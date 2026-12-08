//! musid-dli's aggregated search as a Rufin source.
//!
//! musid is a provider-agnostic music library: one `ProviderRegistry` fans a
//! search out across every registered service (Netease, QQ Music, KuGou,
//! KuWo, Migu, Bilibili, Jamendo, Apple, YouTube Music, …), and a stream
//! resolver turns one of its tracks into a playable URL. It cannot list
//! albums, artists or folders, and it holds no server-side collection to
//! walk.
//!
//! Rufin's browsing views read the Catalog, not the source, so a source that
//! stores nothing shows nothing: Albums, Tracks, Artists and Home would all
//! be empty and the source would only ever answer a search. musid does have
//! something to store, though — its providers publish charts — and a chart
//! is a shelf of real tracks with album and artist names attached. This
//! source therefore:
//!
//! * `acquire_catalog` collects the charts of every service that publishes
//!   one and admits them, so Albums, Tracks, Artists and Home are filled
//!   from real music rather than invented rows.
//! * `live_search` runs the aggregated search and admits its hits, so a
//!   search also grows the library with what it found.
//! * `resolve_stream` asks musid for a URL and hands it to playback.
//! * `lyrics` asks the service behind a hit for its words.
//!
//! What remains unanswered — server playlists, favorites, ratings, folders —
//! musid genuinely has no answer for, and this source answers the way Rufin
//! answers a server that does not offer the feature, rather than failing the
//! connection.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use futures_util::stream::{FuturesUnordered, StreamExt};
use md5_digest::{Digest, Md5};
use musid_dli::provider::ChartProvider;
use musid_dli::search::AggregationOptions;
use musid_dli::{AudioFormat, ProviderRegistry, ResolveOptions, SearchQuery, Track, TrackId};

use crate::{SourceError, SourceProgress, SourceProgressStage, SourceResult};

/// How long one provider may take before the aggregation moves on without
/// it. The same order as Rufin's own per-request timeouts: a search that
/// waits longer than a listener's patience has already failed.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(12);

/// How long one provider may take to resolve a stream. Resolving is a
/// redirect chase plus a token exchange on several services, so it gets more
/// room than a search.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(20);

/// How many of a service's charts the catalog takes. A provider publishes
/// dozens — KuGou has 56 — and Rufin has no view that would keep them apart,
/// so the top few stand in for "the service's charts" without asking for
/// eighteen pages of JSON on every sync.
const CHARTS_PER_PROVIDER: usize = 2;

/// How many entries of one chart the catalog takes. Long enough to fill a
/// Home row and the first screens of a list; a chart's tail repeats across
/// charts anyway.
const TRACKS_PER_CHART: usize = 30;

