use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use cache_compute::Cached;
use cfg_if::cfg_if;
use chrono::{DateTime, Utc};
use futures_concurrency::future::Join;
use futures_util::FutureExt;
use metrics::{Counter, Gauge, Histogram};
use serde_json::value::RawValue;
use sqlx::types::Json;
use tokio::sync::{broadcast, mpsc, Mutex, Notify, Semaphore};
use tokio::task::JoinSet;
use tokio::time::{Instant, MissedTickBehavior};
use tracing::Instrument;
use wasmtime::component::Component;

use crate::error::{ClonableAnyhowError, TaskStatus};
use crate::event::{self, Event, EventSource, Notification, PgEventSource};
use crate::flag::{ShutdownFlag, ShutdownGuard};
use crate::plugin::{DurablePlugin, Plugin};
use crate::scheduler::{Component as SchedulerComponent, ScheduleEvent};
use crate::task::{Task, TaskState};
use crate::util::{IntoPgInterval, Mailbox, MetricSpan};
use crate::Config;

const LOG_ERROR_INDEX: i32 = i32::MAX - 1;
const LOG_PANIC_INDEX: i32 = i32::MAX;

pub(crate) struct SharedState {
    pub shutdown: ShutdownFlag,
    pub pool: sqlx::PgPool,
    pub(crate) storage: Arc<dyn crate::storage::Storage>,
    pub client: reqwest::Client,
    pub notifications: broadcast::Sender<Notification>,
    /// Fired when the event source reports [`Event::Lagged`]. Notification
    /// events may have been lost, so tasks blocked waiting on a notification
    /// should re-poll the `notification` table.
    pub(crate) notification_resync: broadcast::Sender<()>,
    pub config: Config,
    pub plugins: Vec<Box<dyn Plugin>>,

    pub scheduler: Arc<dyn crate::scheduler::Scheduler>,
    pub clock: Arc<dyn crate::clock::Clock>,
    pub entropy: Arc<dyn crate::entropy::Entropy>,

    leader: Mailbox<i64>,
    suspend: Notify,
    cache: Mutex<uluru::LRUCache<ProgramCache, 32>>,

    /// Limit how many task compilations are allowed to be ongoing at the same
    /// time. These are expensive and can easily end up eating all the memory
    /// and compute time needed by a worker if it gets hammered.
    compile_sema: Semaphore,

    pub(crate) metrics: SharedMetrics,
}

impl SharedState {
    /// Acquire a connection from the pool, retrying transient pool-acquire
    /// timeouts with exponential backoff before giving up.
    ///
    /// A pool-acquire timeout (`pool timed out while waiting for an open
    /// connection`) is usually transient: a momentary spike in connection
    /// demand that clears on its own. Propagating it immediately would tear the
    /// whole worker down and rely on the supervisor to rebuild it, which is
    /// heavy-handed for a transient blip. Instead we retry the acquire up to
    /// [`Config::pool_acquire_max_retries`] times, only escalating to a worker
    /// teardown once the condition is sustained.
    ///
    /// All other errors (and a timeout that outlasts the retry budget) are
    /// returned to the caller as before.
    pub(crate) async fn acquire(&self) -> sqlx::Result<sqlx::pool::PoolConnection<sqlx::Postgres>> {
        let mut retry = PoolRetry::new(self);
        loop {
            match self.pool.acquire().await {
                Ok(conn) => return Ok(conn),
                Err(error) => retry.handle(error).await?,
            }
        }
    }

    /// Begin a transaction on the pool, retrying transient pool-acquire
    /// timeouts with exponential backoff before giving up.
    ///
    /// See [`SharedState::acquire`] for why transient timeouts are retried
    /// rather than immediately tearing the worker down.
    pub(crate) async fn begin(&self) -> sqlx::Result<sqlx::Transaction<'static, sqlx::Postgres>> {
        let mut retry = PoolRetry::new(self);
        loop {
            match self.pool.begin().await {
                Ok(tx) => return Ok(tx),
                Err(error) => retry.handle(error).await?,
            }
        }
    }
}

/// Tracks the exponential-backoff state while retrying transient pool-acquire
/// timeouts. See [`SharedState::acquire`].
struct PoolRetry<'a> {
    shared: &'a SharedState,
    retries: u32,
    backoff: Duration,
}

impl<'a> PoolRetry<'a> {
    fn new(shared: &'a SharedState) -> Self {
        Self {
            shared,
            retries: 0,
            backoff: shared.config.pool_acquire_backoff,
        }
    }

    /// Decide what to do after a failed pool operation.
    ///
    /// If the error is a transient [`sqlx::Error::PoolTimedOut`] and the retry
    /// budget is not yet exhausted, this sleeps for the current backoff (while
    /// staying responsive to shutdown) and returns `Ok(())` to signal that the
    /// operation should be retried. Otherwise it returns the error so the
    /// caller propagates it, which escalates to a worker teardown.
    async fn handle(&mut self, error: sqlx::Error) -> sqlx::Result<()> {
        if !matches!(error, sqlx::Error::PoolTimedOut)
            || self.retries >= self.shared.config.pool_acquire_max_retries
        {
            return Err(error);
        }

        self.retries += 1;
        tracing::warn!(
            retries = self.retries,
            max_retries = self.shared.config.pool_acquire_max_retries,
            "timed out acquiring a database connection from the pool; retrying in {}",
            humantime::Duration::from(self.backoff)
        );

        // Remain responsive to shutdown so that a graceful shutdown is not
        // delayed by the full backoff period. If shutdown fires we give up and
        // propagate the error; the worker is coming down anyway.
        let mut shutdown = std::pin::pin!(self.shared.shutdown.wait());
        tokio::select! {
            biased;

            _ = shutdown.as_mut() => return Err(error),
            _ = self.shared.clock.sleep(self.backoff) => ()
        }

        self.backoff = next_backoff(self.backoff, self.shared.config.pool_acquire_max_backoff);
        Ok(())
    }
}

/// Double `backoff`, clamping the result to `max`.
fn next_backoff(backoff: Duration, max: Duration) -> Duration {
    backoff.saturating_mul(2).min(max)
}

/// How long the leader waits before it tries again to wake up suspended tasks
/// that it could not wake up, because their rows were locked or the database
/// returned an error that should go away.
const LEADER_RETRY_DELAY: Duration = Duration::from_millis(250);

/// The longest the leader waits between attempts while the database keeps
/// returning errors. The delay doubles from [`LEADER_RETRY_DELAY`] up to this.
const LEADER_MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

/// How long the leader should sleep before it can wake the task suspended
/// until `wakeup_at`.
///
/// `wake_suspended_tasks` only wakes tasks once `wakeup_at + suspend_margin`
/// has passed, so waking any earlier would not find anything to do.
fn next_wakeup_delay(
    now: DateTime<Utc>,
    wakeup_at: DateTime<Utc>,
    suspend_margin: Duration,
) -> Duration {
    let margin = chrono::Duration::from_std(suspend_margin).unwrap_or(chrono::Duration::MAX);

    wakeup_at
        .signed_duration_since(now)
        .checked_add(&margin)
        .unwrap_or(chrono::Duration::MAX)
        .to_std()
        .unwrap_or(Duration::ZERO)
}

