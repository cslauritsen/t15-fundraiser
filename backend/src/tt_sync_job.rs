//! The TroopTrack sync, run as a background task so it can wait out TroopTrack's rate limits
//! without holding a browser request open.
//!
//! One sync runs at a time across the app. Its state is kept in memory only (`SyncJobs`, in
//! `TtConfig`): `/admin/trooptrack` shows the running sync's progress and reloads itself until
//! it ends, then shows how it ended. A restart loses the state; synced data is already saved,
//! and an interrupted sync can simply be run again.

use crate::admin_households::{self, HouseholdSyncSummary};
use crate::trooptrack::{Progress, SyncError, SyncRequest, TtConfig};
use crate::{AppState, db, trooptrack, tt_token};
use chrono::{DateTime, Utc};
use secrecy::SecretString;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The running sync, or the last one.
#[derive(Debug, Default)]
pub struct SyncJobs(Mutex<Option<Job>>);

#[derive(Debug, Clone)]
pub struct Job {
    pub started_by: String,
    pub started_at: DateTime<Utc>,
    pub progress: Arc<Progress>,
    /// When it ended and how; `None` while it runs.
    pub outcome: Option<(DateTime<Utc>, Outcome)>,
}

#[derive(Debug, Clone)]
pub enum Outcome {
    Synced(Synced),
    /// A message for the admin. Details are in the server log.
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct Synced {
    pub run: db::TtSyncRun,
    pub youth: usize,
    pub unknown: usize,
    /// Every event type in the date range, so the form can suggest them.
    pub types_seen: Vec<String>,
    pub hh: HouseholdSyncSummary,
}

impl SyncJobs {
    /// A copy of the running or last job.
    pub fn current(&self) -> Option<Job> {
        self.0.lock().expect("jobs lock").clone()
    }

    pub fn is_running(&self) -> bool {
        self.0.lock().expect("jobs lock").as_ref().is_some_and(|j| j.outcome.is_none())
    }

    /// Records a new running job, unless one is already running.
    fn try_begin(&self, started_by: &str, now: DateTime<Utc>) -> Option<Arc<Progress>> {
        let mut slot = self.0.lock().expect("jobs lock");
        if slot.as_ref().is_some_and(|j| j.outcome.is_none()) {
            return None;
        }
        let progress = Arc::new(Progress::default());
        progress.step("Starting", 0);
        *slot = Some(Job { started_by: started_by.to_string(), started_at: now, progress: progress.clone(), outcome: None });
        Some(progress)
    }