/// Builds the registry a musid source searches with: every service this build
/// compiled in, each in the search and stream-resolve slots it fills.
///
/// The services that need a session — the ones behind a login — are
/// registered as they come: their own constructors start them signed out, and
/// a query they cannot answer signed out comes back as that provider's
/// failure rather than as a broken source. `RustyPipeProvider` is the one that
/// wants a directory to keep its session in, so it is left out: nothing here
/// owns a path to give it, and a source that guesses one would write into a
/// sandbox that is not Rufin's.
pub(crate) fn registry() -> Arc<ProviderRegistry> {
    let mut registry = ProviderRegistry::new();
    // One instance per service, put into every slot that service fills. The
    // chart-bearing services are a subset (the ones with a public chart list),
    // so they get their own arm rather than a second instance.
    macro_rules! service {
        ($provider:expr) => {{
            let provider = Arc::new($provider);
            let _ = registry
                .try_register_search(Arc::clone(&provider) as Arc<dyn musid_dli::TrackSearch>);
            let _ = registry.try_register_stream_resolver(
                Arc::clone(&provider) as Arc<dyn musid_dli::StreamResolver>
            );
            let _ = registry
                .try_register_lyrics(Arc::clone(&provider) as Arc<dyn musid_dli::LyricsProvider>);
        }};
    }
    macro_rules! charting_service {
        ($provider:expr) => {{
            let provider = Arc::new($provider);
            let _ = registry
                .try_register_search(Arc::clone(&provider) as Arc<dyn musid_dli::TrackSearch>);
            let _ = registry.try_register_stream_resolver(
                Arc::clone(&provider) as Arc<dyn musid_dli::StreamResolver>
            );
            let _ = registry
                .try_register_lyrics(Arc::clone(&provider) as Arc<dyn musid_dli::LyricsProvider>);
            let _ = registry.try_register_chart(Arc::clone(&provider) as Arc<dyn ChartProvider>);
        }};
    }

    charting_service!(musid_dli::source_netease::NeteaseProvider::new());
    charting_service!(musid_dli::source_qqmusic::QqMusicProvider::new());
    charting_service!(musid_dli::source_kugou::KugouProvider::new());
    charting_service!(musid_dli::source_kuwo::KuwoProvider::new());
    charting_service!(musid_dli::source_migu::MiguProvider::new());
    charting_service!(musid_dli::source_bilibili::BilibiliProvider::new());
    service!(musid_dli::source_jamendo::JamendoProvider::new());
    service!(musid_dli::source_apple::AppleMusicProvider::new());
    service!(musid_dli::source_fivesing::FivesingProvider::new());
    service!(musid_dli::source_qianqian::QianqianProvider::new());
    service!(musid_dli::source_joox::JooxProvider::new());

    Arc::new(registry)
}

/// A musid source: the registry plus the two faces Rufin asks of it.
pub(crate) struct MusidSource {
    registry: Arc<ProviderRegistry>,
}

impl MusidSource {
    pub(crate) fn new(registry: Arc<ProviderRegistry>) -> Self {
        Self { registry }
    }

    /// The keyword search musid aggregates.
    ///
    /// `offsets` are the part of Rufin's search contract musid cannot
    /// honour: the aggregation pages every provider from its first page and
    /// does not accept a page cursor, so a deeper page returns nothing
    /// rather than repeating page one. `music_folder` has no counterpart at
    /// all — musid knows no folders — and is ignored by the caller.
    pub(crate) async fn live_search(
        &self,
        source_id: &str,
        query: &str,
        offsets: [Option<usize>; 3],
    ) -> SourceResult<(library::CatalogBatch, [bool; 3])> {
        if query.trim().is_empty() {
            return Ok(Default::default());
        }
        if offsets.iter().any(Option::is_some) {
            return Ok(Default::default());
        }
        let options = AggregationOptions {
            timeout: SEARCH_TIMEOUT,
            deduplicate: true,
            max_pages: 1,
            ..Default::default()
        };
        let found = musid_dli::search::aggregate_search_typed(
            self.registry.as_ref(),
            &SearchQuery::new(query),
            &options,
        )
        .await;
        // A provider that failed is a provider, not the search: musid reports
        // failures beside results so one dead service does not hide the rest.
        for failure in &found.failures {
            tracing::debug!(
                provider = %failure.provider,
                message = %failure.message,
                "a musid provider answered a search with an error"
            );
        }
        Ok((batch_of(source_id, found.tracks), [false; 3]))
    }