pub(crate) struct SharedMetrics {
    task_spawn: Counter,
    task_suspend: Counter,
    task_complete: Counter,
    task_failed: Counter,
    task_taken: Counter,
    wasm_compile_latency: Histogram,
}

impl SharedMetrics {
    pub fn new() -> Self {
        Self {
            task_spawn: metrics::counter!("durable.task_spawn"),
            task_suspend: metrics::counter!("durable.task_suspend"),
            task_complete: metrics::counter!("durable.task_complete"),
            task_failed: metrics::counter!("durable.task_failed"),
            task_taken: metrics::counter!("durable.task_tasken"),

            wasm_compile_latency: metrics::histogram!("durable.wasm_compile_latency"),
        }
    }
}

pub(crate) struct TaskData {
    pub id: i64,
    pub name: String,
    pub created_at: DateTime<Utc>,
    pub wasm: i64,
    pub data: Json<Box<RawValue>>,
}

pub struct WorkerBuilder {
    config: Config,
    pool: sqlx::PgPool,
    event_source: Option<Box<dyn EventSource>>,
    client: Option<reqwest::Client>,
    wasmtime_config: Option<wasmtime::Config>,
    plugins: Vec<Box<dyn Plugin>>,
    scheduler: Option<Arc<dyn crate::scheduler::Scheduler>>,
    clock: Option<Arc<dyn crate::clock::Clock>>,
    entropy: Option<Arc<dyn crate::entropy::Entropy>>,
    migrate: bool,
    validate: bool,
}

impl WorkerBuilder {
    pub fn new(pool: sqlx::PgPool) -> Self {
        Self {
            config: Config::default(),
            pool,
            event_source: None,
            client: None,
            wasmtime_config: None,
            plugins: vec![Box::new(DurablePlugin)],
            scheduler: None,
            clock: None,
            entropy: None,
            migrate: false,
            validate: true,
        }
    }

    pub fn config(mut self, config: Config) -> Self {
        self.config = config;
        self
    }

    pub fn client(mut self, client: reqwest::Client) -> Self {
        self.client = Some(client);
        self
    }

    pub fn wasmtime_config(mut self, config: wasmtime::Config) -> Self {
        self.wasmtime_config = Some(config);
        self
    }

    /// Add a new API plugin to the runtime.
    pub fn plugin(mut self, plugin: Box<dyn Plugin>) -> Self {
        self.plugins.push(plugin);
        self
    }

    /// Set a custom event source for receiving PostgreSQL LISTEN/NOTIFY
    /// events.
    ///
    /// In production, the default [`PgEventSource`] is used, which connects
    /// to PostgreSQL and listens on the `durable:*` channels. In deterministic
    /// simulation testing, provide an event source that controls when and
    /// whether notifications are delivered, and can simulate connection loss
    /// via [`Event::Lagged`].
    pub fn event_source(mut self, event_source: Box<dyn EventSource>) -> Self {
        self.event_source = Some(event_source);
        self
    }

    /// Set a custom scheduler for controlling component interleaving.
    ///
    /// In production, the default [`NoopScheduler`](crate::NoopScheduler) is
    /// used. In deterministic simulation testing, provide a scheduler that
    /// gates each component behind a permit to control execution order.
    pub fn scheduler(mut self, scheduler: Arc<dyn crate::scheduler::Scheduler>) -> Self {
        self.scheduler = Some(scheduler);
        self
    }

    /// Set a custom clock for controlling the runtime's view of time.
    ///
    /// In production, the default [`SystemClock`](crate::SystemClock) is used.
    /// In deterministic simulation testing, provide a clock that returns
    /// controlled values.
    pub fn clock(mut self, clock: Arc<dyn crate::clock::Clock>) -> Self {
        self.clock = Some(clock);
        self
    }

    /// Set a custom entropy source for controlling randomness.
    ///
    /// In production, the default [`SystemEntropy`](crate::SystemEntropy) is
    /// used. In deterministic simulation testing, provide an entropy source
    /// backed by a seeded RNG.
    pub fn entropy(mut self, entropy: Arc<dyn crate::entropy::Entropy>) -> Self {
        self.entropy = Some(entropy);
        self
    }

    /// Whether the database should be automatically migrated on runner startup
    /// if the schema version in the database differs from what we expect.
    ///
    /// If true, this will attempt to migrate the database during the
    /// [`WorkerBuilder::build`] call. Otherwise, this will error if the
    /// database version does not match the worker version.
    ///
    /// This is a low-effort way to ensure that the database is always as
    /// expected when running with a single worker. It is not recommended to use
    /// in a larger cluster.
    ///
    /// Note that automatic migrations will never revert previous migrations,
    /// this means that if you downgrade the runner then it will fail to start
    /// until a manual database revert is performed.
    ///
    /// This is false by default.
    pub fn migrate(mut self, migrate: bool) -> Self {
        self.migrate = migrate;
        self
    }

    /// Validate that the database matches what this worker needs.
    pub fn validate_database(mut self, validate: bool) -> Self {
        self.validate = validate;
        self
    }

    pub async fn build(self) -> anyhow::Result<Worker> {
        let migrator = crate::migrate::Migrator::new();
        let mut conn = self.pool.acquire().await?;
        if self.migrate {
            let options = crate::migrate::Options {
                target: migrator.latest(),
                transaction_mode: durable_migrate::TransactionMode::Single,
                ..Default::default()
            };

            migrator
                .migrate(&mut conn, &options)
                .await
                .context("failed to migrate the database")?;
        } else if self.validate {
            let version = migrator
                .read_database_version(&mut conn)
                .await?
                .unwrap_or(0);
            let latest = migrator.latest_version();

            if version != latest {
                anyhow::bail!(
                    "database version does not match that required by this durable worker \
                     (expected {latest}, got {version} instead)"
                )
            }
        }
        drop(conn);

        let shared = Arc::new(SharedState {
            shutdown: ShutdownFlag::new(),
            client: self.client.unwrap_or_default(),
            notifications: broadcast::channel(128).0,
            notification_resync: broadcast::channel(1).0,
            scheduler: self
                .scheduler
                .unwrap_or_else(|| Arc::new(crate::scheduler::NoopScheduler)),
            clock: self
                .clock
                .unwrap_or_else(|| Arc::new(crate::clock::SystemClock)),
            entropy: self
                .entropy
                .unwrap_or_else(|| Arc::new(crate::entropy::SystemEntropy)),
            leader: Mailbox::new(-1),
            suspend: Notify::new(),
            cache: Mutex::new(uluru::LRUCache::new()),
            compile_sema: Semaphore::new(self.config.max_concurrent_compilations),
            storage: Arc::new(crate::storage::PgStorage::new(self.pool.clone())),
            pool: self.pool,
            config: self.config,
            plugins: self.plugins,
            metrics: SharedMetrics::new(),
        });

        let config = self.wasmtime_config.unwrap_or_else(|| {
            let mut config = wasmtime::Config::new();
            config.wasm_backtrace_details(wasmtime::WasmBacktraceDetails::Enable);
            config.cranelift_opt_level(wasmtime::OptLevel::Speed);
            config.debug_info(true);
            config
        });

        let engine = wasmtime::Engine::new(&config)?;
        let event_source = match self.event_source {
            Some(source) => source,
            None => Box::new(PgEventSource::new(&shared.pool).await?),
        };

        Ok(Worker {
            shared,
            engine,
            event_source,

            // A worker id of -1 should never overlap with an existing worker
            // id.
            worker_id: -1,
            tasks: JoinSet::new(),
            blocked: false,
            claim_retry: None,

            active_tasks: metrics::gauge!("durable.active_tasks"),
        })
    }
}

