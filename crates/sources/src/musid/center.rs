use super::*;
use std::sync::LazyLock;

static HEALTH: LazyLock<Mutex<BTreeMap<String, serde_json::Value>>> = LazyLock::new(Mutex::default);
pub(super) fn health(id: &str, status: &str, elapsed: Duration) {
    HEALTH.lock().insert(
        id.to_owned(),
        serde_json::json!({"status":status,"ms":elapsed.as_millis()}),
    );
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Choices {
    policy: String,
    versions: BTreeMap<String, String>,
    lyrics: BTreeMap<String, String>,
}

static CHOICES: LazyLock<RwLock<Choices>> = LazyLock::new(|| {
    let saved = choice_file()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    RwLock::new(saved)
});

fn choice_file() -> Option<PathBuf> {
    Some(app_identity::folders()?.data.join("musid/choices.json"))
}

pub fn musid_policy() -> String {
    CHOICES.read().policy.clone()
}
pub fn musid_pin(uri: &str, lyrics: bool) -> Option<String> {
    let prefs = CHOICES.read();
    (if lyrics {
        &prefs.lyrics
    } else {
        &prefs.versions
    })
    .get(uri)
    .cloned()
}

pub fn musid_save_choice(uri: &str, kind: &str, choice: &str) -> SourceResult<()> {
    let path = choice_file().ok_or(SourceError::InvalidConfig("Storage unavailable".into()))?;
    let mut prefs = CHOICES.write();
    let mut next = prefs.clone();
    match kind {
        "policy"
            if matches!(choice, "" | "local" | "cached" | "lossless" | "album")
                || provider_info_by_id(choice).is_some() =>
        {
            next.policy = choice.to_owned()
        }
        "lyrics" | "version" if !uri.is_empty() => {
            let map = if kind == "lyrics" {
                &mut next.lyrics
            } else {
                &mut next.versions
            };
            if choice.is_empty() {
                map.remove(uri);
            } else {
                map.insert(uri.to_owned(), choice.to_owned());
            }
        }
        _ => return Err(SourceError::InvalidRequest("Invalid choice")),
    }
    persist_tracks(&path, &next).map_err(|err| SourceError::Other(err.to_string()))?;
    *prefs = next;
    drop(prefs);
    shared_runtime().invalidate_all_caches();
    Ok(())
}

pub fn musid_health() -> String {
    serde_json::to_string(&*HEALTH.lock()).unwrap_or_default()
}

/// How a playback request was answered, for the person to see which service served it.
#[derive(Clone, Default, serde::Serialize)]
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
pub struct MusidResolution {
    /// The service's id.
    pub provider: String,
    /// The service's name as its listing shows it.
    pub service: String,
    /// The tier asked for and the tier served, as words.
    pub requested: String,
    pub quality: String,
    /// The encoding served, as words.
    pub format: String,
    /// Why this service served it: `LX`, `original`, `preference` or `fallback`.
    pub reason: String,
    pub preview: bool,
    pub duration_known: bool,
}

/// A service's last answer, for "Music services".
#[derive(Clone, Default, serde::Serialize)]
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
pub struct MusidHealth {
    /// `ok`, `error`, `timeout`, `unreachable`, `preview` or `resolve_error`.
    pub state: String,
    pub ms: i64,
}

/// A quality tier as words. They are the services' own names for them and are not translated.
pub fn tier(quality: StreamQuality) -> String {
    match quality {
        StreamQuality::Low => "Low",
        StreamQuality::Standard => "Standard",
        StreamQuality::High => "High",
        StreamQuality::Lossless => "Lossless",
        StreamQuality::HiRes => "Hi-Res",
        StreamQuality::Unknown => "Unknown",
    }
    .to_owned()
}

/// An encoding as words.
pub fn codec(format: AudioFormat) -> String {
    match format {
        AudioFormat::Mp3 => "MP3",
        AudioFormat::Flac => "FLAC",
        AudioFormat::Aac => "AAC",
        AudioFormat::M4a => "M4A",
        AudioFormat::Opus => "Opus",
        AudioFormat::Ogg => "Ogg",
        AudioFormat::Wav => "WAV",
        AudioFormat::Unknown => "Unknown",
    }
    .to_owned()
}

static PLAYED: LazyLock<Mutex<VecDeque<(String, MusidResolution)>>> = LazyLock::new(Mutex::default);

pub fn musid_resolution(uri: &str) -> Option<MusidResolution> {
    PLAYED
        .lock()
        .iter()
        .rev()
        .find(|(key, _)| key == uri)
        .map(|(_, info)| info.clone())
}

pub fn musid_note_resolution(uri: String, info: MusidResolution) {
    let mut held = PLAYED.lock();
    held.retain(|(key, _)| key != &uri);
    held.push_back((uri, info));
    if held.len() > 128 {
        held.pop_front();
    }
}

/// A service's last answer and how long it took.
pub fn musid_provider_health(id: &str) -> MusidHealth {
    let health: serde_json::Value = serde_json::from_str(&musid_health()).unwrap_or_default();
    let entry = &health[id];
    MusidHealth {
        state: entry["status"].as_str().unwrap_or("unknown").to_owned(),
        ms: entry["ms"].as_i64().unwrap_or_default(),
    }
}

pub(super) fn resolved(
    playable: Option<&library::Playable>,
    original: &Track,
    candidate: &Track,
    requested: StreamQuality,
    reason: &str,
    stream: StreamInfo,
) -> audio_processing::ResolvedStream {
    if let Some(item) = playable {
        // A clip is told by the song's own length; a copy that did not carry it goes by the
        // original's.
        let full = if candidate.duration.is_some() {
            candidate
        } else {
            original
        };
        musid_note_resolution(
            item.media_uri.clone(),
            MusidResolution {
                provider: candidate.id.provider.clone(),
                service: provider_info_by_id(&candidate.id.provider)
                    .map_or_else(|| candidate.id.provider.clone(), |info| info.name),
                requested: tier(requested),
                quality: tier(stream.quality),
                format: codec(stream.format),
                preview: is_truncated_preview(full, &stream),
                duration_known: stream.duration.is_some(),
                reason: reason.to_owned(),
            },
        );
    }
    resolved_stream_of(stream)
}