    /// The tracks every chart-bearing service publishes, as one batch.
    ///
    /// This is what gives a musid source a library: Rufin's Albums, Tracks,
    /// Artists and Home views read the Catalog, and a source that admits
    /// nothing leaves all four empty. A chart is a real shelf — ranked,
    /// refreshed by the service, with album and artist names carried on each
    /// entry — so it is admitted the way a server's album list would be.
    ///
    /// Every service is asked at once: six round trips in the time of the
    /// slowest one. A service that fails is logged and dropped rather than
    /// failing the sync, the same way one dead provider does not fail a
    /// search.
    pub(crate) async fn charts(
        &self,
        source_id: &str,
        progress: &(dyn Fn(SourceProgress) + Send + Sync),
        cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> SourceResult<library::CatalogBatch> {
        let providers: Vec<Arc<dyn ChartProvider>> = self
            .registry
            .provider_ids()
            .into_iter()
            .filter_map(|id| self.registry.chart_provider(&id).cloned())
            .collect();
        progress(SourceProgress {
            stage: SourceProgressStage::Connecting,
            completed: 0,
            total: Some(providers.len()),
        });
        let mut jobs = FuturesUnordered::new();
        for provider in providers {
            jobs.push(chart_tracks_of(provider));
        }
        let mut tracks = Vec::new();
        let mut done = 0;
        while let Some(found) = jobs.next().await {
            if cancelled() {
                return Err(SourceError::Cancelled);
            }
            tracks.extend(found);
            done += 1;
            progress(SourceProgress {
                stage: SourceProgressStage::Tracks,
                completed: done,
                total: Some(done + jobs.len()),
            });
        }
        progress(SourceProgress {
            stage: SourceProgressStage::Finalizing,
            completed: 1,
            total: Some(1),
        });
        Ok(batch_of(source_id, tracks))
    }

    /// What a musid track resolves to, as a stream playback can open.
    pub(crate) async fn resolve_stream(
        &self,
        track_object_id: &str,
        quality: crate::AudioQuality,
    ) -> SourceResult<audio_processing::ResolvedStream> {
        let track = track_of(track_object_id)?;
        let options = ResolveOptions {
            quality: musid_quality(quality),
        };
        let stream = musid_dli::resolve::resolve_candidates(
            self.registry.as_ref(),
            &[track],
            &options,
            RESOLVE_TIMEOUT,
        )
        .await
        .map_err(|failures| resolve_failure(&failures))?;
        let mut resolved = audio_processing::ResolvedStream::new(stream.url);
        // The source hands out the headers its endpoint wants with the URL; the player
        // sends them or the CDN answers as if the request came from somewhere else.
        if !stream.headers.is_empty() {
            resolved = resolved.with_headers(stream.headers.clone());
        }
        if let Some(content_type) = content_type(stream.format) {
            resolved = resolved.with_content_type(Some(content_type));
        }
        Ok(resolved)
    }

    /// The lyrics a service behind a hit holds for it, as LRC text.
    ///
    /// Only some services carry lyrics, and a hit from one that does not simply has none —
    /// this is `Ok(None)`, not an error, which is what keeps a lyrics panel quiet rather than
    /// red.
    pub(crate) async fn lyrics(&self, track_object_id: &str) -> SourceResult<Option<String>> {
        let track = track_of(track_object_id)?;
        let Some(provider) = self.registry.lyrics_provider(&track.id.provider) else {
            return Ok(None);
        };
        match provider.lyrics(&track).await {
            Ok(document) => Ok(document.map(|document| document.original)),
            Err(error) => {
                tracing::debug!(
                    provider = %track.id.provider,
                    %error,
                    "a musid provider answered a lyrics request with an error"
                );
                Ok(None)
            }
        }
    }
}

/// One service's charts, flattened to their top entries.
///
/// A chart list is one request and a chart is another, so a service costs one
/// plus as many as are taken. A service that fails either one is logged and
/// skipped rather than failing the sync, the same way one dead provider does
/// not fail a search.
async fn chart_tracks_of(provider: Arc<dyn ChartProvider>) -> Vec<Track> {
    let name = provider.id().to_owned();
    let charts = match provider.charts().await {
        Ok(charts) => charts,
        Err(error) => {
            tracing::debug!(
                provider = %name,
                %error,
                "a musid provider answered a chart list with an error"
            );
            return Vec::new();
        }
    };
    let mut tracks = Vec::new();
    for chart in charts.into_iter().take(CHARTS_PER_PROVIDER) {
        match provider.chart_tracks(&chart.id.id).await {
            Ok(entries) => tracks.extend(
                entries
                    .into_iter()
                    .take(TRACKS_PER_CHART)
                    .map(|entry| entry.track),
            ),
            Err(error) => {
                tracing::debug!(
                    provider = %name,
                    chart = %chart.title,
                    %error,
                    "a musid provider answered a chart with an error"
                );
            }
        }
    }
    tracks
}

/// One list of musid tracks as the Catalog takes it: the tracks themselves,
/// the albums they name, and the artists they credit.
///
/// A track alone would leave Rufin's browsing views empty. Albums lists
/// albums, Artists lists artists, and Home's rows read both, so a batch that
/// carried only tracks would show a library with no shelves. The album is
/// therefore named explicitly: a service's own album id when it publishes one,
/// else the name it carries hashed into a stable id, so two hits of one album
/// share a row instead of each growing its own.
fn batch_of(source_id: &str, tracks: Vec<Track>) -> library::CatalogBatch {
    let source = library::SourceId::new(source_id);
    let mut batch = library::CatalogBatch::default();
    let mut seen = HashSet::new();
    for track in tracks {
        let object_id = object_id_of(&track.id);
        if !seen.insert(object_id.clone()) {
            // One track charted by two services, or charted twice by one.
            continue;
        }
        let artwork = artwork_binding(track.artwork_url.as_deref());
        let album = track
            .album
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let album_object_id = album.map(|name| album_object_id_of(&track, name));
        if let (Some(name), Some(object)) = (album, album_object_id.as_deref()) {
            if batch.albums.iter().all(|album| album.object_id != object) {
                batch.albums.push(album_observation(
                    object,
                    name,
                    &track.artists,
                    artwork.clone(),
                ));
            }
        }
        for credit in credits_of(&track.artists) {
            if batch
                .artists
                .iter()
                .all(|artist| artist.object_id != credit.object_id)
            {
                batch.artists.push(artist_observation(credit));
            }
        }
        batch.tracks.push(observation(
            &source,
            &track,
            object_id,
            album_object_id,
            artwork,
        ));
    }
    batch
}

/// One musid track as Rufin's Catalog takes it.
///
/// The object id round-trips the provider and the service's own id, so a
/// resolve can be rebuilt from the media URI alone: Rufin hands a source
/// nothing but that URI when a track plays, and a process-wide cache of
/// search hits would be a leak with a lifetime nobody owns.
fn observation(
    source: &library::SourceId,
    track: &Track,
    object_id: String,
    album_object_id: Option<String>,
    artwork: Option<Vec<u8>>,
) -> library::TrackObservation {
    let media_uri = library::source_entity_uri(source, "track", &object_id);
    library::TrackObservation {
        object_id,
        media_uri: Some(media_uri),
        album_object_id,
        metadata: library::TrackMetadata {
            sort_text: track.title.to_lowercase(),
            title: track.title.clone(),
            artist: track.artists.join(" / "),
            album: track
                .album
                .clone()
                .unwrap_or_else(|| "Unknown Album".to_owned()),
            duration_millis: track
                .duration
                .map_or(0, |duration| duration.as_millis() as i64),
            artists: credits_of(&track.artists),
            ..Default::default()
        },
        artwork_binding: artwork,
        ..Default::default()
    }
}

/// The album a track names, as a Catalog record. Its year and release date are
/// left unknown: musid's providers publish neither, and a guessed year would
/// put an album in Recently Released on evidence nobody gave.
fn album_observation(
    object_id: &str,
    title: &str,
    artists: &[String],
    artwork: Option<Vec<u8>>,
) -> library::AlbumObservation {
    library::AlbumObservation {
        object_id: object_id.to_owned(),
        metadata: library::AlbumMetadata {
            title: title.to_owned(),
            artist: artists.join(" / "),
            sort_text: title.to_lowercase(),
            album_artists: credits_of(artists),
            ..Default::default()
        },
        artwork_binding: artwork,
        ..Default::default()
    }
}

fn artist_observation(credit: library::ArtistCredit) -> library::ArtistObservation {
    library::ArtistObservation {
        object_id: credit.object_id.clone(),
        metadata: library::ArtistMetadata {
            name: credit.name,
            sort_text: credit.sort_text,
            musicbrainz_artist_id: credit.musicbrainz_artist_id,
        },
        ..Default::default()
    }
}

/// The credits a list of names implies. musid names artists but gives them no
/// identity, so the name is the identity: hashed into an object id so that two
/// hits of one artist land on one row.
fn credits_of(artists: &[String]) -> Vec<library::ArtistCredit> {
    let mut credits: Vec<library::ArtistCredit> = Vec::new();
    for name in artists.iter().map(|name| name.trim()) {
        if name.is_empty() {
            continue;
        }
        let object_id = artist_object_id_of(name);
        if credits.iter().any(|credit| credit.object_id == object_id) {
            continue;
        }
        credits.push(library::ArtistCredit {
            object_id,
            name: name.to_owned(),
            sort_text: Some(name.to_lowercase()),
            musicbrainz_artist_id: None,
        });
    }
    credits
}

/// The album a track is on, as an identity: the service's own album id when it
/// has one — provider-prefixed, because two services number their albums
/// independently — else the name and its artist hashed together.
fn album_object_id_of(track: &Track, name: &str) -> String {
    match track.album_id.as_deref().map(str::trim) {
        Some(id) if !id.is_empty() => format!("{} Album:{id}", track.id.provider),
        _ => format!(
            "Album:{}",
            stable_id(&format!("{name}\u{0}{}", track.artists.join("\u{0}")))
        ),
    }
}

fn artist_object_id_of(name: &str) -> String {
    format!("Artist:{}", stable_id(name))
}

fn stable_id(value: &str) -> String {
    format!("{:032x}", u128::from_be_bytes(Md5::digest(value).into()))
}

/// The picture a track's address names, as a Catalog binding.
///
/// Several services answer with a path on their own CDN rather than an
/// address — Migu sends `/data/oss/…` — and no client can fetch that without
/// the prefix the service hides. Those become no picture rather than a broken
/// one, and the album falls back to the picture its other tracks carry.
fn artwork_binding(url: Option<&str>) -> Option<Vec<u8>> {
    let url = url?.trim();
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return None;
    }
    serde_json::to_vec(&[library::ArtworkCandidate::new(
        library::ArtworkImage::Url {
            url: url.to_owned(),
        },
        None,
    )])
    .ok()
}

