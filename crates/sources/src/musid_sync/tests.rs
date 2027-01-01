use super::*;

use musid_dli::provider::{MusicProvider, SearchPage, TrackSearch};

use parking_lot::Mutex;
use serde_json::json;

use std::collections::BTreeMap;
use std::time::Duration;

const SOURCE: &str = "netease";
const TARGET: &str = "qqmusic";

fn song(provider: &str, id: &str, title: &str, artist: &str) -> Track {
    Track {
        id: TrackId::new(provider, id),
        title: title.to_owned(),
        artists: vec![artist.to_owned()],
        album: None,
        album_id: None,
        duration: Some(Duration::from_secs(245)),
        artwork_url: None,
        isrc: None,
        available_qualities: Vec::<StreamQuality>::new(),
        audio: None,
        extra: BTreeMap::new(),
    }
}

fn collection(provider_id: &str, id: &str, kind: MusidSyncKind) -> MusidSyncCollection {
    MusidSyncCollection {
        kind,
        id: id.to_owned(),
        name: id.to_owned(),
        provider_id: provider_id.to_owned(),
        track_count: 0,
    }
}

fn existing(collection: MusidSyncCollection) -> MusidSyncTarget {
    MusidSyncTarget::Existing { collection }
}

fn new_playlist(name: &str) -> MusidSyncTarget {
    MusidSyncTarget::NewPlaylist {
        provider_id: TARGET.to_owned(),
        name: name.to_owned(),
    }
}

/// A service as a sync sees it, in memory: what the account holds, what its search answers and
/// what was written to it.
struct Fake {
    held: Mutex<BTreeMap<String, Vec<Track>>>,
    search: Mutex<BTreeMap<String, Vec<Track>>>,
    created: Mutex<Vec<String>>,
    /// What was written, in order: "add" or "remove", the collection, and how many songs.
    writes: Mutex<Vec<(&'static str, String, usize)>>,
    incomplete: AtomicBool,
    searches: std::sync::atomic::AtomicUsize,
    fail_after_first: AtomicBool,
    /// The songs a search fails for.
    failing: Mutex<std::collections::BTreeSet<String>>,
}

impl Fake {
    fn holding(collections: &[(&str, &[Track])]) -> Arc<Self> {
        Arc::new(Self {
            held: Mutex::new(
                collections
                    .iter()
                    .map(|(id, songs)| ((*id).to_owned(), songs.to_vec()))
                    .collect(),
            ),
            search: Mutex::new(BTreeMap::new()),
            created: Mutex::new(Vec::new()),
            writes: Mutex::new(Vec::new()),
            incomplete: AtomicBool::new(false),
            searches: Default::default(),
            fail_after_first: AtomicBool::new(false),
            failing: Mutex::new(Default::default()),
        })
    }

    /// Makes the service's search answer `found` for a song titled `title`.
    fn answering(self: &Arc<Self>, title: &str, found: Vec<Track>) -> Arc<Self> {
        self.search.lock().insert(title.to_owned(), found);
        Arc::clone(self)
    }

    /// Makes the service's search fail for a song titled `title`.
    fn failing(self: &Arc<Self>, title: &str) -> Arc<Self> {
        self.failing.lock().insert(title.to_owned());
        Arc::clone(self)
    }

    fn titles(&self, id: &str) -> Vec<String> {
        self.held
            .lock()
            .get(id)
            .map(|songs| songs.iter().map(|song| song.title.clone()).collect())
            .unwrap_or_default()
    }

    fn created(&self) -> Vec<String> {
        self.created.lock().clone()
    }

    fn writes(&self) -> Vec<(&'static str, String, usize)> {
        self.writes.lock().clone()
    }
}

#[async_trait::async_trait]
impl Service for Fake {
    async fn collections(&self) -> SourceResult<Vec<MusidSyncCollection>> {
        Ok(self
            .held
            .lock()
            .keys()
            .map(|id| collection("fake", id, MusidSyncKind::Playlist))
            .collect())
    }

    async fn songs(&self, collection: &MusidSyncCollection) -> SourceResult<Snapshot> {
        Ok(Snapshot {
            songs: self
                .held
                .lock()
                .get(&collection.id)
                .cloned()
                .unwrap_or_default(),
            complete: !self.incomplete.load(Ordering::Relaxed),
        })
    }

    async fn create_playlist(&self, name: &str) -> SourceResult<MusidSyncCollection> {
        self.created.lock().push(name.to_owned());
        self.held.lock().insert(name.to_owned(), Vec::new());
        Ok(collection("fake", name, MusidSyncKind::Playlist))
    }

