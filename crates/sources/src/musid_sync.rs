//! Syncing playlists and liked songs between two signed-in services.
//!
//! A collection of one account, a playlist or the songs it liked, is compared with one of
//! another account: what the target lacks is found there by search and added, and a mirror also
//! removes what the source no longer has. Reading an account's collections and their songs goes
//! through musid-dli where the crate offers it; the writes, and QQ Music's liked songs, which the
//! crate leaves out, are the services' own requests under the saved session, as VoiceFox makes
//! them.

mod journal;
pub use journal::{musid_schedule, musid_sync_due, musid_sync_history};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use futures_util::{StreamExt, stream};
use musid_dli::matcher::{HIGH_CONFIDENCE_SCORE, rank_alternatives};
use musid_dli::provider::{CollectionProvider, PlaylistProvider, TrackSearch};
use musid_dli::session::SessionStore;
use musid_dli::{SearchQuery, StreamQuality, Track, TrackId};
use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::musid::{
    MusidLoginState, MusidProviderInfo, provider_info_by_id, saved_login_status, sync_runtime,
};
use crate::{SourceError, SourceResult};

/// The services a sync can write to.
const SYNC_PROVIDERS: [&str; 2] = ["netease", "qqmusic"];

const NETEASE: &str = "netease";
const QQMUSIC: &str = "qqmusic";

/// How long one request of a sync may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// How long reading one collection whole may take: a long one is several requests.
const COLLECTION_TIMEOUT: Duration = Duration::from_secs(120);

/// How many songs one write carries: NetEase caps a playlist edit at 100 tracks.
const WRITE_BATCH: usize = 100;

/// How many collections one page of an account lists, and how many pages are read.
const COLLECTION_PAGE: usize = 100;
const COLLECTION_PAGES: u32 = 20;

/// How many candidates of a search are matched.
const CANDIDATES: usize = 30;

/// Searches that failed one after another before the run stops asking: a service that fails
/// three in a row is down, not unlucky.
const SEARCH_FAILURES_IN_A_ROW: usize = 3;

/// QQ Music keeps an account's liked songs as the folder `dirid` 201, apart from its playlists.
const QQ_FAVORITES_DIR: &str = "201";
const QQ_FAVORITES_NAME: &str = "我喜欢";
const QQ_PLAYLIST_REFERER: &str = "https://y.qq.com/n/yqq/playlist";
const QQ_MUSICU_URL: &str = "https://u.y.qq.com/cgi-bin/musicu.fcg";

const NETEASE_REFERER: &str = "https://music.163.com/";

const BROWSER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

/// What a search could not place is reported with.
const NOT_FOUND: &str = "The target service has no match for this song";

static RUNS: LazyLock<SyncRuns> = LazyLock::new(SyncRuns::default);

#[derive(Default)]
struct SyncRuns {
    active: Mutex<Option<Arc<AtomicBool>>>,
    progress: Mutex<MusidSyncProgress>,
}

impl SyncRuns {
    fn start(&self) -> SourceResult<ActiveGuard<'_>> {
        let mut active = self.active.lock();
        if active.is_some() {
            return Err(SourceError::InvalidRequest("A sync is already running"));
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        *active = Some(Arc::clone(&cancelled));
        Ok(ActiveGuard {
            runs: self,
            cancelled,
        })
    }

    fn cancel(&self) {
        if let Some(cancelled) = self.active.lock().as_ref() {
            cancelled.store(true, Ordering::Relaxed);
        }
    }
}

struct ActiveGuard<'a> {
    runs: &'a SyncRuns,
    cancelled: Arc<AtomicBool>,
}

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        let mut active = self.runs.active.lock();
        *self.runs.progress.lock() = MusidSyncProgress::default();
        *active = None;
    }
}

/// How long a mirror preview stays valid, and how many of them are kept.
const PREVIEW_TTL: Duration = Duration::from_secs(10 * 60);
const PREVIEW_CAPACITY: usize = 64;

/// What a mirror preview confirmed: the two collections as they were read and the options the
/// owner saw. A run compares the collections with it before it writes or removes anything.
struct MirrorPreview {
    source_provider_id: String,
    target_provider_id: String,
    source_kind: MusidSyncKind,
    source_id: String,
    target: MusidSyncTarget,
    options: MusidSyncOptions,
    source_account: String,
    target_account: String,
    source_ids: HashSet<TrackId>,
    target_ids: HashSet<TrackId>,
    removal_ids: Vec<TrackId>,
    expires: Instant,
}

static MIRROR_PREVIEWS: LazyLock<Mutex<HashMap<String, MirrorPreview>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

impl MirrorPreview {
    /// Whether `source` into `target` under `options` is what was previewed.
    fn is_for(
        &self,
        source: &MusidSyncCollection,
        target: &MusidSyncTarget,
        options: MusidSyncOptions,
    ) -> bool {
        self.source_provider_id == source.provider_id
            && self.source_kind == source.kind
            && self.source_id == source.id
            && self.target_provider_id == target.provider_id()
            && same_target(&self.target, target)
            && self.options == options
    }
}

fn same_collection(a: &MusidSyncCollection, b: &MusidSyncCollection) -> bool {
    a.provider_id == b.provider_id && a.kind == b.kind && a.id == b.id
}

/// The same destination: an existing collection by its identity, or a new playlist by name.
fn same_target(left: &MusidSyncTarget, right: &MusidSyncTarget) -> bool {
    match (left, right) {
        (
            MusidSyncTarget::Existing { collection: a },
            MusidSyncTarget::Existing { collection: b },
        ) => same_collection(a, b),
        (
            MusidSyncTarget::NewPlaylist {
                provider_id: a,
                name: an,
            },
            MusidSyncTarget::NewPlaylist {
                provider_id: b,
                name: bn,
            },
        ) => a == b && an == bn,
        _ => false,
    }
}

fn issue_preview(preview: MirrorPreview) -> SourceResult<String> {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).map_err(|error| SourceError::Other(error.to_string()))?;
    let token: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let now = Instant::now();
    let mut previews = MIRROR_PREVIEWS.lock();
    previews.retain(|_, entry| entry.expires > now);
    while previews.len() >= PREVIEW_CAPACITY {
        let Some(oldest) = previews
            .iter()
            .min_by_key(|(_, entry)| entry.expires)
            .map(|(token, _)| token.clone())
        else {
            break;
        };
        previews.remove(&oldest);
    }
    previews.insert(
        token.clone(),
        MirrorPreview {
            expires: now + PREVIEW_TTL,
            ..preview
        },
    );
    Ok(token)
}

/// Takes the preview `token` for a mirror of `source` into `target`; a preview works once.
fn take_preview(
    token: &str,
    source: &MusidSyncCollection,
    target: &MusidSyncTarget,
    options: MusidSyncOptions,
    source_account: &str,
    target_account: &str,
) -> SourceResult<MirrorPreview> {
    let stale =
        || SourceError::InvalidRequest("The preview is no longer valid; preview the mirror again");
    let mut previews = MIRROR_PREVIEWS.lock();
    let preview = previews.remove(token).ok_or_else(stale)?;
    if preview.expires <= Instant::now()
        || !preview.is_for(source, target, options)
        || preview.source_account != source_account
        || preview.target_account != target_account
    {
        return Err(stale());
    }
    Ok(preview)
}

/// A playlist of a signed-in account, or the songs it liked.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
pub enum MusidSyncKind {
    #[default]
    Playlist,
    Favorites,
}

/// One collection of a signed-in account, as its service lists it.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
pub struct MusidSyncCollection {
    pub kind: MusidSyncKind,
    pub id: String,
    pub name: String,
    pub provider_id: String,
    pub track_count: u32,
}

/// What a sync writes into: a collection the target account already has, or a playlist created
/// on its service with that name.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
pub enum MusidSyncTarget {
    Existing { collection: MusidSyncCollection },
    NewPlaylist { provider_id: String, name: String },
}

impl MusidSyncTarget {
    fn provider_id(&self) -> &str {
        match self {
            Self::Existing { collection } => &collection.provider_id,
            Self::NewPlaylist { provider_id, .. } => provider_id,
        }
    }

    /// Whether it names `collection` itself, which nothing can sync into.
    fn is(&self, collection: &MusidSyncCollection) -> bool {
        matches!(self, Self::Existing { collection: target } if same_collection(target, collection))
    }
}

/// Whether a sync goes one way or both.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
pub enum MusidSyncDirection {
    /// From the source into the target.
    #[default]
    SourceToTarget,
    /// Each way, as two syncs.
    Bidirectional,
}

