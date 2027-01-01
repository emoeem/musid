use super::*;

/// Login statuses for every compiled-in musid provider, from saved sessions while offline.
pub async fn musid_provider_statuses() -> Vec<MusidProviderStatus> {
    let runtime = shared_runtime();
    let mut out = Vec::with_capacity(PROVIDERS.len());
    for spec in PROVIDERS.iter().filter(|spec| built_in(spec)) {
        let login = match runtime.auth_registry.authentication_provider(spec.id) {
            Some(_) if crate::offline::is_offline() => {
                saved_login_status(&runtime.sessions, spec.id)
            }
            Some(provider) => match provider.login_status().await {
                Ok(LoginStatus::LoggedIn {
                    user_id,
                    display_name,
                }) => MusidLoginState::LoggedIn {
                    user_id,
                    display_name,
                },
                Ok(LoginStatus::Expired) => MusidLoginState::Expired,
                Ok(LoginStatus::LoggedOut) | Err(_) => MusidLoginState::LoggedOut,
            },
            None => MusidLoginState::LoggedOut,
        };
        out.push(MusidProviderStatus {
            info: provider_info(spec),
            login,
        });
    }
    out
}

pub(crate) fn saved_login_status(sessions: &SessionStore, provider: &str) -> MusidLoginState {
    let Some(session) = sessions.get(provider) else {
        return MusidLoginState::LoggedOut;
    };
    if session
        .expires_at
        .is_some_and(|expires| expires <= crate::source::unix_now() as u64)
        || session.tokens.contains_key("login_expired")
    {
        return MusidLoginState::Expired;
    }
    MusidLoginState::LoggedIn {
        user_id: session.user_id,
        display_name: session.display_name,
    }
}

/// The compiled-in metadata of the provider `provider_id`, by the id Musid names it or the
/// service's own (see [`crate::musid::service_id`]).
pub(crate) fn provider_info_by_id(provider_id: &str) -> Option<MusidProviderInfo> {
    let id = crate::musid::service_id(provider_id);
    PROVIDERS
        .iter()
        .find(|spec| spec.id == id && built_in(spec))
        .map(provider_info)
}

/// What a sync between two signed-in services needs of the shared runtime.
pub(crate) struct SyncRuntime {
    pub(crate) sessions: SessionStore,
}

pub(crate) fn sync_runtime() -> SyncRuntime {
    let runtime = shared_runtime();
    SyncRuntime {
        sessions: runtime.sessions.clone(),
    }
}

/// Starts a QR login session for `provider_id`, returning PNG image bytes ready
/// for display in GTK or mobile clients.
pub async fn musid_start_qr_login(provider_id: &str) -> SourceResult<MusidQrSession> {
    crate::offline::check()?;
    let runtime = shared_runtime();
    start_qr_login_in(&runtime.auth_registry, provider_id).await
}

/// Starts a WeChat QR login session for providers that offer a secondary WeChat
/// OAuth scan channel (currently QQ Music).
pub async fn musid_start_wechat_qr_login(provider_id: &str) -> SourceResult<MusidQrSession> {
    if provider_id != "qqmusic" {
        return Err(SourceError::InvalidRequest(
            "Provider does not support WeChat QR login",
        ));
    }
    crate::offline::check()?;
    let runtime = shared_runtime();
    let session = runtime
        .qqmusic
        .create_wechat_login()
        .await
        .map_err(|error| SourceError::Auth(error.to_string()))?;
    let png_bytes = qr_image_bytes(session.image_png.as_deref(), &session.url)?;
    Ok(MusidQrSession {
        provider_id: provider_id.to_owned(),
        key: session.key,
        url: session.url,
        png_bytes,
        expires_in: session.expires_in,
    })
}

pub(super) async fn start_qr_login_in(
    registry: &ProviderRegistry,
    provider_id: &str,
) -> SourceResult<MusidQrSession> {
    let provider =
        registry
            .qr_authentication_provider(provider_id)
            .ok_or(SourceError::InvalidRequest(
                "Provider does not support QR login",
            ))?;
    let session = provider
        .create_qr_login()
        .await
        .map_err(|error| SourceError::Auth(error.to_string()))?;
    let png_bytes = qr_image_bytes(session.image_png.as_deref(), &session.url)?;
    Ok(MusidQrSession {
        provider_id: provider_id.to_owned(),
        key: session.key,
        url: session.url,
        png_bytes,
        expires_in: session.expires_in,
    })
}

