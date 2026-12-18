//! The worker: a Postgres-backed job queue plus the long-running loops.
//!
//! Jobs are claimed with `FOR UPDATE SKIP LOCKED` and leased, so several workers can run side by side
//! and a crashed one simply lets its lease expire. Failures retry with exponential backoff; failures that
//! can never succeed (a malformed payload, a permission denied) are parked as dead immediately, with the reason.

use crate::{
    dispatch::{DispatchDeps, dispatch_webhook},
    error::EngineError,
    jobs as kinds,
    ops::{AlertInputs, AlertSender, collect_alerts},
    ports::ReviewRunner,
    sync::{GithubCommenter, SyncDeps, announce_payout, refresh_bounty_card, send_refund_reminders},
};
use chrono::{Duration as ChronoDuration, Utc};
use escrow_chain::{ChainReader, ReleaseSigner};
use escrow_db::{Db, Job, jobs, sessions, webhooks};
use std::{
    fmt::Display,
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};
use tokio_util::sync::CancellationToken;

const LEASE_SECS: i64 = 180;

pub struct WorkerDeps {
    pub db: Db,
    pub dispatch: DispatchDeps,
    pub sync: SyncDeps,
    pub reviews: Option<Arc<dyn ReviewRunner>>,
    pub chain: Arc<dyn ChainReader>,
    pub relayer: Option<Arc<dyn ReleaseSigner>>,
    pub alerts: Arc<AlertSender>,
    /// False when the GitHub App is not configured: GitHub jobs then stay queued instead of retrying until they die.
    pub github_configured: bool,
    pub min_relayer_xlm: f64,
    pub grace: ChronoDuration,
    /// Rows each housekeeping step has removed, and how often it failed. Shared with the `/metrics` endpoint.
    pub housekeeping: Arc<HousekeepingStats>,
    /// How often the periodic loops run.
    pub intervals: PeriodicIntervals,
}

/// How often each periodic loop runs. The defaults are the values the loops used before they were configurable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeriodicIntervals {
    pub reminders: Duration,
    pub alerts: Duration,
    pub housekeeping: Duration,
}

impl PeriodicIntervals {
    /// From whole seconds. A zero is raised to one second, because a zero-length timer interval panics.
    pub fn from_secs(reminders: u64, alerts: u64, housekeeping: u64) -> Self {
        Self {
            reminders: Duration::from_secs(reminders.max(1)),
            alerts: Duration::from_secs(alerts.max(1)),
            housekeeping: Duration::from_secs(housekeeping.max(1)),
        }
    }
}

impl Default for PeriodicIntervals {
    fn default() -> Self {
        Self::from_secs(3600, 60, 6 * 3600)
    }
}

/// One cleanup step of the six-hourly housekeeping run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HousekeepingStep {
    /// Login sessions past their expiry.
    Sessions,
    /// Wallet-link challenges past their expiry (kept a day longer).
    Challenges,
    /// Finished jobs older than a week.
    JobsDone,
    /// Running jobs whose lease expired with no attempts left, parked as dead.
    JobsReaped,
    /// Rate-limit windows older than a day.
    RateLimits,
}

impl HousekeepingStep {
    pub const ALL: [HousekeepingStep; 5] = [Self::Sessions, Self::Challenges, Self::JobsDone, Self::JobsReaped, Self::RateLimits];