    async fn add(
        &self,
        collection: &MusidSyncCollection,
        songs: &[Track],
        _cancel: &CancelFlag<'_>,
    ) -> SourceResult<WriteResult> {
        if self.fail_after_first.load(Ordering::Relaxed) && !self.writes.lock().is_empty() {
            return Ok(WriteResult {
                unconfirmed: songs.len(),
                error: Some("lost write response".into()),
                ..Default::default()
            });
        }
        self.held
            .lock()
            .entry(collection.id.clone())
            .or_default()
            .extend(songs.iter().cloned());
        self.writes
            .lock()
            .push(("add", collection.id.clone(), songs.len()));
        Ok(WriteResult {
            confirmed: songs.len(),
            ..Default::default()
        })
    }

    async fn remove(
        &self,
        collection: &MusidSyncCollection,
        songs: &[Track],
        _cancel: &CancelFlag<'_>,
    ) -> SourceResult<WriteResult> {
        self.held
            .lock()
            .entry(collection.id.clone())
            .or_default()
            .retain(|held| !songs.iter().any(|song| song.id == held.id));
        self.writes
            .lock()
            .push(("remove", collection.id.clone(), songs.len()));
        Ok(WriteResult {
            confirmed: songs.len(),
            ..Default::default()
        })
    }

    async fn find(&self, song: &Track) -> SourceResult<Vec<Track>> {
        self.searches.fetch_add(1, Ordering::Relaxed);
        if self.failing.lock().contains(&song.title) {
            return Err(SourceError::Network(
                "The search did not answer in time".into(),
            ));
        }
        Ok(self
            .search
            .lock()
            .get(&song.title)
            .cloned()
            .unwrap_or_default())
    }
}

fn never() -> impl Fn() -> bool {
    || false
}

fn counts(plan: &MusidSyncPlan) -> (u32, u32, u32) {
    (plan.additions, plan.removals, plan.already_present)
}

#[tokio::test]
async fn a_plan_counts_what_the_target_lacks() {
    let source = Fake::holding(&[(
        "liked",
        &[
            song(SOURCE, "1", "Sunny", "A"),
            song(SOURCE, "2", "Rain", "B"),
            song(SOURCE, "3", "Snow", "C"),
        ],
    )]);
    let target = Fake::holding(&[("mine", &[song(TARGET, "9", "Rain", "B")])]);
    let plan = plan_of(
        source.as_ref(),
        target.as_ref(),
        &collection(SOURCE, "liked", MusidSyncKind::Favorites),
        &existing(collection(TARGET, "mine", MusidSyncKind::Playlist)),
        MusidSyncPolicy::Additive,
    )
    .await
    .expect("plan");
    assert_eq!(counts(&plan.plan), (2, 0, 1));
    assert_eq!(plan.plan.source.id, "liked");
}

static RUN_TEST: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
#[tokio::test]
async fn a_mirror_removes_what_the_source_no_longer_has() {
    let _serial = RUN_TEST.lock().await;
    let source = Fake::holding(&[("liked", &[song(SOURCE, "1", "Sunny", "A")])]);
    let target = Fake::holding(&[(
        "mine",
        &[
            song(TARGET, "8", "Rain", "B"),
            song(TARGET, "9", "Sunny", "A"),
        ],
    )]);
    let mirror = plan_of(
        source.as_ref(),
        target.as_ref(),
        &collection(SOURCE, "liked", MusidSyncKind::Playlist),
        &existing(collection(TARGET, "mine", MusidSyncKind::Playlist)),
        MusidSyncPolicy::Mirror,
    )
    .await
    .expect("plan");
    assert_eq!(counts(&mirror.plan), (0, 1, 1));
    let additive = plan_of(
        source.as_ref(),
        target.as_ref(),
        &collection(SOURCE, "liked", MusidSyncKind::Playlist),
        &existing(collection(TARGET, "mine", MusidSyncKind::Playlist)),
        MusidSyncPolicy::Additive,
    )
    .await
    .expect("plan");
    assert_eq!(counts(&additive.plan), (0, 0, 1));
    let backend = FakeBackend(source, Arc::clone(&target));
    let options = mirror_options();
    let plans = sync_plan_with(&backend, mirror.plan.source, mirror.plan.target, options)
        .await
        .unwrap();
    let report = sync_run_with(&backend, plans, options)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(
        (report.added, report.removed, report.already_present),
        (0, 1, 1)
    );
    assert_eq!(target.titles("mine"), ["Sunny"]);
    assert_eq!(target.writes(), [("remove", "mine".to_owned(), 1)]);
}

#[tokio::test]
async fn a_sync_adds_what_the_search_places_and_reports_the_rest() {
    let source = Fake::holding(&[(
        "liked",
        &[
            song(SOURCE, "1", "Sunny", "A"),
            song(SOURCE, "2", "Rain", "B"),
        ],
    )]);
    let target = Fake::holding(&[("mine", &[])]).answering(
        "Sunny",
        vec![
            song(TARGET, "50", "Another", "X"),
            song(TARGET, "51", "Sunny", "A"),
        ],
    );
    let report = run_plan(
        source.as_ref(),
        target.as_ref(),
        &collection(SOURCE, "liked", MusidSyncKind::Playlist),
        &existing(collection(TARGET, "mine", MusidSyncKind::Playlist)),
        MusidSyncPolicy::Additive,
        &never(),
        (None, &Mutex::default()),
    )
    .await
    .expect("sync");
    assert_eq!(
        (report.added, report.removed, report.already_present),
        (1, 0, 0)
    );
    assert_eq!(
        report.failed,
        [MusidSyncFailure {
            title: "Rain".to_owned(),
            artist: "B".to_owned(),
            reason: NOT_FOUND.to_owned(),
        }]
    );
    assert_eq!(target.titles("mine"), ["Sunny"]);
    assert_eq!(
        (
            report.source_provider_id.as_str(),
            report.target_provider_id.as_str(),
            report.target_name.as_str()
        ),
        (SOURCE, TARGET, "mine")
    );
}

#[tokio::test]
async fn a_live_version_is_another_song() {
    let source = Fake::holding(&[("live", &[song(SOURCE, "1", "Sunny (Live)", "A")])]);
    let target = Fake::holding(&[("mine", &[song(TARGET, "9", "Sunny", "A")])])
        .answering("Sunny (Live)", vec![song(TARGET, "8", "Sunny", "A")]);
    let plan = plan_of(
        source.as_ref(),
        target.as_ref(),
        &collection(SOURCE, "live", MusidSyncKind::Playlist),
        &existing(collection(TARGET, "mine", MusidSyncKind::Playlist)),
        MusidSyncPolicy::Additive,
    )
    .await
    .expect("plan");
    assert_eq!(counts(&plan.plan), (1, 0, 0));
    let report = run_plan(
        source.as_ref(),
        target.as_ref(),
        &collection(SOURCE, "live", MusidSyncKind::Playlist),
        &existing(collection(TARGET, "mine", MusidSyncKind::Playlist)),
        MusidSyncPolicy::Additive,
        &never(),
        (None, &Mutex::default()),
    )
    .await
    .expect("sync");
    assert_eq!(report.added, 0);
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].title, "Sunny (Live)");
}

