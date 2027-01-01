use super::*;

impl MusidSource {
    /// Searches enabled providers for clean studio equivalents of `target`
    /// (`score >= min_score` and no asymmetric live/remix/cover/instrumental
    /// version token) for cross-source stream unblock and lyrics fallback.
    pub(crate) async fn cross_provider_alternatives(
        &self,
        target: &Track,
        min_score: u8,
    ) -> Vec<Track> {
        let title = target.title.trim();
        if title.is_empty() {
            return Vec::new();
        }
        let keyword = match target
            .artists
            .first()
            .map(|a| a.trim())
            .filter(|a| !a.is_empty())
        {
            Some(artist) => format!("{title} {artist}"),
            None => title.to_owned(),
        };
        let query = SearchQuery {
            keyword,
            page: 1,
            page_size: 10,
        };
        let mut jobs = FuturesUnordered::new();
        for provider in self.registry.search_providers() {
            jobs.push(search_one(provider.clone(), query.clone()));
        }
        let mut found = Vec::new();
        while let Some((_, answer)) = jobs.next().await {
            if let Answer::Found(page) = answer {
                found.extend(page.items);
            }
        }
        // Only the matches a stream or lyrics request may play are kept, for the request that
        // plays one of them later; the rest of the page would push tracks a page still shows
        // out of the bounded store.
        let matches: Vec<Track> = rank_alternatives(target, &found, min_score)
            .into_iter()
            .filter(|candidate| {
                !candidate.flags.version_token_mismatch
                    && crate::musid_sync::compatible_recording(target, &candidate.track)
            })
            .map(|candidate| candidate.track)
            .collect();
        self.tracks.record_many(&matches);
        matches
    }

    /// Resolves a musid track into an HTTP stream with all required CDN headers,
    /// using `StreamCache` + `NegativeCache` + `ProviderHealthMonitor` and
    /// transparently falling back across matched cross-provider equivalents
    /// when the primary track is VIP-locked, geo-blocked, or a 30s preview.
    pub(crate) async fn resolve_stream(
        &self,
        track_object_id: &str,
        playable: Option<&library::Playable>,
        quality: crate::AudioQuality,
    ) -> SourceResult<audio_processing::ResolvedStream> {
        let mut preview = None;
        let track = self.tracks.lookup(track_object_id, playable)?;
        match tokio::time::timeout(
            RESOLVE_BUDGET,
            self.resolve_stream_within(&track, playable, quality, &mut preview),
        )
        .await
        {
            Ok(answer) => answer,
            Err(_) => preview
                .map(|(candidate, requested, reason, stream)| {
                    center::resolved(playable, &track, &candidate, requested, reason, stream)
                })
                .ok_or_else(|| SourceError::Network("Stream resolution timed out".into())),
        }
    }

