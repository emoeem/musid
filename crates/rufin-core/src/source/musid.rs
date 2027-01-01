//! The three clients share one set of version, discovery and radio choices.
use super::SourceOwner;
use library::{Catalog, ReadCancellation, SearchRequest, SearchSection, TrackKey, TrackView};
use sources::{SourceError, SourceResult};
use std::collections::HashSet;

#[derive(Clone, serde::Serialize)]
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
pub struct MusidPick {
    pub uri: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub source: String,
    pub format: String,
    pub seconds: i64,
    pub reason: String,
    pub lyrics: bool,
    pub pinned: bool,
    pub lyrics_pinned: bool,
}

fn same_recording(a: &TrackView, b: &TrackView) -> bool {
    let (a, b) = (&a.metadata, &b.metadata);
    let normalize = |s: &str| s.split_whitespace().collect::<String>().to_lowercase();
    !a.title.trim().is_empty()
        && !matches!((&a.musicbrainz_recording_id, &b.musicbrainz_recording_id), (Some(left),Some(right)) if !left.is_empty() && !right.is_empty() && left != right)
        && !a.artist.is_empty()
        && normalize(&a.title) == normalize(&b.title)
        && normalize(&a.artist) == normalize(&b.artist)
        && (a.duration_millis <= 0
            || b.duration_millis <= 0
            || a.duration_millis.abs_diff(b.duration_millis) <= 8000)
}

async fn matching(
    catalog: &Catalog,
    seed: &TrackView,
    search: &str,
) -> SourceResult<Vec<TrackView>> {
    let cancel = ReadCancellation::new();
    let section = SearchSection::Tracks;
    let found = catalog
        .search(None, &SearchRequest::new(search), &[section], &cancel)
        .await?;
    let keys = found.keys[section.index()]
        .iter()
        .take(128)
        .map(|k| TrackKey::from_raw(*k))
        .collect::<Vec<_>>();
    let mut rows = catalog.tracks(&keys, &cancel).await?;
    rows.retain(|row| {
        row.media_uri != seed.media_uri && !row.metadata.video && row.access.cue_path.is_none()
    });
    Ok(rows)
}

impl SourceOwner {
    fn enabled_copy(&self, row: &TrackView) -> bool {
        let Some(id) = row.source_id.as_ref() else {
            return true;
        };
        let Some(config) = self.configuration(&library::SourceId::new(id.clone())) else {
            return true;
        };
        if config.kind != "musid" {
            return true;
        }
        let Some((provider, _)) = row.object_id.as_deref().and_then(|id| id.split_once(':')) else {
            return false;
        };
        sources::musid_settings(&config)
            .is_ok_and(|settings| !settings.disabled_providers.iter().any(|id| id == provider))
    }

    pub(crate) async fn preferred_copy(
        &self,
        original: &library::Playable,
    ) -> Option<library::Playable> {
        if original.video || original.window.is_some() {
            return None;
        }
        let pin = sources::musid_pin(&original.media_uri, false);
        let policy = sources::musid_policy();
        if pin.is_none()
            && (!matches!(policy.as_str(), "local" | "cached")
                || original.source_kind.as_deref() != Some("musid"))
        {
            return None;
        }
        let catalog = &self.shared.catalog;
        let cancel = ReadCancellation::new();
        let seed = catalog.track(&original.media_uri, &cancel).await.ok()??;
        let row = if let Some(uri) = pin {
            catalog.track(&uri, &cancel).await.ok()??
        } else {
            let matches = matching(catalog, &seed, &seed.metadata.title).await.ok()?;
            matches.into_iter().find(|other| {
                same_recording(&seed, other)
                    && self.enabled_copy(other)
                    && (if policy == "cached" {
                        other.access.is_downloaded
                    } else {
                        other.media_uri.starts_with("file:")
                            || other.media_uri.starts_with("content:")
                    })
            })?
        };
        if !same_recording(&seed, &row) || !self.enabled_copy(&row) {
            return None;
        }
        let copy = catalog.playable(row.track_key).await.ok()??;
        (!copy.video && copy.window.is_none()).then_some(copy)
    }