/// `provider:service-id`, which is what musid's own `TrackId` is: the
/// provider name cannot contain the separator because musid normalizes it to
/// an identifier, and a service id that does is re-split on the first colon
/// only.
fn object_id_of(id: &TrackId) -> String {
    format!("{}:{}", id.provider, id.id)
}

fn track_of(object_id: &str) -> SourceResult<Track> {
    let (provider, id) = object_id.split_once(':').ok_or(SourceError::NotFound)?;
    Ok(Track {
        id: TrackId::new(provider, id),
        title: String::new(),
        artists: Vec::new(),
        album: None,
        album_id: None,
        duration: None,
        artwork_url: None,
        isrc: None,
        available_qualities: Vec::new(),
        audio: None,
        extra: Default::default(),
    })
}

/// Rufin's quality request as a musid tier.
///
/// A transcode request names the codec and rate the caller wants; musid's
/// tiers are what a service serves, so the closest tier wins. `Original`
/// asks for the service's best, which is musid's lossless tier.
fn musid_quality(quality: crate::AudioQuality) -> musid_dli::StreamQuality {
    use musid_dli::StreamQuality;
    match quality {
        crate::AudioQuality::Original => StreamQuality::Lossless,
        crate::AudioQuality::Transcoded(encoding) => match encoding.bitrate_kbps {
            Some(kbps) if kbps >= 900 => StreamQuality::Lossless,
            Some(kbps) if kbps >= 256 => StreamQuality::High,
            Some(kbps) if kbps >= 128 => StreamQuality::Standard,
            Some(_) => StreamQuality::Low,
            // A codec with no rate named asks for the service's own encoding,
            // which is never the low tier.
            None => StreamQuality::High,
        },
    }
}