    async fn resolve_stream_within(
        &self,
        track: &Track,
        playable: Option<&library::Playable>,
        quality: crate::AudioQuality,
        preview: &mut Option<(Track, StreamQuality, &'static str, StreamInfo)>,
    ) -> SourceResult<audio_processing::ResolvedStream> {
        let policy =
            if playable.is_some_and(|item| center::musid_pin(&item.media_uri, false).is_some()) {
                String::new()
            } else {
                center::musid_policy()
            };
        let options = ResolveOptions {
            quality: if policy == "lossless" {
                StreamQuality::HiRes
            } else {
                musid_quality(quality)
            },
        };
        let answers = self.answers.current();
        let pipeline = ResolvePipeline {
            health: Some(self.registry.health_monitor()),
            cache: Some(&answers.stream),
            negative: Some(&answers.negative),
        };
        let mut failure = SourceError::NotFound;
        let mut alternatives = None;
        let prefer_other = policy == "lossless"
            || (provider_info_by_id(&policy).is_some() && policy != service_id(&track.id.provider));
        if prefer_other {
            let mut candidates = self
                .cross_provider_alternatives(track, CROSS_PROVIDER_MIN_SCORE)
                .await;
            candidates.insert(0, track.clone());
            candidates.sort_by_key(|t| {
                if policy == "lossless" {
                    let best = t
                        .available_qualities
                        .iter()
                        .filter(|q| **q != StreamQuality::Unknown)
                        .max()
                        .copied()
                        .unwrap_or(StreamQuality::Low);
                    5 - (best as u8)
                } else {
                    u8::from(t.id.provider != policy)
                }
            });
            alternatives = Some(candidates);
        }
        let mut tried = HashSet::new();
        for round in 0..2 {
            let mut candidates = match (round, alternatives.take()) {
                (0, Some(candidates)) => candidates,
                (0, None) => vec![track.clone()],
                (_, _) if prefer_other => break,
                _ => {
                    self.cross_provider_alternatives(track, CROSS_PROVIDER_MIN_SCORE)
                        .await
                }
            };
            if policy == "album" {
                candidates.sort_by_key(|song| {
                    (
                        song.id.provider != track.id.provider,
                        song.album != track.album,
                    )
                });
            }
            for candidate in candidates {
                let primary = candidate.id == track.id;
                // Apple Music serves streams only to its own apps.
                if !primary && candidate.id.provider == "apple" {
                    continue;
                }
                if !tried.insert(candidate.id.clone()) {
                    continue;
                }
                if candidate.id.provider == YOUTUBE_MUSIC && !youtube_reachable().await {
                    failure = SourceError::Network(
                        "YouTube Music cannot be reached from this network".into(),
                    );
                    continue;
                }
                // A clip is told by the song's own length; a copy that did not carry it goes by
                // the original's.
                let full = if candidate.duration.is_some() {
                    &candidate
                } else {
                    track
                };
                let lx = self
                    .lx_sources
                    .as_ref()
                    .filter(|lx| lx.has_enabled_scripts_for(&candidate.id.provider));
                let first = lx.is_some_and(|lx| lx.prefer_lx());
                for custom in [first, !first] {
                    let started = std::time::Instant::now();
                    let reason = if custom {
                        "LX"
                    } else if primary {
                        "original"
                    } else if prefer_other {
                        "preference"
                    } else {
                        "fallback"
                    };
                    let stream = if custom {
                        let Some(manager) = lx else { continue };
                        let Some(stream) = manager
                            .resolve_stream(&candidate, lx_quality(quality))
                            .await
                        else {
                            continue;
                        };
                        stream
                    } else {
                        let timeout = if primary {
                            RESOLVE_TIMEOUT
                        } else {
                            FALLBACK_RESOLVE_TIMEOUT
                        };
                        match resolve_candidates_cached(
                            self.registry.as_ref(),
                            pipeline,
                            std::slice::from_ref(&candidate),
                            &options,
                            timeout,
                        )
                        .await
                        {
                            Ok(stream) => stream,
                            Err(errors) => {
                                center::health(
                                    &candidate.id.provider,
                                    "resolve_error",
                                    started.elapsed(),
                                );
                                if primary {
                                    failure = resolve_failure(&errors);
                                }
                                continue;
                            }
                        }
                    };
                    let is_preview = is_truncated_preview(full, &stream);
                    center::health(
                        &candidate.id.provider,
                        if is_preview { "preview" } else { "ok" },
                        started.elapsed(),
                    );
                    let requested = if custom {
                        lx_quality(quality)
                    } else {
                        options.quality
                    };
                    if is_preview {
                        // The best clip is kept for when nothing serves the whole song: the one
                        // of the better quality, or the longer one of the same quality.
                        let better = preview.as_ref().is_none_or(|(_, kept, _, served)| {
                            requested > *kept
                                || (requested == *kept && served.duration < stream.duration)
                        });
                        if better {
                            *preview = Some((candidate.clone(), requested, reason, stream));
                        }
                        continue;
                    }
                    return Ok(center::resolved(
                        playable, track, &candidate, requested, reason, stream,
                    ));
                }
                if tried.len() >= 6 {
                    break;
                }
            }
        }
        if let Some((candidate, requested, reason, stream)) = preview.take() {
            return Ok(center::resolved(
                playable, track, &candidate, requested, reason, stream,
            ));
        }
        Err(failure)
    }
}