#[derive(Clone)]
pub struct WorkerHandle {
    shared: Arc<SharedState>,
}

impl WorkerHandle {
    /// Tell the [`Worker`] to shut down.
    ///
    /// Future calls to [`Worker::run`] will continue to shut down immediately
    /// until the flag is cleared by calling [`reset`].
    ///
    /// [`reset`]: WorkerHandle::reset
    pub fn shutdown(&self) {
        self.shared.shutdown.raise();
    }

    /// Reset the handle and allow future calls to [`Worker::run`] to process
    /// workflow tasks.
    pub fn reset(&self) {
        self.shared.shutdown.reset();
    }
}

/// When to next retry claiming tasks whose rows were locked.
#[derive(Copy, Clone, Debug)]
struct ClaimRetry {
    at: DateTime<Utc>,
    backoff: Duration,
}

impl ClaimRetry {
    const MIN_BACKOFF: Duration = Duration::from_millis(50);
    const MAX_BACKOFF: Duration = Duration::from_secs(1);

    /// Schedule the next retry, backing off if `prev` was also a retry.
    fn next(prev: Option<Self>, now: DateTime<Utc>) -> Self {
        let backoff = match prev {
            // An event caused this claim before the retry was due, so the retry
            // stays where it is.
            Some(prev) if now < prev.at => return prev,
            Some(prev) => (prev.backoff * 2).min(Self::MAX_BACKOFF),
            None => Self::MIN_BACKOFF,
        };

        Self {
            at: now + backoff,
            backoff,
        }
    }

    /// How long to wait until the retry is due.
    ///
    /// This never exceeds the backoff, even if the clock goes backwards.
    fn delay(&self, now: DateTime<Utc>) -> Duration {
        (self.at - now)
            .to_std()
            .unwrap_or_default()
            .min(self.backoff)
    }
}

struct ProgramCache {
    id: i64,
    value: Arc<Cached<Component, ClonableAnyhowError>>,
}

pub struct Worker {
    shared: Arc<SharedState>,
    engine: wasmtime::Engine,
    event_source: Box<dyn EventSource>,

    worker_id: i64,
    tasks: JoinSet<()>,
    blocked: bool,

    /// Set when the last claim skipped a task because its row was locked.
    claim_retry: Option<ClaimRetry>,

    /// A metric tracking how many tasks are currently active on this worker.
    active_tasks: Gauge,
}

impl Worker {
    pub fn handle(&self) -> WorkerHandle {
        WorkerHandle {
            shared: self.shared.clone(),
        }
    }

    pub async fn run(&mut self) -> anyhow::Result<()> {
        let mut conn = self.shared.acquire().await?;
        self.worker_id = self
            .shared
            .storage
            .insert_worker(&mut conn, self.shared.clock.now())
            .await?;
        drop(conn);

        tracing::info!("durable worker id is {}", self.worker_id);

        self.shared
            .scheduler
            .notify(ScheduleEvent::WorkerRegistered {
                worker_id: self.worker_id,
            });

        self.load_leader_id().await?;

        let worker_id = self.worker_id;
        let heartbeat = Self::heartbeat(self.shared.clone(), self.worker_id)
            .instrument(tracing::info_span!("heartbeat"));
        let validate = Self::validate_workers(self.shared.clone(), self.worker_id)
            .instrument(tracing::info_span!("validate_workers"));
        let leader = Self::leader(self.shared.clone(), self.worker_id)
            .instrument(tracing::info_span!("leader"));
        let cleanup = Self::task_cleanup(self.shared.clone(), self.worker_id)
            .instrument(tracing::info_span!("task_cleanup"));
        let stuck_notify = Self::stuck_notify(self.shared.clone(), self.worker_id)
            .instrument(tracing::info_span!("stuck_notify"));
        let process = self
            .process_events()
            .instrument(tracing::info_span!("process"));

        let span = tracing::info_span!("worker", id = worker_id);
        // We want to run these all in the same tokio task so that if it has
        // problems then the heartbeat will fail.
        //
        // Spawned tasks are put into their own joinset because running
        // everything in a single task is not reasonable.
        let (heartbeat, validate, leader, process, cleanup, stuck_notify) =
            (heartbeat, validate, leader, process, cleanup, stuck_notify)
                .join()
                .instrument(span.clone())
                .await;

        span.in_scope(|| {
            tracing::info!("deleting worker database entry");
        });
        let result = async {
            let mut conn = self.shared.pool.acquire().await?;
            self.shared
                .storage
                .delete_worker(&mut conn, self.worker_id)
                .await
        }
        .await
        .context("failed to delete the worker entry from the database");

        self.shared.scheduler.notify(ScheduleEvent::WorkerDeleted {
            worker_id: self.worker_id,
        });

        self.tasks.abort_all();

        process?;
        validate?;
        heartbeat?;
        leader?;
        cleanup?;
        stuck_notify?;
        result?;

        Ok(())
    }

    /// This task is responsible for keeping the heartbeat up to date.
    async fn heartbeat(shared: Arc<SharedState>, worker_id: i64) -> anyhow::Result<()> {
        let _guard = ShutdownGuard::new(&shared.shutdown);
        let mut shutdown = std::pin::pin!(shared.shutdown.wait());
        let mut sleep_duration = Duration::ZERO;

        'outer: loop {
            tokio::select! {
                biased;

                _ = shutdown.as_mut() => break 'outer,
                _ = shared.clock.sleep(sleep_duration) => ()
            }

            let _guard = shared
                .scheduler
                .acquire(SchedulerComponent::Heartbeat { worker_id })
                .await;

            let mut conn = shared.acquire().await?;
            let alive = shared
                .storage
                .heartbeat_worker(&mut conn, worker_id, shared.clock.now())
                .await?;
            drop(conn);

            // Our record is gone from the database. This means that some other
            // worker determined that we were inactive.
            //
            // We should shutdown and then (optionally) restart with a new
            // worker id.
            if !alive {
                shared.shutdown.raise();
                anyhow::bail!("worker entry was deleted from the database");
            }

            let mut interval = shared.config.heartbeat_interval;
            let jitter = shared.entropy.random_range(0..(interval / 4).as_nanos());
            interval -= Duration::from_nanos(jitter as u64);

            sleep_duration = interval;
        }

