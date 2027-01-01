//! One opt-in link per profile. Only additive jobs are ever repeated automatically.
use super::*;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Serialize, Deserialize)]
struct Link {
    source: MusidSyncCollection,
    target: MusidSyncCollection,
    accounts: [String; 2],
    days: u32,
    next: i64,
    /// Runs in a row that could not finish. The first is written to the history; the ones after
    /// it would only repeat it.
    #[serde(default)]
    failures: u32,
}

/// How soon a link that could not run is tried again, instead of a whole interval later.
const RETRY_DELAY: i64 = 3600;

#[derive(Clone, Default, Serialize, Deserialize)]
struct Journal {
    link: Option<Link>,
    history: Vec<String>,
}

fn path() -> Option<PathBuf> {
    Some(app_identity::folders()?.data.join("musid/sync.json"))
}
static LOG: LazyLock<Mutex<Journal>> = LazyLock::new(|| {
    Mutex::new(
        path()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default(),
    )
});

fn update(f: impl FnOnce(&mut Journal)) -> SourceResult<()> {
    let file = path().ok_or(SourceError::InvalidConfig("Storage unavailable".into()))?;
    let mut held = LOG.lock();
    let mut state = held.clone();
    f(&mut state);
    crate::musid::persist_tracks(&file, &state).map_err(|e| SourceError::Other(e.to_string()))?;
    *held = state;
    Ok(())
}

fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

fn accounts(
    backend: &dyn SyncBackend,
    source: &MusidSyncCollection,
    target: &MusidSyncCollection,
) -> [String; 2] {
    [
        backend.account(&source.provider_id),
        backend.account(&target.provider_id),
    ]
}

pub fn musid_schedule(plan: Option<MusidSyncPlan>, days: u32) -> SourceResult<()> {
    if days == 0 {
        return update(|state| state.link = None);
    }
    let plan = plan.ok_or(SourceError::InvalidRequest("Preview a playlist first"))?;
    let MusidSyncTarget::Existing { collection: target } = plan.target else {
        return Err(SourceError::InvalidRequest("Choose an existing playlist"));
    };
    if !matches!(days, 1 | 7 | 30)
        || plan.preview_token.is_some()
        || plan.source.provider_id == target.provider_id
        || !plan.conflicts.is_empty()
        || plan.removals != 0
    {
        return Err(SourceError::InvalidRequest(
            "Only one-way additions can be scheduled",
        ));
    }
    let backend = sync_services();
    backend.service(&plan.source.provider_id)?;
    backend.service(&target.provider_id)?;
    let accounts = accounts(&backend, &plan.source, &target);
    if accounts.iter().any(String::is_empty) {
        return Err(SourceError::InvalidRequest("Sign in again"));
    }
    let link = Link {
        source: plan.source,
        target,
        accounts,
        days,
        next: now() + i64::from(days) * 86400,
        failures: 0,
    };
    update(move |state| state.link = Some(link))
}

/// Whether `link` is still the configured link, as it was when this run found it due.
fn current(link: &Link) -> bool {
    LOG.lock()
        .link
        .as_ref()
        .is_some_and(|job| same_link(job, link))
}

fn same_link(a: &Link, b: &Link) -> bool {
    a.next == b.next
        && a.days == b.days
        && a.accounts == b.accounts
        && same_collection(&a.source, &b.source)
        && same_collection(&a.target, &b.target)
}

/// Changes the configured link while it is still `link`; false once it was stopped or set anew
/// in the meantime, which is left alone.
fn change(link: &Link, edit: impl FnOnce(&mut Link)) -> bool {
    let mut changed = false;
    let _ = update(|state| {
        if let Some(job) = state.link.as_mut()
            && same_link(job, link)
        {
            edit(job);
            changed = true;
        }
    });
    changed
}

/// The link ran: the next run is a whole interval away.
fn ran(link: &Link) {
    change(link, |job| {
        job.next = now() + i64::from(job.days) * 86400;
        job.failures = 0;
    });
}

