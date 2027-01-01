use super::*;

/// Bounded sidecar store preserving full `musid_dli::Track` records (notably
/// `extra` hashes/resource IDs and `available_qualities`) across search, chart
/// sync, collection expansion, and restarts.
#[derive(Default)]
struct TrackCache {
    order: VecDeque<String>,
    entries: HashMap<String, Track>,
    changed: HashSet<String>,
    base: Option<String>,
}

impl TrackCache {
    fn record(&mut self, tracks: impl DoubleEndedIterator<Item = Track>, capacity: usize) {
        // Keep the latest observation of each track, filling fields a sparse duplicate did not
        // carry from older observations. A playlist entry without `extra` must not hide the hash
        // a search result stored. Refresh positions in one pass rather than scanning the whole
        // eviction queue for every track.
        let mut seen = HashSet::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        let mut newest: Vec<(String, Track)> = Vec::new();
        for track in tracks.rev() {
            let key = object_id_of(&track.id);
            if let Some(&position) = index.get(&key) {
                let (_, current) = &mut newest[position];
                merge_missing_track(current, track);
                continue;
            }
            if newest.len() >= capacity {
                break;
            }
            seen.insert(key.clone());
            index.insert(key.clone(), newest.len());
            newest.push((key, track));
        }
        self.order.retain(|key| !seen.contains(key));
        while self.order.len() > capacity - newest.len() {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
        for (key, mut track) in newest.into_iter().rev() {
            if let Some(existing) = self.entries.remove(&key) {
                merge_missing_track(&mut track, existing);
            }
            self.changed.insert(key.clone());
            self.order.push_back(key.clone());
            self.entries.insert(key, track);
        }
    }
}

/// Fills what `primary` lacks from `fallback` without replacing data `primary` carries. Used
/// when the same track is observed twice in one result or across cache updates: one endpoint
/// may omit `extra`, artwork, duration or qualities that the other has.
fn merge_missing_track(primary: &mut Track, fallback: Track) {
    let Track {
        id: _,
        title,
        artists,
        album,
        album_id,
        duration,
        artwork_url,
        isrc,
        available_qualities,
        audio,
        extra,
    } = fallback;
    if primary.title.is_empty() {
        primary.title = title;
    }
    if primary.artists.is_empty() {
        primary.artists = artists;
    }
    if primary.album.is_none() {
        primary.album = album;
    }
    if primary.album_id.is_none() {
        primary.album_id = album_id;
    }
    if primary.duration.is_none() {
        primary.duration = duration;
    }
    if primary.artwork_url.is_none() {
        primary.artwork_url = artwork_url;
    }
    if primary.isrc.is_none() {
        primary.isrc = isrc;
    }
    for quality in available_qualities {
        if !primary.available_qualities.contains(&quality) {
            primary.available_qualities.push(quality);
        }
    }
    if primary.audio.is_none() {
        primary.audio = audio;
    }
    for (key, value) in extra {
        if primary
            .extra
            .get(&key)
            .is_none_or(|existing| existing.is_empty())
        {
            primary.extra.insert(key, value);
        }
    }
}

#[cfg(test)]
#[test]
fn track_cache_refreshes_recent_observations() {
    let mut cache = TrackCache::default();
    let a = track_of("example:a").expect("track a");
    let b = track_of("example:b").expect("track b");
    let c = track_of("example:c").expect("track c");
    cache.record([a.clone(), b].into_iter(), 2);
    cache.record([a, c].into_iter(), 2);
    assert_eq!(
        cache.order,
        VecDeque::from(["example:a".to_owned(), "example:c".to_owned()])
    );
    assert_eq!(cache.entries.len(), 2);
    assert!(!cache.entries.contains_key("example:b"));
}

#[cfg(test)]
#[test]
fn a_track_seen_again_as_it_is_evicts_after_the_rest() {
    let store = Arc::new(TrackStore::in_memory());
    let a = track_of("example:a").expect("track a");
    let b = track_of("example:b").expect("track b");
    let others = (0..MAX_CACHED_TRACKS - 2)
        .map(|index| track_of(&format!("example:o{index}")).expect("track"))
        .collect::<Vec<_>>();
    store.record_many(&[a.clone(), b.clone()]);
    store.record_many(&others);
    store.record_many(std::slice::from_ref(&a));
    store.record_many(&[track_of("example:last").expect("track")]);
    let kept = store.cache.lock().entries.clone();
    assert_eq!(
        kept.get("example:a"),
        Some(&a),
        "seen again lately, as it is"
    );
    assert!(!kept.contains_key("example:b"), "not seen since");
}

#[cfg(test)]
#[test]
fn track_cache_keeps_fields_from_a_sparse_duplicate() {
    let mut rich = track_of("example:rich").expect("track");
    rich.title = "Song".to_owned();
    rich.artists = vec!["Artist".to_owned()];
    rich.album = Some("Album".to_owned());
    rich.duration = Some(Duration::from_secs(180));
    rich.available_qualities = vec![StreamQuality::Lossless];
    rich.extra.insert("hash".into(), "abc123".into());
    let mut sparse = track_of("example:rich").expect("track");
    sparse.title = "Song".to_owned();

    let mut cache = TrackCache::default();
    cache.record([rich.clone()].into_iter(), 2);
    cache.record([sparse.clone()].into_iter(), 2);
    let cached = &cache.entries["example:rich"];
    assert_eq!(cached.extra.get("hash").map(String::as_str), Some("abc123"));
    assert_eq!(cached.artists, vec!["Artist".to_owned()]);
    assert_eq!(cached.duration, Some(Duration::from_secs(180)));
    assert_eq!(cached.available_qualities, vec![StreamQuality::Lossless]);

    let mut batch = TrackCache::default();
    batch.record([rich, sparse].into_iter(), 2);
    let cached = &batch.entries["example:rich"];
    assert_eq!(cached.extra.get("hash").map(String::as_str), Some("abc123"));
    assert_eq!(cached.album.as_deref(), Some("Album"));
}

pub(crate) struct TrackStore {
    cache: Mutex<TrackCache>,
    path: Option<PathBuf>,
    generation: AtomicU64,
    flushed: AtomicU64,
    flushing: AtomicBool,
}

impl TrackStore {
    #[cfg(test)]
    pub(crate) fn in_memory() -> Self {
        Self {
            cache: Mutex::new(TrackCache::default()),
            path: None,
            generation: AtomicU64::new(0),
            flushed: AtomicU64::new(0),
            flushing: AtomicBool::new(false),
        }
    }