        Ok(())
    }

    /// This task is responsible for periodically validating that all workers in
    /// the table are still live.
    async fn validate_workers(shared: Arc<SharedState>, worker_id: i64) -> anyhow::Result<()> {
        // When detecting whether workers are live we want two main things:
        // - Dead workers should be removed promptly, as soon as they fail to
        //   update their heartbeat within the requested interval.
        // - We would like to avoid having the database melt down when there are
        //   a few workers.
        //
        // Explicitly out of consideration is working well when there are 1000+
        // workers.
        //
        // How we do things here is that we order workers by id, each worker
        // looks at the one just in front of it and schedules a liveness
        // check for just after that worker would expire. The worker
        // with the oldest ID is then responsible for checking the one
        // with the newest ID.

        let _guard = ShutdownGuard::new(&shared.shutdown);
        let mut shutdown = std::pin::pin!(shared.shutdown.wait());
        let mut sleep_duration = Duration::ZERO;

        let mut following: Option<i64> = None;

        'outer: loop {
            tokio::select! {
                biased;

                _ = shutdown.as_mut() => break 'outer,
                _ = shared.clock.sleep(sleep_duration) => ()
            }

            let _guard = shared
                .scheduler
                .acquire(SchedulerComponent::ValidateWorkers { worker_id })
                .await;

            let mut tx = shared.begin().await?;
            let timeout = shared.config.heartbeat_timeout.into_pg_interval();

            let mut result = if let Some(following) = following.take() {
                shared
                    .storage
                    .delete_following_expired_worker(
                        &mut tx,
                        following,
                        timeout,
                        shared.clock.now(),
                    )
                    .await?
            } else {
                Default::default()
            };

            if result.rows_affected() > 0 {
                result.extend(std::iter::once(
                    shared
                        .storage
                        .delete_other_expired_workers(
                            &mut tx,
                            worker_id,
                            timeout,
                            shared.clock.now(),
                        )
                        .await?,
                ));

                tracing::debug!(
                    target: "durable_runtime::validate_workers",
                    "deleted {} expired workers",
                    result.rows_affected()
                );
            }

            // Select either the next worker in sequence, or the newest id in
            // the sequence.
            let record = shared
                .storage
                .next_worker_in_sequence(&mut tx, worker_id)
                .await?;

            tx.commit().await?;

            let interval;
            if let Some(record) = record {
                tracing::trace!(
                    target: "durable_runtime::validate_workers",
                    "following worker {}",
                    record.id
                );

                following = Some(record.id);

                let expires =
                    record.heartbeat_at + shared.config.heartbeat_timeout + Duration::from_secs(1);
                interval = (expires - shared.clock.now()).to_std().unwrap_or_default();
            } else {
                interval = shared.config.heartbeat_interval;
            }

            tracing::trace!(
                target: "durable_runtime::validate_workers",
                "sleeping for {}s",
                interval.as_secs_f32()
            );

            sleep_duration = interval;
        }

        Ok(())
    }

    async fn leader(shared: Arc<SharedState>, worker_id: i64) -> anyhow::Result<()> {
        let _guard = ShutdownGuard::new(&shared.shutdown);
        let mut shutdown = std::pin::pin!(shared.shutdown.wait());

        let mut sleep_duration = Duration::ZERO;
        let mut retry_delay = LEADER_RETRY_DELAY;
        let mut leader_id = shared.leader.get();
        let mut leader_stream = std::pin::pin!(shared.leader.stream());

        tracing::info!("cluster leader is {}", leader_id);

        'outer: loop {
            tokio::select! {
                biased;

                _ = shutdown.as_mut() => break 'outer,
                id = leader_stream.as_mut().next() => {
                    tracing::info!("cluster leader is now {id}");
                    leader_id = id
                },
                _ = shared.suspend.notified(), if leader_id == worker_id => (),
                _ = shared.clock.sleep(sleep_duration) => ()
            }

            if leader_id != worker_id {
                sleep_duration = Duration::from_secs(3600);
                continue;
            }

            let _guard = shared
                .scheduler
                .acquire(SchedulerComponent::Leader { worker_id })
                .await;

            let mut conn = shared.acquire().await?;

            // Note that we include the task id in the subquery ORDER BY clause
            // so that postgresql is forced to evaluate it for each
            // row.
            //
            // If we don't do that all the rows here get the same random number.
            let wake_time = shared.clock.now();
            let result = async {
                let result = shared
                    .storage
                    .wake_suspended_tasks(
                        &mut conn,
                        shared.config.suspend_margin.into_pg_interval(),
                        wake_time,
                    )
                    .await?;
                let wakeup_at = shared.storage.next_wakeup_at(&mut conn).await?;

                Ok::<_, sqlx::Error>((result, wakeup_at))
            }
            .await;

            let (result, wakeup_at) = match result {
                Ok(result) => {
                    retry_delay = LEADER_RETRY_DELAY;
                    result
                }
                // The leader going down takes the whole worker with it, so
                // errors from these queries that are not the leader's fault
                // are retried instead.
                Err(error) if is_transient_sqlx_error(&error) => {
                    tracing::warn!(
                        "failed to wake suspended tasks, will retry in {}: {error}",
                        humantime::Duration::from(retry_delay)
                    );
                    sleep_duration = retry_delay;
                    retry_delay = next_backoff(retry_delay, LEADER_MAX_RETRY_DELAY);
                    continue;
                }
                Err(error) => return Err(error.into()),
            };

            let count = result.rows_affected();
            if count > 0 {
                tracing::info!("woke up {count} tasks");
                shared.scheduler.notify(ScheduleEvent::TasksWoken { count });
            }

            let delay = match wakeup_at {
                // This task was due when we woke up tasks above but it is still
                // suspended, so its row was locked and it was skipped. Whoever
                // holds the lock is most likely waking the task up, but check
                // again soon in case they are not.
                Some(wakeup_at)
                    if next_wakeup_delay(wake_time, wakeup_at, shared.config.suspend_margin)
                        .is_zero() =>
                {
                    LEADER_RETRY_DELAY
                }
                Some(wakeup_at) => {
                    next_wakeup_delay(shared.clock.now(), wakeup_at, shared.config.suspend_margin)
                }
                None => Duration::from_secs(60),
            };

            sleep_duration = delay;
        }

        Ok(())
    }

    /// This task is responsible for deleting entries for old tasks.
    async fn task_cleanup(shared: Arc<SharedState>, worker_id: i64) -> anyhow::Result<()> {
        let cleanup_age = match shared.config.cleanup_age {
            Some(cleanup_age) => cleanup_age,
            None => {
                shared.shutdown.wait().await;
                return Ok(());
            }
        };

        let _guard = ShutdownGuard::new(&shared.shutdown);
        let mut shutdown = std::pin::pin!(shared.shutdown.wait());

        let mut leader_id = shared.leader.get();
        let mut leader_stream = std::pin::pin!(shared.leader.stream());

        let mut interval = tokio::time::interval(Duration::from_secs(3600));
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

        'outer: loop {
            tokio::select! {
                biased;

                _ = shutdown.as_mut() => break 'outer,
                _ = interval.tick(), if leader_id == worker_id => (),
                new_leader = leader_stream.as_mut().next() => {
                    leader_id = new_leader;
                    continue 'outer;
                }
            }

            let _guard = shared
                .scheduler
                .acquire(SchedulerComponent::TaskCleanup { worker_id })
                .await;

            let limit = shared.config.cleanup_batch_limit as i64;
            let interval = cleanup_age.into_pg_interval();
            let mut conn = match shared.pool.acquire().await {
                Ok(conn) => conn,
                Err(e) => {
                    tracing::warn!("failed to acquire a connection to perform task cleanup: {e}");
                    continue;
                }
            };

            // We do cleanup
            loop {
                let result = shared
                    .storage
                    .cleanup_old_tasks(&mut conn, interval, limit)
                    .await;

                match result {
                    Ok(result) if result.rows_affected() < limit as u64 => break,
                    Ok(_) => (),
                    Err(e) => {
                        tracing::error!("failed to clean up old durable tasks: {e}");
                        break;
                    }
                }
            }
        }

        Ok(())
    }

    /// This task is responsible for re-activating any workers that get stuck.
    async fn stuck_notify(shared: Arc<SharedState>, worker_id: i64) -> anyhow::Result<()> {
        let _guard = ShutdownGuard::new(&shared.shutdown);
        let mut shutdown = std::pin::pin!(shared.shutdown.wait());

        let mut leader_id = shared.leader.get();
        let mut leader_stream = std::pin::pin!(shared.leader.stream());

        let mut interval = tokio::time::interval(Duration::from_secs(600));
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

        'outer: loop {
            tokio::select! {
                biased;

                _ = shutdown.as_mut() => break 'outer,
                _ = interval.tick(), if leader_id == worker_id => (),
                new_leader = leader_stream.as_mut().next() => {
                    leader_id = new_leader;
                    continue 'outer;
                }
            }

            let _guard = shared
                .scheduler
                .acquire(SchedulerComponent::StuckNotify { worker_id })
                .await;

            let mut conn = match shared.pool.acquire().await {
                Ok(conn) => conn,
                Err(e) => {
                    tracing::warn!("failed to acquire a connection to send notifications: {e}");
                    continue;
                }
            };

            let result = shared.storage.unwedge_stuck_notifications(&mut conn).await;

            match result {
                Ok(res) if res.rows_affected() != 0 => {
                    tracing::warn!(
                        count = res.rows_affected(),
                        "unwedged tasks with stuck notifications"
                    );
                }
                Ok(_) => (),
                Err(e) => tracing::error!("failed to notify stuck tasks: {e}"),
            }
        }

        Ok(())
    }

    async fn process_events(&mut self) -> anyhow::Result<()> {
        let shutdown = self.shared.shutdown.clone();
        let _guard = ShutdownGuard::new(&shutdown);
        let mut shutdown = std::pin::pin!(shutdown.wait());
        let (tx, mut rx) = tokio::sync::mpsc::channel::<i64>(1024);

        self.spawn_new_tasks(&tx).await?;
        self.load_leader_id().await?;

        let clock = self.shared.clock.clone();

        'outer: loop {
            let retry_delay = self
                .claim_retry
                .map(|retry| retry.delay(clock.now()))
                .unwrap_or_default();

            let event = tokio::select! {
                biased;

                _ = shutdown.as_mut() => break 'outer,
                _ = self.tasks.join_next(), if !self.tasks.is_empty() => LoopEvent::TaskComplete,
                id = rx.recv() => LoopEvent::TaskFailed(id.expect("failed task channel closed unexpectedly")),
                _ = clock.sleep(retry_delay), if self.claim_retry.is_some() => LoopEvent::RetryClaim,
                event = self.event_source.next() => LoopEvent::Event(event?),
            };

            // Clean up any tasks that have completed already.
            let mut completed = matches!(event, LoopEvent::TaskComplete);
            while self.tasks.try_join_next().is_some() {
                completed = true;
            }

            let _guard = self
                .shared
                .scheduler
                .acquire(SchedulerComponent::ProcessEvents {
                    worker_id: self.worker_id,
                })
                .await;

            // This needs to happen no matter which event we got. The tasks
            // cleaned up above don't get a TaskComplete event of their own.
            if completed && self.blocked {
                self.spawn_new_tasks(&tx).await?;
            }

            let event = match event {
                LoopEvent::Event(event) => event,
                LoopEvent::TaskComplete => continue,
                LoopEvent::RetryClaim => {
                    self.spawn_new_tasks(&tx).await?;
                    continue;
                }
                LoopEvent::TaskFailed(id) => {
                    let mut failed = vec![id];

                    let mut count = 0;
                    while let Ok(id) = rx.try_recv() {
                        failed.push(id);

                        count += 1;
                        if count > 1024 {
                            break;
                        }
                    }

                    let mut conn = self.shared.acquire().await?;
                    self.shared
                        .storage
                        .reset_failed_tasks(&mut conn, &failed, self.worker_id)
                        .await?;

                    continue;
                }
            };

            match event {
                Event::Notification(notif) => {
                    let _ = self.shared.notifications.send(notif);
                }
                // Check if the task is scheduled to another worker. Don't do
                // anything in that case.
                Event::Task(event::Task {
                    running_on: Some(id),
                    ..
                }) if id != self.worker_id => (),
                Event::Task(_) => self.spawn_new_tasks(&tx).await?,
                Event::TaskSuspend(_) => {
                    self.shared.suspend.notify_waiters();
                }

                Event::Worker(event::Worker { worker_id }) => {
                    let leader_id = self.shared.leader.get();
                    match leader_id {
                        id if id == worker_id => (),
                        -1 => (),
                        _ => continue,
                    }

                    self.load_leader_id().await?;
                }

                // We don't know what we missed so do everything.
                Event::Lagged => {
                    let _ = self.shared.notification_resync.send(());
                    self.spawn_new_tasks(&tx).await?;
                    self.load_leader_id().await?;
                    self.shared.suspend.notify_waiters();
                }
            }
        }

        Ok(())
    }

    async fn load_leader_id(&mut self) -> anyhow::Result<()> {
        let mut conn = self.shared.acquire().await?;
        let record = self.shared.storage.load_leader_id(&mut conn).await?;
        drop(conn);

        let new_leader = record.unwrap_or(-1);

        self.shared.leader.store(new_leader);
        self.shared
            .scheduler
            .notify(ScheduleEvent::LeaderChanged { new_leader });

        Ok(())
    }

    /// Spawn all new tasks that are scheduled on this server and also those
    /// that aren't scheduled on any server.
    async fn spawn_new_tasks(&mut self, failure: &mpsc::Sender<i64>) -> anyhow::Result<()> {
        let max_tasks = self.shared.config.max_tasks;
        let allowed = max_tasks.saturating_sub(self.tasks.len());
        if allowed == 0 {
            // We are blocked, so a task completing will trigger the next claim.
            self.claim_retry = None;
            return Ok(());
        }

        let _guard = self
            .shared
            .scheduler
            .acquire(SchedulerComponent::SpawnTasks {
                worker_id: self.worker_id,
            })
            .await;

        let mut tx = self.shared.begin().await?;
        let tasks = self
            .shared
            .storage
            .claim_tasks(&mut tx, self.worker_id, allowed as i64)
            .await?;

        if tasks.len() + self.tasks.len() >= max_tasks {
            self.shared
                .storage
                .release_owned_ready_tasks(&mut tx, self.worker_id)
                .await?;

            self.blocked = true;
            self.claim_retry = None;
        } else if self
            .shared
            .storage
            .has_claimable_tasks(&mut tx, self.worker_id)
            .await?
        {
            // There was room for more tasks but some were left behind. Unless
            // they only just became ready, that means their rows were locked by
            // another transaction. That transaction may not emit an event when
            // it commits: for example, inserting a notification for a task that
            // is already ready still locks its row. We have already used up the
            // event for the task becoming ready so nothing else would tell us
            // to look again.
            self.claim_retry = Some(ClaimRetry::next(self.claim_retry, self.shared.clock.now()));
        } else {
            self.claim_retry = None;
        }

        tx.commit().await?;

        if !tasks.is_empty() {
            tracing::debug!("launching {} tasks", tasks.len());
        }

        for task in &tasks {
            self.shared.scheduler.notify(ScheduleEvent::TaskClaimed {
                worker_id: self.worker_id,
                task_id: task.id,
            });
        }

        for task in tasks {
            let shared = self.shared.clone();
            let engine = self.engine.clone();
            let worker_id = self.worker_id;
            let failures = failure.clone();

            let task_id = task.id;
            tracing::trace!(
                target: "durable_runtime::worker::spawn_new_tasks",
                id = task_id,
                "launching task {}", task.name
            );

            let active_tasks = self.active_tasks.clone();
            let future = async move {
                let _guard = MetricSpan::enter(active_tasks);
                let task_id = task.id;
                if let Err(e) = Self::run_task(shared, engine, task, worker_id)
                    .instrument(tracing::info_span!("task", task_id))
                    .await
                {
                    tracing::error!(task_id, "worker task exited with an error: {e}");

                    // An error here means we are already shutting down and
                    // normal shutdown recovery should take
                    // care of any remaining tasks.
                    let _ = failures.send(task_id).await;
                }
            };

            cfg_if! {
                if #[cfg(all(tokio_unstable, feature = "tokio-console"))] {
                    self.tasks
                        .build_task()
                        .name(&format!("task {}", task_id))
                        .spawn(future)
                        .context("failed to spawn task on the joinset")?;
                } else {
                    self.tasks.spawn(future);
                }
            }
        }

        Ok(())
    }

    async fn run_task(
        shared: Arc<SharedState>,
        engine: wasmtime::Engine,
        task: TaskData,
        worker_id: i64,
    ) -> anyhow::Result<()> {
        let task_id = task.id;

        shared.metrics.task_spawn.increment(1);

        // We are using the loop here to do some early breaks.
        #[allow(clippy::never_loop)]
        let status = loop {
            let future = Self::run_task_impl(shared.clone(), engine, task, worker_id);
            break match AssertUnwindSafe(future).catch_unwind().await {
                Ok(Ok(status)) => status,
                Ok(Err(error)) => {
                    match find_sqlx_error(&error) {
                        Some(sqlx::Error::PoolClosed) => {
                            // Nothing we can do, since we can't make database
                            // queries.
                            break TaskStatus::Suspend;
                        }
                        // These errors are external to the runtime and should
                        // usually be resolvable if the workflow is retried
                        // somewhere else at a later point in time.
                        //
                        // This should also help to reduce the number of
                        // workflow aborts that are "not the fault" of the
                        // workflow itself. These will (eventually) instead
                        // get turned into worker errors, which can be handled
                        // at a higher level.
                        Some(error) if is_transient_sqlx_error(error) => {
                            tracing::warn!(
                                task_id,
                                "task hit a transient database error and will be retried: {error}"
                            );

                            // Attempt to reset the task state so it can be
                            // picked up again.
                            //
                            // If this fails then the task failure gets reported
                            // to the main event
                            // loop which can ensure it gets retried.
                            let mut conn = shared.pool.acquire().await?;
                            shared
                                .storage
                                .reset_task_for_retry(&mut conn, task_id, worker_id)
                                .await?;

                            break TaskStatus::Suspend;
                        }
                        _ => (),
                    }

                    if is_event_conflict(&error) {
                        // Another execution of this task recorded the same
                        // event first. That happens when a worker misses its
                        // heartbeats, its row is deleted, and we claim the
                        // task while its execution is still running. Neither
                        // execution did anything wrong, so start over from the
                        // recorded events if we still own the task.
                        let mut conn = shared.pool.acquire().await?;
                        let result = shared
                            .storage
                            .reset_task_for_retry(&mut conn, task_id, worker_id)
                            .await?;

                        if result.rows_affected() == 0 {
                            break TaskStatus::NotScheduledOnWorker;
                        }

                        break TaskStatus::Suspend;
                    }

                    let message = format!("{error:?}\n");

                    let result = async {
                        let mut conn = shared.pool.acquire().await?;
                        shared
                            .storage
                            .insert_log(&mut conn, task_id, LOG_ERROR_INDEX, &message)
                            .await
                    }
                    .await;

                    if let Err(e) = result {
                        tracing::error!("failed to save error logs to the database: {e}");
                    }

                    TaskStatus::ExitFailure
                }
                Err(payload) => {
                    let message: &str = if let Some(message) = payload.downcast_ref::<String>() {
                        message
                    } else if let Some(message) = payload.downcast_ref::<&str>() {
                        message
                    } else {
                        "Box<dyn Any>"
                    };

                    tracing::error!("task {task_id} panicked: {message}");

                    let result = async {
                        let mut conn = shared.pool.acquire().await?;
                        shared
                            .storage
                            .insert_log(
                                &mut conn,
                                task_id,
                                LOG_PANIC_INDEX,
                                &format!("task panicked: {message}\n"),
                            )
                            .await
                    }
                    .await;

                    if let Err(e) = result {
                        tracing::error!("failed to save error logs to the database: {e}");
                    }

                    TaskStatus::ExitFailure
                }
            };
        };

        // The final writes below only apply if we still own the task. If
        // another worker has claimed it in the meantime then we treat it as
        // having been taken from us.
        let status = match status {
            TaskStatus::ExitSuccess => {
                let mut conn = shared.pool.acquire().await?;
                let result = shared
                    .storage
                    .mark_task_complete(&mut conn, task_id, worker_id)
                    .await?;

                if result.rows_affected() == 0 {
                    TaskStatus::NotScheduledOnWorker
                } else {
                    TaskStatus::ExitSuccess
                }
            }
            TaskStatus::ExitFailure => {
                let mut conn = shared.pool.acquire().await?;
                let result = shared
                    .storage
                    .mark_task_failed(&mut conn, task_id, worker_id)
                    .await?;

                if result.rows_affected() == 0 {
                    TaskStatus::NotScheduledOnWorker
                } else {
                    TaskStatus::ExitFailure
                }
            }
            status => status,
        };

        match status {
            TaskStatus::NotScheduledOnWorker => {
                tracing::debug!("task {task_id} was taken by another worker");

                // Don't do anything since we no longer own this task.
                shared.metrics.task_taken.increment(1);
            }
            TaskStatus::Suspend => {
                // The task should have set itself to the suspended state before
                // returning this error code. Nothing we need to do here.
                shared.metrics.task_suspend.increment(1);
                shared.scheduler.notify(ScheduleEvent::TaskSuspended {
                    task_id,
                    wakeup_at: None,
                });
            }
            TaskStatus::ExitSuccess => {
                shared.metrics.task_complete.increment(1);
                shared.scheduler.notify(ScheduleEvent::TaskCompleted {
                    task_id,
                    success: true,
                });
            }
            TaskStatus::ExitFailure => {
                shared.metrics.task_failed.increment(1);
                shared.scheduler.notify(ScheduleEvent::TaskCompleted {
                    task_id,
                    success: false,
                });
            }
        }

        tracing::trace!("task exited with status {status:?}");

        Ok(())
    }

    async fn run_task_impl(
        shared: Arc<SharedState>,
        engine: wasmtime::Engine,
        task: TaskData,
        worker_id: i64,
    ) -> anyhow::Result<TaskStatus> {
        use wasmtime::component::*;

        use crate::bindings::Imports;

        // tracing::info!(
        //     target: "durable_runtime::worker::task_launch",
        //     "launching task `{}`", task.name);
        let component = {
            let mut cache = shared.cache.lock().await;

            match cache.find(|entry| entry.id == task.wasm) {
                Some(entry) => entry.value.clone(),
                None => {
                    let cached = Arc::new(Cached::new());

                    cache.insert(ProgramCache {
                        id: task.wasm,
                        value: cached.clone(),
                    });

                    cached
                }
            }
        };

        // Compile the component, but perform request coalescing so that it only
        // happens once. Compiling one is an expensive operation, so if
        let component = component
            .get_or_compute(|| async {
                let mut conn = shared.pool.acquire().await.map_err(anyhow::Error::from)?;
                let wasm = shared
                    .storage
                    .fetch_wasm_blob(&mut conn, task.wasm)
                    .await
                    .map_err(anyhow::Error::from)?;
                drop(conn);

                // If an error occurs then we just allow ourselves to proceed
                // anyway.
                let _permit = shared.compile_sema.acquire().await;

                let start = Instant::now();
                let component = tokio::task::spawn_blocking({
                    let engine = engine.clone();
                    move || Component::new(&engine, &wasm)
                })
                .await
                .context("component compilation panicked")?
                .map_err(anyhow::Error::from)?;

                let elapsed = start.elapsed();
                tracing::debug!(
                    target: "durable_runtime::worker::task_compile",
                    id = task.wasm,
                    "compiling new module took {}",
                    humantime::Duration::from(elapsed)
                );

                shared.metrics.wasm_compile_latency.record(elapsed);

                Ok(component)
            })
            .await
            .map_err(|error| match error {
                // The wrapper around a failed computation does not expose the
                // error as its source, which would hide a database error from
                // the retry handling in `run_task`.
                cache_compute::Error::Computation(error) => anyhow::Error::new(error),
                error => anyhow::Error::new(error),
            })?;

        let events = async {
            let mut conn = shared.pool.acquire().await?;
            shared
                .storage
                .fetch_recorded_events(&mut conn, task.id)
                .await
        }
        .await
        .unwrap_or_default();

        let task_id = task.id;
        let mut task = Task {
            state: TaskState::new(shared.clone(), task, worker_id, events),
            plugins: Default::default(),
            resources: crate::Resources::default(),
        };

        let mut linker = Linker::new(&engine);
        for plugin in shared.plugins.iter() {
            plugin
                .setup(&mut linker, &mut task)
                .map_err(anyhow::Error::from)
                .with_context(|| format!("failed to set up plugin `{}`", plugin.name()))?;
        }

        // linker
        //     .define_unknown_imports_as_traps(&component)
        //     .context("failed to define unknown imports as traps")?;

        let mut store = wasmtime::Store::new(&engine, task);

        let instance = Imports::instantiate_async(&mut store, &component, &linker)
            .await
            .map_err(anyhow::Error::from)
            .context("failed to instantiate the wasm component")?;
        let guest = instance.wasi_cli_run();

        let mut error = None;
        let status = match guest.call_run(&mut store).await {
            Ok(Ok(())) => TaskStatus::ExitSuccess,
            Ok(Err(())) => TaskStatus::ExitFailure,
            Err(e) => {
                let e: anyhow::Error = e.into();
                if let Some(exit) = as_task_exit(&e) {
                    exit
                } else {
                    error = Some(e);
                    TaskStatus::ExitFailure
                }
            }
        };

        if !status.is_final() {
            return Ok(status);
        }

        // Some errors are recoverable. We handle those at up one method so that
        // retries can propagate upwards if recovery fails.
        let error = match error {
            Some(error) if is_recoverable_error(&error) => return Err(error),
            error => error,
        };

        if let Some(txn) = store.data_mut().state.transaction_mut() {
            let index = txn.index();
            let logs = std::mem::take(&mut txn.logs);

            if !logs.is_empty() {
                tracing::debug!(
                    target: "durable::task_log",
                    "task {}: {}",
                    task_id,
                    logs.trim_end()
                );

                let result = async {
                    let mut conn = shared.pool.acquire().await?;
                    shared
                        .storage
                        .insert_log(&mut conn, task_id, index, &logs)
                        .await
                }
                .await;

                if let Err(e) = result {
                    tracing::error!("failed to save remaining logs to the database: {e}");
                }
            }
        }

        if let Some(error) = error {
            let message = format!("{error:?}\n");

            tracing::warn!("task failed to execute with an error: {message}");

            let result = async {
                let mut conn = shared.pool.acquire().await?;
                shared
                    .storage
                    .upsert_log_error(&mut conn, task_id, LOG_ERROR_INDEX, &message)
                    .await
            }
            .await;

            if let Err(e) = result {
                tracing::error!("failed to save error logs to the database: {e}");
            }
        }

        Ok(status)
    }
}