/// A resolve that tried every candidate and failed reports why the last one
/// did.
///
/// musid's `ResolveFailure` keeps only a provider name and a message — the
/// error's category is flattened away before it reaches the caller — so a
/// network cause cannot be told apart from a region block here. Reporting
/// `Network` on the text alone would make Rufin mark a whole source
/// unreachable over a single geo-blocked track, so this stays `Other`.
fn resolve_failure(failures: &[musid_dli::resolve::ResolveFailure]) -> SourceError {
    let Some(last) = failures.last() else {
        return SourceError::NotFound;
    };
    SourceError::Other(format!("{}: {}", last.provider, last.message))
}

/// The MIME type for a format musid can name, where HTTP needs telling:
/// several services answer with an extensionless URL.
fn content_type(format: AudioFormat) -> Option<String> {
    Some(
        match format {
            AudioFormat::Mp3 => "audio/mpeg",
            AudioFormat::Flac => "audio/flac",
            AudioFormat::Aac | AudioFormat::M4a => "audio/mp4",
            AudioFormat::Ogg | AudioFormat::Opus => "audio/ogg",
            AudioFormat::Wav => "audio/wav",
            AudioFormat::Unknown => return None,
        }
        .to_string(),
    )
}

#[cfg(test)]
mod probe {
    use super::*;

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn types_are_send_and_sync() {
        assert_send_sync::<MusidSource>();
        assert_send_sync::<crate::Source>();
        assert_send_sync::<library::Catalog>();
        assert_send_sync::<ProviderRegistry>();
        assert_send_sync::<musid_dli::Error>();
        assert_send_sync::<musid_dli::search::AggregatedSearch>();
        assert_send_sync::<musid_dli::search::ProviderSearchError>();
    }
}