#[tokio::test]
async fn a_new_playlist_is_created_for_what_is_added() {
    let source = Fake::holding(&[("liked", &[song(SOURCE, "1", "Sunny", "A")])]);
    let target = Fake::holding(&[]).answering("Sunny", vec![song(TARGET, "51", "Sunny", "A")]);
    let report = run_plan(
        source.as_ref(),
        target.as_ref(),
        &collection(SOURCE, "liked", MusidSyncKind::Playlist),
        &new_playlist("Copy"),
        MusidSyncPolicy::Additive,
        &never(),
        (None, &Mutex::default()),
    )
    .await
    .expect("sync");
    assert_eq!((report.added, report.target_name.as_str()), (1, "Copy"));
    assert_eq!(target.created(), ["Copy"]);
    assert_eq!(target.titles("Copy"), ["Sunny"]);

    // A song the search cannot place creates nothing.
    let nowhere = Fake::holding(&[]);
    let report = run_plan(
        source.as_ref(),
        nowhere.as_ref(),
        &collection(SOURCE, "liked", MusidSyncKind::Playlist),
        &new_playlist("Copy"),
        MusidSyncPolicy::Additive,
        &never(),
        (None, &Mutex::default()),
    )
    .await
    .expect("sync");
    assert_eq!((report.added, report.failed.len()), (0, 1));
    assert!(nowhere.created().is_empty());
}

#[tokio::test]
async fn a_song_a_playlist_repeats_is_synced_once() {
    let source = Fake::holding(&[(
        "liked",
        &[
            song(SOURCE, "1", "Sunny", "A"),
            song(SOURCE, "1", "Sunny", "A"),
            song(SOURCE, "2", "Rain", "B"),
        ],
    )]);
    let target = Fake::holding(&[("mine", &[])])
        .answering("Sunny", vec![song(TARGET, "51", "Sunny", "A")])
        .answering("Rain", vec![song(TARGET, "52", "Rain", "B")]);
    let report = run_plan(
        source.as_ref(),
        target.as_ref(),
        &collection(SOURCE, "liked", MusidSyncKind::Playlist),
        &existing(collection(TARGET, "mine", MusidSyncKind::Playlist)),
        MusidSyncPolicy::Additive,
        &never(),
        (None, &Mutex::default()),
    )
    .await
    .expect("sync");
    assert_eq!(report.added, 2);
    assert_eq!(target.writes(), [("add", "mine".to_owned(), 2)]);
}