fn as_task_exit(error: &anyhow::Error) -> Option<TaskStatus> {
    error
        .chain()
        .filter_map(|e| e.downcast_ref::<TaskStatus>())
        .copied()
        .next()
}

enum LoopEvent {
    Event(Event),
    TaskComplete,
    TaskFailed(i64),
    /// It is time to retry claiming tasks whose rows were locked.
    RetryClaim,
}

/// Find the first [`sqlx::Error`] in the chain of `error`.
///
/// This also looks inside a [`ClonableAnyhowError`], which is how an error from
/// loading a program is shared between the tasks waiting on it.
fn find_sqlx_error(error: &anyhow::Error) -> Option<&sqlx::Error> {
    error.chain().find_map(|e| {
        if let Some(error) = e.downcast_ref::<sqlx::Error>() {
            return Some(error);
        }

        e.downcast_ref::<ClonableAnyhowError>()
            .and_then(|e| find_sqlx_error(e.inner()))
    })
}

/// Whether `error` comes from the state of the database or the connection to
/// it, and not from anything the task did.
///
/// A task that hits one of these is retried, since running it again later
/// should work.
fn is_transient_sqlx_error(error: &sqlx::Error) -> bool {
    match error {
        sqlx::Error::PoolTimedOut | sqlx::Error::WorkerCrashed | sqlx::Error::Io(_) => true,
        sqlx::Error::Database(error) => error
            .code()
            .is_some_and(|code| is_transient_sqlstate(&code)),
        _ => false,
    }
}

