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
        })
    }

    /// Makes the service's search answer `found` for a song titled `title`.
    fn answering(self: &Arc<Self>, title: &str, found: Vec<Track>) -> Arc<Self> {
        self.search.lock().insert(title.to_owned(), found);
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

    async fn songs(&self, collection: &MusidSyncCollection) -> SourceResult<Vec<Track>> {
        Ok(self
            .held
            .lock()
            .get(&collection.id)
            .cloned()
            .unwrap_or_default())
    }

    async fn create_playlist(&self, name: &str) -> SourceResult<MusidSyncCollection> {
        self.created.lock().push(name.to_owned());
        self.held.lock().insert(name.to_owned(), Vec::new());
        Ok(collection("fake", name, MusidSyncKind::Playlist))
    }

    async fn add(&self, collection: &MusidSyncCollection, songs: &[Track]) -> SourceResult<usize> {
        self.held
            .lock()
            .entry(collection.id.clone())
            .or_default()
            .extend(songs.iter().cloned());
        self.writes
            .lock()
            .push(("add", collection.id.clone(), songs.len()));
        Ok(songs.len())
    }

    async fn remove(
        &self,
        collection: &MusidSyncCollection,
        songs: &[Track],
    ) -> SourceResult<usize> {
        self.held
            .lock()
            .entry(collection.id.clone())
            .or_default()
            .retain(|held| !songs.iter().any(|song| song.id == held.id));
        self.writes
            .lock()
            .push(("remove", collection.id.clone(), songs.len()));
        Ok(songs.len())
    }

    async fn find(&self, song: &Track) -> SourceResult<Vec<Track>> {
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
    assert_eq!(counts(&plan), (2, 0, 1));
    assert_eq!(plan.source.id, "liked");
}

#[tokio::test]
async fn a_mirror_removes_what_the_source_no_longer_has() {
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
    assert_eq!(counts(&mirror), (0, 1, 1));
    let additive = plan_of(
        source.as_ref(),
        target.as_ref(),
        &collection(SOURCE, "liked", MusidSyncKind::Playlist),
        &existing(collection(TARGET, "mine", MusidSyncKind::Playlist)),
        MusidSyncPolicy::Additive,
    )
    .await
    .expect("plan");
    assert_eq!(counts(&additive), (0, 0, 1));
    let report = run_plan(
        source.as_ref(),
        target.as_ref(),
        &collection(SOURCE, "liked", MusidSyncKind::Playlist),
        &existing(collection(TARGET, "mine", MusidSyncKind::Playlist)),
        MusidSyncPolicy::Mirror,
        &never(),
    )
    .await
    .expect("sync");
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
    assert_eq!(counts(&plan), (1, 0, 0));
    let report = run_plan(
        source.as_ref(),
        target.as_ref(),
        &collection(SOURCE, "live", MusidSyncKind::Playlist),
        &existing(collection(TARGET, "mine", MusidSyncKind::Playlist)),
        MusidSyncPolicy::Additive,
        &never(),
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