#[tokio::test]
async fn writes_go_in_batches_of_one_hundred() {
    let songs: Vec<Track> = (0..250)
        .map(|number| song(SOURCE, &number.to_string(), &format!("Song {number}"), "A"))
        .collect();
    let source = Fake::holding(&[("liked", &songs)]);
    let target = Fake::holding(&[("mine", &[])]);
    for number in 0..250 {
        target.answering(
            &format!("Song {number}"),
            vec![song(
                TARGET,
                &format!("t{number}"),
                &format!("Song {number}"),
                "A",
            )],
        );
    }
    let report = run_plan(
        source.as_ref(),
        target.as_ref(),
        &collection(SOURCE, "liked", MusidSyncKind::Playlist),
        &existing(collection(TARGET, "mine", MusidSyncKind::Playlist)),
        MusidSyncPolicy::Additive,
        &never(),
        (None, &Mutex::default()),
    )
    .await
    .expect("sync");
    assert_eq!(report.added, 250);
    assert_eq!(
        target.writes(),
        [
            ("add", "mine".to_owned(), 100),
            ("add", "mine".to_owned(), 100),
            ("add", "mine".to_owned(), 50),
        ]
    );
}

#[tokio::test]
async fn a_cancelled_sync_writes_nothing() {
    let source = Fake::holding(&[("liked", &[song(SOURCE, "1", "Sunny", "A")])]);
    let target =
        Fake::holding(&[("mine", &[])]).answering("Sunny", vec![song(TARGET, "51", "Sunny", "A")]);
    let cancelled = || true;
    let report = run_plan(
        source.as_ref(),
        target.as_ref(),
        &collection(SOURCE, "liked", MusidSyncKind::Playlist),
        &existing(collection(TARGET, "mine", MusidSyncKind::Playlist)),
        MusidSyncPolicy::Additive,
        &cancelled,
        (None, &Mutex::default()),
    )
    .await
    .expect("a stopped sync reports itself");
    assert!(report.cancelled);
    assert_eq!((report.added, report.removed), (0, 0));
    assert!(target.writes().is_empty());
}

#[tokio::test]
async fn a_sync_stopped_after_a_write_reports_what_it_wrote() {
    let songs: Vec<Track> = (0..150)
        .map(|number| song(SOURCE, &number.to_string(), &format!("Song {number}"), "A"))
        .collect();
    let source = Fake::holding(&[("liked", &songs)]);
    let target = Fake::holding(&[("mine", &[])]);
    for number in 0..150 {
        target.answering(
            &format!("Song {number}"),
            vec![song(
                TARGET,
                &format!("t{number}"),
                &format!("Song {number}"),
                "A",
            )],
        );
    }
    // The sync is stopped as soon as the first batch is written.
    let written = Arc::clone(&target);
    let cancelled = move || !written.writes().is_empty();
    let report = run_plan(
        source.as_ref(),
        target.as_ref(),
        &collection(SOURCE, "liked", MusidSyncKind::Playlist),
        &existing(collection(TARGET, "mine", MusidSyncKind::Playlist)),
        MusidSyncPolicy::Additive,
        &cancelled,
        (None, &Mutex::default()),
    )
    .await
    .expect("sync");
    assert!(report.cancelled);
    assert_eq!(report.added, 100);
    assert_eq!(report.target_name, "mine");
    assert_eq!(target.writes(), [("add", "mine".to_owned(), 100)]);
}

#[test]
fn a_collection_is_not_synced_into_itself() {
    let liked = collection(SOURCE, "1", MusidSyncKind::Favorites);
    assert!(existing(liked.clone()).is(&liked));
    assert!(!existing(collection(SOURCE, "2", MusidSyncKind::Favorites)).is(&liked));
    assert!(!new_playlist("Copy").is(&liked));
    let renamed = MusidSyncCollection {
        name: "Else".into(),
        track_count: 10,
        ..liked.clone()
    };
    assert!(existing(renamed).is(&liked));
}

#[test]
fn the_same_recording_is_matched_however_it_is_spelled() {
    let mut by_isrc = song(TARGET, "7", "Another name", "Other");
    by_isrc.isrc = Some("abc12".to_owned());
    let mut with_isrc = song(SOURCE, "2", "Sunny", "A");
    with_isrc.isrc = Some("ABC-12".to_owned());
    let source = [
        song(SOURCE, "1", "Sunny", "A"),
        with_isrc,
        song(SOURCE, "3", "Sunny Day", "Ann"),
    ];
    let target = [
        song(SOURCE, "1", "Sunny", "A"),
        by_isrc,
        song(TARGET, "8", " sunny   day ", "Ann"),
    ];
    // By id, by ISRC and by title and artists without case or spacing.
    let found = difference(&source, &target, false);
    assert_eq!((found.additions.len(), found.present), (0, 3));
}

#[test]
fn another_song_is_neither_added_to_nor_removed_from_what_it_holds() {
    let found = difference(
        &[song(SOURCE, "1", "Sunny", "A")],
        &[song(TARGET, "9", "Rain", "B")],
        true,
    );
    assert_eq!(found.additions.len(), 1);
    assert_eq!(found.removals.len(), 1);
    assert_eq!(found.present, 0);
}