/// What a sync does with the songs the target holds beyond the source.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
pub enum MusidSyncPolicy {
    /// Leaves them: the target only gains.
    #[default]
    Additive,
    /// Removes them, so the target comes to hold what the source does.
    Mirror,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
pub struct MusidSyncOptions {
    pub direction: MusidSyncDirection,
    pub policy: MusidSyncPolicy,
}

/// What one sync would do.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
pub struct MusidSyncPlan {
    pub source: MusidSyncCollection,
    pub target: MusidSyncTarget,
    /// What the plan counted when it was made; a sync reads its collections again.
    #[serde(default)]
    pub additions: u32,
    #[serde(default)]
    pub removals: u32,
    #[serde(default)]
    pub already_present: u32,
    /// A mirror's confirmation: the run only removes what this preview saw, and only while
    /// the collections are as they were when it was made. Every other plan leaves it empty.
    #[serde(default)]
    pub preview_token: Option<String>,
    #[serde(default)]
    pub to_add: Vec<String>,
    #[serde(default)]
    pub to_remove: Vec<String>,
    #[serde(default)]
    pub conflicts: Vec<String>,
}

/// One song a sync could not place on the target service.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
pub struct MusidSyncFailure {
    pub title: String,
    pub artist: String,
    pub reason: String,
}

/// What one sync did.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize)]
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
pub struct MusidSyncReport {
    pub source_provider_id: String,
    pub target_provider_id: String,
    pub target_name: String,
    pub added: u32,
    pub removed: u32,
    pub already_present: u32,
    pub failed: Vec<MusidSyncFailure>,
    /// The sync was stopped before its end; what it had written by then stays written.
    pub cancelled: bool,
    /// What ended the sync before its end, when a request failed. Counting stops there; what
    /// was confirmed before it stays counted.
    #[serde(default)]
    pub error: Option<String>,
    /// Writes that were sent but whose outcome the service did not confirm. They may or may
    /// not have taken effect.
    #[serde(default)]
    pub unconfirmed: u32,
}

/// Where the sync that runs is.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize)]
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
pub struct MusidSyncProgress {
    /// How many of the songs to add have been placed on the target service, and how many there are.
    pub placed: u32,
    pub to_place: u32,
    /// How many of those have been written, and how many there are to write.
    pub written: u32,
    pub to_write: u32,
}

/// Where the sync that runs is, for whoever shows it.
pub fn musid_sync_progress() -> MusidSyncProgress {
    *RUNS.progress.lock()
}

fn show_progress(
    progress: &Mutex<MusidSyncProgress>,
    placed: usize,
    to_place: usize,
    written: usize,
    to_write: usize,
) {
    *progress.lock() = MusidSyncProgress {
        placed: placed as u32,
        to_place: to_place as u32,
        written: written as u32,
        to_write: to_write as u32,
    };
}

/// Stops the sync that is running, if one is.
pub fn musid_sync_cancel() {
    RUNS.cancel();
}

/// The services a sync can write to, each with a saved, unexpired session.
pub fn musid_sync_providers() -> Vec<MusidProviderInfo> {
    let runtime = sync_runtime();
    SYNC_PROVIDERS
        .iter()
        .filter(|id| {
            matches!(
                saved_login_status(&runtime.sessions, id),
                MusidLoginState::LoggedIn { .. }
            )
        })
        .filter_map(|id| provider_info_by_id(id))
        .collect()
}

/// The playlists and the liked songs of `provider_id`'s signed-in account.
pub async fn musid_sync_collections(provider_id: &str) -> SourceResult<Vec<MusidSyncCollection>> {
    crate::offline::check()?;
    sync_services().service(provider_id)?.collections().await
}

/// What syncing `source` into `target` would do: one plan, or two when the sync goes both ways.
/// A mirror goes one way only and its plan carries the preview token the run needs.
pub async fn musid_sync_plan(
    source: MusidSyncCollection,
    target: MusidSyncTarget,
    options: MusidSyncOptions,
) -> SourceResult<Vec<MusidSyncPlan>> {
    let services = sync_services();
    sync_plan_with(&services, source, target, options).await
}

async fn sync_plan_with(
    backend: &dyn SyncBackend,
    source: MusidSyncCollection,
    target: MusidSyncTarget,
    options: MusidSyncOptions,
) -> SourceResult<Vec<MusidSyncPlan>> {
    crate::offline::check()?;
    if target.is(&source) {
        return Err(SourceError::InvalidRequest(
            "A collection cannot be synced into itself",
        ));
    }
    // Each direction of a mirror computes its removals from the collections as they were
    // before anything is written; the two would disagree after the first wrote.
    if options.policy == MusidSyncPolicy::Mirror
        && options.direction == MusidSyncDirection::Bidirectional
    {
        return Err(SourceError::InvalidRequest(
            "A mirror goes one way only; choose one direction",
        ));
    }
    let source_account = backend.account(&source.provider_id);
    let target_account = backend.account(target.provider_id());
    let mut plans = vec![
        plan_one(
            backend,
            &source,
            &target,
            options,
            &source_account,
            &target_account,
        )
        .await?,
    ];
    if options.direction == MusidSyncDirection::Bidirectional {
        let MusidSyncTarget::Existing { collection: back } = &target else {
            return Err(SourceError::InvalidRequest(
                "A sync in both directions needs an existing target",
            ));
        };
        plans.push(
            plan_one(
                backend,
                back,
                &MusidSyncTarget::Existing {
                    collection: source.clone(),
                },
                options,
                &target_account,
                &source_account,
            )
            .await?,
        );
    }
    Ok(plans)
}

async fn plan_one(
    backend: &dyn SyncBackend,
    source: &MusidSyncCollection,
    target: &MusidSyncTarget,
    options: MusidSyncOptions,
    source_account: &str,
    target_account: &str,
) -> SourceResult<MusidSyncPlan> {
    let from = backend.service(&source.provider_id)?;
    let to = backend.service(target.provider_id())?;
    let planned = plan_of(from.as_ref(), to.as_ref(), source, target, options.policy).await?;
    let mut plan = planned.plan;
    if options.policy == MusidSyncPolicy::Mirror {
        plan.preview_token = Some(issue_preview(MirrorPreview {
            source_provider_id: source.provider_id.clone(),
            target_provider_id: target.provider_id().to_owned(),
            source_kind: source.kind,
            source_id: source.id.clone(),
            target: target.clone(),
            options,
            source_account: source_account.to_owned(),
            target_account: target_account.to_owned(),
            source_ids: planned.source_ids,
            target_ids: planned.target_ids,
            removal_ids: planned.removal_ids,
            expires: Instant::now(),
        })?);
    }
    Ok(plan)
}

/// Does what `plans` say, each after reading its two collections again. A stopped sync ends
/// the run: the reports tell what each had written. A failed request also ends it, and its
/// report says what failed and what was confirmed before.
pub async fn musid_sync_run(
    plans: Vec<MusidSyncPlan>,
    options: MusidSyncOptions,
) -> SourceResult<Vec<MusidSyncReport>> {
    let services = sync_services();
    let reports = sync_run_with(&services, plans, options).await?;
    journal::record(&reports);
    Ok(reports)
}

async fn sync_run_with(
    backend: &dyn SyncBackend,
    plans: Vec<MusidSyncPlan>,
    options: MusidSyncOptions,
) -> SourceResult<Vec<MusidSyncReport>> {
    crate::offline::check()?;
    if plans.is_empty()
        || plans.len() > 2
        || (options.policy == MusidSyncPolicy::Mirror
            && (plans.len() != 1 || options.direction == MusidSyncDirection::Bidirectional))
    {
        return Err(SourceError::InvalidRequest(
            "Invalid sync directions or plan count",
        ));
    }
    if plans.iter().any(|plan| plan.target.is(&plan.source)) {
        return Err(SourceError::InvalidRequest(
            "A collection cannot be synced into itself",
        ));
    }
    let active = RUNS.start()?;
    let cancelled = || active.cancelled.load(Ordering::Relaxed);
    let mut reports = Vec::with_capacity(plans.len());
    for plan in plans {
        let mirror = if options.policy == MusidSyncPolicy::Mirror {
            let token = plan.preview_token.as_deref().ok_or_else(|| {
                SourceError::InvalidRequest(
                    "A mirror needs a preview: preview it again before running it",
                )
            })?;
            let source_account = backend.account(&plan.source.provider_id);
            let target_account = backend.account(plan.target.provider_id());
            Some(take_preview(
                token,
                &plan.source,
                &plan.target,
                options,
                &source_account,
                &target_account,
            )?)
        } else {
            None
        };
        let (from, to) = match backend.service(&plan.source.provider_id).and_then(|from| {
            backend
                .service(plan.target.provider_id())
                .map(|to| (from, to))
        }) {
            Ok(services) => services,
            Err(error) => {
                reports.push(MusidSyncReport {
                    error: Some(error.to_string()),
                    ..header(&plan.source, &plan.target)
                });
                break;
            }
        };
        let report = match run_plan(
            from.as_ref(),
            to.as_ref(),
            &plan.source,
            &plan.target,
            options.policy,
            &cancelled,
            (mirror.as_ref(), &active.runs.progress),
        )
        .await
        {
            Ok(report) => report,
            // Stopped while still reading, which writes nothing; the plans before it keep
            // their reports.
            Err(SourceError::Cancelled) => MusidSyncReport {
                cancelled: true,
                ..header(&plan.source, &plan.target)
            },
            Err(error) => {
                reports.push(MusidSyncReport {
                    error: Some(error.to_string()),
                    ..header(&plan.source, &plan.target)
                });
                break;
            }
        };
        let stopped = report.cancelled || report.error.is_some();
        reports.push(report);
        if stopped {
            break;
        }
    }
    Ok(reports)
}

/// A report that has done nothing yet.
fn header(source: &MusidSyncCollection, target: &MusidSyncTarget) -> MusidSyncReport {
    MusidSyncReport {
        source_provider_id: source.provider_id.clone(),
        target_provider_id: target.provider_id().to_owned(),
        target_name: match target {
            MusidSyncTarget::Existing { collection } => collection.name.clone(),
            MusidSyncTarget::NewPlaylist { name, .. } => name.clone(),
        },
        ..Default::default()
    }
}

/// What one service does for a sync.
#[async_trait::async_trait]
trait Service: Send + Sync {
    async fn collections(&self) -> SourceResult<Vec<MusidSyncCollection>>;
    /// The songs of `collection`, and whether the service confirmed the whole list was read.
    async fn songs(&self, collection: &MusidSyncCollection) -> SourceResult<Snapshot>;
    async fn create_playlist(&self, name: &str) -> SourceResult<MusidSyncCollection>;
    async fn add(
        &self,
        collection: &MusidSyncCollection,
        songs: &[Track],
        cancelled: &CancelFlag<'_>,
    ) -> SourceResult<WriteResult>;
    async fn remove(
        &self,
        collection: &MusidSyncCollection,
        songs: &[Track],
        cancelled: &CancelFlag<'_>,
    ) -> SourceResult<WriteResult>;
    async fn validate_removals(
        &self,
        _collection: &MusidSyncCollection,
        _songs: &[Track],
    ) -> SourceResult<()> {
        Ok(())
    }
    /// The songs a search for `song` finds on this service.
    async fn find(&self, song: &Track) -> SourceResult<Vec<Track>>;
}

/// Tells a write whether the owner stopped the sync.
type CancelFlag<'a> = dyn Fn() -> bool + Send + Sync + 'a;

/// The songs of a collection, and whether none is missing.
#[derive(Clone, Debug, Default)]
struct Snapshot {
    songs: Vec<Track>,
    complete: bool,
}

/// What writing to one service did.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct WriteResult {
    /// Songs the service confirmed as written.
    confirmed: usize,
    /// Songs whose write was sent and whose outcome the service did not confirm.
    unconfirmed: usize,
    /// The owner stopped the sync before the next song was sent.
    cancelled: bool,
    /// Songs the service refused, by their index in the batch, with the reason.
    failed: Vec<(usize, String)>,
    /// What ended the batch; songs neither confirmed nor listed in `failed` were not sent.
    error: Option<String>,
}