/// Polls an active QR login session and persists the resulting session when
/// authentication succeeds.
pub async fn musid_poll_qr_login(provider_id: &str, key: &str) -> SourceResult<MusidQrPoll> {
    crate::offline::check()?;
    let runtime = shared_runtime();
    let poll = poll_qr_login_in(
        &runtime.auth_registry,
        &runtime.sessions,
        runtime.file_sessions.clone(),
        provider_id,
        key,
    )
    .await?;
    if poll.state == MusidQrPollState::Success {
        runtime.invalidate_provider_caches(provider_id);
    }
    Ok(poll)
}

pub(super) async fn poll_qr_login_in(
    registry: &ProviderRegistry,
    sessions: &SessionStore,
    file_sessions: Option<Arc<FileSessionStore>>,
    provider_id: &str,
    key: &str,
) -> SourceResult<MusidQrPoll> {
    let provider =
        registry
            .qr_authentication_provider(provider_id)
            .ok_or(SourceError::InvalidRequest(
                "Provider does not support QR login",
            ))?;
    let poll = provider
        .poll_qr_login(key)
        .await
        .map_err(|error| SourceError::Auth(error.to_string()))?;
    let state = match poll.status {
        QrLoginStatus::Waiting
        | QrLoginStatus::NetworkError
        | QrLoginStatus::ServerError
        | QrLoginStatus::RiskControl => MusidQrPollState::Waiting,
        QrLoginStatus::Scanned => MusidQrPollState::Scanned,
        QrLoginStatus::Success => {
            if let (Some(store), Some(session)) = (file_sessions, sessions.get(provider_id)) {
                let id = provider_id.to_owned();
                let saved = tokio::task::spawn_blocking(move || store.save(&id, &session)).await;
                match saved {
                    Ok(Err(error)) => tracing::warn!(
                        provider = provider_id,
                        %error,
                        "could not persist musid QR session"
                    ),
                    Err(error) => tracing::warn!(
                        provider = provider_id,
                        %error,
                        "musid QR session persistence worker panicked"
                    ),
                    Ok(Ok(())) => {}
                }
            }
            MusidQrPollState::Success
        }
        QrLoginStatus::Expired | QrLoginStatus::InvalidSession => MusidQrPollState::Expired,
        QrLoginStatus::Failed => MusidQrPollState::Failed,
    };
    let user_name = poll.user_name();
    Ok(MusidQrPoll {
        state,
        message: poll.message,
        user_name,
    })
}

/// Imports a browser `Cookie` header string (or `key=value; ...` pairs) for
/// `provider_id` and persists it to disk.
pub fn musid_set_cookies(provider_id: &str, raw_cookies: &str) -> SourceResult<()> {
    let runtime = shared_runtime();
    let saved = set_cookies_in(
        &runtime.sessions,
        runtime.file_sessions.as_deref(),
        provider_id,
        raw_cookies,
    );
    // The session in memory or on disk may have changed whichever way saving went.
    runtime.invalidate_provider_caches(provider_id);
    saved
}

pub(super) fn set_cookies_in(
    sessions: &SessionStore,
    file_sessions: Option<&FileSessionStore>,
    provider_id: &str,
    raw_cookies: &str,
) -> SourceResult<()> {
    if !PROVIDERS
        .iter()
        .any(|spec| spec.id == provider_id && spec.cookie_login)
    {
        return Err(SourceError::InvalidRequest(
            "Provider does not accept cookie login",
        ));
    }
    let mut cookies = parse_cookie_header(raw_cookies);
    if cookies.is_empty() {
        return Err(SourceError::Auth(
            "Cookie string contains no key=value pairs".into(),
        ));
    }
    if provider_id == "kugou" && !cookies.contains_key("KUGOU_API_MID") {
        cookies.insert("KUGOU_API_MID".to_owned(), stable_id(raw_cookies));
    }
    let user_id = infer_cookie_user_id(provider_id, &cookies);
    let session = ProviderSession {
        cookies,
        tokens: BTreeMap::new(),
        user_id,
        display_name: None,
        ..Default::default()
    };
    // The file first: a session the disk refused is not one the next start can use.
    if let Some(store) = file_sessions {
        store
            .save(provider_id, &session)
            .map_err(|error| SourceError::Other(error.to_string()))?;
    }
    sessions
        .set(provider_id, session)
        .map_err(|error| SourceError::Auth(error.to_string()))?;
    Ok(())
}

