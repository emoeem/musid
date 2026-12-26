//! Syncing playlists and liked songs between two signed-in services.
//!
//! A collection of one account, a playlist or the songs it liked, is compared with one of
//! another account: what the target lacks is found there by search and added, and a mirror also
//! removes what the source no longer has. Reading an account's collections and their songs goes
//! through musid-dli where the crate offers it; the writes, and QQ Music's liked songs, which the
//! crate leaves out, are the services' own requests under the saved session, as VoiceFox makes
//! them.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use musid_dli::matcher::{HIGH_CONFIDENCE_SCORE, rank_alternatives};
use musid_dli::provider::{CollectionProvider, PlaylistProvider, TrackSearch};
use musid_dli::session::SessionStore;
use musid_dli::{ProviderRegistry, SearchQuery, StreamQuality, Track, TrackId};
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

/// QQ Music keeps an account's liked songs as the folder `dirid` 201, apart from its playlists.
const QQ_FAVORITES_DIR: &str = "201";
const QQ_FAVORITES_NAME: &str = "我喜欢";
const QQ_PLAYLIST_REFERER: &str = "https://y.qq.com/n/yqq/playlist";
const QQ_MUSICU_URL: &str = "https://u.y.qq.com/cgi-bin/musicu.fcg";

const NETEASE_REFERER: &str = "https://music.163.com/";

const BROWSER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

/// What a search could not place is reported with.
const NOT_FOUND: &str = "The target service has no match for this song";

static CANCELLED: AtomicBool = AtomicBool::new(false);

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
        matches!(self, Self::Existing { collection: target } if *target == *collection)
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
}

/// Where the sync that runs is.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
pub struct MusidSyncProgress {
    /// How many of the songs to add have been placed on the target service, and how many there are.
    pub placed: u32,
    pub to_place: u32,
    /// How many of those have been written, and how many there are to write.
    pub written: u32,
    pub to_write: u32,
}

static PROGRESS: Mutex<MusidSyncProgress> = Mutex::new(MusidSyncProgress {
    placed: 0,
    to_place: 0,
    written: 0,
    to_write: 0,
});

/// Where the sync that runs is, for whoever shows it.
pub fn musid_sync_progress() -> MusidSyncProgress {
    *PROGRESS.lock()
}

fn show_progress(placed: usize, to_place: usize, written: usize, to_write: usize) {
    *PROGRESS.lock() = MusidSyncProgress {
        placed: placed as u32,
        to_place: to_place as u32,
        written: written as u32,
        to_write: to_write as u32,
    };
}

/// Stops the sync that is running, if one is.
pub fn musid_sync_cancel() {
    CANCELLED.store(true, Ordering::SeqCst);
}