    /// The name used in logs and as the `step` label on the metrics.
    pub fn name(self) -> &'static str {
        match self {
            Self::Sessions => "sessions",
            Self::Challenges => "challenges",
            Self::JobsDone => "jobs_done",
            Self::JobsReaped => "jobs_reaped",
            Self::RateLimits => "rate_limits",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// Counters for the housekeeping run, one pair per [`HousekeepingStep`]: rows removed and failed runs.
#[derive(Default)]
pub struct HousekeepingStats {
    purged: [AtomicU64; 5],
    failed: [AtomicU64; 5],
}

impl HousekeepingStats {
    /// Rows this step has removed since the process started.
    pub fn purged(&self, step: HousekeepingStep) -> u64 {
        self.purged[step.index()].load(Relaxed)
    }

    /// Times this step has failed since the process started.
    pub fn failed(&self, step: HousekeepingStep) -> u64 {
        self.failed[step.index()].load(Relaxed)
    }

    /// Counts and logs the result of one step: rows removed at info level, a failure at warn level with the step name.
    pub fn record<E: Display>(&self, step: HousekeepingStep, result: Result<u64, E>) {
        match result {
            Ok(rows) => {
                self.purged[step.index()].fetch_add(rows, Relaxed);
                tracing::info!(step = step.name(), rows, "housekeeping step finished");
            }
            Err(e) => {
                self.failed[step.index()].fetch_add(1, Relaxed);
                tracing::warn!(step = step.name(), error = %e, "housekeeping step failed");
            }
        }
    }
}

/// Runs every housekeeping step once. A failing step is logged and counted, and the others still run.
pub async fn run_housekeeping(pool: &sqlx::PgPool, stats: &HousekeepingStats, now: chrono::DateTime<Utc>) {
    use HousekeepingStep::*;
    stats.record(Sessions, sessions::purge_expired(pool, now).await);
    stats.record(Challenges, sessions::purge_challenges(pool, now - ChronoDuration::days(1)).await);
    stats.record(JobsDone, jobs::purge_done(pool, now - ChronoDuration::days(7)).await);
    stats.record(JobsReaped, jobs::reap_exhausted(pool).await);
    // rate-limit windows older than a day are never read again (the shared limiter counts per window)
    stats.record(RateLimits, escrow_db::rate_limits::prune(pool, 86_400).await);
}

/// Seconds to wait before retrying a job that has failed `attempts` times: 4, 8, 16, ... capped at 15 minutes.
pub fn retry_backoff_secs(attempts: i32) -> i64 {
    (1i64 << (attempts.clamp(1, 20) + 1)).min(15 * 60)
}

fn payload_i64(job: &Job, key: &str) -> Result<i64, EngineError> {
    job.payload.get(key).and_then(|v| v.as_i64()).ok_or_else(|| EngineError::Payload(format!("job {} has no `{key}`", job.id)))
}

const WEBHOOK_TIMEOUT_SECS: u64 = 120;
const GITHUB_SYNC_TIMEOUT_SECS: u64 = 60;
/// Above the default `AI_TIMEOUT_SECS` (120), so the reviewer's own timeout fires first and gives the better error.
const REVIEW_TIMEOUT_SECS: u64 = 170;
const DEFAULT_JOB_TIMEOUT_SECS: u64 = 120;
// Every limit stays under the lease, so a job is cut off before its lease can expire and a second worker can start it again.
const _: () = {
    assert!(WEBHOOK_TIMEOUT_SECS < LEASE_SECS as u64);
    assert!(GITHUB_SYNC_TIMEOUT_SECS < LEASE_SECS as u64);
    assert!(REVIEW_TIMEOUT_SECS < LEASE_SECS as u64);
    assert!(DEFAULT_JOB_TIMEOUT_SECS < LEASE_SECS as u64);
};

/// The longest one run of a job of this kind may take.
pub fn job_timeout(kind: &str) -> Duration {
    Duration::from_secs(match kind {
        kinds::WEBHOOK => WEBHOOK_TIMEOUT_SECS,
        kinds::CARD_REFRESH | kinds::PAYOUT_ANNOUNCE => GITHUB_SYNC_TIMEOUT_SECS,
        kinds::REVIEW => REVIEW_TIMEOUT_SECS,
        _ => DEFAULT_JOB_TIMEOUT_SECS,
    })
}

/// Runs a job's future for at most `limit`. If it is still running then, it is dropped and the result is a transient
/// [`EngineError::TimedOut`], so the job is retried with backoff like any other transient failure.
pub async fn with_job_timeout<F>(kind: &str, limit: Duration, run: F) -> Result<String, EngineError>
where
    F: Future<Output = Result<String, EngineError>>,
{
    match tokio::time::timeout(limit, run).await {
        Ok(result) => result,
        Err(_) => Err(EngineError::TimedOut { kind: kind.to_string(), limit }),
    }
}

/// Runs one job. The returned label is for logs.
pub async fn handle_job(w: &WorkerDeps, job: &Job) -> Result<String, EngineError> {
    match job.kind.as_str() {
        kinds::WEBHOOK => {
            let id = job.payload.get("id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
            let event = job.payload.get("event").and_then(|v| v.as_str()).unwrap_or_default().to_string();
            let payload = job.payload.get("payload").cloned().unwrap_or_default();
            match dispatch_webhook(&w.dispatch, &event, &payload).await {
                Ok(label) => {
                    webhooks::mark_processed(&w.db.pool, &id, None).await?;
                    Ok(format!("{event}: {label}"))
                }
                Err(e) => {
                    // record the failure on the delivery as soon as retrying is pointless or exhausted
                    if !e.is_transient() || job.attempts >= job.max_attempts {
                        webhooks::mark_processed(&w.db.pool, &id, Some(&e.to_string())).await?;
                    }
                    Err(e)
                }
            }
        }
        kinds::CARD_REFRESH => Ok(format!("card {:?}", refresh_bounty_card(&w.sync, payload_i64(job, "bountyId")?).await?)),
        kinds::PAYOUT_ANNOUNCE => Ok(format!("announced={}", announce_payout(&w.sync, payload_i64(job, "bountyId")?).await?)),
        kinds::REVIEW => {
            let Some(runner) = &w.reviews else {
                return Err(EngineError::Other("AI review is not configured".into()));
            };
            let force = job.payload.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
            match runner.run(payload_i64(job, "prId")?, force).await {
                Ok(label) => Ok(format!("review {label}")),
                Err(f) if f.transient => Err(EngineError::Chain(escrow_chain::ChainError::Http(f.message))),
                Err(f) => Err(EngineError::Other(f.message)),
            }
        }
        other => Err(EngineError::Other(format!("unknown job kind `{other}`"))),
    }
}

/// Claims and runs jobs until stopped. `concurrency` workers share the queue.
pub async fn run_queue(w: Arc<WorkerDeps>, stop: CancellationToken, concurrency: usize, poll: Duration) {
    let mut kinds_to_run: Vec<&str> = vec![kinds::WEBHOOK, kinds::CARD_REFRESH, kinds::PAYOUT_ANNOUNCE];
    if w.reviews.is_some() {
        kinds_to_run.push(kinds::REVIEW);
    }
    if !w.github_configured {
        kinds_to_run.retain(|k| !kinds::GITHUB_KINDS.contains(k));
        tracing::warn!("GitHub App is not configured: jobs that need it stay queued until it is");
    }
    if kinds_to_run.is_empty() {
        stop.cancelled().await;
        return;
    }
    let mut tasks = tokio::task::JoinSet::new();
    for n in 0..concurrency.max(1) {
        let (w, stop, kinds_to_run) = (w.clone(), stop.clone(), kinds_to_run.clone());
        tasks.spawn(async move {
            while !stop.is_cancelled() {
                match jobs::claim(&w.db.pool, &kinds_to_run, LEASE_SECS).await {
                    Ok(Some(job)) => run_one(&w, &job, n).await,
                    Ok(None) => {
                        tokio::select! { _ = stop.cancelled() => break, _ = tokio::time::sleep(poll) => {} }
                    }
                    Err(e) => {
                        tracing::error!(error = %e, "could not claim a job");
                        tokio::time::sleep(poll).await;
                    }
                }
            }
        });
    }
    while tasks.join_next().await.is_some() {}
}

async fn run_one(w: &WorkerDeps, job: &Job, worker: usize) {
    let pool = &w.db.pool;
    match with_job_timeout(&job.kind, job_timeout(&job.kind), handle_job(w, job)).await {
        Ok(label) => {
            tracing::info!(worker, job = job.id, kind = %job.kind, %label, "job done");
            if let Err(e) = jobs::complete(pool, job.id).await {
                tracing::error!(job = job.id, error = %e, "could not mark the job done");
            }
        }
        Err(e) if e.is_transient() => {
            let mut wait = retry_backoff_secs(job.attempts);
            // a rate limit names the time GitHub will accept calls again: never retry before it
            if let Some(at) = e.retry_at() {
                wait = wait.max((at - Utc::now()).num_seconds().max(1));
            }
            tracing::warn!(worker, job = job.id, kind = %job.kind, attempt = job.attempts, error = %e, retry_in_secs = wait, "job failed, will retry");
            match jobs::fail(pool, job.id, &e.to_string(), wait).await {
                Ok(true) => tracing::error!(job = job.id, kind = %job.kind, "job gave up after its last attempt"),
                Ok(false) => {}
                Err(db) => tracing::error!(job = job.id, error = %db, "could not record the failure"),
            }
        }
        Err(e) => {
            tracing::error!(worker, job = job.id, kind = %job.kind, error = %e, "job can never succeed; parked as dead");
            let _ = jobs::bury(pool, job.id, &e.to_string()).await;
        }
    }
}

/// Refund reminders, alert checks and housekeeping, each on its interval from [`PeriodicIntervals`].
pub async fn run_periodic(w: Arc<WorkerDeps>, stop: CancellationToken) {
    let mut reminders = tokio::time::interval(w.intervals.reminders);
    let mut alerts = tokio::time::interval(w.intervals.alerts);
    let mut housekeeping = tokio::time::interval(w.intervals.housekeeping);
    loop {
        tokio::select! {
            _ = stop.cancelled() => break,
            _ = reminders.tick() => {
                let commenter = GithubCommenter { db: w.db.clone(), gh: w.sync.gh.clone() };
                match send_refund_reminders(&w.db, &commenter, w.grace, &w.sync.web_url, Utc::now()).await {
                    Ok(o) if !o.sent.is_empty() || !o.failed.is_empty() => {
                        tracing::info!(sent = ?o.sent, failed = ?o.failed, "refund reminders");
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!(error = %e, "reminders skipped"),
                }
            }
            _ = alerts.tick() => {
                let balance = match &w.relayer { Some(r) => r.balance_xlm().await.ok(), None => None };
                let tip = w.chain.latest_ledger().await.ok();
                match collect_alerts(&w.db, &AlertInputs { relayer_balance_xlm: balance, min_relayer_xlm: w.min_relayer_xlm, latest_ledger: tip, now: Utc::now() }).await {
                    Ok(msgs) => { w.alerts.send(&msgs, std::time::Instant::now()).await; }
                    Err(e) => tracing::warn!(error = %e, "alert check failed"),
                }
            }
            _ = housekeeping.tick() => {
                run_housekeeping(&w.db.pool, &w.housekeeping, Utc::now()).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_and_caps_at_fifteen_minutes() {
        assert_eq!(retry_backoff_secs(1), 4);
        assert_eq!(retry_backoff_secs(2), 8);
        assert_eq!(retry_backoff_secs(5), 64);
        assert_eq!(retry_backoff_secs(20), 900);
        assert_eq!(retry_backoff_secs(0), 4);
        assert_eq!(retry_backoff_secs(-3), 4);
    }

    #[test]
    fn housekeeping_counts_rows_removed_per_step() {
        let stats = HousekeepingStats::default();
        stats.record(HousekeepingStep::Sessions, Ok::<u64, String>(3));
        stats.record(HousekeepingStep::Sessions, Ok::<u64, String>(2));
        stats.record(HousekeepingStep::JobsDone, Ok::<u64, String>(7));
        assert_eq!(stats.purged(HousekeepingStep::Sessions), 5);
        assert_eq!(stats.purged(HousekeepingStep::JobsDone), 7);
        assert_eq!(stats.purged(HousekeepingStep::Challenges), 0);
    }

    #[test]
    fn housekeeping_counts_a_failure_against_its_own_step_and_adds_no_rows() {
        let stats = HousekeepingStats::default();
        stats.record(HousekeepingStep::RateLimits, Err::<u64, _>("connection reset"));
        assert_eq!(stats.failed(HousekeepingStep::RateLimits), 1);
        assert_eq!(stats.purged(HousekeepingStep::RateLimits), 0);
        for step in HousekeepingStep::ALL.into_iter().filter(|s| *s != HousekeepingStep::RateLimits) {
            assert_eq!(stats.failed(step), 0, "{}", step.name());
        }
    }

    #[test]
    fn housekeeping_step_names_are_unique_and_match_their_slot() {
        let mut names: Vec<_> = HousekeepingStep::ALL.iter().map(|s| s.name()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), HousekeepingStep::ALL.len());
        for (i, step) in HousekeepingStep::ALL.into_iter().enumerate() {
            assert_eq!(step.index(), i);
        }
    }

    #[tokio::test]
    async fn a_job_that_never_returns_times_out_as_a_transient_failure() {
        let hang = std::future::pending::<Result<String, EngineError>>();
        let err = with_job_timeout("webhook", Duration::from_millis(20), hang).await.unwrap_err();
        assert!(err.is_transient(), "a timeout must be retried");
        let text = err.to_string();
        assert!(text.contains("webhook") && text.contains("timed out after 20ms"), "{text}");
    }

    #[tokio::test]
    async fn a_job_inside_its_limit_keeps_its_own_result() {
        let ok = with_job_timeout("card_refresh", Duration::from_secs(5), async { Ok::<_, EngineError>("done".to_string()) }).await;
        assert_eq!(ok.unwrap(), "done");
        let failed =
            with_job_timeout("card_refresh", Duration::from_secs(5), async { Err::<String, _>(EngineError::Payload("bad".into())) }).await;
        let e = failed.unwrap_err();
        assert!(!e.is_transient(), "a permanent failure is not turned into a retry");
    }

    #[test]
    fn every_job_kind_has_a_limit_below_the_lease() {
        let lease = Duration::from_secs(LEASE_SECS as u64);
        for kind in [kinds::WEBHOOK, kinds::CARD_REFRESH, kinds::PAYOUT_ANNOUNCE, kinds::REVIEW, "something_new"] {
            let limit = job_timeout(kind);
            assert!(limit > Duration::ZERO && limit < lease, "{kind}: {limit:?}");
        }
        assert!(job_timeout(kinds::REVIEW) > job_timeout(kinds::CARD_REFRESH));
    }

    #[test]
    fn periodic_intervals_default_to_the_old_fixed_values_and_never_hit_zero() {
        let d = PeriodicIntervals::default();
        assert_eq!(
            (d.reminders, d.alerts, d.housekeeping),
            (Duration::from_secs(3600), Duration::from_secs(60), Duration::from_secs(21_600))
        );
        let zero = PeriodicIntervals::from_secs(0, 0, 0);
        assert!(
            zero.reminders >= Duration::from_secs(1)
                && zero.alerts >= Duration::from_secs(1)
                && zero.housekeeping >= Duration::from_secs(1)
        );
    }
}