/// Whether a `SQLSTATE` reported by the server describes a failure that is
/// expected to go away if the statement is run again later.
///
/// sqlx reports these as [`sqlx::Error::Database`], even when the server is
/// about to close the connection.
fn is_transient_sqlstate(code: &str) -> bool {
    matches!(
        code,
        // Class 08 is "connection exception". protocol_violation (08P01) is
        // left out, because sending the same statement again would fail the
        // same way.
        "08000" | "08001" | "08003" | "08004" | "08006" | "08007"
            // read_only_sql_transaction, which is what a write gets after
            // the server it is connected to stops being the primary.
            | "25006"
            // serialization_failure
            | "40001"
            // deadlock_detected
            | "40P01"
            // too_many_connections
            | "53300"
            // query_canceled
            | "57014"
            // admin_shutdown, crash_shutdown and cannot_connect_now. These
            // are what a query gets when the server is restarted.
            | "57P01"
            | "57P02"
            | "57P03"
    )
}

/// Whether `error` is a primary key conflict on the `durable.event` or
/// `durable.log` row for a workflow transaction.
///
/// `commit_event_with_log` only inserts these rows while the task is running on
/// the current worker, and it locks the task row so that check cannot use a
/// stale `running_on`. This should therefore no longer happen, but if a stale
/// execution does record an event that the task's owner also tries to record,
/// the owner has lost a race and should retry the task rather than fail it.
fn is_event_conflict(error: &anyhow::Error) -> bool {
    let Some(sqlx::Error::Database(error)) = find_sqlx_error(error) else {
        return false;
    };

    error.is_unique_violation()
        && matches!(
            (error.table(), error.constraint()),
            (Some("event"), Some("event_pkey")) | (Some("log"), Some("log_pkey"))
        )
}