/// Where a sync's services come from, and who is signed in to each.
trait SyncBackend: Send + Sync {
    fn service(&self, provider_id: &str) -> SourceResult<Arc<dyn Service>>;
    fn account(&self, provider_id: &str) -> String;
}

/// What a plan computed, with the snapshots a mirror preview is bound to.
struct Planned {
    plan: MusidSyncPlan,
    source_ids: HashSet<TrackId>,
    target_ids: HashSet<TrackId>,
    removal_ids: Vec<TrackId>,
}

async fn plan_of(
    from: &dyn Service,
    to: &dyn Service,
    source: &MusidSyncCollection,
    target: &MusidSyncTarget,
    policy: MusidSyncPolicy,
) -> SourceResult<Planned> {
    let source_snapshot = from.songs(source).await?;
    if policy == MusidSyncPolicy::Mirror && !source_snapshot.complete {
        return Err(SourceError::InvalidRequest(
            "The source collection could not be read completely, so a mirror would remove the wrong songs"
                .into(),
        ));
    }
    let target_songs = match target {
        MusidSyncTarget::Existing { collection } => {
            let snapshot = to.songs(collection).await?;
            if policy == MusidSyncPolicy::Mirror && !snapshot.complete {
                return Err(SourceError::InvalidRequest(
                    "The target collection was not read completely",
                ));
            }
            snapshot.songs
        }
        MusidSyncTarget::NewPlaylist { .. } => Vec::new(),
    };
    let difference = difference(
        &source_snapshot.songs,
        &target_songs,
        policy == MusidSyncPolicy::Mirror,
    );
    Ok(Planned {
        plan: MusidSyncPlan {
            source: source.clone(),
            target: target.clone(),
            additions: difference.additions.len() as u32,
            removals: difference.removals.len() as u32,
            already_present: difference.present as u32,
            preview_token: None,
            to_add: difference.additions.iter().map(describe).collect(),
            to_remove: difference.removals.iter().map(describe).collect(),
            conflicts: difference.conflicts.clone(),
        },
        removal_ids: difference
            .removals
            .iter()
            .map(|song| song.id.clone())
            .collect(),
        source_ids: source_snapshot
            .songs
            .iter()
            .map(|song| song.id.clone())
            .collect(),
        target_ids: target_songs.iter().map(|song| song.id.clone()).collect(),
    })
}

async fn run_plan(
    from: &dyn Service,
    to: &dyn Service,
    source: &MusidSyncCollection,
    target: &MusidSyncTarget,
    policy: MusidSyncPolicy,
    cancelled: &CancelFlag<'_>,
    (mirror, progress): (Option<&MirrorPreview>, &Mutex<MusidSyncProgress>),
) -> SourceResult<MusidSyncReport> {
    let mut report = header(source, target);
    if policy == MusidSyncPolicy::Mirror && mirror.is_none() {
        return Err(SourceError::InvalidRequest(
            "A mirror needs a preview: preview it again before running it",
        ));
    }
    let source_snapshot = from.songs(source).await?;
    if cancelled() {
        report.cancelled = true;
        return Ok(report);
    }
    let collection = match target {
        MusidSyncTarget::Existing { collection } => Some(collection.clone()),
        MusidSyncTarget::NewPlaylist { .. } => None,
    };
    let target_songs = match &collection {
        Some(collection) => {
            let snapshot = to.songs(collection).await?;
            if cancelled() {
                report.cancelled = true;
                return Ok(report);
            }
            if mirror.is_some() && !snapshot.complete {
                return Err(SourceError::InvalidRequest(
                    "The target collection was not read completely",
                ));
            }
            snapshot.songs
        }
        None => Vec::new(),
    };
    if let Some(preview) = mirror {
        if !source_snapshot.complete {
            return Err(SourceError::InvalidRequest(
                "The source collection could not be read completely, so nothing was removed",
            ));
        }
        let source_ids: HashSet<TrackId> = source_snapshot
            .songs
            .iter()
            .map(|song| song.id.clone())
            .collect();
        let target_ids: HashSet<TrackId> =
            target_songs.iter().map(|song| song.id.clone()).collect();
        if source_ids != preview.source_ids || target_ids != preview.target_ids {
            return Err(SourceError::InvalidRequest(
                "The collections changed since the preview; preview the mirror again",
            ));
        }
    }
    let mut collection = collection;
    let difference = difference(
        &source_snapshot.songs,
        &target_songs,
        policy == MusidSyncPolicy::Mirror,
    );
    if let Some(preview) = mirror {
        if !difference
            .removals
            .iter()
            .map(|song| &song.id)
            .eq(preview.removal_ids.iter())
        {
            return Err(SourceError::InvalidRequest(
                "The songs to remove changed; preview the mirror again",
            ));
        }
        if let Some(collection) = &collection {
            to.validate_removals(collection, &difference.removals)
                .await?;
        }
    }
    report.already_present = difference.present as u32;
    if mirror.is_some() && !difference.conflicts.is_empty() {
        report.error = Some("Review conflicting recordings before mirroring".into());
        return Ok(report);
    }
    // Every song is placed before any is written: one the search cannot place is reported.
    let mut resolved = Vec::with_capacity(difference.additions.len());
    show_progress(progress, 0, difference.additions.len(), 0, 0);
    // Preserve playlist order and limit the number of requests in flight.
    let mut reserved: HashSet<_> = target_songs.iter().map(|s| s.id.clone()).collect();
    let requests = difference
        .additions
        .iter()
        .enumerate()
        .map(|(placed, song)| async move { (placed, song, to.find(song).await) })
        .collect::<Vec<_>>();
    let mut pending = stream::iter(requests).buffered(3);
    let mut failures_in_a_row = 0usize;
    loop {
        if cancelled() {
            report.cancelled = true;
            return Ok(report);
        }
        let next = tokio::select! {
            next = pending.next() => next,
            () = tokio::time::sleep(Duration::from_millis(200)) => continue,
        };
        let Some((placed, song, result)) = next else {
            break;
        };
        let candidates = match result {
            Ok(candidates) => candidates,
            Err(error) => {
                // One song's search failing is that song's failure; what was placed is still
                // written. A service that fails several searches in a row is down, and is asked
                // no further.
                failures_in_a_row += 1;
                if failures_in_a_row >= SEARCH_FAILURES_IN_A_ROW {
                    report.error = Some(error.to_string());
                    return Ok(report);
                }
                report.failed.push(MusidSyncFailure {
                    title: song.title.clone(),
                    artist: song.artists.join(" / "),
                    reason: error.to_string(),
                });
                show_progress(progress, placed + 1, difference.additions.len(), 0, 0);
                continue;
            }
        };
        failures_in_a_row = 0;
        let taken = candidates
            .iter()
            .enumerate()
            .filter_map(|(i, t)| reserved.contains(&t.id).then_some(i))
            .collect();
        match best_match(song, &candidates, &taken) {
            Some(index) => {
                reserved.insert(candidates[index].id.clone());
                resolved.push(candidates[index].clone());
            }
            None => report.failed.push(MusidSyncFailure {
                title: song.title.clone(),
                artist: song.artists.join(" / "),
                reason: NOT_FOUND.into(),
            }),
        }
        show_progress(progress, placed + 1, difference.additions.len(), 0, 0);
    }
    drop(pending);
    if collection.is_none() && !resolved.is_empty() {
        let MusidSyncTarget::NewPlaylist { name, .. } = target else {
            unreachable!("only a new playlist has no collection yet")
        };
        if cancelled() {
            report.cancelled = true;
            return Ok(report);
        }
        collection = match to.create_playlist(name).await {
            Ok(created) => Some(created),
            Err(error) => {
                report.error = Some(error.to_string());
                return Ok(report);
            }
        };
    }
    let Some(collection) = collection.as_ref() else {
        return Ok(report);
    };
    show_progress(
        progress,
        difference.additions.len(),
        difference.additions.len(),
        0,
        resolved.len(),
    );
    let mut wrote_all = resolved.len() == difference.additions.len();
    for batch in resolved.chunks(WRITE_BATCH) {
        if cancelled() {
            report.cancelled = true;
            return Ok(report);
        }
        let result = match to.add(collection, batch, cancelled).await {
            Ok(result) => result,
            Err(error) => {
                report.error = Some(error.to_string());
                return Ok(report);
            }
        };
        let result = reconcile_write(to, collection, batch, true, result, cancelled).await;
        record_write(&mut report, batch, &result, true);
        if result.cancelled {
            report.cancelled = true;
            return Ok(report);
        }
        if let Some(error) = result.error {
            report.error = Some(error);
            return Ok(report);
        }
        if result.confirmed != batch.len() || !result.failed.is_empty() || result.unconfirmed > 0 {
            wrote_all = false;
        }
        show_progress(
            progress,
            difference.additions.len(),
            difference.additions.len(),
            report.added as usize,
            resolved.len(),
        );
    }
    if difference.removals.is_empty() {
        return Ok(report);
    }
    // A mirror removes only after every addition was confirmed: a song whose addition is
    // unconfirmed or failed must not be replaced by a removal of what the target holds.
    if !wrote_all || report.error.is_some() {
        report.error =
            Some("The mirror removed nothing because not every song could be added".into());
        return Ok(report);
    }
    for batch in difference.removals.chunks(WRITE_BATCH) {
        if cancelled() {
            report.cancelled = true;
            return Ok(report);
        }
        let result = match to.remove(collection, batch, cancelled).await {
            Ok(result) => result,
            Err(error) => {
                report.error = Some(error.to_string());
                return Ok(report);
            }
        };
        let result = reconcile_write(to, collection, batch, false, result, cancelled).await;
        record_write(&mut report, batch, &result, false);
        if result.cancelled {
            report.cancelled = true;
            return Ok(report);
        }
        if let Some(error) = result.error {
            report.error = Some(error);
            return Ok(report);
        }
    }
    Ok(report)
}