#[cfg(test)]
mod send_regression {
    use super::*;

    fn is_send<F: std::future::Future + Send>(_future: F) {}

    #[test]
    fn aggregate_search_future_is_send() {
        let registry = registry();
        let query = SearchQuery::new("probe");
        let options = AggregationOptions::default();
        is_send(musid_dli::search::aggregate_search_typed(
            registry.as_ref(),
            &query,
            &options,
        ));
    }

    #[test]
    fn source_search_future_is_send() {
        let source = MusidSource::new(registry());
        is_send(source.live_search("probe", "q", [None; 3]));
    }
}

/// The `kind` a musid source is stored under.
pub(crate) const KIND: &str = "musid";

/// The name a musid source is given when the user does not name it.
const DEFAULT_NAME: &str = "musid";

/// The stored shape of a musid source. musid has no server to address and no
/// credential to keep, so the payload carries nothing; it exists because the
/// configuration's payload is the source's own business, and a version stamp
/// is what lets a later one change without guessing at the old bytes.
#[derive(serde::Serialize, serde::Deserialize)]
struct MusidSourceConfig {
    version: u32,
}

/// The payload version a musid source is written with.
const SOURCE_CONFIG_VERSION: u32 = 1;

impl MusidSourceConfig {
    fn into_payload(self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }

    fn from_configuration(stored: &crate::SourceConfiguration) -> SourceResult<Self> {
        if stored.kind != KIND {
            return Err(SourceError::InvalidConfig(format!(
                "expected {KIND}, found {}",
                stored.kind
            )));
        }
        let payload: MusidSourceConfig = crate::config::decode_provider_payload(stored)?;
        crate::config::require_payload_version(payload.version, SOURCE_CONFIG_VERSION)?;
        Ok(payload)
    }
}

/// Connects a musid source. The registry is the whole configuration — it is
/// built from what this build compiled in — so connecting only records the
/// kind and the name.
pub(crate) fn connect(
    source_id: crate::SourceId,
    name: Option<String>,
) -> SourceResult<crate::ConnectedSource> {
    let configuration = crate::config::encode_provider_payload(
        source_id,
        KIND,
        name.unwrap_or_else(|| DEFAULT_NAME.to_owned()),
        MusidSourceConfig {
            version: SOURCE_CONFIG_VERSION,
        }
        .into_payload(),
    );
    Ok(crate::ConnectedSource::musid(configuration))
}