/// The link could not run: it is tried again in an hour, and the first failure in a row is
/// what the history tells.
fn postponed(link: &Link, what: &str) {
    let mut first = false;
    change(link, |job| {
        job.next = now() + RETRY_DELAY;
        first = job.failures == 0;
        job.failures += 1;
    });
    if first {
        log(format!("⚠ {what}. Trying again in an hour."));
    }
}

/// A service's name as the person knows it, for the history.
fn service(id: &str) -> String {
    crate::musid::provider_info_by_id(id).map_or(id.to_owned(), |info| info.name)
}

pub fn musid_sync_history() -> Vec<String> {
    let state = LOG.lock();
    let mut rows = state.history.clone();
    if let Some(link) = &state.link {
        let date = time::OffsetDateTime::from_unix_timestamp(link.next)
            .map(|t| t.date().to_string())
            .unwrap_or_default();
        rows.insert(
            0,
            format!(
                "↻ {}d · {} → {} · {}",
                link.days, link.source.name, link.target.name, date
            ),
        );
    }
    rows
}

fn log(text: String) {
    if let Err(error) = update(|state| {
        let now = time::OffsetDateTime::now_utc();
        state.history.insert(
            0,
            format!(
                "{} {:02}:{:02} UTC · {text}",
                now.date(),
                now.hour(),
                now.minute()
            ),
        );
        state.history.truncate(30);
    }) {
        tracing::warn!(%error,"Could not save sync history");
    }
}

/// What a run left to tell: nothing failed, nothing is unconfirmed and it was not stopped.
fn clean(report: &MusidSyncReport) -> bool {
    report.error.is_none()
        && report.unconfirmed == 0
        && report.failed.is_empty()
        && !report.cancelled
}

pub(super) fn record(reports: &[MusidSyncReport]) {
    for r in reports {
        let flag = if r.cancelled {
            "■"
        } else if !clean(r) {
            "⚠"
        } else {
            "✓"
        };
        log(format!(
            "{flag} {} → {} · {} · +{} −{} · ×{} ?{}",
            service(&r.source_provider_id),
            service(&r.target_provider_id),
            r.target_name,
            r.added,
            r.removed,
            r.failed.len(),
            r.unconfirmed
        ));
    }
}

pub async fn musid_sync_due() {
    if crate::offline::is_offline() || RUNS.active.lock().is_some() {
        return;
    }
    let Some(link) = LOG
        .lock()
        .link
        .clone()
        .filter(|l| l.next <= now() && matches!(l.days, 1 | 7 | 30))
    else {
        return;
    };
    let backend = sync_services();
    if accounts(&backend, &link.source, &link.target) != link.accounts
        || link.accounts.iter().any(String::is_empty)
    {
        if update(|state| state.link = None).is_ok() {
            log("⚠ Sign-in changed. Automatic sync stopped.".into());
        }
        return;
    }
    let target = MusidSyncTarget::Existing {
        collection: link.target.clone(),
    };
    let options = MusidSyncOptions::default();
    let plans = match sync_plan_with(&backend, link.source.clone(), target, options).await {
        Ok(plans) => plans,
        Err(_) => {
            postponed(&link, "Could not compare playlists");
            return;
        }
    };
    // Stopped or set anew while the collections were read: what was read is not what it asks for.
    // A sign-in that changed since is left for the next minute to stop the link with a note.
    if !current(&link) || accounts(&sync_services(), &link.source, &link.target) != link.accounts {
        return;
    }
    if plans.iter().any(|p| !p.conflicts.is_empty()) {
        ran(&link);
        log("⚠ Review the playlists before syncing".into());
        return;
    }
    match sync_run_with(&backend, plans, options).await {
        Ok(reports) if reports.iter().all(clean) => {
            ran(&link);
            record(&reports);
        }
        // What it wrote stays written; the next run adds only what is still missing.
        Ok(_) => postponed(&link, "Automatic sync did not finish"),
        Err(_) => postponed(&link, "Automatic sync did not run"),
    }
}