#[test]
fn netease_marks_the_liked_songs_by_their_special_type() {
    let liked = netease_collection(&json!({
        "id": 12, "name": "我喜欢的音乐", "specialType": 5, "trackCount": 300
    }))
    .expect("the liked songs are a collection");
    assert_eq!(
        (liked.kind, liked.id.as_str(), liked.track_count),
        (MusidSyncKind::Favorites, "12", 300)
    );
    let plain = netease_collection(&json!({
        "id": "13", "name": "Road", "specialType": 0, "trackCount": 7
    }))
    .expect("a playlist is a collection");
    assert_eq!(
        (plain.kind, plain.id.as_str(), plain.provider_id.as_str()),
        (MusidSyncKind::Playlist, "13", NETEASE)
    );
    assert!(netease_collection(&json!({"id": 0, "name": "", "specialType": 5})).is_none());
}

#[test]
fn a_qq_song_carries_what_playing_and_removing_it_need() {
    let track = qq_track_of(&json!({
        "mid": "001abc",
        "id": 4832,
        "title": "Sunny",
        "singer": [{"name": "A"}, {"name": "B"}],
        "album": {"mid": "002", "name": "Album"},
        "interval": 245,
        "file": {"media_mid": "001abc.mp3", "size_128mp3": 3000, "size_flac": 40000000}
    }))
    .expect("a song");
    assert_eq!(
        (track.id.provider.as_str(), track.id.id.as_str()),
        (QQMUSIC, "001abc")
    );
    assert_eq!(track.artists, ["A", "B"]);
    assert_eq!(track.album.as_deref(), Some("Album"));
    assert_eq!(track.duration, Some(Duration::from_secs(245)));
    assert_eq!(track.extra.get("songId").map(String::as_str), Some("4832"));
    assert_eq!(
        track.extra.get("strMediaMid").map(String::as_str),
        Some("001abc.mp3")
    );
    assert_eq!(
        track.extra.get("size_flac").map(String::as_str),
        Some("40000000")
    );
    assert!(!track.extra.contains_key("size_320mp3"));
    assert_eq!(
        track.available_qualities,
        [StreamQuality::Low, StreamQuality::Lossless]
    );
    assert!(qq_track_of(&json!({"mid": "  ", "title": "Sunny"})).is_none());
    assert!(qq_track_of(&json!({"mid": "001", "title": " "})).is_none());
}