// Services either send the entire batch or stop at the first lost response.
// Never replay an ambiguous write. Reconcile only explicit IDs on a complete read.
async fn reconcile_write(
    to: &dyn Service,
    collection: &MusidSyncCollection,
    batch: &[Track],
    adding: bool,
    mut result: WriteResult,
    cancelled: &CancelFlag<'_>,
) -> WriteResult {
    if result.unconfirmed == 0 || result.cancelled || cancelled() {
        return result;
    }
    let sent = result.confirmed + result.failed.len() + result.unconfirmed;
    if sent > batch.len() || !result.failed.is_empty() {
        return result;
    }
    if let Ok(snapshot) = to.songs(collection).await
        && snapshot.complete
        && !cancelled()
    {
        let ids: HashSet<_> = snapshot.songs.iter().map(|t| &t.id).collect();
        let checked = batch[result.confirmed..sent]
            .iter()
            .filter(|t| ids.contains(&t.id) == adding)
            .count();
        result.unconfirmed -= checked;
        result.confirmed += checked;
        if result.confirmed == batch.len() {
            result.error = None;
        }
    }
    result
}

/// Adds what one write confirmed, failed or left unknown to `report`.
fn record_write(report: &mut MusidSyncReport, songs: &[Track], result: &WriteResult, adding: bool) {
    if adding {
        report.added += result.confirmed as u32;
    } else {
        report.removed += result.confirmed as u32;
    }
    report.unconfirmed += result.unconfirmed as u32;
    for (index, reason) in &result.failed {
        if let Some(song) = songs.get(*index) {
            report.failed.push(MusidSyncFailure {
                title: song.title.clone(),
                artist: song.artists.join(" / "),
                reason: reason.clone(),
            });
        }
    }
}

/// What `target` lacks of `source`, and, for a mirror, what it holds beyond it.
struct Difference {
    additions: Vec<Track>,
    removals: Vec<Track>,
    present: usize,
    conflicts: Vec<String>,
}

/// A song is matched to the target's song that is the same recording: the same id, then the same
/// ISRC, then the same title, artists and album, and else the best match the scorer trusts. A
/// live or a remix of a song is another song, which the scorer's version check says.
fn difference(source: &[Track], target: &[Track], mirror: bool) -> Difference {
    let mut by_id = HashMap::new();
    let mut by_isrc: HashMap<String, Vec<usize>> = HashMap::new();
    let mut by_key: HashMap<(String, String, String), Vec<usize>> = HashMap::new();
    for (index, song) in target.iter().enumerate() {
        by_id.insert(song.id.clone(), index);
        if let Some(isrc) = isrc_of(song) {
            by_isrc.entry(isrc).or_default().push(index);
        }
        by_key.entry(exact_key(song)).or_default().push(index);
    }
    let mut used = HashSet::new();
    let mut additions = Vec::new();
    let mut missing = Vec::new();
    let mut present = 0usize;
    let mut seen = HashSet::new();
    for song in source {
        // A playlist that repeats a song needs it once.
        if !seen.insert(song.id.clone()) {
            continue;
        }
        let same_id = by_id
            .get(&song.id)
            .copied()
            .filter(|index| !used.contains(index));
        let exact = by_key.get(&exact_key(song));
        let compatible =
            |index: &usize| !used.contains(index) && compatible_recording(song, &target[*index]);
        let same_isrc = || {
            isrc_of(song)
                .and_then(|id| by_isrc.get(&id))
                .and_then(|indices| indices.iter().copied().find(compatible))
        };
        let same_key = || exact.and_then(|indices| indices.iter().copied().find(compatible));
        let found = same_id
            .or_else(same_isrc)
            .or_else(same_key)
            .or_else(|| scored(song, target, &used));
        match found {
            Some(index) => {
                used.insert(index);
                present += 1;
            }
            None => {
                additions.push(song.clone());
                missing.push(song);
            }
        }
    }
    // The target's song of the same title and artists that no source song took, and that is
    // another recording: another length, another recording id, a version of it, or one whose
    // length is not known to tell. Which one is meant is for the person to decide. Only a song
    // nothing was matched to counts, so two versions of one song in the source are not a
    // conflict with the target's one.
    let mut conflicts = Vec::new();
    for song in missing {
        let key = title_artists_key(song);
        let another_recording = |other: &Track| {
            !compatible_recording(song, other)
                || rank_alternatives(song, std::slice::from_ref(other), 0)
                    .first()
                    .is_some_and(|matched| {
                        matched.flags.version_token_mismatch || matched.flags.duration_unknown
                    })
        };
        if let Some(other) = target
            .iter()
            .enumerate()
            .filter(|(index, _)| !used.contains(index))
            .map(|(_, other)| other)
            .find(|other| title_artists_key(other) == key && another_recording(other))
        {
            conflicts.push(format!("{} ↔ {}", describe(song), describe(other)));
        }
    }
    let held = used.iter().map(|&i| &target[i].id).collect::<HashSet<_>>();
    let removals = (mirror && conflicts.is_empty())
        .then(|| {
            target
                .iter()
                .enumerate()
                .filter(|(index, song)| !used.contains(index) && !held.contains(&song.id))
                .map(|(_, song)| song.clone())
                .collect()
        })
        .unwrap_or_default();
    Difference {
        additions,
        removals,
        present,
        conflicts,
    }
}

/// The song in `candidates` that is `song` on another service.
fn best_match(song: &Track, candidates: &[Track], used: &HashSet<usize>) -> Option<usize> {
    let locate = |test: &dyn Fn(&Track) -> bool| {
        candidates
            .iter()
            .enumerate()
            .position(|(i, other)| !used.contains(&i) && test(other))
    };
    locate(&|other| other.id == song.id)
        .or_else(|| {
            isrc_of(song).and_then(|id| {
                locate(&|other| {
                    isrc_of(other).as_ref() == Some(&id) && compatible_recording(song, other)
                })
            })
        })
        .or_else(|| {
            locate(&|other| {
                exact_key(other) == exact_key(song) && compatible_recording(song, other)
            })
        })
        .or_else(|| scored(song, candidates, used))
}

fn describe(track: &Track) -> String {
    let duration = track
        .duration
        .map(|d| format!("{}:{:02}", d.as_secs() / 60, d.as_secs() % 60))
        .unwrap_or_default();
    format!(
        "{} · {} · {} · {}",
        track.title,
        track.artists.join(" / "),
        track.album.as_deref().unwrap_or_default(),
        duration
    )
}

pub(crate) fn compatible_recording(a: &Track, b: &Track) -> bool {
    if let (Some(a), Some(b)) = (isrc_of(a), isrc_of(b))
        && a != b
    {
        return false;
    }
    if let (Some(a), Some(b)) = (a.duration, b.duration)
        && a.abs_diff(b) > Duration::from_secs(8)
    {
        return false;
    }
    true
}

/// The best match the scorer trusts: [`HIGH_CONFIDENCE_SCORE`] at least, and no version of the
/// song that only one side carries.
fn scored(song: &Track, candidates: &[Track], used: &HashSet<usize>) -> Option<usize> {
    rank_alternatives(song, candidates, HIGH_CONFIDENCE_SCORE)
        .into_iter()
        .filter(|matched| {
            !matched.flags.version_token_mismatch && compatible_recording(song, &matched.track)
        })
        .find_map(|matched| {
            candidates
                .iter()
                .enumerate()
                .position(|(i, candidate)| !used.contains(&i) && candidate.id == matched.track.id)
        })
}