    async fn picks_for(&self, operation: &str, uri: &str) -> SourceResult<Vec<MusidPick>> {
        let catalog = &self.shared.catalog;
        let cancel = ReadCancellation::new();
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let day = now.div_euclid(86400);
        let mut rows = Vec::new();
        let mut artist = String::new();
        match operation {
            "retry" => {
                let Some(source_id) = self.musid_source_id() else {
                    return Ok(Vec::new());
                };
                let source = self
                    .open_client(source_id)
                    .await
                    .map_err(SourceError::Other)?;
                let query = source.musid_last_query();
                let found = source.musid_retry(catalog).await?;
                // The search these answers belong to shows them where it is still open.
                let mut shown = false;
                if let Some(query) = query
                    && let Some((_, pages)) = self
                        .shared
                        .service_found
                        .lock()
                        .iter_mut()
                        .find(|(asked, _)| *asked == query)
                {
                    pages.push([found.clone(), Vec::new(), Vec::new()]);
                    shown = true;
                }
                if shown {
                    self.notice(super::feed::Notice::Found);
                }
                let keys = found
                    .iter()
                    .copied()
                    .map(TrackKey::from_raw)
                    .collect::<Vec<_>>();
                rows = catalog.tracks(&keys, &cancel).await?;
            }
            "versions" | "match" | "radio" => {
                let seed = catalog
                    .track(uri, &cancel)
                    .await?
                    .ok_or(SourceError::NotFound)?;
                artist.clone_from(&seed.metadata.artist);
                if operation == "radio" {
                    if !sources::offline::is_offline()
                        && let (Some(id), Some(object)) = (&seed.source_id, &seed.object_id)
                        && let Some(source) =
                            self.cached_client(&library::SourceId::new(id.clone()))
                        && source.progressive_search("radio")
                    {
                        let _ = source.musid_radio(catalog, object, 24).await;
                    }
                    if let Some(source) = seed.source_key {
                        let ids = catalog
                            .radio_candidates(
                                source,
                                library::RadioSeed::Track(uri.into()),
                                &[],
                                library::RadioTaste {
                                    skip_low_rated: true,
                                    here: sources::offline::is_offline(),
                                    ..Default::default()
                                },
                                &[seed.track_key],
                                32,
                                now,
                                day,
                                &cancel,
                            )
                            .await?;
                        rows = catalog.tracks(&ids, &cancel).await?;
                    }
                    if !artist.is_empty() {
                        let mut related = matching(catalog, &seed, &artist).await?;
                        related.retain(|row| row.metadata.artist.eq_ignore_ascii_case(&artist));
                        rows.splice(..0, related);
                    }
                    rows.retain(|row| !same_recording(&seed, row));
                } else {
                    if operation == "match"
                        && let Some(id) = &seed.source_id
                    {
                        let source_id = library::SourceId::new(id.clone());
                        if self
                            .configuration(&source_id)
                            .is_some_and(|c| c.kind == "musid")
                        {
                            let source = self
                                .open_client(source_id)
                                .await
                                .map_err(SourceError::Other)?;
                            if let Some(playable) = catalog.playable(seed.track_key).await? {
                                source.musid_versions(catalog, &playable).await?;
                            }
                        }
                    }
                    rows = matching(catalog, &seed, &seed.metadata.title).await?;
                    rows.retain(|row| same_recording(&seed, row));
                    rows.insert(0, seed);
                }
            }
            "daily" | "favorites" => {
                for favorites in [true, false] {
                    let criteria = library::MixCriteria {
                        definition: Default::default(),
                        albums: false,
                        favorites,
                        here: sources::offline::is_offline(),
                    };
                    if let library::MixPick::Tracks(ids) = catalog
                        .mix_pick(None, &criteria, 80, now, day, &cancel)
                        .await?
                    {
                        rows.extend(catalog.tracks(&ids, &cancel).await?);
                    }
                    if operation == "favorites" {
                        break;
                    }
                }
            }
            _ => return Err(SourceError::InvalidRequest("Unknown music selection")),
        }
        let cur = sources::musid_pin(uri, false);
        let lyrics = sources::musid_pin(uri, true);
        let discovery = matches!(operation, "daily" | "radio");
        if discovery {
            rows.sort_by_key(|t| {
                let state = &t.state;
                let recent = state.last_played.is_some_and(|at| now - at < 86400);
                (
                    recent,
                    state.skip_count > state.play_count,
                    !t.metadata.artist.eq_ignore_ascii_case(&artist),
                    !state.favorite,
                    state.play_count > 0,
                )
            });
        }
        let mut seen = HashSet::new();
        let mut songs = HashSet::new();
        let mut result = Vec::new();
        for row in rows {
            if row.metadata.video
                || !seen.insert(row.media_uri.clone())
                || (row.media_uri != uri && !self.enabled_copy(&row))
            {
                continue;
            }
            if discovery
                && (!songs.insert((
                    row.metadata.title.to_lowercase(),
                    row.metadata.artist.to_lowercase(),
                )) || row.state.rating.is_some_and(|r| r <= 40))
            {
                continue;
            }
            let is_musid = row
                .source_id
                .as_ref()
                .and_then(|id| self.configuration(&library::SourceId::new(id.clone())))
                .is_some_and(|c| c.kind == "musid");
            let reason = if row.media_uri == uri {
                "original"
            } else if row.access.is_downloaded {
                "cached"
            } else if row.state.favorite {
                "favorite"
            } else if operation == "radio" && row.metadata.artist.eq_ignore_ascii_case(&artist) {
                "artist"
            } else if discovery && row.state.play_count == 0 {
                "unplayed"
            } else if discovery {
                "mix"
            } else {
                "version"
            };
            result.push(MusidPick {
                pinned: cur.as_ref() == Some(&row.media_uri),
                lyrics_pinned: lyrics.as_ref() == Some(&row.media_uri),
                uri: row.media_uri,
                title: row.metadata.title,
                artist: row.metadata.artist,
                album: row.metadata.album,
                source: row.access.source_name,
                format: row.metadata.source_format.unwrap_or_default(),
                seconds: row.metadata.duration_millis / 1000,
                reason: reason.into(),
                lyrics: is_musid,
            });
            if discovery && result.len() == 24 {
                break;
            }
        }
        Ok(result)
    }
}