fn is_recoverable_error(error: &anyhow::Error) -> bool {
    if is_event_conflict(error) {
        return true;
    }

    if let Some(error) = find_sqlx_error(error) {
        return matches!(error, sqlx::Error::PoolClosed) || is_transient_sqlx_error(error);
    }

    false
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::{TimeZone, Utc};

    use super::{
        find_sqlx_error, is_recoverable_error, is_transient_sqlstate, next_backoff,
        next_wakeup_delay, ClaimRetry,
    };
    use crate::error::ClonableAnyhowError;

    /// An error from loading a program is shared between the tasks waiting on
    /// it. A database error inside it must still be found, so that those tasks
    /// are retried and not failed.
    #[test]
    fn sqlx_error_is_found_inside_shared_program_error() {
        let shared = ClonableAnyhowError::new(anyhow::Error::from(sqlx::Error::PoolTimedOut));
        let error = anyhow::Error::new(shared);
        assert!(matches!(
            find_sqlx_error(&error),
            Some(sqlx::Error::PoolTimedOut)
        ));
        assert!(is_recoverable_error(&error));

        let inner = anyhow::Error::from(sqlx::Error::WorkerCrashed).context("while loading");
        let error = anyhow::Error::new(ClonableAnyhowError::new(inner)).context("outer");
        assert!(is_recoverable_error(&error));

        let error = anyhow::Error::new(ClonableAnyhowError::new(anyhow::anyhow!("invalid wasm")));
        assert!(!is_recoverable_error(&error));
    }

    #[test]
    fn transient_sqlstates() {
        for code in [
            "08006", "25006", "40001", "40P01", "53300", "57014", "57P01", "57P02", "57P03",
        ] {
            assert!(is_transient_sqlstate(code), "{code} should be transient");
        }

        // protocol_violation, unique_violation, syntax_error,
        // division_by_zero, undefined_table and insufficient_privilege are
        // the fault of whoever ran the query.
        for code in ["08P01", "23505", "42601", "22012", "42P01", "42501"] {
            assert!(
                !is_transient_sqlstate(code),
                "{code} should not be transient"
            );
        }
    }

    #[test]
    fn next_backoff_doubles_until_clamped() {
        let max = Duration::from_secs(30);

        // The backoff doubles on each step...
        assert_eq!(
            next_backoff(Duration::from_secs(1), max),
            Duration::from_secs(2)
        );
        assert_eq!(
            next_backoff(Duration::from_secs(2), max),
            Duration::from_secs(4)
        );
        assert_eq!(
            next_backoff(Duration::from_secs(8), max),
            Duration::from_secs(16)
        );

        // ...up until it reaches the maximum, after which it stays clamped.
        assert_eq!(next_backoff(Duration::from_secs(16), max), max);
        assert_eq!(next_backoff(Duration::from_secs(30), max), max);
        assert_eq!(next_backoff(Duration::from_secs(60), max), max);
    }

    #[test]
    fn next_backoff_does_not_overflow() {
        let max = Duration::from_secs(30);

        // Doubling near the representable maximum must saturate rather than
        // panic, and the clamp still applies.
        assert_eq!(next_backoff(Duration::MAX, max), max);
    }

    #[test]
    fn next_wakeup_delay_waits_for_wakeup_plus_margin() {
        let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let margin = Duration::from_secs(10);

        // A wakeup in the future waits until wakeup_at + suspend_margin.
        assert_eq!(
            next_wakeup_delay(now, now + chrono::Duration::seconds(30), margin),
            Duration::from_secs(40)
        );

        // A wakeup that is due now still has to wait out the margin.
        assert_eq!(next_wakeup_delay(now, now, margin), margin);

        // A wakeup within the margin waits for the remainder of the margin.
        assert_eq!(
            next_wakeup_delay(now, now - chrono::Duration::seconds(4), margin),
            Duration::from_secs(6)
        );

        // A wakeup that has already passed wakeup_at + suspend_margin does not
        // wait at all.
        assert_eq!(
            next_wakeup_delay(now, now - chrono::Duration::seconds(10), margin),
            Duration::ZERO
        );
        assert_eq!(
            next_wakeup_delay(now, now - chrono::Duration::seconds(60), margin),
            Duration::ZERO
        );
    }

    #[test]
    fn claim_retry_backs_off_to_the_maximum() {
        let mut now = Utc::now();
        let mut retry = ClaimRetry::next(None, now);
        assert_eq!(retry.delay(now), ClaimRetry::MIN_BACKOFF);

        for _ in 0..10 {
            let prev = retry;
            now = prev.at;
            retry = ClaimRetry::next(Some(prev), now);
            assert_eq!(
                retry.delay(now),
                (prev.backoff * 2).min(ClaimRetry::MAX_BACKOFF)
            );
        }

        assert_eq!(retry.delay(now), ClaimRetry::MAX_BACKOFF);
    }

    #[test]
    fn claim_retry_is_not_postponed_by_other_claims() {
        let now = Utc::now();
        let retry = ClaimRetry::next(None, now);
        let later = now + ClaimRetry::MIN_BACKOFF / 2;

        assert_eq!(ClaimRetry::next(Some(retry), later).at, retry.at);
    }

    #[test]
    fn claim_retry_delay_is_bounded_when_the_clock_goes_backwards() {
        let now = Utc::now();
        let retry = ClaimRetry::next(None, now);

        assert_eq!(
            retry.delay(now - chrono::Duration::hours(1)),
            ClaimRetry::MIN_BACKOFF
        );
    }
}