fn isrc_of(song: &Track) -> Option<String> {
    song.isrc
        .as_deref()
        .map(str::trim)
        .filter(|isrc| !isrc.is_empty())
        .map(|isrc| isrc.to_ascii_uppercase().replace(['-', ' '], ""))
}

/// Title, artists in order of name, and album without case or spacing, for an exact comparison.
fn exact_key(song: &Track) -> (String, String, String) {
    let (title, artists) = title_artists_key(song);
    (
        title,
        artists,
        song.album.as_deref().map(fold).unwrap_or_default(),
    )
}

/// Title and artists in order of name without case or spacing: what [`exact_key`] compares
/// without the album, so a song is found again on another release.
fn title_artists_key(song: &Track) -> (String, String) {
    let mut artists = song.artists.clone();
    artists.sort();
    (fold(&song.title), fold(&artists.join("\u{1}")))
}

fn fold(text: &str) -> String {
    text.chars()
        .filter(|character| !character.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

struct Services {
    sessions: SessionStore,
}

impl SyncBackend for Services {
    fn service(&self, provider_id: &str) -> SourceResult<Arc<dyn Service>> {
        cookies_of(&self.sessions, provider_id)?;
        match provider_id {
            NETEASE => {
                let provider = Arc::new(
                    musid_dli::source_netease::NeteaseProvider::new()
                        .with_session_store(self.sessions.clone()),
                );
                Ok(Arc::new(NeteaseSync {
                    collections: provider.clone(),
                    search: provider,
                    sessions: self.sessions.clone(),
                    http: http(),
                }))
            }
            QQMUSIC => {
                let provider = Arc::new(
                    musid_dli::source_qqmusic::QqMusicProvider::new()
                        .with_session_store(self.sessions.clone()),
                );
                Ok(Arc::new(QqMusicSync {
                    playlists: provider.clone(),
                    search: provider,
                    sessions: self.sessions.clone(),
                    http: http(),
                    created: Mutex::new(HashMap::new()),
                }))
            }
            _ => Err(SourceError::InvalidRequest("This service cannot sync")),
        }
    }

    fn account(&self, provider_id: &str) -> String {
        let Some(session) = self.sessions.get(provider_id) else {
            return String::new();
        };
        // Bind previews to the account and its credentials without retaining a copy of them.
        serde_json::to_vec(&session)
            .ok()
            .map_or_else(String::new, |bytes| {
                blake3::hash(&bytes).to_hex().to_string()
            })
    }
}

fn sync_services() -> Services {
    let runtime = sync_runtime();
    let sessions = SessionStore::default();
    for id in SYNC_PROVIDERS {
        if let Some(session) = runtime.sessions.get(id) {
            let _ = sessions.set(id, session);
        }
    }
    Services { sessions }
}

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .user_agent(BROWSER_AGENT)
        .build()
        .unwrap_or_default()
}

fn network(error: reqwest::Error) -> SourceError {
    SourceError::Network(error.to_string())
}

fn service_name(provider_id: &str) -> String {
    provider_info_by_id(provider_id).map_or_else(|| provider_id.to_owned(), |info| info.name)
}

/// The saved session of `provider_id`, as its service wants the cookies sent.
fn cookies_of(sessions: &SessionStore, provider_id: &str) -> SourceResult<String> {
    let session = sessions.get(provider_id).ok_or_else(|| {
        SourceError::Auth(format!("{} is not signed in", service_name(provider_id)))
    })?;
    if session.tokens.contains_key("login_expired") {
        return Err(SourceError::Auth(format!(
            "{}'s session has expired",
            service_name(provider_id)
        )));
    }
    Ok(cookie_header(&session.cookies))
}

fn cookie_header(cookies: &BTreeMap<String, String>) -> String {
    cookies
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// A service's refusal, with the code it answered.
fn refused(answer: &Value, what: &str) -> SourceError {
    SourceError::Other(format!(
        "{what}: the service answered code {}",
        answer["code"]
    ))
}

/// The JSON of an answer, which some QQ Music endpoints wrap in a callback.
async fn answer(response: reqwest::Response) -> SourceResult<Value> {
    let response = response.error_for_status().map_err(network)?;
    let status = response.status();
    if !status.is_success() {
        return Err(SourceError::Network(format!("HTTP {status}")));
    }
    let text = response.text().await.map_err(network)?;
    serde_json::from_str(unpadded(&text))
        .map_err(|error| SourceError::Network(format!("HTTP {status}: {error}")))
}

/// An answer without the JSONP shell some QQ Music endpoints wrap it in.
fn unpadded(text: &str) -> &str {
    let body = text.trim();
    if body.starts_with('{') {
        return body;
    }
    match body
        .split_once('(')
        .and_then(|(_, rest)| rest.rsplit_once(')'))
    {
        Some((inner, _)) => inner.trim(),
        None => body,
    }
}

/// Every song of the collection `id`, as `collections` reads it.
async fn whole(collections: &Arc<dyn CollectionProvider>, id: &str) -> SourceResult<Vec<Track>> {
    tokio::time::timeout(COLLECTION_TIMEOUT, collections.playlist_tracks(id))
        .await
        .map_err(|_| SourceError::Network("The service did not answer in time".into()))?
        .map_err(|error| SourceError::Network(error.to_string()))
}

/// The songs a search for `song` finds: by title and artists, and by title alone when that finds
/// nothing; each once, at most [`CANDIDATES`]. A search the service answers with nothing is one
/// that finds nothing; any other failure is the sync's.
// Short-lived per-provider cache only for strong matches. No URLs are persisted.
type MatchCache = HashMap<(String, TrackId), (Instant, Track)>;
static MATCHES: LazyLock<Mutex<MatchCache>> = LazyLock::new(Mutex::default);
pub(crate) fn clear_matches() {
    MATCHES.lock().clear();
}

async fn cached_candidates(search: &dyn TrackSearch, song: &Track) -> SourceResult<Vec<Track>> {
    let key = (search.id().to_owned(), song.id.clone());
    if let Some((at, candidate)) = MATCHES.lock().get(&key)
        && at.elapsed() < Duration::from_secs(1200)
        && best_match(song, std::slice::from_ref(candidate), &HashSet::new()).is_some()
    {
        return Ok(vec![candidate.clone()]);
    }
    let found = search_candidates(search, song).await?;
    if let Some(index) = best_match(song, &found, &HashSet::new()) {
        let mut cache = MATCHES.lock();
        if cache.len() >= 2048 {
            cache.clear();
        }
        cache.insert(key, (Instant::now(), found[index].clone()));
    }
    Ok(found)
}

async fn search_candidates(search: &dyn TrackSearch, song: &Track) -> SourceResult<Vec<Track>> {
    let queries = [
        format!("{} {}", song.title, song.artists.join(" ")),
        song.title.clone(),
    ];
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    for query in queries {
        if query.trim().is_empty() {
            continue;
        }
        let query = SearchQuery::new(query);
        let request = async {
            let mut response = search.search(&query).await;
            for delay in [2, 4] {
                if !matches!(response, Err(musid_dli::Error::RateLimited { .. })) {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(delay)).await;
                response = search.search(&query).await;
            }
            response
        };
        let page = match tokio::time::timeout(REQUEST_TIMEOUT, request).await {
            Ok(Ok(page)) => page,
            // NetEase answers a search without results with its code 400, saying so.
            Ok(Err(musid_dli::Error::InvalidResponse {
                code: Some(400), ..
            })) => continue,
            Ok(Err(error)) => return Err(SourceError::Network(error.to_string())),
            Err(_) => {
                return Err(SourceError::Network(
                    "The search did not answer in time".into(),
                ));
            }
        };
        for candidate in page.items {
            if seen.insert(candidate.id.clone()) {
                found.push(candidate);
            }
        }
        if found.len() >= CANDIDATES || best_match(song, &found, &HashSet::new()).is_some() {
            break;
        }
    }
    Ok(found)
}

fn playlist(provider_id: &str, id: String, name: &str) -> MusidSyncCollection {
    MusidSyncCollection {
        kind: MusidSyncKind::Playlist,
        id,
        name: name.trim().to_owned(),
        provider_id: provider_id.to_owned(),
        track_count: 0,
    }
}

fn track_ids(songs: &[Track]) -> String {
    songs
        .iter()
        .map(|song| song.id.id.as_str())
        .collect::<Vec<_>>()
        .join(",")
}

struct NeteaseSync {
    sessions: SessionStore,
    collections: Arc<dyn CollectionProvider>,
    search: Arc<dyn TrackSearch>,
    http: reqwest::Client,
}

impl NeteaseSync {
    async fn get(&self, url: &str) -> SourceResult<Value> {
        let response = self
            .http
            .get(url)
            .header("cookie", cookies_of(&self.sessions, NETEASE)?)
            .header("referer", NETEASE_REFERER)
            .send()
            .await
            .map_err(network)?;
        answer(response).await
    }

    /// Adds or removes `songs` in the playlist, as `operation` says.
    async fn edit(
        &self,
        operation: &str,
        id: &str,
        songs: &[Track],
        what: &str,
        cancelled: &CancelFlag<'_>,
    ) -> SourceResult<WriteResult> {
        let cookie = cookies_of(&self.sessions, NETEASE)?;
        if cancelled() {
            return Ok(WriteResult {
                cancelled: true,
                ..Default::default()
            });
        }
        let url = format!(
            "https://music.163.com/api/playlist/tracks?op={operation}&pid={id}&tracks={}",
            track_ids(songs)
        );
        let response = match self
            .http
            .get(&url)
            .header("cookie", cookie)
            .header("referer", NETEASE_REFERER)
            .send()
            .await
        {
            Ok(response) => response,
            Err(error) => {
                // The request left this machine; whether the service applied it is not known.
                return Ok(WriteResult {
                    unconfirmed: songs.len(),
                    error: Some(network(error).to_string()),
                    ..Default::default()
                });
            }
        };
        let answer = match answer(response).await {
            Ok(answer) => answer,
            Err(error) => {
                return Ok(WriteResult {
                    unconfirmed: songs.len(),
                    error: Some(error.to_string()),
                    ..Default::default()
                });
            }
        };
        match answer["code"].as_i64() {
            Some(200) => Ok(WriteResult {
                confirmed: songs.len(),
                ..Default::default()
            }),
            // Nothing was added, and the service says nothing of why.
            Some(502) if operation == "add" => Ok(WriteResult {
                failed: (0..songs.len())
                    .map(|index| {
                        (
                            index,
                            "the service did not add the song (code 502)".to_owned(),
                        )
                    })
                    .collect(),
                ..Default::default()
            }),
            _ => Ok(WriteResult {
                error: Some(refused(&answer, what).to_string()),
                ..Default::default()
            }),
        }
    }

    /// Likes or unlikes each song in turn, keeping count of every song the service confirmed;
    /// a refusal names the song and a request that failed leaves that one unconfirmed.
    async fn like(
        &self,
        songs: &[Track],
        on: bool,
        cancelled: &CancelFlag<'_>,
    ) -> SourceResult<WriteResult> {
        let cookie = cookies_of(&self.sessions, NETEASE)?;
        let mut result = WriteResult::default();
        for (index, song) in songs.iter().enumerate() {
            if cancelled() {
                result.cancelled = true;
                return Ok(result);
            }
            let url = format!(
                "https://music.163.com/api/song/like?id={}&like={on}",
                song.id.id
            );
            let response = match self
                .http
                .get(&url)
                .header("cookie", &cookie)
                .header("referer", NETEASE_REFERER)
                .send()
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    result.unconfirmed += 1;
                    result.error = Some(network(error).to_string());
                    return Ok(result);
                }
            };
            let answer = match answer(response).await {
                Ok(answer) => answer,
                Err(error) => {
                    result.unconfirmed += 1;
                    result.error = Some(error.to_string());
                    return Ok(result);
                }
            };
            match answer["code"].as_i64() {
                Some(200) => result.confirmed += 1,
                _ => {
                    let what = if on {
                        "NetEase did not like the song"
                    } else {
                        "NetEase did not unlike the song"
                    };
                    result
                        .failed
                        .push((index, refused(&answer, what).to_string()));
                }
            }
        }
        Ok(result)
    }

    /// How many songs the service says the playlist holds, to check a whole read against.
    async fn declared_ids(&self, id: &str) -> SourceResult<Vec<u64>> {
        let answer = self
            .get(&format!(
                "https://music.163.com/api/v3/playlist/detail?id={id}&n=0&s=0"
            ))
            .await?;
        if answer["code"].as_i64() != Some(200) {
            return Err(refused(&answer, "NetEase did not read the playlist"));
        }
        let playlist = &answer["playlist"];
        declared_net_ease_ids(playlist)
    }
}