    pub(super) fn open(path: Option<PathBuf>) -> Self {
        let mut cache = TrackCache::default();
        if let Some(ref file) = path
            && let Ok(bytes) = std::fs::read(file)
            && let Ok(stored) = serde_json::from_slice::<Vec<Track>>(&bytes)
        {
            cache.record(stored.into_iter(), MAX_CACHED_TRACKS);
            cache.changed.clear();
            let base = blake3::hash(&bytes).to_hex().to_string();
            // A crash after replacing a full snapshot can leave the preceding delta.
            if let Ok(data) = std::fs::read(file.with_extension("delta.json"))
                && let Ok((id, updates)) = serde_json::from_slice::<(String, Vec<Track>)>(&data)
                && id == base
            {
                cache.record(updates.into_iter(), MAX_CACHED_TRACKS);
            }
            cache.base = Some(base);
        }
        Self {
            cache: Mutex::new(cache),
            path,
            generation: AtomicU64::new(0),
            flushed: AtomicU64::new(0),
            flushing: AtomicBool::new(false),
        }
    }

    /// Records `tracks` immediately in memory and schedules a single coalesced
    /// background `spawn_blocking` disk flush so Tokio worker threads never
    /// block on JSON serialization or atomic tempfile persistence.
    pub(super) fn record_many(self: &Arc<Self>, tracks: &[Track]) {
        if tracks.is_empty() {
            return;
        }
        {
            let mut guard = self.cache.lock();
            if tracks
                .iter()
                .all(|t| guard.entries.get(&object_id_of(&t.id)) == Some(t))
            {
                // Seen again as they are: nothing to write, but recently used, so they evict
                // after what was not looked at since.
                let mut again = HashSet::new();
                let recent = tracks
                    .iter()
                    .filter(|t| again.insert(object_id_of(&t.id)))
                    .map(|t| object_id_of(&t.id))
                    .collect::<Vec<_>>();
                guard.order.retain(|key| !again.contains(key));
                guard.order.extend(recent);
                return;
            }
            guard.record(tracks.iter().cloned(), MAX_CACHED_TRACKS);
            if self.path.is_none() {
                guard.changed.clear();
            }
        }
        if self.path.is_none() {
            return;
        }
        self.generation.fetch_add(1, Ordering::Release);
        if self.flushing.swap(true, Ordering::AcqRel) {
            return;
        }
        let store = Arc::clone(self);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            drop(handle.spawn_blocking(move || store.flush_loop()));
        } else {
            store.flush_loop();
        }
    }