#[cfg_attr(feature = "bindings", uniffi::export)]
impl SourceOwner {
    /// The last search's outcome for "Music services": `all` or `partial` first, then the
    /// services that answered nothing, by name. Empty while all answered or one is still asked.
    pub fn musid_search_failures(&self) -> Vec<String> {
        let Some(source) = self
            .musid_source_id()
            .and_then(|id| self.cached_client(&id))
        else {
            return Vec::new();
        };
        let (all, ids) = source.musid_failed_search();
        if ids.is_empty() {
            return Vec::new();
        }
        let known = sources::musid_providers();
        let mut listed = vec![if all { "all" } else { "partial" }.to_owned()];
        listed.extend(ids.into_iter().map(|id| {
            known
                .iter()
                .find(|provider| provider.id == id)
                .map_or(id.clone(), |provider| provider.name.clone())
        }));
        listed
    }

    pub fn musid_provider_health(&self, id: String) -> sources::MusidHealth {
        sources::musid_provider_health(&id)
    }
    pub fn musid_health(&self) -> String {
        sources::musid_health()
    }
    pub fn musid_policy(&self) -> String {
        sources::musid_policy()
    }
    pub fn musid_resolution(&self, uri: String) -> Option<sources::MusidResolution> {
        sources::musid_resolution(&uri)
    }

    pub async fn musid_picks(
        &self,
        operation: String,
        uri: String,
    ) -> SourceResult<Vec<MusidPick>> {
        let owner = self.clone();
        self.shared
            .runtime
            .spawn(async move { owner.picks_for(&operation, &uri).await })
            .await
            .map_err(|e| SourceError::Other(e.to_string()))?
    }

    pub async fn musid_choose(
        &self,
        uri: String,
        kind: String,
        choice: String,
    ) -> SourceResult<()> {
        let owner = self.clone();
        self.shared
            .runtime
            .spawn(async move {
                if kind != "policy" && !choice.is_empty() {
                    let rows = owner.picks_for("versions", &uri).await?;
                    if !rows
                        .iter()
                        .any(|row| row.uri == choice && (kind != "lyrics" || row.lyrics))
                    {
                        return Err(SourceError::InvalidRequest("Choose a matching recording"));
                    }
                }
                let key = uri.clone();
                let lyrics = kind == "lyrics";
                tokio::task::spawn_blocking(move || {
                    sources::musid_save_choice(&key, &kind, &choice)
                })
                .await
                .map_err(|e| SourceError::Other(e.to_string()))??;
                if lyrics {
                    owner
                        .shared
                        .catalog
                        .remove_track_lyrics_by_authority(&uri, "source")
                        .await?;
                }
                Ok(())
            })
            .await
            .map_err(|e| SourceError::Other(e.to_string()))?
    }
}
