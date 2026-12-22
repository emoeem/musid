//! Offline: while it is on, nothing in this crate opens a connection, and the server event
//! feeds close until it is off. One switch for the device, set by core from the stored setting.

use std::sync::LazyLock;

use tokio::sync::watch;

use crate::{SourceError, SourceResult};

static OFFLINE: LazyLock<watch::Sender<bool>> = LazyLock::new(|| watch::channel(false).0);

pub fn set_offline(offline: bool) {
    OFFLINE.send_if_modified(|current| std::mem::replace(current, offline) != offline);
}

pub fn is_offline() -> bool {
    *OFFLINE.borrow()
}

/// Reject a request while the device's manual offline setting is on.
pub fn check() -> SourceResult<()> {
    if is_offline() {
        Err(offline_error())
    } else {
        Ok(())
    }
}

fn offline_error() -> SourceError {
    SourceError::Network("Rufin is offline".into())
}

/// Returns once offline is off.
pub(crate) async fn online() {
    let _ = OFFLINE.subscribe().wait_for(|offline| !offline).await;
}

/// Runs a connection's work until it ends or offline turns on, which drops it and closes the
/// connection.
pub(crate) async fn until_offline<T>(
    work: impl Future<Output = SourceResult<T>>,
) -> SourceResult<T> {
    let mut offline = OFFLINE.subscribe();
    tokio::select! {
        biased;
        _ = offline.wait_for(|offline| *offline) => Err(offline_error()),
        result = work => result,
    }
}