    fn flush_loop(&self) {
        let Some(ref path) = self.path else {
            self.flushing.store(false, Ordering::Release);
            return;
        };
        loop {
            let target = self.generation.load(Ordering::Acquire);
            if self.flushed.load(Ordering::Relaxed) >= target {
                self.flushing.store(false, Ordering::Release);
                if self.generation.load(Ordering::Acquire) > target
                    && !self.flushing.swap(true, Ordering::AcqRel)
                {
                    continue;
                }
                break;
            }
            // Rewrite just the entries observed since the last compaction. Filtering the
            // order also preserves eviction order when a sparse observation is replayed.
            let (base, snapshot) = {
                let mut guard = self.cache.lock();
                let base = guard.base.clone().filter(|_| guard.changed.len() < 1024);
                let snapshot = guard
                    .order
                    .iter()
                    .filter(|k| base.is_none() || guard.changed.contains(*k))
                    .filter_map(|k| guard.entries.get(k).cloned())
                    .collect::<Vec<_>>();
                if base.is_none() {
                    guard.changed.clear();
                }
                (base, snapshot)
            };
            let result = match base {
                Some(id) => persist_tracks(&path.with_extension("delta.json"), &(id, &snapshot))
                    .map(|_| None),
                None => persist_tracks(path, &snapshot).map(Some),
            };
            match result {
                Ok(Some(id)) => self.cache.lock().base = Some(id),
                Ok(None) => {}
                Err(error) => {
                    self.cache.lock().base = None;
                    tracing::warn!(%error, "could not write the musid track store");
                    self.flushing.store(false, Ordering::Release);
                    break;
                }
            }
            self.flushed.store(target, Ordering::Release);
        }
    }

    pub(crate) fn lookup(
        &self,
        object_id: &str,
        playable: Option<&library::Playable>,
    ) -> SourceResult<Track> {
        if let Some(found) = self.cache.lock().entries.get(object_id).cloned() {
            return Ok(found);
        }
        let mut track = track_of(object_id)?;
        if let Some(playable) = playable {
            if !playable.names.title.is_empty() {
                track.title.clone_from(&playable.names.title);
            }
            if !playable.names.album_artist.is_empty() {
                track.artists = playable
                    .names
                    .album_artist
                    .split(" / ")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
            }
            if !playable.names.album.is_empty() {
                track.album = Some(playable.names.album.clone());
            }
            if playable.duration_millis > 0 {
                track.duration = Some(Duration::from_millis(playable.duration_millis));
            }
        }
        Ok(track)
    }
}

/// Writes the store next to itself and moves it into place, so a reader never sees half of it.
pub(crate) fn persist_tracks(
    path: &Path,
    tracks: &impl serde::Serialize,
) -> std::io::Result<String> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| std::io::Error::other("the track store has no folder"))?;
    std::fs::create_dir_all(parent)?;
    let bytes =
        serde_json::to_vec(tracks).map_err(|error| std::io::Error::other(error.to_string()))?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(&bytes)?;
    temp.persist(path).map_err(|persist| persist.error)?;
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

#[test]
fn small_edits_use_a_delta_and_ignore_a_stale_generation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tracks.json");
    let store = Arc::new(TrackStore::open(Some(path.clone())));
    let mut songs = (0..1000)
        .map(|i| track_of(&format!("qqmusic:{i}")).unwrap())
        .collect::<Vec<_>>();
    store.record_many(&songs);
    let first = std::fs::read(&path).unwrap();
    songs[0].title = "updated".into();
    store.record_many(&songs[..1]);
    assert_eq!(std::fs::read(&path).unwrap(), first);
    let delta = std::fs::metadata(path.with_extension("delta.json"))
        .unwrap()
        .len();
    assert!(delta < 1024);
    let reopened = TrackStore::open(Some(path.clone()));
    assert_eq!(reopened.lookup("qqmusic:0", None).unwrap().title, "updated");
    store.record_many(&songs[..1]);
    assert_eq!(store.generation.load(Ordering::Relaxed), 2);
    songs[0].title = "new base".into();
    persist_tracks(&path, &songs).unwrap();
    assert_eq!(
        TrackStore::open(Some(path))
            .lookup("qqmusic:0", None)
            .unwrap()
            .title,
        "new base"
    );
}