#[test]
fn an_answer_sheds_a_jsonp_shell() {
    assert_eq!(unpadded(r#"  {"code":200}  "#), r#"{"code":200}"#);
    assert_eq!(unpadded(r#"cb({"code":0});"#), r#"{"code":0}"#);
    assert_eq!(unpadded("not json"), "not json");
}

#[test]
fn a_cookie_header_joins_the_session() {
    let cookies = [
        ("uin".to_owned(), "o42".to_owned()),
        ("key".to_owned(), "k".to_owned()),
    ]
    .into_iter()
    .collect::<BTreeMap<_, _>>();
    assert_eq!(cookie_header(&cookies), "key=k; uin=o42");
}

/// A service's search, as a sync asks it: what it answers each query.
struct SearchFake(BTreeMap<String, Found>);

#[derive(Clone)]
enum Found {
    /// The one song given.
    One(Box<Track>),
    /// Nothing, as NetEase says it.
    Nothing,
    /// A failure of the service.
    Failed,
}

impl SearchFake {
    fn new(answers: &[(&str, Found)]) -> Self {
        Self(
            answers
                .iter()
                .map(|(query, found)| ((*query).to_owned(), found.clone()))
                .collect(),
        )
    }
}

#[async_trait::async_trait]
impl MusicProvider for SearchFake {
    fn id(&self) -> &str {
        "fake"
    }

    fn name(&self) -> &str {
        "Fake"
    }
}

#[async_trait::async_trait]
impl TrackSearch for SearchFake {
    async fn search(&self, query: &SearchQuery) -> Result<SearchPage, musid_dli::Error> {
        Ok(match self.0.get(&query.keyword) {
            Some(Found::One(track)) => SearchPage {
                items: vec![track.as_ref().clone()],
                ..Default::default()
            },
            // NetEase answers a search without results with its code 400.
            Some(Found::Nothing) => {
                return Err(musid_dli::Error::InvalidResponse {
                    provider: Some(NETEASE.to_owned()),
                    code: Some(400),
                    detail: None,
                });
            }
            Some(Found::Failed) => return Err(musid_dli::Error::Timeout),
            None => SearchPage::default(),
        })
    }
}

#[tokio::test]
async fn a_search_the_service_answers_with_nothing_finds_nothing() {
    let wanted = song(SOURCE, "1", "Sunny", "A");
    // By title and artist nothing is found, so the title alone is asked.
    let found = SearchFake::new(&[
        ("Sunny A", Found::Nothing),
        (
            "Sunny",
            Found::One(Box::new(song(TARGET, "9", "Sunny", "A"))),
        ),
    ]);
    assert_eq!(search_candidates(&found, &wanted).await.unwrap().len(), 1);

    // When every query is answered with nothing, the song has no candidates, which is no error.
    let none = SearchFake::new(&[("Sunny A", Found::Nothing), ("Sunny", Found::Nothing)]);
    assert!(search_candidates(&none, &wanted).await.unwrap().is_empty());

    // Any other failure is the sync's.
    let broken = SearchFake::new(&[("Sunny A", Found::Failed)]);
    assert!(search_candidates(&broken, &wanted).await.is_err());
}

#[tokio::test]
async fn a_plan_need_not_say_what_it_counted_to_be_run() {
    let plan: MusidSyncPlan = serde_json::from_value(json!({
        "source": {
            "kind": "Playlist",
            "id": "7",
            "name": "Road",
            "provider_id": "netease",
            "track_count": 3
        },
        "target": {"NewPlaylist": {"provider_id": "qqmusic", "name": "Copy"}}
    }))
    .expect("a plan");
    assert_eq!(
        (plan.additions, plan.removals, plan.already_present),
        (0, 0, 0)
    );
    assert_eq!(plan.target.provider_id(), QQMUSIC);
}

struct FakeBackend(Arc<Fake>, Arc<Fake>);

impl SyncBackend for FakeBackend {
    fn service(&self, provider: &str) -> SourceResult<Arc<dyn Service>> {
        match provider {
            SOURCE => Ok(self.0.clone()),
            TARGET => Ok(self.1.clone()),
            _ => Err(SourceError::InvalidRequest("unexpected provider")),
        }
    }

    fn account(&self, provider: &str) -> String {
        provider.to_owned()
    }
}

fn mirror_options() -> MusidSyncOptions {
    MusidSyncOptions {
        direction: MusidSyncDirection::SourceToTarget,
        policy: MusidSyncPolicy::Mirror,
    }
}

#[tokio::test]
async fn a_mirror_rejects_drift_and_consumes_its_preview() {
    let _serial = RUN_TEST.lock().await;
    let source = Fake::holding(&[("liked", &[])]);
    let target = Fake::holding(&[("mine", &[song(TARGET, "8", "Rain", "B")])]);
    let backend = FakeBackend(source, target.clone());
    let options = mirror_options();
    let plans = sync_plan_with(
        &backend,
        collection(SOURCE, "liked", MusidSyncKind::Playlist),
        existing(collection(TARGET, "mine", MusidSyncKind::Playlist)),
        options,
    )
    .await
    .unwrap();
    target
        .held
        .lock()
        .insert("mine".into(), vec![song(TARGET, "9", "Snow", "C")]);
    let report = sync_run_with(&backend, plans.clone(), options)
        .await
        .unwrap()
        .remove(0);
    assert!(report.error.unwrap().contains("changed since the preview"));
    assert!(target.writes().is_empty());
    assert!(sync_run_with(&backend, plans, options).await.is_err());
}

#[tokio::test]
async fn an_incomplete_or_two_way_mirror_is_rejected() {
    let source = Fake::holding(&[("liked", &[])]);
    let target = Fake::holding(&[("mine", &[])]);
    let backend = FakeBackend(source.clone(), target.clone());
    let from = collection(SOURCE, "liked", MusidSyncKind::Playlist);
    let to = existing(collection(TARGET, "mine", MusidSyncKind::Playlist));
    let options = MusidSyncOptions {
        direction: MusidSyncDirection::Bidirectional,
        ..mirror_options()
    };
    assert!(
        sync_plan_with(&backend, from.clone(), to.clone(), options)
            .await
            .is_err()
    );
    source.incomplete.store(true, Ordering::Relaxed);
    assert!(
        sync_plan_with(&backend, from.clone(), to.clone(), mirror_options())
            .await
            .is_err()
    );
    source.incomplete.store(false, Ordering::Relaxed);
    target.incomplete.store(true, Ordering::Relaxed);
    assert!(
        sync_plan_with(&backend, from, to, mirror_options())
            .await
            .is_err()
    );
    assert!(target.writes().is_empty());
}

#[test]
fn a_run_is_exclusive_and_idle_cancel_does_not_affect_the_next_run() {
    let runs = SyncRuns::default();
    runs.cancel();
    let run = runs.start().unwrap();
    assert!(!run.cancelled.load(Ordering::Relaxed));
    assert!(runs.start().is_err());
    runs.cancel();
    assert!(run.cancelled.load(Ordering::Relaxed));
    drop(run);
    assert!(!runs.start().unwrap().cancelled.load(Ordering::Relaxed));
}

#[test]
fn qq_playlists_need_a_unique_owned_directory_and_valid_song_rows() {
    assert_eq!(qq_write_directory(&[(42, 3), (57, 9)], 42).unwrap(), "3");
    assert!(qq_write_directory(&[(42, 3), (57, 3)], 42).is_err());
    assert!(qq_write_directory(&[(42, 3)], 57).is_err());
    let empty =
        json!({"code": 0, "req": {"code": 0, "data": {"total_song_num": 0, "songlist": []}}});
    assert!(qq_song_page(&empty, "req").unwrap().1.is_empty());
    for body in [
        json!({"code": 1000, "req": empty["req"]}),
        json!({"code": 0, "req": {"code": 0, "data": {"total_song_num": 1}}}),
        json!({"code": 0, "req": {"code": 0, "data": {"total_song_num": 1, "songlist": [{}]}}}),
    ] {
        assert!(qq_song_page(&body, "req").is_err());
    }
}

#[tokio::test]
async fn a_lost_second_write_keeps_the_first_batch_in_the_report() {
    let songs: Vec<_> = (0..101)
        .map(|n| song(SOURCE, &n.to_string(), &format!("Song {n}"), "A"))
        .collect();
    let from = Fake::holding(&[("liked", &songs)]);
    let to = Fake::holding(&[("mine", &[])]);
    to.fail_after_first.store(true, Ordering::Relaxed);
    for track in &songs {
        to.answering(
            &track.title,
            vec![song(TARGET, &track.id.id, &track.title, "A")],
        );
    }
    let report = run_plan(
        from.as_ref(),
        to.as_ref(),
        &collection(SOURCE, "liked", MusidSyncKind::Playlist),
        &existing(collection(TARGET, "mine", MusidSyncKind::Playlist)),
        MusidSyncPolicy::Additive,
        &never(),
        (None, &Mutex::default()),
    )
    .await
    .unwrap();
    assert_eq!((report.added, report.unconfirmed), (100, 1));
    assert_eq!(report.error.as_deref(), Some("lost write response"));
}

#[test]
fn preview_and_search_agree_on_recording_conflicts() {
    let mut a = song(SOURCE, "1", "Sunny", "A");
    let mut b = song(TARGET, "2", "Sunny", "A");
    let check = |a: &Track, b: &Track| {
        let candidates = std::slice::from_ref(b);
        let d = difference(std::slice::from_ref(a), candidates, true);
        assert_eq!(
            (
                d.present,
                d.additions.len(),
                d.conflicts.len(),
                d.removals.len()
            ),
            (0, 1, 1, 0)
        );
        assert_eq!(best_match(a, candidates, &HashSet::new()), None);
    };
    b.duration = Some(Duration::from_secs(65));
    check(&a, &b);
    b.duration = None;
    assert_eq!(difference(&[a.clone()], &[b.clone()], true).present, 1);
    a.isrc = Some("USAAA2000001".into());
    b.isrc = Some("USAAA2000002".into());
    check(&a, &b);
}

#[test]
fn another_version_of_a_source_song_is_no_conflict_with_the_targets_one() {
    let full = song(SOURCE, "1", "Sunny", "A");
    let mut clip = song(SOURCE, "2", "Sunny", "A");
    clip.duration = Some(Duration::from_secs(65));
    let theirs = song(TARGET, "9", "Sunny", "A");
    // In either order: the target's song is one of the two, and the other is only missing.
    for source in [[&full, &clip], [&clip, &full]] {
        let source = source.into_iter().cloned().collect::<Vec<_>>();
        let found = difference(&source, std::slice::from_ref(&theirs), true);
        assert_eq!(
            (
                found.present,
                found.additions.len(),
                found.conflicts.len(),
                found.removals.len()
            ),
            (1, 1, 0, 0)
        );
    }
}

#[test]
fn a_same_named_song_of_another_length_is_a_conflict_whatever_its_album() {
    let source = song(SOURCE, "1", "Sunny", "A");
    let mut theirs = song(TARGET, "9", "Sunny", "A");
    theirs.album = Some("Greatest Hits".into());
    theirs.duration = Some(Duration::from_secs(65));
    let found = difference(
        std::slice::from_ref(&source),
        std::slice::from_ref(&theirs),
        true,
    );
    assert_eq!(
        (
            found.present,
            found.additions.len(),
            found.conflicts.len(),
            found.removals.len()
        ),
        (0, 1, 1, 0)
    );
    // Another length no one knows is not a conflict: nothing says it is another recording.
    theirs.duration = None;
    let found = difference(&[source], &[theirs], true);
    assert_eq!(
        (found.present, found.additions.len(), found.conflicts.len()),
        (0, 1, 1)
    );
}

#[tokio::test]
async fn a_mirror_with_a_conflicting_recording_writes_nothing() {
    let _serial = RUN_TEST.lock().await;
    let source = Fake::holding(&[("liked", &[song(SOURCE, "1", "Sunny", "A")])]);
    let mut clip = song(TARGET, "9", "Sunny", "A");
    clip.duration = Some(Duration::from_secs(65));
    let target = Fake::holding(&[("mine", &[clip])])
        .answering("Sunny", vec![song(TARGET, "8", "Sunny", "A")]);
    let backend = FakeBackend(source, Arc::clone(&target));
    let options = mirror_options();
    let plans = sync_plan_with(
        &backend,
        collection(SOURCE, "liked", MusidSyncKind::Playlist),
        existing(collection(TARGET, "mine", MusidSyncKind::Playlist)),
        options,
    )
    .await
    .unwrap();
    assert_eq!(plans[0].conflicts.len(), 1);
    let report = sync_run_with(&backend, plans, options)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(
        report.error.as_deref(),
        Some("Review conflicting recordings before mirroring")
    );
    assert!(target.writes().is_empty());
    assert_eq!(target.titles("mine"), ["Sunny"]);
    assert_eq!(target.searches.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn a_search_that_fails_is_one_song_s_failure() {
    let source = Fake::holding(&[(
        "liked",
        &[
            song(SOURCE, "1", "Sunny", "A"),
            song(SOURCE, "2", "Rain", "B"),
            song(SOURCE, "3", "Snow", "C"),
        ],
    )]);
    let target = Fake::holding(&[("mine", &[])])
        .answering("Sunny", vec![song(TARGET, "50", "Sunny", "A")])
        .answering("Snow", vec![song(TARGET, "51", "Snow", "C")])
        .failing("Rain");
    let report = run_plan(
        source.as_ref(),
        target.as_ref(),
        &collection(SOURCE, "liked", MusidSyncKind::Playlist),
        &existing(collection(TARGET, "mine", MusidSyncKind::Playlist)),
        MusidSyncPolicy::Additive,
        &never(),
        (None, &Mutex::default()),
    )
    .await
    .expect("sync");
    assert_eq!(
        (report.added, report.removed, report.already_present),
        (2, 0, 0)
    );
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].title, "Rain");
    assert!(report.error.is_none(), "{:?}", report.error);
    assert_eq!(target.titles("mine"), ["Sunny", "Snow"]);
    // A service that fails every search in a row is not asked further.
    let target = Fake::holding(&[("mine", &[])])
        .failing("Sunny")
        .failing("Rain")
        .failing("Snow");
    let report = run_plan(
        source.as_ref(),
        target.as_ref(),
        &collection(SOURCE, "liked", MusidSyncKind::Playlist),
        &existing(collection(TARGET, "mine", MusidSyncKind::Playlist)),
        MusidSyncPolicy::Additive,
        &never(),
        (None, &Mutex::default()),
    )
    .await
    .expect("sync");
    assert!(report.error.is_some());
    assert!(target.writes().is_empty());
}

#[tokio::test]
async fn readback_needs_complete_membership_and_never_replays_a_write() {
    let batch = [song(TARGET, "1", "Sunny", "A")];
    let to = Fake::holding(&[("mine", &batch)]);
    let target = collection(TARGET, "mine", MusidSyncKind::Playlist);
    let lost = WriteResult {
        unconfirmed: 1,
        error: Some("lost".into()),
        ..Default::default()
    };
    let result = reconcile_write(to.as_ref(), &target, &batch, true, lost.clone(), &never()).await;
    assert_eq!(
        (result.confirmed, result.unconfirmed, result.error),
        (1, 0, None)
    );
    to.incomplete.store(true, Ordering::Relaxed);
    assert_eq!(
        reconcile_write(to.as_ref(), &target, &batch, true, lost.clone(), &never()).await,
        lost
    );
    assert!(to.writes().is_empty());
}

#[tokio::test]
async fn long_playlist_is_ordered_and_repeated_sync_needs_no_search_or_write() {
    let songs: Vec<_> = (0..500)
        .map(|n| song(SOURCE, &n.to_string(), &format!("Track {n}"), "A"))
        .collect();
    let from = Fake::holding(&[("liked", &songs)]);
    let to = Fake::holding(&[("mine", &[])]);
    for track in &songs {
        to.answering(
            &track.title,
            vec![song(TARGET, &track.id.id, &track.title, "A")],
        );
    }
    for expected in [500, 0] {
        let report = run_plan(
            from.as_ref(),
            to.as_ref(),
            &collection(SOURCE, "liked", MusidSyncKind::Playlist),
            &existing(collection(TARGET, "mine", MusidSyncKind::Playlist)),
            MusidSyncPolicy::Additive,
            &never(),
            (None, &Mutex::default()),
        )
        .await
        .unwrap();
        assert_eq!(report.added, expected);
        assert_eq!(from.titles("liked"), to.titles("mine"));
        assert_eq!(to.searches.load(Ordering::Relaxed), 500);
        assert_eq!(to.writes().len(), 5);
    }
}