#[async_trait::async_trait]
impl Service for NeteaseSync {
    async fn collections(&self) -> SourceResult<Vec<MusidSyncCollection>> {
        let account = self
            .get("https://music.163.com/api/nuser/account/get")
            .await?;
        let uid = account["account"]["id"]
            .as_i64()
            .or_else(|| account["profile"]["userId"].as_i64())
            .filter(|uid| *uid > 0)
            .ok_or_else(|| SourceError::Auth("NetEase login has expired".into()))?;
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for page in 1..=COLLECTION_PAGES {
            let offset = COLLECTION_PAGE * (page as usize - 1);
            let answer = self
                .get(&format!(
                    "https://music.163.com/api/user/playlist?uid={uid}&limit={COLLECTION_PAGE}&offset={offset}&includeVideo=true"
                ))
                .await?;
            let listed = answer["playlist"].as_array();
            let count = listed.map_or(0, Vec::len);
            for item in listed.into_iter().flatten() {
                if let Some(collection) = netease_collection(item)
                    && seen.insert(collection.id.clone())
                {
                    out.push(collection);
                }
            }
            if count < COLLECTION_PAGE {
                break;
            }
        }
        Ok(out)
    }

    async fn songs(&self, collection: &MusidSyncCollection) -> SourceResult<Snapshot> {
        positive_id(&collection.id)?;
        let songs = whole(&self.collections, &collection.id).await?;
        let expected = self.declared_ids(&collection.id).await?;
        let mut ids = songs
            .iter()
            .filter_map(|song| song.id.id.parse().ok())
            .collect::<Vec<u64>>();
        ids.sort_unstable();
        let complete = ids.len() == songs.len() && ids == expected;
        Ok(Snapshot { songs, complete })
    }

    async fn create_playlist(&self, name: &str) -> SourceResult<MusidSyncCollection> {
        let response = self
            .http
            .get("https://music.163.com/api/playlist/create")
            .header("cookie", cookies_of(&self.sessions, NETEASE)?)
            .header("referer", NETEASE_REFERER)
            .query(&[("name", name)])
            .send()
            .await
            .map_err(network)?;
        let answer = answer(response).await?;
        let id = answer["id"]
            .as_u64()
            .or_else(|| answer["playlist"]["id"].as_u64())
            .map(|id| id.to_string())
            .ok_or_else(|| refused(&answer, "NetEase did not create the playlist"))?;
        Ok(playlist(NETEASE, id, name))
    }

    async fn add(
        &self,
        collection: &MusidSyncCollection,
        songs: &[Track],
        cancelled: &CancelFlag<'_>,
    ) -> SourceResult<WriteResult> {
        positive_id(&collection.id)?;
        for song in songs {
            positive_id(&song.id.id)?;
        }
        if collection.kind == MusidSyncKind::Favorites {
            return self.like(songs, true, cancelled).await;
        }
        self.edit(
            "add",
            &collection.id,
            songs,
            "NetEase did not add the songs",
            cancelled,
        )
        .await
    }

    async fn validate_removals(
        &self,
        collection: &MusidSyncCollection,
        songs: &[Track],
    ) -> SourceResult<()> {
        positive_id(&collection.id)?;
        for song in songs {
            positive_id(&song.id.id)?;
        }
        Ok(())
    }

    async fn remove(
        &self,
        collection: &MusidSyncCollection,
        songs: &[Track],
        cancelled: &CancelFlag<'_>,
    ) -> SourceResult<WriteResult> {
        self.validate_removals(collection, songs).await?;
        if collection.kind == MusidSyncKind::Favorites {
            return self.like(songs, false, cancelled).await;
        }
        self.edit(
            "del",
            &collection.id,
            songs,
            "NetEase did not remove the songs",
            cancelled,
        )
        .await
    }

    async fn find(&self, song: &Track) -> SourceResult<Vec<Track>> {
        cached_candidates(self.search.as_ref(), song).await
    }
}

/// One playlist of the account, or its liked songs, which NetEase marks with `specialType` 5.
fn netease_collection(item: &Value) -> Option<MusidSyncCollection> {
    let id = number_or_text(&item["id"])?;
    let name = item["name"].as_str()?.trim();
    if id.is_empty() || name.is_empty() {
        return None;
    }
    Some(MusidSyncCollection {
        kind: if number_or_text(&item["specialType"]).as_deref() == Some("5") {
            MusidSyncKind::Favorites
        } else {
            MusidSyncKind::Playlist
        },
        id,
        name: name.to_owned(),
        provider_id: NETEASE.to_owned(),
        track_count: item["trackCount"]
            .as_u64()
            .map_or(0, |count| count.min(u32::MAX as u64) as u32),
    })
}

/// A number, or a string that says one, as the service spells it.
fn number_or_text(value: &Value) -> Option<String> {
    match value {
        Value::Number(number) => Some(number.to_string()),
        Value::String(text) => Some(text.trim().to_owned()).filter(|text| !text.is_empty()),
        _ => None,
    }
}

fn positive_id(id: &str) -> SourceResult<u64> {
    id.parse::<u64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or(SourceError::InvalidRequest(
            "Expected a positive numeric id",
        ))
}

fn declared_net_ease_ids(playlist: &Value) -> SourceResult<Vec<u64>> {
    let count = playlist["trackCount"]
        .as_u64()
        .and_then(|count| usize::try_from(count).ok())
        .ok_or(SourceError::InvalidRequest(
            "NetEase did not report the playlist size",
        ))?;
    let rows = playlist["trackIds"]
        .as_array()
        .or_else(|| playlist["tracks"].as_array())
        .ok_or(SourceError::InvalidRequest(
            "NetEase did not return a playlist track list",
        ))?;
    let incomplete = || SourceError::InvalidRequest("NetEase returned an incomplete playlist");
    if rows.len() != count {
        return Err(incomplete());
    }
    let mut ids = rows
        .iter()
        .map(|row| {
            row["id"]
                .as_u64()
                .or_else(|| row.as_u64())
                .filter(|id| *id > 0)
                .ok_or_else(incomplete)
        })
        .collect::<SourceResult<Vec<_>>>()?;
    ids.sort_unstable();
    Ok(ids)
}

const QQ_PAGE_SIZE: usize = 1000;
const QQ_TRACK_PAGES: usize = 20;