fn check_cancelled() -> SourceResult<()> {
    if CANCELLED.load(Ordering::SeqCst) {
        Err(SourceError::Cancelled)
    } else {
        Ok(())
    }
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
pub async fn musid_sync_plan(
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
    let services = sync_services();
    let mut plans = vec![
        plan_of(
            services.service(&source.provider_id)?.as_ref(),
            services.service(target.provider_id())?.as_ref(),
            &source,
            &target,
            options.policy,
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
            plan_of(
                services.service(&back.provider_id)?.as_ref(),
                services.service(&source.provider_id)?.as_ref(),
                back,
                &MusidSyncTarget::Existing {
                    collection: source.clone(),
                },
                options.policy,
            )
            .await?,
        );
    }
    Ok(plans)
}

/// Does what `plans` say, each after reading its two collections again. A stopped sync ends
/// the run: the reports tell what each had written.
pub async fn musid_sync_run(
    plans: Vec<MusidSyncPlan>,
    options: MusidSyncOptions,
) -> SourceResult<Vec<MusidSyncReport>> {
    crate::offline::check()?;
    CANCELLED.store(false, Ordering::SeqCst);
    let services = sync_services();
    let cancelled = || CANCELLED.load(Ordering::SeqCst);
    let mut reports = Vec::with_capacity(plans.len());
    for plan in plans {
        let report = match run_plan(
            services.service(&plan.source.provider_id)?.as_ref(),
            services.service(plan.target.provider_id())?.as_ref(),
            &plan.source,
            &plan.target,
            options.policy,
            &cancelled,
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
            Err(error) => return Err(error),
        };
        let stopped = report.cancelled;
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
    async fn songs(&self, collection: &MusidSyncCollection) -> SourceResult<Vec<Track>>;
    async fn create_playlist(&self, name: &str) -> SourceResult<MusidSyncCollection>;
    async fn add(&self, collection: &MusidSyncCollection, songs: &[Track]) -> SourceResult<usize>;
    async fn remove(
        &self,
        collection: &MusidSyncCollection,
        songs: &[Track],
    ) -> SourceResult<usize>;
    /// The songs a search for `song` finds on this service.
    async fn find(&self, song: &Track) -> SourceResult<Vec<Track>>;
}

async fn plan_of(
    from: &dyn Service,
    to: &dyn Service,
    source: &MusidSyncCollection,
    target: &MusidSyncTarget,
    policy: MusidSyncPolicy,
) -> SourceResult<MusidSyncPlan> {
    let source_songs = from.songs(source).await?;
    let target_songs = match target {
        MusidSyncTarget::Existing { collection } => to.songs(collection).await?,
        MusidSyncTarget::NewPlaylist { .. } => Vec::new(),
    };
    let difference = difference(
        &source_songs,
        &target_songs,
        policy == MusidSyncPolicy::Mirror,
    );
    Ok(MusidSyncPlan {
        source: source.clone(),
        target: target.clone(),
        additions: difference.additions.len() as u32,
        removals: difference.removals.len() as u32,
        already_present: difference.present as u32,
    })
}

async fn run_plan(
    from: &dyn Service,
    to: &dyn Service,
    source: &MusidSyncCollection,
    target: &MusidSyncTarget,
    policy: MusidSyncPolicy,
    cancelled: &(dyn Fn() -> bool + Send + Sync),
) -> SourceResult<MusidSyncReport> {
    // The report names its target from the start: a sync stopped before its end still says
    // where it was going.
    let mut report = header(source, target);
    let source_songs = from.songs(source).await?;
    let (mut collection, target_songs) = match target {
        MusidSyncTarget::Existing { collection } => {
            (Some(collection.clone()), to.songs(collection).await?)
        }
        MusidSyncTarget::NewPlaylist { .. } => (None, Vec::new()),
    };
    let difference = difference(
        &source_songs,
        &target_songs,
        policy == MusidSyncPolicy::Mirror,
    );
    report.already_present = difference.present as u32;
    // Every song is placed before any is written: one the search cannot place is reported.
    let mut resolved = Vec::with_capacity(difference.additions.len());
    show_progress(0, difference.additions.len(), 0, 0);
    for (placed, song) in difference.additions.iter().enumerate() {
        if cancelled() {
            report.cancelled = true;
            return Ok(report);
        }
        let candidates = to.find(song).await?;
        match best_match(song, &candidates, &HashSet::new()) {
            Some(index) => resolved.push(candidates[index].clone()),
            None => report.failed.push(MusidSyncFailure {
                title: song.title.clone(),
                artist: song.artists.join(" / "),
                reason: NOT_FOUND.into(),
            }),
        }
        show_progress(placed + 1, difference.additions.len(), 0, 0);
    }
    if collection.is_none() && !resolved.is_empty() {
        let MusidSyncTarget::NewPlaylist { name, .. } = target else {
            unreachable!("only a new playlist has no collection yet")
        };
        collection = Some(to.create_playlist(name).await?);
    }
    let Some(collection) = collection.as_ref() else {
        return Ok(report);
    };
    show_progress(
        resolved.len(),
        difference.additions.len(),
        0,
        resolved.len(),
    );
    for batch in resolved.chunks(WRITE_BATCH) {
        if cancelled() {
            report.cancelled = true;
            return Ok(report);
        }
        report.added += to.add(collection, batch).await? as u32;
        show_progress(
            resolved.len(),
            difference.additions.len(),
            report.added as usize,
            resolved.len(),
        );
    }
    if !difference.removals.is_empty() {
        if cancelled() {
            report.cancelled = true;
            return Ok(report);
        }
        report.removed += to.remove(collection, &difference.removals).await? as u32;
    }
    Ok(report)
}

/// What `target` lacks of `source`, and, for a mirror, what it holds beyond it.
struct Difference {
    additions: Vec<Track>,
    removals: Vec<Track>,
    present: usize,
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
    let unused = |used: &HashSet<usize>, indices: &[usize]| {
        indices.iter().copied().find(|index| !used.contains(index))
    };
    let mut used = HashSet::new();
    let mut additions = Vec::new();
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
        let same_isrc = || {
            isrc_of(song)
                .and_then(|isrc| by_isrc.get(&isrc))
                .and_then(|indices| unused(&used, indices))
        };
        let same_key = || {
            by_key
                .get(&exact_key(song))
                .and_then(|indices| unused(&used, indices))
        };
        let found = same_id
            .or_else(same_isrc)
            .or_else(same_key)
            .or_else(|| scored(song, target, &used));
        match found {
            Some(index) => {
                used.insert(index);
                present += 1;
            }
            None => additions.push(song.clone()),
        }
    }
    let removals = mirror
        .then(|| {
            target
                .iter()
                .enumerate()
                .filter(|(index, _)| !used.contains(index))
                .map(|(_, song)| song.clone())
                .collect()
        })
        .unwrap_or_default();
    Difference {
        additions,
        removals,
        present,
    }
}

/// The song in `candidates` that is `song` on another service.
fn best_match(song: &Track, candidates: &[Track], used: &HashSet<usize>) -> Option<usize> {
    let same_id = candidates
        .iter()
        .position(|candidate| candidate.id == song.id)
        .filter(|index| !used.contains(index));
    let same_isrc = || {
        let isrc = isrc_of(song)?;
        candidates
            .iter()
            .position(|candidate| isrc_of(candidate).is_some_and(|other| other == isrc))
    };
    same_id
        .or_else(same_isrc)
        .or_else(|| scored(song, candidates, used))
        .filter(|index| !used.contains(index))
}

/// The best match the scorer trusts: [`HIGH_CONFIDENCE_SCORE`] at least, and no version of the
/// song that only one side carries.
fn scored(song: &Track, candidates: &[Track], used: &HashSet<usize>) -> Option<usize> {
    rank_alternatives(song, candidates, HIGH_CONFIDENCE_SCORE)
        .into_iter()
        .find(|matched| !matched.flags.version_token_mismatch)
        .and_then(|matched| {
            candidates
                .iter()
                .position(|candidate| candidate.id == matched.track.id)
        })
        .filter(|index| !used.contains(index))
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
    let mut artists = song.artists.clone();
    artists.sort();
    (
        fold(&song.title),
        fold(&artists.join("\u{1}")),
        song.album.as_deref().map(fold).unwrap_or_default(),
    )
}

fn fold(text: &str) -> String {
    text.chars()
        .filter(|character| !character.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

struct Services {
    sessions: SessionStore,
    registry: Arc<ProviderRegistry>,
}

impl Services {
    fn service(&self, provider_id: &str) -> SourceResult<Box<dyn Service>> {
        let unsupported = || SourceError::InvalidRequest("This service cannot sync");
        let collections = || self.registry.collection_provider(provider_id).cloned();
        let search = || self.registry.search_provider(provider_id).cloned();
        match provider_id {
            NETEASE => Ok(Box::new(NeteaseSync {
                collections: collections().ok_or_else(unsupported)?,
                search: search().ok_or_else(unsupported)?,
                sessions: self.sessions.clone(),
                http: http(),
            })),
            QQMUSIC => Ok(Box::new(QqMusicSync {
                playlists: self
                    .registry
                    .playlist_provider(provider_id)
                    .cloned()
                    .ok_or_else(unsupported)?,
                collections: collections().ok_or_else(unsupported)?,
                search: search().ok_or_else(unsupported)?,
                sessions: self.sessions.clone(),
                http: http(),
            })),
            _ => Err(SourceError::InvalidRequest("This service cannot sync")),
        }
    }
}

fn sync_services() -> Services {
    let runtime = sync_runtime();
    Services {
        sessions: runtime.sessions,
        registry: runtime.registry,
    }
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
    let status = response.status();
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
        let page =
            match tokio::time::timeout(REQUEST_TIMEOUT, search.search(&SearchQuery::new(query)))
                .await
            {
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
        if found.len() >= CANDIDATES {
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
    ) -> SourceResult<usize> {
        let answer = self
            .get(&format!(
                "https://music.163.com/api/playlist/tracks?op={operation}&pid={id}&tracks={}",
                track_ids(songs)
            ))
            .await?;
        match answer["code"].as_i64() {
            Some(200) => Ok(songs.len()),
            // Nothing was added, and the service says nothing of why.
            Some(502) if operation == "add" => Ok(0),
            _ => Err(refused(&answer, what)),
        }
    }

    /// Likes or unlikes each song; a service that says nothing of one leaves it uncounted.
    async fn like(&self, songs: &[Track], on: bool) -> SourceResult<usize> {
        let mut changed = 0;
        for song in songs {
            check_cancelled()?;
            let answer = self
                .get(&format!(
                    "https://music.163.com/api/song/like?id={}&like={on}",
                    song.id.id
                ))
                .await?;
            if answer["code"].as_i64() == Some(200) {
                changed += 1;
            }
        }
        Ok(changed)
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

    async fn songs(&self, collection: &MusidSyncCollection) -> SourceResult<Vec<Track>> {
        whole(&self.collections, &collection.id).await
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

    async fn add(&self, collection: &MusidSyncCollection, songs: &[Track]) -> SourceResult<usize> {
        if collection.kind == MusidSyncKind::Favorites {
            return self.like(songs, true).await;
        }
        self.edit(
            "add",
            &collection.id,
            songs,
            "NetEase did not add the songs",
        )
        .await
    }

    async fn remove(
        &self,
        collection: &MusidSyncCollection,
        songs: &[Track],
    ) -> SourceResult<usize> {
        if collection.kind == MusidSyncKind::Favorites {
            return self.like(songs, false).await;
        }
        self.edit(
            "del",
            &collection.id,
            songs,
            "NetEase did not remove the songs",
        )
        .await
    }

    async fn find(&self, song: &Track) -> SourceResult<Vec<Track>> {
        search_candidates(self.search.as_ref(), song).await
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

struct QqMusicSync {
    sessions: SessionStore,
    playlists: Arc<dyn PlaylistProvider>,
    collections: Arc<dyn CollectionProvider>,
    search: Arc<dyn TrackSearch>,
    http: reqwest::Client,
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

    /// The account's liked songs, and how many the service says there are.
    async fn favorites(&self) -> SourceResult<(u32, Vec<Track>)> {
        let (cookies, _) = self.session()?;
        let body = json!({
            "comm": { "ct": 20, "cv": 1859, "uin": 0, "format": "json" },
            "music.srfDissInfo.DissInfo": {
                "method": "CgiGetDiss",
                "module": "music.srfDissInfo.DissInfo",
                "param": {
                    "disstid": 0,
                    "dirid": 201,
                    "song_begin": 0,
                    "song_num": 1000,
                    "enc_host_uin": ""
                }
            }
        });
        let response = self
            .http
            .post(QQ_MUSICU_URL)
            .header("cookie", cookies)
            .header("referer", "https://y.qq.com/")
            .json(&body)
            .send()
            .await
            .map_err(network)?;
        let answer = answer(response).await?;
        let data = &answer["music.srfDissInfo.DissInfo"]["data"];
        let songs: Vec<Track> = data["songlist"]
            .as_array()
            .map(|items| items.iter().filter_map(qq_track_of).collect())
            .unwrap_or_default();
        let count = data["total_song_num"]
            .as_u64()
            .map_or(songs.len() as u64, |count| count)
            .min(u32::MAX as u64) as u32;
        Ok((count, songs))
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
        match self.favorites().await {
            Ok((count, _)) => out.push(MusidSyncCollection {
                kind: MusidSyncKind::Favorites,
                id: QQ_FAVORITES_DIR.to_owned(),
                name: QQ_FAVORITES_NAME.to_owned(),
                provider_id: QQMUSIC.to_owned(),
                track_count: count,
            }),
            Err(error) => {
                tracing::debug!(%error, "QQ Music did not list its liked songs");
            }
        }
        Ok(out)
    }

    async fn songs(&self, collection: &MusidSyncCollection) -> SourceResult<Vec<Track>> {
        if collection.kind == MusidSyncKind::Favorites {
            return Ok(self.favorites().await?.1);
        }
        whole(&self.collections, &collection.id).await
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
                let id = answer["dirid"]
                    .as_i64()
                    .or_else(|| answer["data"]["dirid"].as_i64())
                    .map(|id| id.to_string())
                    .ok_or_else(|| refused(&answer, "QQ Music did not name the new playlist"))?;
                Ok(playlist(QQMUSIC, id, name))
            }
            Some(21) => Err(SourceError::Other(
                "QQ Music already has a playlist of that name".into(),
            )),
            _ => Err(refused(&answer, "QQ Music did not create the playlist")),
        }
    }

    async fn add(&self, collection: &MusidSyncCollection, songs: &[Track]) -> SourceResult<usize> {
        // The service names a song by its mid here.
        let mids: Vec<&str> = songs
            .iter()
            .map(|song| song.id.id.as_str())
            .filter(|mid| !mid.is_empty())
            .collect();
        if mids.is_empty() {
            return Err(SourceError::Other(
                "QQ Music was given no song to add".into(),
            ));
        }
        let midlist = mids.join(",");
        let typelist = vec!["13"; mids.len()].join(",");
        let answer = self
            .playlist_request(
                "https://c.y.qq.com/splcloud/fcgi-bin/fcg_music_add2songdir.fcg?g_tk=5381",
                vec![
                    ("midlist", midlist),
                    ("typelist", typelist),
                    ("dirid", collection.id.clone()),
                    ("addtype", String::new()),
                    ("formsender", "4".to_owned()),
                    ("r2", "0".to_owned()),
                    ("r3", "1".to_owned()),
                    ("utf8", "1".to_owned()),
                    ("g_tk", "5381".to_owned()),
                ],
                false,
            )
            .await?;
        match answer["code"].as_i64() {
            Some(0) => Ok(mids.len()),
            _ => Err(refused(&answer, "QQ Music did not add the songs")),
        }
    }

    async fn remove(
        &self,
        collection: &MusidSyncCollection,
        songs: &[Track],
    ) -> SourceResult<usize> {
        // The service names a song by its id here, not by its mid.
        let ids: Vec<&str> = songs
            .iter()
            .filter_map(|song| song.extra.get("songId").map(String::as_str))
            .filter(|id| !id.is_empty())
            .collect();
        if ids.is_empty() {
            return Err(SourceError::Other(
                "QQ Music was given no song to remove".into(),
            ));
        }
        let types = vec!["3"; ids.len()].join(",");
        let answer = self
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
                    ("dirid", collection.id.clone()),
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
            .await?;
        match answer["code"].as_i64() {
            Some(0) => Ok(ids.len()),
            _ => Err(refused(&answer, "QQ Music did not remove the songs")),
        }
    }

    async fn find(&self, song: &Track) -> SourceResult<Vec<Track>> {
        search_candidates(self.search.as_ref(), song).await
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