/// Opens a stored musid source. Rejects a payload this build cannot read, so
/// a source written by a later version fails at open with the version named
/// rather than searching with half its settings.
pub(crate) fn open(configuration: &crate::SourceConfiguration) -> SourceResult<MusidSource> {
    MusidSourceConfig::from_configuration(configuration)?;
    Ok(MusidSource::new(registry()))
}

#[cfg(test)]
mod live {
    //! One real round trip through the services, run by hand:
    //! `cargo test -p sources musid::live -- --ignored --nocapture`. It is
    //! ignored by default because it reaches the public services musid
    //! speaks to, and a search that answers today may be rate-limited
    //! tomorrow; it is here to prove the wiring against the real thing, not
    //! to gate a build.

    use playback::StreamRequest;

    use std::sync::atomic::AtomicBool;

    #[tokio::test]
    #[ignore = "reaches the public services musid searches"]
    async fn searching_returns_tracks_and_one_of_them_resolves() {
        let connected = crate::Source::connect(
            crate::SourceId::new("musid:live:probe"),
            crate::SourceSetup::Musid {
                name: Some("probe".to_owned()),
            },
            "",
        )
        .await
        .expect("connect");
        let (configuration, source, _credential) = connected.into_parts();
        assert_eq!(configuration.kind, crate::musid::KIND);

        let directory = tempfile::tempdir().expect("tempdir");
        let catalog = library::Catalog::open(directory.path().join("library.sqlite3"))
            .await
            .expect("catalog");
        catalog
            .reconcile_source(
                &configuration.source_id,
                &configuration.kind,
                &configuration.name,
            )
            .await
            .expect("reconcile");

        let page = source
            .live_search(&catalog, "周杰伦 晴天", [None; 3], None)
            .await
            .expect("search");
        let tracks = page.keys[0].clone();
        assert!(!tracks.is_empty(), "musid returned no tracks");

        let keys: Vec<library::TrackKey> = tracks
            .iter()
            .copied()
            .map(library::TrackKey::from_raw)
            .collect();
        let playables = catalog.playables(&keys).await.expect("playables");
        assert_eq!(playables.len(), keys.len(), "not every hit materialised");
        assert!(
            playables[0].media_uri.starts_with("rufin:source/track/"),
            "a hit materialised into {}",
            playables[0].media_uri
        );
        // The charts are what the browsing views read, so a listing that leaves them
        // unwritten leaves Albums, Tracks and Home empty however well search works.
        source
            .acquire_catalog(
                &catalog,
                &|_| {},
                std::sync::Arc::new(AtomicBool::new(false)),
                crate::Refresh::Resync,
            )
            .await
            .expect("charts");
        assert!(
            catalog
                .cached_source(configuration.source_id.as_str())
                .expect("source row")
                .catalog_complete,
            "the charts are a whole listing, so the source should count as synced"
        );
        let objects = catalog
            .source_track_ids(&configuration.source_id)
            .await
            .expect("indexed objects");
        assert!(
            objects.len() > playables.len(),
            "the charts wrote nothing the walk had not already admitted"
        );
        let source_key = catalog
            .cached_source(configuration.source_id.as_str())
            .expect("source row")
            .source;
        let home = catalog
            .home_page(
                source_key,
                None,
                0,
                0,
                &[library::HomeBlockKind::NewlyAdded],
                &[],
                &library::ReadCancellation::new(),
            )
            .await
            .expect("home");
        assert!(
            !home.newly_added.albums.is_empty(),
            "no album reached Home: the charts wrote tracks without their albums"
        );

        let playable = playables.first().expect("a playable track among the hits");
        let stream = source
            .stream(
                playable,
                StreamRequest::original(playable.media_uri.clone()),
            )
            .await
            .expect("resolve");
        assert!(
            stream.uri().starts_with("http"),
            "resolved {}",
            stream.uri()
        );
    }
}