fn qq_song_page(answer: &Value, key: &str) -> SourceResult<(usize, Vec<Track>)> {
    let reply = &answer[key];
    let data = &reply["data"];
    if answer["code"].as_i64() != Some(0)
        || reply["code"].as_i64() != Some(0)
        || (data.get("code").is_some() && data["code"].as_i64() != Some(0))
    {
        return Err(SourceError::Other(
            "QQ Music did not confirm the playlist read".into(),
        ));
    }
    let incomplete = || SourceError::InvalidRequest("QQ Music returned an incomplete playlist");
    let total = data["total_song_num"]
        .as_u64()
        .or_else(|| data["dirinfo"]["songnum"].as_u64())
        .and_then(|count| usize::try_from(count).ok())
        .ok_or_else(incomplete)?;
    let songs = data["songlist"]
        .as_array()
        .ok_or_else(incomplete)?
        .iter()
        .map(|item| qq_track_of(item).ok_or_else(incomplete))
        .collect::<SourceResult<Vec<_>>>()?;
    Ok((total, songs))
}

/// Resolves a global QQ playlist ID to a unique writable directory on this account.
fn qq_write_directory(directories: &[(u64, u64)], id: u64) -> SourceResult<String> {
    let invalid = || {
        SourceError::InvalidRequest(
            "QQ Music did not identify a unique writable directory for this playlist",
        )
    };
    let mut matches = directories.iter().filter(|(tid, _)| *tid == id);
    let (_, dir) = matches.next().ok_or_else(invalid)?;
    if *dir == 201
        || matches.next().is_some()
        || directories
            .iter()
            .filter(|(_, candidate)| candidate == dir)
            .count()
            != 1
    {
        return Err(invalid());
    }
    Ok(dir.to_string())
}

struct QqMusicSync {
    sessions: SessionStore,
    playlists: Arc<dyn PlaylistProvider>,
    search: Arc<dyn TrackSearch>,
    http: reqwest::Client,
    created: Mutex<HashMap<String, String>>,
}

impl QqMusicSync {
    /// The session's cookies, and the account's uin.
    fn session(&self) -> SourceResult<(String, String)> {
        let session = self.sessions.get(QQMUSIC).ok_or_else(|| {
            SourceError::Auth(format!("{} is not signed in", service_name(QQMUSIC)))
        })?;
        if session.tokens.contains_key("login_expired") {
            return Err(SourceError::Auth("QQ Music's session has expired".into()));
        }
        let uin = ["uin", "wxuin"]
            .iter()
            .find_map(|name| session.cookies.get(*name))
            .map(|value| value.trim_start_matches('o').trim().to_owned())
            .filter(|value| !value.is_empty())
            .or_else(|| session.user_id.clone().filter(|value| !value.is_empty()))
            .ok_or_else(|| SourceError::Auth("QQ Music's login has no account id".into()))?;
        Ok((cookie_header(&session.cookies), uin))
    }

    async fn song_page(
        &self,
        collection: &MusidSyncCollection,
        offset: usize,
    ) -> SourceResult<(usize, Vec<Track>)> {
        const FAVORITES: &str = "music.srfDissInfo.DissInfo";
        let (cookies, _) = self.session()?;
        let (key, request) = if collection.kind == MusidSyncKind::Favorites
            && collection.id == QQ_FAVORITES_DIR
        {
            (
                FAVORITES,
                json!({
                    "method": "CgiGetDiss", "module": FAVORITES,
                    "param": {"disstid": 0, "dirid": 201, "song_begin": offset, "song_num": QQ_PAGE_SIZE, "enc_host_uin": ""}
                }),
            )
        } else {
            if collection.kind == MusidSyncKind::Favorites {
                return Err(SourceError::InvalidRequest("Invalid QQ Music favorites id"));
            }
            (
                "req",
                json!({
                    "method": "uniform_get_Dissinfo", "module": "music.srfDissInfo.aiDissInfo",
                    "param": {"disstid": positive_id(&collection.id)?, "enc_host_uin": "", "tag": 1, "userInfo": 1, "song_begin": offset, "song_num": QQ_PAGE_SIZE, "onlysonglist": 0}
                }),
            )
        };
        let body =
            json!({"comm": {"ct": 20, "cv": 1859, "uin": 0, "format": "json"}, (key): request});
        let response = self
            .http
            .post(QQ_MUSICU_URL)
            .header("cookie", cookies)
            .header("referer", "https://y.qq.com/")
            .json(&body)
            .send()
            .await
            .map_err(network)?;
        qq_song_page(&answer(response).await?, key)
    }

    async fn read_songs(&self, collection: &MusidSyncCollection) -> SourceResult<Snapshot> {
        let mut songs = Vec::new();
        let mut expected = None;
        let mut pages = HashSet::new();
        let incomplete = || SourceError::InvalidRequest("QQ Music returned an incomplete playlist");
        for _ in 0..QQ_TRACK_PAGES {
            crate::offline::check()?;
            let (total, page) = self.song_page(collection, songs.len()).await?;
            if expected
                .replace(total)
                .is_some_and(|previous| previous != total)
                || songs.len() + page.len() > total
            {
                return Err(incomplete());
            }
            if !page.is_empty()
                && !pages.insert(page.iter().map(|song| song.id.clone()).collect::<Vec<_>>())
            {
                return Err(incomplete());
            }
            let empty = page.is_empty();
            songs.extend(page);
            if songs.len() == total {
                return Ok(Snapshot {
                    songs,
                    complete: true,
                });
            }
            if empty {
                return Err(incomplete());
            }
        }
        Err(incomplete())
    }

    async fn write_directory(&self, collection: &MusidSyncCollection) -> SourceResult<String> {
        if collection.kind == MusidSyncKind::Favorites {
            return if collection.id == QQ_FAVORITES_DIR {
                Ok(collection.id.clone())
            } else {
                Err(SourceError::InvalidRequest("Invalid QQ Music favorites id"))
            };
        }
        if let Some(dir) = self.created.lock().get(&collection.id).cloned() {
            return Ok(dir);
        }
        let id = positive_id(&collection.id)?;
        let (cookies, uin) = self.session()?;
        let mut directories = Vec::new();
        for page in 0..COLLECTION_PAGES as usize {
            let answer = answer(
                self.http
                    .get("https://c.y.qq.com/rsc/fcgi-bin/fcg_user_created_diss")
                    .header("cookie", &cookies)
                    .header("referer", QQ_PLAYLIST_REFERER)
                    .query(&[
                        ("hostuin", uin.clone()),
                        ("loginUin", uin.clone()),
                        ("hostUin", "0".into()),
                        ("sin", (page * COLLECTION_PAGE).to_string()),
                        ("size", COLLECTION_PAGE.to_string()),
                        ("format", "json".into()),
                        ("g_tk", "5381".into()),
                    ])
                    .send()
                    .await
                    .map_err(network)?,
            )
            .await?;
            if answer["code"].as_i64() != Some(0) {
                return Err(refused(&answer, "QQ Music did not list owned playlists"));
            }
            let listed =
                answer["data"]["disslist"]
                    .as_array()
                    .ok_or(SourceError::InvalidRequest(
                        "QQ Music did not list owned playlists",
                    ))?;
            for item in listed {
                let tid = item["tid"]
                    .as_u64()
                    .or_else(|| item["tid"].as_str().and_then(|value| value.parse().ok()))
                    .ok_or(SourceError::InvalidRequest(
                        "QQ Music did not identify an owned playlist",
                    ))?;
                if tid == 0 {
                    continue;
                }
                let dir = number_or_text(&item["dirid"]).ok_or(SourceError::InvalidRequest(
                    "QQ Music did not give an owned playlist a directory",
                ))?;
                directories.push((tid, positive_id(&dir)?));
            }
            if listed.len() < COLLECTION_PAGE {
                return qq_write_directory(&directories, id);
            }
        }
        Err(SourceError::InvalidRequest(
            "QQ Music did not finish listing owned playlists",
        ))
    }

    /// A playlist request of the web client: the session's cookies, and the account's uin, which
    /// some of its endpoints ask for twice.
    async fn playlist_request(
        &self,
        url: &str,
        mut query: Vec<(&'static str, String)>,
        with_login_uin: bool,
    ) -> SourceResult<Value> {
        let (cookies, uin) = self.session()?;
        if with_login_uin {
            query.push(("loginUin", uin.clone()));
        }
        query.push(("uin", uin));
        let response = self
            .http
            .get(url)
            .header("cookie", cookies)
            .header("referer", QQ_PLAYLIST_REFERER)
            .query(&query)
            .send()
            .await
            .map_err(network)?;
        answer(response).await
    }
}

#[async_trait::async_trait]
impl Service for QqMusicSync {
    async fn collections(&self) -> SourceResult<Vec<MusidSyncCollection>> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for page in 1..=COLLECTION_PAGES {
            let listed = tokio::time::timeout(
                REQUEST_TIMEOUT,
                self.playlists.user_playlists(page, COLLECTION_PAGE as u32),
            )
            .await
            .map_err(|_| SourceError::Network("QQ Music did not answer in time".into()))?
            .map_err(|error| SourceError::Network(error.to_string()))?;
            let count = listed.len();
            for playlist in listed {
                if seen.insert(playlist.id.id.clone()) {
                    out.push(MusidSyncCollection {
                        kind: MusidSyncKind::Playlist,
                        id: playlist.id.id,
                        name: playlist.title,
                        provider_id: QQMUSIC.to_owned(),
                        track_count: playlist.track_count.unwrap_or(0),
                    });
                }
            }
            if count < COLLECTION_PAGE {
                break;
            }
        }
        // The liked songs are apart from the playlists: a service that does not list them still
        // leaves the playlists to sync.
        let mut favorites = MusidSyncCollection {
            kind: MusidSyncKind::Favorites,
            id: QQ_FAVORITES_DIR.to_owned(),
            name: QQ_FAVORITES_NAME.to_owned(),
            provider_id: QQMUSIC.to_owned(),
            track_count: 0,
        };
        match self.song_page(&favorites, 0).await {
            Ok((count, _)) => {
                favorites.track_count = u32::try_from(count).unwrap_or(u32::MAX);
                out.push(favorites);
            }
            Err(error) => tracing::debug!(%error, "QQ Music did not list its liked songs"),
        }
        Ok(out)
    }

