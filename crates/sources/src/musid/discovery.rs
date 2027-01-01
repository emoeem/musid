use super::*;

/// Lists all leaderboards / charts published by `provider_id`.
pub async fn musid_list_charts(provider_id: &str) -> SourceResult<Vec<MusidChartSummary>> {
    crate::offline::check()?;
    let runtime = shared_runtime();
    let provider = runtime
        .auth_registry
        .chart_provider(provider_id)
        .cloned()
        .ok_or(SourceError::InvalidRequest(
            "Provider does not publish charts",
        ))?;
    let charts = tokio::time::timeout(SEARCH_TIMEOUT, provider.charts())
        .await
        .map_err(|_| SourceError::Network("Chart listing timed out".into()))?
        .map_err(|error| SourceError::Network(error.to_string()))?;
    Ok(charts
        .into_iter()
        .map(|chart| MusidChartSummary {
            provider_id: provider_id.to_owned(),
            chart_id: chart.id.id,
            title: chart.title,
            description: chart.description,
            updated_description: chart.updated_description,
        })
        .collect())
}

/// Lists playlist categories published by `provider_id`.
pub async fn musid_playlist_categories(
    provider_id: &str,
) -> SourceResult<Vec<MusidPlaylistCategoryInfo>> {
    crate::offline::check()?;
    let runtime = shared_runtime();
    let Some(provider) = runtime
        .auth_registry
        .playlist_provider(provider_id)
        .cloned()
    else {
        return Ok(Vec::new());
    };
    let categories = match tokio::time::timeout(SEARCH_TIMEOUT, provider.categories()).await {
        Ok(Ok(list)) => list,
        Ok(Err(_)) | Err(_) => return Ok(Vec::new()),
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for cat in categories {
        let name = cat.name.trim();
        if name.is_empty() || !seen.insert(name.to_owned()) {
            continue;
        }
        out.push(MusidPlaylistCategoryInfo {
            id: if cat.id.trim().is_empty() {
                name.to_owned()
            } else {
                cat.id
            },
            name: name.to_owned(),
            group: cat.group,
            hot: cat.hot,
        });
    }
    Ok(out)
}

/// Browses hot/category playlists or searches playlists by keyword on `provider_id`.
pub async fn musid_browse_playlists(
    provider_id: &str,
    category: &str,
    keyword: &str,
    page: u32,
    page_size: u32,
) -> SourceResult<Vec<MusidPlaylistSummary>> {
    crate::offline::check()?;
    let runtime = shared_runtime();
    let provider = runtime
        .auth_registry
        .playlist_provider(provider_id)
        .cloned()
        .ok_or(SourceError::InvalidRequest(
            "Provider does not publish playlists",
        ))?;
    let page = page.max(1);
    let page_size = page_size.clamp(1, 60);
    let kw = keyword.trim();
    let cat = category.trim();

    let playlists = if !kw.is_empty() {
        match tokio::time::timeout(SEARCH_TIMEOUT, provider.search_playlists(kw, page)).await {
            Ok(Ok(found)) => found,
            Ok(Err(
                musid_dli::Error::Unsupported(_) | musid_dli::Error::UnsupportedOperation { .. },
            )) => {
                let fallback =
                    tokio::time::timeout(SEARCH_TIMEOUT, provider.playlists("", page, page_size))
                        .await
                        .map_err(|_| SourceError::Network("Playlist request timed out".into()))?
                        .map_err(|e| SourceError::Network(e.to_string()))?;
                let needle = kw.to_lowercase();
                fallback
                    .into_iter()
                    .filter(|p| p.title.to_lowercase().contains(&needle))
                    .collect()
            }
            Ok(Err(err)) => return Err(SourceError::Network(err.to_string())),
            Err(_) => return Err(SourceError::Network("Playlist search timed out".into())),
        }
    } else {
        tokio::time::timeout(SEARCH_TIMEOUT, provider.playlists(cat, page, page_size))
            .await
            .map_err(|_| SourceError::Network("Playlist listing timed out".into()))?
            .map_err(|err| SourceError::Network(err.to_string()))?
    };

    Ok(playlists
        .into_iter()
        .map(|pl| {
            let binding = artwork_binding(pl.artwork_url.as_deref());
            MusidPlaylistSummary {
                provider_id: provider_id.to_owned(),
                playlist_id: pl.id.id,
                title: pl.title,
                description: pl.description.filter(|d| !d.trim().is_empty()),
                artwork_url: pl.artwork_url,
                artwork_binding: binding,
                track_count: pl.track_count,
                play_count: pl.play_count,
                creator: pl.creator.filter(|c| !c.trim().is_empty()),
            }
        })
        .collect())
}

/// One service's charts, each kept apart as its own shelf.
pub(super) async fn chart_shelves_of(provider: Arc<dyn ChartProvider>) -> (Vec<ChartChunk>, bool) {
    let name = provider.id().to_owned();
    let display = provider.name().to_owned();
    let charts = match tokio::time::timeout(SEARCH_TIMEOUT, provider.charts()).await {
        Ok(Ok(charts)) => charts,
        Ok(Err(error)) => {
            tracing::debug!(
                provider = %name,
                %error,
                "a musid provider answered a chart list with an error"
            );
            return (Vec::new(), false);
        }
        Err(_) => {
            tracing::debug!(
                provider = %name,
                "a musid provider did not answer a chart list in time"
            );
            return (Vec::new(), false);
        }
    };
    let mut chunks = Vec::new();
    let mut whole = true;
    for chart in charts.into_iter().take(CHARTS_PER_PROVIDER) {
        match tokio::time::timeout(SEARCH_TIMEOUT, provider.chart_tracks(&chart.id.id)).await {
            Ok(Ok(entries)) => {
                let entries = entries
                    .into_iter()
                    .take(TRACKS_PER_CHART)
                    .collect::<Vec<_>>();
                if entries.is_empty() {
                    continue;
                }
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
                let artwork = first_artwork_of(&tracks);
                chunks.push(ChartChunk {
                    tracks,
                    shelf: ChartShelf {
                        object_id,
                        name: format!("{display} · {}", chart.title),
                        entries: shelf_entries,
                        artwork,
                    },
                });
            }
            Ok(Err(error)) => {
                whole = false;
                tracing::debug!(
                    provider = %name,
                    chart = %chart.title,
                    %error,
                    "a musid provider answered a chart with an error"
                );
            }
            Err(_) => {
                whole = false;
                tracing::debug!(
                    provider = %name,
                    chart = %chart.title,
                    "a musid provider did not answer a chart in time"
                );
            }
        }
    }
    (chunks, whole)
}

/// Public hot/recommended playlists (`PlaylistProvider::playlists("", 1, N)`),
/// synced as `HotPlaylist:{provider}:{id}` shelves with cover artwork alongside charts.
/// Reports `whole = false` while the service fails, so the shelves it listed before stay
/// listed until it answers again.
pub(super) async fn hot_playlist_shelves_of(
    playlists: Arc<dyn PlaylistProvider>,
    collections: Arc<dyn CollectionProvider>,
) -> (Vec<ChartChunk>, bool) {
    let provider_id = playlists.id().to_owned();
    let short = provider_short_name(&provider_id).to_owned();
    let list = match tokio::time::timeout(
        SEARCH_TIMEOUT,
        playlists.playlists("", 1, HOT_PLAYLISTS_PER_PROVIDER as u32),
    )
    .await
    {
        Ok(Ok(list)) => list,
        Ok(Err(error)) if !error.is_retryable() => return (Vec::new(), true),
        Ok(Err(error)) => {
            tracing::debug!(
                provider = %provider_id,
                %error,
                "a musid provider answered a hot playlist list with an error"
            );
            return (Vec::new(), false);
        }
        Err(_) => {
            tracing::debug!(
                provider = %provider_id,
                "a musid provider did not answer a hot playlist list in time"
            );
            return (Vec::new(), false);
        }
    };
    let mut chunks = Vec::new();
    let mut whole = true;
    for playlist in list.into_iter().take(HOT_PLAYLISTS_PER_PROVIDER) {
        let fetched = if !playlist.tracks.is_empty() {
            Ok(playlist.tracks)
        } else {
            match tokio::time::timeout(SEARCH_TIMEOUT, collections.playlist_tracks(&playlist.id.id))
                .await
            {
                Ok(res) => res,
                Err(_) => {
                    whole = false;
                    continue;
                }
            }
        };
        let raw_tracks = match fetched {
            Ok(tracks) => tracks,
            // A playlist the service no longer holds is left out; one it failed to read keeps
            // the shelves the service listed before.
            Err(error) => {
                whole &= !error.is_retryable();
                continue;
            }
        };
        let mut seen = HashSet::new();
        let mut entries = Vec::new();
        let mut tracks = Vec::new();
        for track in raw_tracks.into_iter().take(TRACKS_PER_HOT_PLAYLIST) {
            let track_object_id = object_id_of(&track.id);
            if seen.insert(track_object_id.clone()) {
                entries.push(library::PlaylistEntryObservation {
                    object_id: track_object_id.clone(),
                    track_id: track_object_id,
                });
                tracks.push(track);
            }
        }
        if entries.is_empty() {
            continue;
        }
        let artwork =
            artwork_binding(playlist.artwork_url.as_deref()).or_else(|| first_artwork_of(&tracks));
        chunks.push(ChartChunk {
            tracks,
            shelf: ChartShelf {
                object_id: format!("HotPlaylist:{provider_id}:{}", playlist.id.id),
                name: format!("{short} · {}", playlist.title),
                entries,
                artwork,
            },
        });
    }
    (chunks, whole)
}

/// A saved playlist as its service holds it now.
pub(super) struct RefetchedPlaylist {
    pub(super) tracks: Vec<Track>,
    pub(super) title: String,
    pub(super) artwork_url: Option<String>,
}

/// The playlist `playlist_id` as `provider` holds it now; None when the service no longer
/// has it. A failed or slow answer is an error, so that its shelf stays as it was.
pub(super) async fn saved_playlist_tracks(
    provider: Arc<dyn CollectionProvider>,
    playlist_id: &str,
) -> SourceResult<Option<RefetchedPlaylist>> {
    let playlist = match tokio::time::timeout(SEARCH_TIMEOUT, provider.playlist(playlist_id)).await
    {
        Ok(Ok(playlist)) => playlist,
        Ok(Err(error)) if is_gone(&error) => return Ok(None),
        Ok(Err(error)) => return Err(SourceError::Network(error.to_string())),
        Err(_) => {
            return Err(SourceError::Network(
                "Playlist detail request timed out".into(),
            ));
        }
    };
    let mut tracks = playlist.tracks;
    if tracks.is_empty() {
        tracks = match tokio::time::timeout(SEARCH_TIMEOUT, provider.playlist_tracks(playlist_id))
            .await
        {
            Ok(Ok(list)) => list,
            Ok(Err(error)) if is_gone(&error) => return Ok(None),
            Ok(Err(error)) => return Err(SourceError::Network(error.to_string())),
            Err(_) => {
                return Err(SourceError::Network(
                    "Playlist tracks request timed out".into(),
                ));
            }
        };
    }
    Ok(Some(RefetchedPlaylist {
        tracks,
        title: playlist.title,
        artwork_url: playlist.artwork_url,
    }))
}

/// The chart `chart_id` as `provider` lists it now, with its tracks; None when the chart is
/// no longer among the service's charts.
pub(super) async fn saved_chart_tracks(
    provider: Arc<dyn ChartProvider>,
    chart_id: &str,
) -> SourceResult<Option<RefetchedPlaylist>> {
    let listed = match tokio::time::timeout(SEARCH_TIMEOUT, provider.charts()).await {
        Ok(Ok(listed)) => listed,
        Ok(Err(error)) if is_gone(&error) => return Ok(None),
        Ok(Err(error)) => return Err(SourceError::Network(error.to_string())),
        Err(_) => {
            return Err(SourceError::Network("Charts request timed out".into()));
        }
    };
    let Some(chart) = listed.into_iter().find(|chart| chart.id.id == chart_id) else {
        return Ok(None);
    };
    let entries = match tokio::time::timeout(SEARCH_TIMEOUT, provider.chart_tracks(chart_id)).await
    {
        Ok(Ok(entries)) => entries,
        Ok(Err(error)) if is_gone(&error) => return Ok(None),
        Ok(Err(error)) => return Err(SourceError::Network(error.to_string())),
        Err(_) => {
            return Err(SourceError::Network(
                "Chart tracks request timed out".into(),
            ));
        }
    };
    Ok(Some(RefetchedPlaylist {
        tracks: entries.into_iter().map(|entry| entry.track).collect(),
        title: chart.title,
        artwork_url: None,
    }))
}
