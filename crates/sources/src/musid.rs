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

/// One chart as a shelf the Catalog can hold: the header Rufin lists it by,
/// and the ranked entries a playlist page writes.
///
/// A chart is the only thing musid publishes that is *ordered*, so it is the
/// only thing worth showing as a playlist: Albums and Artists lose the rank
/// the service put on it.
pub(crate) struct ChartShelf {
    pub(crate) object_id: String,
    pub(crate) name: String,
    pub(crate) entries: Vec<library::PlaylistEntryObservation>,
}

/// What one service answered: the tracks its charts named (so the caller can
/// admit them as library rows) and the charts themselves as shelves.
pub(crate) struct ChartChunk {
    tracks: Vec<Track>,
    shelf: ChartShelf,
}

/// One sync's charts: the batch to admit, the shelves to write, and whether
/// the services actually listed everything (so a shelf that is missing can be
/// told apart from a service that was merely down).
pub(crate) struct Charts {
    pub(crate) batch: library::CatalogBatch,
    pub(crate) shelves: Vec<ChartShelf>,
    pub(crate) listed: bool,
}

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
    ) -> SourceResult<Charts> {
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
            jobs.push(chart_shelves_of(provider));
        }
        let mut tracks = Vec::new();
        let mut shelves = Vec::new();
        // A listing is only whole when every service answered every chart it
        // listed: a service that failed is not evidence its chart was retired,
        // and a completion that believed it would hide a shelf still playable.
        let mut listed = true;
        let mut answered = 0usize;
        let mut done = 0;
        while let Some(found) = jobs.next().await {
            if cancelled() {
                return Err(SourceError::Cancelled);
            }
            let (chunks, whole) = found;
            listed &= whole;
            if !chunks.is_empty() {
                answered += 1;
            }
            for chunk in chunks {
                // The tracks go through the same batch as any other hit, so an
                // entry's track is a real row before its playlist points at it.
                tracks.extend(chunk.tracks);
                shelves.push(chunk.shelf);
            }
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
        let mut batch = batch_of(source_id, tracks);
        batch.playlists = shelves
            .iter()
            .map(|shelf| library::PlaylistObservation {
                object_id: shelf.object_id.clone(),
                name: shelf.name.clone(),
                sort_text: shelf.name.to_lowercase(),
                // A chart is the service's, not the listener's: nothing here
                // can add to it or rename it, and saying so keeps the menus
                // from offering edits that would go nowhere.
                writable: Some(false),
                metadata_writable: Some(false),
                artwork_binding: None,
            })
            .collect();
        Ok(Charts {
            batch,
            shelves,
            // Nothing answered at all is an outage, not an empty chart list.
            listed: listed && answered > 0,
        })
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

/// One service's charts, each kept apart as its own shelf.
///
/// A chart list is one request and a chart is another, so a service costs one
/// plus as many as are taken. A service that fails either one is logged and
/// skipped rather than failing the sync, the same way one dead provider does
/// not fail a search.
async fn chart_shelves_of(provider: Arc<dyn ChartProvider>) -> (Vec<ChartChunk>, bool) {
    let name = provider.id().to_owned();
    let display = provider.name().to_owned();
    let charts = match provider.charts().await {
        Ok(charts) => charts,
        Err(error) => {
            tracing::debug!(
                provider = %name,
                %error,
                "a musid provider answered a chart list with an error"
            );
            return (Vec::new(), false);
        }
    };
    let mut chunks = Vec::new();
    // Whether every chart the service listed answered. One that did not is not
    // evidence its chart is gone: a completion sees no page for it otherwise.
    let mut whole = true;
    for chart in charts.into_iter().take(CHARTS_PER_PROVIDER) {
        match provider.chart_tracks(&chart.id.id).await {
            Ok(entries) => {
                let entries = entries
                    .into_iter()
                    .take(TRACKS_PER_CHART)
                    .collect::<Vec<_>>();
                if entries.is_empty() {
                    continue;
                }
                // Two services can publish a chart of the same name ("飙升榜"
                // is not unique), so the id carries both the service and the
                // chart's own id. An entry's object id is its rank's track, so
                // a chart that reorders next day edits ranks instead of
                // replacing every row.
                let object_id = format!("Chart:{name}:{}", chart.id.id);
                let mut seen = HashSet::new();
                let mut shelf_entries = Vec::with_capacity(entries.len());
                let mut tracks = Vec::with_capacity(entries.len());
                for entry in entries {
                    let track_object_id = object_id_of(&entry.track.id);
                    if !seen.insert(track_object_id.clone()) {
                        continue;
                    }
                    shelf_entries.push(library::PlaylistEntryObservation {
                        object_id: track_object_id.clone(),
                        track_id: track_object_id,
                    });
                    tracks.push(entry.track);
                }
                if shelf_entries.is_empty() {
                    continue;
                }
                chunks.push(ChartChunk {
                    tracks,
                    shelf: ChartShelf {
                        object_id,
                        name: format!("{display} · {}", chart.title),
                        entries: shelf_entries,
                    },
                });
            }
            Err(error) => {
                whole = false;
                tracing::debug!(
                    provider = %name,
                    chart = %chart.title,
                    %error,
                    "a musid provider answered a chart with an error"
                );
            }
        }
    }
    (chunks, whole)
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

#[cfg(test)]
mod charts {
    //! Offline proof of the one thing a musid source can store: the charts.
    //!
    //! These tests never reach a service — a fake `ChartProvider` stands in for
    //! one — so they run in a build gate. What they pin is the wiring between
    //! musid's chart model and the Catalog: a chart becomes a listed source
    //! playlist whose entries keep the service's rank, the tracks behind those
    //! entries materialise as rows with their albums, and a shelf is only
    //! retired when the service that published it actually answered.

    use super::*;

    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use musid_dli::provider::MusicProvider;
    use musid_dli::{Chart, ChartEntry, StreamQuality};

    /// What a fake service does this sync.
    ///
    /// The three states are the three things a real service does: publishes its
    /// charts, fails the chart list (a service that is down), or answers with
    /// no charts at all (a service that retired them).
    const PUBLISHES: usize = 0;
    const FAILS: usize = 1;
    const RETIRED: usize = 2;

    struct FakeCharts {
        id: String,
        name: String,
        mode: Arc<AtomicUsize>,
        /// (chart title, [(track id, track title, album)])
        charts: Vec<(
            &'static str,
            Vec<(&'static str, &'static str, &'static str)>,
        )>,
    }

    impl FakeCharts {
        fn new(
            id: &str,
            name: &str,
            charts: Vec<(
                &'static str,
                Vec<(&'static str, &'static str, &'static str)>,
            )>,
        ) -> Self {
            Self {
                id: id.to_owned(),
                name: name.to_owned(),
                mode: Arc::new(AtomicUsize::new(PUBLISHES)),
                charts,
            }
        }

        fn mode(&self) -> Arc<AtomicUsize> {
            self.mode.clone()
        }
    }

    impl MusicProvider for FakeCharts {
        fn id(&self) -> &str {
            &self.id
        }

        fn name(&self) -> &str {
            &self.name
        }
    }

    #[async_trait::async_trait]
    impl ChartProvider for FakeCharts {
        async fn charts(&self) -> Result<Vec<Chart>, musid_dli::Error> {
            match self.mode.load(Ordering::SeqCst) {
                FAILS => Err(musid_dli::Error::Timeout),
                RETIRED => Ok(Vec::new()),
                _ => Ok(self
                    .charts
                    .iter()
                    .map(|(title, _)| Chart {
                        id: TrackId::new(&self.id, *title),
                        title: (*title).to_owned(),
                        description: None,
                        updated_description: None,
                    })
                    .collect()),
            }
        }

        async fn chart_tracks(&self, id: &str) -> Result<Vec<ChartEntry>, musid_dli::Error> {
            let Some((_, entries)) = self.charts.iter().find(|(title, _)| *title == id) else {
                return Err(musid_dli::Error::NotFound);
            };
            Ok(entries
                .iter()
                .enumerate()
                .map(|(rank, (track_id, title, album))| ChartEntry {
                    rank: rank as u32,
                    track: Track {
                        id: TrackId::new(&self.id, *track_id),
                        title: (*title).to_owned(),
                        artists: vec![format!("{} band", self.name)],
                        album: Some((*album).to_owned()),
                        album_id: None,
                        duration: Some(Duration::from_secs(200)),
                        artwork_url: None,
                        isrc: None,
                        available_qualities: Vec::<StreamQuality>::new(),
                        audio: None,
                        extra: BTreeMap::new(),
                    },
                })
                .collect())
        }
    }

    struct Fixture {
        _directory: tempfile::TempDir,
        catalog: library::Catalog,
        source_id: library::SourceId,
        source: crate::Source,
    }

    async fn fixture(providers: Vec<Arc<dyn ChartProvider>>) -> Fixture {
        let mut registry = ProviderRegistry::new();
        for provider in providers {
            registry
                .try_register_chart(provider)
                .expect("a fake service registers in the chart slot");
        }
        let source_id = library::SourceId::new("musid:test:charts");
        let source = crate::Source::new(
            crate::SourceId::new(source_id.as_str()),
            crate::Implementation::Musid(MusidSource::new(Arc::new(registry))),
        );
        let directory = tempfile::tempdir().expect("tempdir");
        let catalog = library::Catalog::open(directory.path().join("library.sqlite3"))
            .await
            .expect("catalog");
        catalog
            .reconcile_source(&source_id, KIND, "musid")
            .await
            .expect("reconcile");
        Fixture {
            _directory: directory,
            catalog,
            source_id,
            source,
        }
    }

    async fn sync(fixture: &Fixture) {
        fixture
            .source
            .acquire_catalog(
                &fixture.catalog,
                &|_| {},
                Arc::new(AtomicBool::new(false)),
                crate::Refresh::Resync,
            )
            .await
            .expect("charts sync");
    }

    /// The object ids of the shelves the Catalog lists, by name.
    async fn shelves(fixture: &Fixture) -> Vec<String> {
        let source = fixture
            .catalog
            .source_key(&fixture.source_id)
            .expect("source row");
        fixture
            .catalog
            .source_playlist_object_ids(source, &library::ReadCancellation::new())
            .await
            .expect("listed playlists")
    }

    /// One shelf's entries as media URIs, in the order it plays.
    ///
    /// A media URI is the address the reader hands playback, and it carries the
    /// track's object id percent-encoded, so an expected entry is built the
    /// same way rather than compared by eye.
    async fn shelf_entries(fixture: &Fixture, object_id: &str) -> Vec<String> {
        let source = fixture
            .catalog
            .source_key(&fixture.source_id)
            .expect("source row");
        let key = crate::playlist_key(&fixture.catalog, source, object_id)
            .await
            .expect("the shelf has a key");
        fixture
            .catalog
            .playlist_entry_uri_page(key, 0)
            .await
            .expect("entries")
            .into_iter()
            .map(|(_, uri)| uri)
            .collect()
    }

    fn uri_of(fixture: &Fixture, object_id: &str) -> String {
        library::source_entity_uri(&fixture.source_id, "track", object_id)
    }

    /// The artists the Artists view lists for this source, as their names.
    ///
    /// Home's own blocks carry albums and tracks only — `section_rows` fills
    /// `artists` from provider sections, which a chart source does not declare
    /// — so the Artists view is what proves the credits became rows. The rows
    /// are read the way a client reads them, so a row that lists but cannot be
    /// built into a row fails here too.
    async fn artists_listed(fixture: &Fixture) -> Vec<String> {
        let source = fixture
            .catalog
            .source_key(&fixture.source_id)
            .expect("source row");
        let read = library::ListRead::new(
            library::ListKind::Artists {
                album_artist: false,
            },
            Some(source),
            library::LibraryField::Title,
        );
        let mut names: Vec<String> =
            crate::listed(&fixture.catalog, library::Read::List(read))
                .await
                .into_iter()
                .filter_map(|row| match row {
                    library::Row::Artist(row) => Some(row.name),
                    _ => None,
                })
                .collect();
        names.sort();
        names
    }

    /// The albums the Albums view lists for this source, as their titles.
    ///
    /// Home's rows and the Albums view read the same album records through
    /// different reads, so a record that reaches one can still miss the other
    /// — a folder or filter that Home does not apply can drop it.
    async fn albums_listed(fixture: &Fixture) -> Vec<String> {
        let source = fixture
            .catalog
            .source_key(&fixture.source_id)
            .expect("source row");
        let read = library::ListRead::new(
            library::ListKind::Albums,
            Some(source),
            library::LibraryField::Title,
        );
        let mut titles: Vec<String> =
            crate::listed(&fixture.catalog, library::Read::List(read))
                .await
                .into_iter()
                .filter_map(|row| match row {
                    library::Row::Album(row) => Some(row.title),
                    _ => None,
                })
                .collect();
        titles.sort();
        titles
    }

    /// Whether the browsing views that read only the Catalog have rows to show.
    ///
    /// Home's Newly added block is the narrowest of them: its albums come from
    /// the album rows the charts write beside each track, so a chart that
    /// stored tracks alone leaves it empty even though the shelf plays.
    async fn newly_added(fixture: &Fixture) -> library::HomeSectionRows {
        let source = fixture
            .catalog
            .source_key(&fixture.source_id)
            .expect("source row");
        fixture
            .catalog
            .home_page(
                source,
                None,
                0,
                0,
                &[library::HomeBlockKind::NewlyAdded],
                &[],
                &library::ReadCancellation::new(),
            )
            .await
            .expect("home")
            .newly_added
    }

    #[tokio::test]
    async fn a_chart_becomes_a_listed_shelf_with_its_rank() {
        let service = Arc::new(FakeCharts::new(
            "fake",
            "Fake",
            vec![(
                "top",
                vec![("t1", "First", "Album"), ("t2", "Second", "Album")],
            )],
        ));
        let fixture = fixture(vec![service]).await;
        sync(&fixture).await;

        // The object id carries the service as well as the chart: two services
        // can publish a chart of the same name.
        assert_eq!(shelves(&fixture).await, vec!["Chart:fake:top"]);
        // The order is the rank the service gave, not insertion order.
        assert_eq!(
            shelf_entries(&fixture, "Chart:fake:top").await,
            vec![uri_of(&fixture, "fake:t1"), uri_of(&fixture, "fake:t2")]
        );
        assert!(
            fixture
                .catalog
                .cached_source(fixture.source_id.as_str())
                .expect("source row")
                .catalog_complete,
            "a whole chart listing is a completed sync"
        );
        // The tracks behind the entries are rows, not dangling ids: a shelf of
        // ids with no tracks plays nothing.
        let tracks = fixture
            .catalog
            .source_track_ids(&fixture.source_id)
            .await
            .expect("indexed tracks");
        assert_eq!(tracks.len(), 2, "every charted track materialised");

        // Albums and Artists read the same rows. A chart that wrote tracks
        // alone would leave both empty while the shelf above still played,
        // which is the bug this property exists for. The names are checked, not
        // the counts: a row with the wrong album or a blank credit is a row
        // nobody can browse, and it would still be a number.
        let added = newly_added(&fixture).await;
        let albums: Vec<&str> = added
            .albums
            .iter()
            .map(|album| album.album.title.as_str())
            .collect();
        assert_eq!(
            albums,
            vec!["Album"],
            "Home's newest albums lost the chart's album: the charts wrote tracks without their album"
        );
        assert_eq!(
            albums_listed(&fixture).await,
            vec!["Album"],
            "the Albums view does not show the chart's album under the name the chart gave it"
        );
        // Artists is its own view, and it reads the artist rows the same way.
        assert_eq!(
            artists_listed(&fixture).await,
            vec!["Fake band".to_owned()],
            "the Artists view lost the chart's credit: the charts wrote tracks without their artist"
        );
    }

    #[tokio::test]
    async fn a_service_that_fails_does_not_retire_its_shelf() {
        let keeps = Arc::new(FakeCharts::new(
            "keeps",
            "Keeps",
            vec![("top", vec![("k1", "Kept", "Album")])],
        ));
        let flaky = Arc::new(FakeCharts::new(
            "flaky",
            "Flaky",
            vec![("top", vec![("f1", "Fragile", "Album")])],
        ));
        let flaky_mode = flaky.mode();
        let fixture = fixture(vec![keeps, flaky]).await;
        sync(&fixture).await;
        assert_eq!(
            shelves(&fixture).await,
            vec!["Chart:flaky:top", "Chart:keeps:top"]
        );

        // The service is down, not its chart: the shelf it published is still
        // playable and must not be hidden by a completion that believed the
        // silence.
        flaky_mode.store(FAILS, Ordering::SeqCst);
        sync(&fixture).await;
        assert_eq!(
            shelves(&fixture).await,
            vec!["Chart:flaky:top", "Chart:keeps:top"],
            "a failed chart list is not evidence the shelf was retired"
        );
    }

    #[tokio::test]
    async fn a_chart_the_service_stops_listing_is_retired() {
        let keeps = Arc::new(FakeCharts::new(
            "keeps",
            "Keeps",
            vec![("top", vec![("k1", "Kept", "Album")])],
        ));
        let retiring = Arc::new(FakeCharts::new(
            "retiring",
            "Retiring",
            vec![("top", vec![("r1", "Leaving", "Album")])],
        ));
        let retiring_mode = retiring.mode();
        let fixture = fixture(vec![keeps, retiring]).await;
        sync(&fixture).await;
        assert_eq!(
            shelves(&fixture).await,
            vec!["Chart:keeps:top", "Chart:retiring:top"]
        );

        // The service answered — with nothing. That is a retired chart, and the
        // completion over the playlist kind is what hides it.
        retiring_mode.store(RETIRED, Ordering::SeqCst);
        sync(&fixture).await;
        assert_eq!(
            shelves(&fixture).await,
            vec!["Chart:keeps:top"],
            "a chart the service stopped publishing is hidden"
        );
    }
}