    fn finish(&self, now: DateTime<Utc>, outcome: Outcome) {
        if let Some(job) = self.0.lock().expect("jobs lock").as_mut() {
            job.outcome = Some((now, outcome));
        }
    }
}

/// Starts a sync in the background with the admin's TroopTrack token. Returns false, starting
/// nothing, when a sync is already running.
pub fn start(st: &AppState, cfg: Arc<TtConfig>, admin_user_id: i64, email: String, token: SecretString, req: SyncRequest) -> bool {
    let Some(progress) = cfg.jobs.try_begin(&email, (st.now)()) else { return false };
    let st = st.clone();
    tokio::spawn(async move {
        // A separate task, so a panic still ends the job instead of leaving it "running".
        let task = tokio::spawn(run(st.clone(), cfg.clone(), admin_user_id, email.clone(), token, req, progress));
        let outcome = task.await.unwrap_or_else(|e| {
            tracing::error!(email, "trooptrack sync task failed: {e}");
            Outcome::Failed("The sync stopped unexpectedly. Check the server log.".into())
        });
        cfg.jobs.finish((st.now)(), outcome);
    });
    true
}

async fn run(
    st: AppState,
    cfg: Arc<TtConfig>,
    admin_user_id: i64,
    email: String,
    token: SecretString,
    req: SyncRequest,
    progress: Arc<Progress>,
) -> Outcome {
    let started = std::time::Instant::now();
    let (start, end, types) = (req.start_on, req.end_on, req.event_types.clone());
    let result = match tokio::time::timeout(cfg.job_timeout, trooptrack::sync(&cfg, &token, req, progress.clone())).await {
        Ok(Ok(r)) => r,
        Err(_) => {
            tracing::error!(email, "trooptrack sync timed out");
            return Outcome::Failed(format!(
                "The sync took longer than {} and was stopped. Try again later.",
                human(cfg.job_timeout)
            ));
        }
        Ok(Err(SyncError::TokenRejected)) => {
            tracing::warn!(email, "trooptrack sync: user token rejected; forgetting it");
            if let Err(e) = st.db.call(move |c| tt_token::forget(c, admin_user_id)).await {
                tracing::error!(email, "forgetting trooptrack token failed: {e:#}");
            }
            return Outcome::Failed(
                "TroopTrack no longer accepts your sign-in (it lasts about an hour). Sign in again to sync.".into(),
            );
        }
        Ok(Err(SyncError::Busy(wait))) => {
            tracing::warn!(email, wait_secs = wait.as_secs(), "trooptrack sync: asked to wait too long");
            return Outcome::Failed(format!(
                "TroopTrack is limiting requests and asked us to wait {}. Sync again after that.",
                human(wait)
            ));
        }
        Ok(Err(e)) => {
            tracing::error!(email, "trooptrack sync failed: {e:#}");
            return Outcome::Failed(
                "Couldn't fetch from TroopTrack. Try again in a minute; if it keeps failing, check the server log.".into(),
            );
        }
    };

    progress.step("Saving", 0);
    let snap = result.snapshot;
    let attended = snap.attendance.iter().filter(|a| a.attended).count();
    let run = db::TtSyncRun {
        synced_by: email.clone(),
        synced_at: db::ts((st.now)()),
        start_on: start.to_string(),
        end_on: end.to_string(),
        event_types: types.join(", "),
        users: snap.users.len() as i64,
        events: snap.events.len() as i64,
        attendees: attended as i64,
    };
    let youth = snap.users.iter().filter(|u| u.kind == db::MemberKind::Youth).count();
    let unknown = snap.users.iter().filter(|u| u.kind == db::MemberKind::Unknown).count();
    let stored_run = run.clone();
    let household_data = result.households;
    let hh = match st
        .db
        .call(move |c| {
            db::store_tt_snapshot(c, &snap, &stored_run)?;
            admin_households::store_sync_households(c, &household_data, &stored_run.synced_at)
        })
        .await
    {
        Ok(hh) => hh,
        Err(e) => {
            tracing::error!(email, "trooptrack sync: storing failed: {e:#}");
            return Outcome::Failed("Fetched from TroopTrack but couldn't save it. Check the server log.".into());
        }
    };
    tracing::info!(
        email,
        users = run.users,
        youth,
        unknown,
        events = run.events,
        attendees = run.attendees,
        households = hh.households,
        household_fetches_failed = hh.failed,
        billing_choices_cleared = hh.cleared_billing,
        retries = progress.get().retries,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "trooptrack sync stored"
    );
    Outcome::Synced(Synced { run, youth, unknown, types_seen: result.event_types_seen.into_iter().collect(), hh })
}

/// "45 seconds", "3 minutes" (rounded up), "2 hours".
pub fn human(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..120 => format!("{s} seconds"),
        120..7200 => format!("{} minutes", s.div_ceil(60)),
        _ => format!("{} hours", s.div_ceil(3600)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_read_naturally() {
        assert_eq!(human(Duration::from_secs(45)), "45 seconds");
        assert_eq!(human(Duration::from_secs(121)), "3 minutes");
        assert_eq!(human(Duration::from_secs(30 * 60)), "30 minutes");
        assert_eq!(human(Duration::from_secs(3 * 3600)), "3 hours");
    }

    #[test]
    fn only_one_job_runs_at_a_time() {
        let jobs = SyncJobs::default();
        let now = Utc::now();
        assert!(jobs.try_begin("a@example.com", now).is_some());
        assert!(jobs.is_running());
        assert!(jobs.try_begin("b@example.com", now).is_none());
        jobs.finish(now, Outcome::Failed("x".into()));
        assert!(!jobs.is_running());
        assert!(jobs.try_begin("b@example.com", now).is_some());
        assert_eq!(jobs.current().unwrap().started_by, "b@example.com");
    }
}