/// Signs out of `provider_id` and removes its persisted session file.
pub async fn musid_logout(provider_id: &str) -> SourceResult<()> {
    let runtime = shared_runtime();
    let signed_out = logout_in(
        &runtime.auth_registry,
        &runtime.sessions,
        runtime.file_sessions.clone(),
        provider_id,
    )
    .await;
    // The session in memory is cleared before its file is; what was cached under it is stale.
    runtime.invalidate_provider_caches(provider_id);
    signed_out
}

pub(super) async fn logout_in(
    registry: &ProviderRegistry,
    sessions: &SessionStore,
    file_sessions: Option<Arc<FileSessionStore>>,
    provider_id: &str,
) -> SourceResult<()> {
    // Signing out this device still clears the local session when the provider cannot be asked.
    if !crate::offline::is_offline()
        && let Some(provider) = registry.authentication_provider(provider_id)
    {
        let _ = provider.logout().await;
    }
    sessions.clear(provider_id);
    if let Some(store) = file_sessions {
        let id = provider_id.to_owned();
        tokio::task::spawn_blocking(move || store.clear(&id))
            .await
            .map_err(|error| SourceError::Other(error.to_string()))?
            .map_err(|error| SourceError::Other(error.to_string()))?;
    }
    Ok(())
}

pub(super) fn parse_cookie_header(raw: &str) -> BTreeMap<String, String> {
    let trimmed = raw.trim();
    let body = trimmed
        .strip_prefix("Cookie:")
        .or_else(|| trimmed.strip_prefix("cookie:"))
        .unwrap_or(trimmed);
    let mut map = BTreeMap::new();
    for segment in body.split([';', '\n', '\r']) {
        let Some((name, value)) = segment.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim().trim_matches('"');
        if !name.is_empty() && !value.is_empty() {
            map.insert(name.to_owned(), value.to_owned());
        }
    }
    map
}

pub(super) fn infer_cookie_user_id(
    provider_id: &str,
    cookies: &BTreeMap<String, String>,
) -> Option<String> {
    let keys: &[&str] = match provider_id {
        "kugou" => &["userid", "KugooID", "uid"],
        "qqmusic" => &["uin", "wxuin", "p_uin"],
        "bilibili" => &["DedeUserID"],
        "netease" => &["__uid", "uid"],
        _ => &[],
    };
    keys.iter()
        .find_map(|key| cookies.get(*key))
        .map(|value| value.trim_start_matches('o').trim().to_owned())
        .filter(|value| !value.is_empty())
}

pub(super) fn qr_image_bytes(
    image_base64: Option<&str>,
    content_url: &str,
) -> SourceResult<Vec<u8>> {
    if let Some(encoded) = image_base64.map(str::trim).filter(|s| !s.is_empty()) {
        return base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|error| SourceError::Auth(format!("invalid QR image payload: {error}")));
    }
    if let Some(rest) = content_url.strip_prefix("data:image/")
        && let Some((_, encoded)) = rest.split_once(";base64,")
    {
        return base64::engine::general_purpose::STANDARD
            .decode(encoded.trim())
            .map_err(|error| SourceError::Auth(format!("invalid QR data URI: {error}")));
    }
    render_qr_png(content_url)
}

pub(super) fn render_qr_png(text: &str) -> SourceResult<Vec<u8>> {
    const SCALE: u32 = 8;
    const BORDER: u32 = 4;
    let code = QrCode::new(text.as_bytes())
        .map_err(|error| SourceError::Auth(format!("could not encode QR code: {error}")))?;
    let width = code.width() as u32;
    let colors = code.to_colors();
    let side = (width + BORDER * 2) * SCALE;
    let mut image = GrayImage::from_pixel(side, side, Luma([255u8]));
    for (index, color) in colors.into_iter().enumerate() {
        if color != Color::Dark {
            continue;
        }
        let x = (index as u32 % width + BORDER) * SCALE;
        let y = (index as u32 / width + BORDER) * SCALE;
        for dy in 0..SCALE {
            for dx in 0..SCALE {
                image.put_pixel(x + dx, y + dy, Luma([0u8]));
            }
        }
    }
    let mut png = Vec::new();
    DynamicImage::ImageLuma8(image)
        .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
        .map_err(|error| SourceError::Other(format!("could not encode QR PNG: {error}")))?;
    Ok(png)
}