    async fn songs(&self, collection: &MusidSyncCollection) -> SourceResult<Snapshot> {
        tokio::time::timeout(COLLECTION_TIMEOUT, self.read_songs(collection))
            .await
            .map_err(|_| {
                SourceError::Network("QQ Music did not finish reading the playlist in time".into())
            })?
    }

    async fn create_playlist(&self, name: &str) -> SourceResult<MusidSyncCollection> {
        let (cookies, uin) = self.session()?;
        let response = self
            .http
            .post("https://c.y.qq.com/splcloud/fcgi-bin/create_playlist.fcg?g_tk=5381")
            .header("cookie", cookies)
            .header("referer", QQ_PLAYLIST_REFERER)
            .form(&[
                ("loginUin", uin.as_str()),
                ("hostUin", "0"),
                ("format", "json"),
                ("inCharset", "utf8"),
                ("outCharset", "utf8"),
                ("notice", "0"),
                ("platform", "yqq"),
                ("needNewCode", "0"),
                ("g_tk", "5381"),
                ("uin", uin.as_str()),
                ("name", name),
                ("show", "1"),
                ("formsender", "1"),
                ("utf8", "1"),
                ("qzreferrer", QQ_PLAYLIST_REFERER),
            ])
            .send()
            .await
            .map_err(network)?;
        let answer = answer(response).await?;
        match answer["code"].as_i64() {
            Some(0) => {
                let dir = number_or_text(&answer["dirid"])
                    .or_else(|| number_or_text(&answer["data"]["dirid"]))
                    .ok_or_else(|| {
                        refused(
                            &answer,
                            "QQ Music did not identify the new playlist directory",
                        )
                    })?;
                if positive_id(&dir)? == 201 {
                    return Err(SourceError::InvalidRequest(
                        "Invalid new QQ Music playlist directory",
                    ));
                }
                // This handle only exists on the service instance which created it and is not a global read id.
                let id = format!("created:{dir}");
                self.created.lock().insert(id.clone(), dir);
                Ok(playlist(QQMUSIC, id, name))
            }
            Some(21) => Err(SourceError::Other(
                "QQ Music already has a playlist of that name".into(),
            )),
            _ => Err(refused(&answer, "QQ Music did not create the playlist")),
        }
    }

    async fn add(
        &self,
        collection: &MusidSyncCollection,
        songs: &[Track],
        cancelled: &CancelFlag<'_>,
    ) -> SourceResult<WriteResult> {
        let directory = self.write_directory(collection).await?;
        if cancelled() {
            return Ok(WriteResult {
                cancelled: true,
                ..Default::default()
            });
        }
        // The service names a song by its mid here.
        let mids: Vec<&str> = songs
            .iter()
            .map(|song| song.id.id.as_str())
            .filter(|mid| !mid.is_empty())
            .collect();
        if mids.len() != songs.len() || mids.is_empty() {
            return Err(SourceError::Other(
                "QQ Music was given no song to add".into(),
            ));
        }
        let midlist = mids.join(",");
        let typelist = vec!["13"; mids.len()].join(",");
        let response = self
            .playlist_request(
                "https://c.y.qq.com/splcloud/fcgi-bin/fcg_music_add2songdir.fcg?g_tk=5381",
                vec![
                    ("midlist", midlist),
                    ("typelist", typelist),
                    ("dirid", directory),
                    ("addtype", String::new()),
                    ("formsender", "4".to_owned()),
                    ("r2", "0".to_owned()),
                    ("r3", "1".to_owned()),
                    ("utf8", "1".to_owned()),
                    ("g_tk", "5381".to_owned()),
                ],
                false,
            )
            .await;
        Ok(qq_write_result(
            response,
            songs.len(),
            "QQ Music did not add the songs",
        ))
    }

    async fn validate_removals(
        &self,
        collection: &MusidSyncCollection,
        songs: &[Track],
    ) -> SourceResult<()> {
        if !songs.is_empty() {
            qq_removal_ids(songs)?;
            self.write_directory(collection).await?;
        }
        Ok(())
    }

    async fn remove(
        &self,
        collection: &MusidSyncCollection,
        songs: &[Track],
        cancelled: &CancelFlag<'_>,
    ) -> SourceResult<WriteResult> {
        let ids = qq_removal_ids(songs)?;
        let directory = self.write_directory(collection).await?;
        if cancelled() {
            return Ok(WriteResult {
                cancelled: true,
                ..Default::default()
            });
        }
        let types = vec!["3"; ids.len()].join(",");
        let response = self
            .playlist_request(
                "https://c.y.qq.com/qzone/fcg-bin/fcg_music_delbatchsong.fcg?g_tk=5381",
                vec![
                    ("hostUin", "0".to_owned()),
                    ("format", "json".to_owned()),
                    ("inCharset", "utf8".to_owned()),
                    ("outCharset", "utf-8".to_owned()),
                    ("notice", "0".to_owned()),
                    ("platform", "yqq.post".to_owned()),
                    ("needNewCode", "0".to_owned()),
                    ("dirid", directory),
                    ("ids", ids.join(",")),
                    ("source", "103".to_owned()),
                    ("types", types),
                    ("formsender", "4".to_owned()),
                    ("flag", "2".to_owned()),
                    ("utf8", "1".to_owned()),
                    ("from", "3".to_owned()),
                ],
                true,
            )
            .await;
        Ok(qq_write_result(
            response,
            songs.len(),
            "QQ Music did not remove the songs",
        ))
    }

    async fn find(&self, song: &Track) -> SourceResult<Vec<Track>> {
        cached_candidates(self.search.as_ref(), song).await
    }
}

fn qq_removal_ids(songs: &[Track]) -> SourceResult<Vec<String>> {
    songs
        .iter()
        .map(|song| {
            let id = song.extra.get("songId").ok_or(SourceError::InvalidRequest(
                "QQ Music did not identify a song to remove",
            ))?;
            Ok(positive_id(id)?.to_string())
        })
        .collect()
}

fn qq_write_result(response: SourceResult<Value>, count: usize, what: &str) -> WriteResult {
    match response {
        Ok(answer) => match answer["code"].as_i64() {
            Some(0) => WriteResult {
                confirmed: count,
                ..Default::default()
            },
            Some(_) => WriteResult {
                error: Some(refused(&answer, what).to_string()),
                ..Default::default()
            },
            None => WriteResult {
                unconfirmed: count,
                error: Some(refused(&answer, what).to_string()),
                ..Default::default()
            },
        },
        Err(error) => WriteResult {
            unconfirmed: count,
            error: Some(error.to_string()),
            ..Default::default()
        },
    }
}

/// One song of a QQ Music list, with what playing it and removing it from a playlist need.
fn qq_track_of(item: &Value) -> Option<Track> {
    let mid = item["mid"].as_str()?.trim();
    if mid.is_empty() {
        return None;
    }
    let title = item["title"]
        .as_str()
        .or_else(|| item["name"].as_str())
        .unwrap_or_default()
        .trim();
    if title.is_empty() {
        return None;
    }
    let file = &item["file"];
    let mut qualities = vec![StreamQuality::Low];
    for (size, quality) in [
        ("size_320mp3", StreamQuality::High),
        ("size_flac", StreamQuality::Lossless),
        ("size_hires", StreamQuality::HiRes),
    ] {
        if file[size].as_u64().unwrap_or(0) > 0 {
            qualities.push(quality);
        }
    }
    let mut extra = BTreeMap::new();
    if let Some(song_id) = item["id"].as_i64() {
        extra.insert("songId".to_owned(), song_id.to_string());
    }
    let media_mid = file["media_mid"]
        .as_str()
        .filter(|mid| !mid.is_empty())
        .unwrap_or(mid);
    extra.insert("strMediaMid".to_owned(), media_mid.to_owned());
    for key in ["size_128mp3", "size_320mp3", "size_flac", "size_hires"] {
        if let Some(size) = file[key].as_u64().filter(|size| *size > 0) {
            extra.insert(key.to_owned(), size.to_string());
        }
    }
    let album_mid = item["album"]["mid"].as_str().map(str::to_owned);
    Some(Track {
        id: TrackId::new(QQMUSIC, mid),
        title: title.to_owned(),
        artists: item["singer"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|singer| singer["name"].as_str().map(str::to_owned))
            .collect(),
        album: item["album"]["name"].as_str().map(str::to_owned),
        album_id: album_mid.clone(),
        duration: item["interval"].as_u64().map(Duration::from_secs),
        artwork_url: album_mid
            .map(|mid| format!("https://y.gtimg.cn/music/photo_new/T002R500x500M000{mid}.jpg")),
        isrc: None,
        available_qualities: qualities,
        audio: None,
        extra,
    })
}

#[cfg(test)]
mod tests;
