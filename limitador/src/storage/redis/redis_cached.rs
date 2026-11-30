use crate::counter::Counter;
use crate::limit::Limit;
use crate::reservation::ReservationId;
use crate::storage::keys::*;
use crate::storage::local_reservations::{LocalReservationRegistry, ReservationRequest};
use crate::storage::redis::counters_cache::{
    AddError, CachedCounterValue, CountersCache, CountersCacheBuilder,
};
use crate::storage::redis::redis_async::AsyncRedisStorage;
use crate::storage::redis::scripts::{load_scripts, ASYNC_SCRIPTS, BATCH_UPDATE_COUNTERS};
use crate::storage::redis::{
    AsyncRedisConnectionProvider, DEFAULT_BATCH_SIZE, DEFAULT_FLUSHING_PERIOD_SEC,
    DEFAULT_MAX_CACHED_COUNTERS,
};
use crate::storage::{AsyncCounterStorage, Authorization, StorageErr};
use async_trait::async_trait;
use backon::{BackoffBuilder, ExponentialBuilder};
use metrics::gauge;
use redis::aio::ConnectionLike;
use redis::{ErrorKind, RedisError};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{watch, Notify, Semaphore};
use tokio::task::{AbortHandle, JoinHandle};
use tracing::{error, info, info_span, warn, Instrument};

// This is just a first version.
//
// The idea is to improve throughput and latencies by caching the limits and
// counters in memory to reduce the number of accesses to Redis. Every counter
// read/write (`is_within_limits`, `update_counter`, `check`, `check_and_update`) goes through
// this cache - `get_counters`/`delete_counters`/`clear` are the exception, delegating straight
// to the underlying `AsyncRedisStorage` since they're not on the hot request path.
//
// There might be several instances of Limitador accessing the same Redis server
// at the same time. This means that cached values might not reflect updates
// done by other Limitador instances. That's the trade-off this implementation
// makes. In order to reduce the number of Redis queries, it sacrifices some
// rate-limit accuracy. We can go over limits, but the amount can be configured
// by tuning the constants below.
//
// Future improvements:
// - Introduce a mechanism to avoid going to Redis to fetch the same counter
// multiple times when it is not cached.

/// Operations return an error after a terminal flush-worker failure.
/// Await [`AsyncCounterStorage::shutdown`] to drain pending writes before stopping.
/// Lost write replies are logged and discarded without replay; serving continues.
/// Shutdown drains remaining work, not a guarantee that discarded writes reached Redis.
/// Dropping storage cancels the worker without guaranteeing a flush.
/// Shut down before stopping the Tokio runtime serving this storage.
pub struct CachedRedisStorage {
    cached_counters: Arc<CountersCache>,
    async_redis_storage: AsyncRedisStorage,
    state: Arc<StorageState>,
    worker: tokio::sync::Mutex<Option<JoinHandle<()>>>,
    // Local-memory only, not shared across processes - see `LocalReservationRegistry`'s docs.
    // A starting point, matching the accuracy trade-offs this backend already makes for
    // counters themselves; not meant for production multi-replica deployments yet.
    reservations: LocalReservationRegistry,
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum CachedRedisHealth {
    Running,
    /// Admission is closed; accepted work is draining.
    Draining,
    /// Successfully drained and joined.
    Stopped,
    /// The worker or shutdown failed; pending writes may be lost.
    Failed(Arc<StorageErr>),
}

/// Read-only lifecycle subscription; does not keep the worker alive.
#[derive(Clone, Debug)]
pub struct CachedRedisSubscription {
    receiver: watch::Receiver<CachedRedisHealth>,
}

impl CachedRedisSubscription {
    /// Read the latest snapshot without marking any notification as seen.
    pub fn current(&self) -> CachedRedisHealth {
        self.receiver.borrow().clone()
    }

    /// Wait for a change; `None` when closed. Cancel-safe; updates may coalesce.
    pub async fn changed(&mut self) -> Option<CachedRedisHealth> {
        self.receiver.changed().await.ok()?;
        Some(self.receiver.borrow_and_update().clone())
    }
}

#[async_trait]
impl AsyncCounterStorage for CachedRedisStorage {
    async fn shutdown(&self, timeout: Duration) -> Result<(), StorageErr> {
        self.shutdown_worker(timeout).await
    }

    // Read-only: a cache hit is served from the local cache, a cache miss reads the authoritative
    // value live from Redis (see `check_reading_misses`).
    #[tracing::instrument(skip_all)]
    async fn is_within_limits(&self, counter: &Counter, delta: u64) -> Result<bool, StorageErr> {
        let _operation = self.state.enter()?;
        let mut counter = counter.clone();
        Ok(matches!(
            self.check_reading_misses(std::slice::from_mut(&mut counter), delta)
                .await?,
            Authorization::Ok
        ))
    }

    // Cache-backed, same trade-off as `check_and_update`: increments are applied locally and
    // flushed to Redis in the background (`Batcher`/`BATCH_UPDATE_COUNTERS`), rather than
    // written synchronously. This keeps Report/Commit's view of a counter consistent with
    // `check`/`check_and_update`'s, rather than requiring a separate live Redis read to see
    // increments applied through this method.
    #[tracing::instrument(skip_all)]
    async fn update_counter(&self, counter: &Counter, delta: u64) -> Result<(), StorageErr> {
        let _operation = self.state.enter()?;
        self.cached_counters
            .increase_by(counter, delta)
            .await
            .map_err(|error| self.state.explain(error))
    }

    #[tracing::instrument(skip_all)]
    async fn check<'a>(
        &self,
        counters: &mut Vec<Counter>,
        delta: u64,
    ) -> Result<Authorization, StorageErr> {
        let _operation = self.state.enter()?;
        self.check_reading_misses(counters, delta).await
    }

    // Notice that this method does not guarantee 100% accuracy when applying the
    // limits. In order to do so, we'd need to run this whole function
    // atomically, but that'd be too slow.
    // This function trades accuracy for speed.
    #[tracing::instrument(skip_all)]
    async fn check_and_update<'a>(
        &self,
        counters: &mut Vec<Counter>,
        delta: u64,
    ) -> Result<Authorization, StorageErr> {
        let _operation = self.state.enter()?;
        let auth = self.check_assuming_fresh_misses(counters, delta);
        if matches!(auth, Authorization::Ok) {
            for counter in counters.iter() {
                self.cached_counters
                    .increase_by(counter, delta)
                    .await
                    .map_err(|error| self.state.explain(error))?;
            }
        }
        Ok(auth)
    }

    #[tracing::instrument(skip_all)]
    async fn get_counters(
        &self,
        limits: &HashSet<Arc<Limit>>,
    ) -> Result<HashSet<Counter>, StorageErr> {
        let _operation = self.state.enter()?;
        self.async_redis_storage.get_counters(limits).await
    }

    #[tracing::instrument(skip_all)]
    async fn delete_counters(&self, limits: &HashSet<Arc<Limit>>) -> Result<(), StorageErr> {
        let _operation = self.state.enter()?;
        self.async_redis_storage.delete_counters(limits).await
    }

    #[tracing::instrument(skip_all)]
    async fn clear(&self) -> Result<(), StorageErr> {
        let _operation = self.state.enter()?;
        self.async_redis_storage.clear().await
    }

    // Local-memory only (see `LocalReservationRegistry`'s docs): admission is checked against
    // this instance's own cached view of each counter. A cache miss can't just default to 0.
    // Unlike `check_and_update` - which writes on every admitted call, so a wrong guess is
    // reconciled by an acknowledged flush (`apply_remote_delta` folds in whatever Redis has
    // beyond what we last accounted for, not just incremental drift) - `reserve` never writes to
    // this cache, so nothing reconciles a wrong guess afterward. And unlike a read-only `check`,
    // whose decision is discarded, an under-estimate here is admitted as a real hold in
    // `LocalReservationRegistry`, which every subsequent `reserve` call on this counter folds
    // into its own admission math via `outstanding()`, compounding the mistake for up to
    // `ReservationLimits::max_ttl`. Misses are fetched live from Redis instead (the read-only
    // `check` path does the same), in one batched round trip.
    #[tracing::instrument(skip_all)]
    async fn reserve(
        &self,
        counters: &mut Vec<Counter>,
        reservation_id: &ReservationId,
        check_amount: u64,
        hold_amount: u64,
        ttl: Duration,
    ) -> Result<Authorization, StorageErr> {
        let _operation = self.state.enter()?;
        let now = SystemTime::now();

        let mut values_and_window_ttls: Vec<Option<(u64, Duration)>> = counters
            .iter()
            .map(|counter| {
                self.cached_counters
                    .get(counter)
                    .map(|cached| (cached.hits(counter), cached.ttl()))
            })
            .collect();

        let missing: Vec<usize> = values_and_window_ttls
            .iter()
            .enumerate()
            .filter_map(|(i, v)| v.is_none().then_some(i))
            .collect();

        if !missing.is_empty() {
            let missing_counters: Vec<Counter> =
                missing.iter().map(|&i| counters[i].clone()).collect();
            let fetched = self
                .async_redis_storage
                .values_and_window_ttls(&missing_counters)
                .await?;
            for (i, value_ttl) in missing.into_iter().zip(fetched) {
                values_and_window_ttls[i] = Some(value_ttl);
            }
        }

        let values_and_window_ttls: Vec<(u64, Duration)> = values_and_window_ttls
            .into_iter()
            .map(|v| v.expect("every entry was either cached or just fetched"))
            .collect();

        Ok(self.reservations.reserve(
            counters,
            &values_and_window_ttls,
            ReservationRequest {
                reservation_id,
                check_amount,
                hold_amount,
                ttl,
                now,
            },
        ))
    }

    #[tracing::instrument(skip_all)]
    async fn release_reservation(
        &self,
        counters: &[Counter],
        reservation_id: &ReservationId,
    ) -> Result<bool, StorageErr> {
        let _operation = self.state.enter()?;
        Ok(self.reservations.release(counters, reservation_id))
    }
}

impl CachedRedisStorage {
    /// Subscribe before moving storage into a limiter; read `current()` for initial state.
    pub fn subscribe(&self) -> CachedRedisSubscription {
        CachedRedisSubscription {
            receiver: self.state.health.subscribe(),
        }
    }

    async fn shutdown_worker(&self, timeout: Duration) -> Result<(), StorageErr> {
        let mut worker = self.worker.lock().await;
        if let Some(outcome) = self.state.shutdown_outcome() {
            return outcome;
        }
        let Some(task) = worker.as_ref() else {
            return Err(StorageErr::internal(
                "cached Redis worker handle is missing",
            ));
        };
        let abort = task.abort_handle();
        let mut attempt = ShutdownAttempt {
            state: Arc::clone(&self.state),
            counters: Arc::clone(&self.cached_counters),
            abort: abort.clone(),
            armed: true,
        };
        self.state.close_admission();
        self.cached_counters.batcher().start_draining();
        let result = tokio::time::timeout(timeout, async {
            self.state.wait_for_operations().await?;
            self.cached_counters.batcher().finish_draining();
            join_worker(&mut worker).await?;
            self.state.check()
        })
        .await
        .unwrap_or_else(|error| {
            Err(StorageErr::with_source(
                "cached Redis shutdown timed out; pending writes may be lost",
                error,
                false,
            ))
        });

        if let Err(error) = result {
            self.state.stop(error, &self.cached_counters);
            abort.abort();
            // Keep the handle in its slot until joining completes, even if this await is cancelled.
            let _ = join_worker(&mut worker).await;
        }
        let outcome = self.state.check();
        {
            let admission = self
                .state
                .admission
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let _ = self.state.shutdown_result.set(outcome.map_err(Arc::new));
            self.state.publish_health(&admission);
        }
        attempt.armed = false;
        self.state.shutdown_outcome().unwrap_or_else(|| {
            Err(StorageErr::internal(
                "cached Redis shutdown outcome is missing",
            ))
        })
    }

    /// Annotate every counter already present in the local cache with its current
    /// `remaining`/`expires_in`, and track whether `delta` more would keep it within its limit.
    /// Returns the first limited authorization found (if any) and the indices of the counters that
    /// were not present in the cache, left for the caller to resolve. Never mutates the cache.
    fn annotate_cached(
        &self,
        counters: &mut [Counter],
        delta: u64,
    ) -> (Option<Authorization>, Vec<usize>) {
        let mut first_limited = None;
        let mut missing: Vec<usize> = vec![];

        for (idx, counter) in counters.iter_mut().enumerate() {
            match self.cached_counters.get(counter) {
                Some(val) => {
                    if first_limited.is_none() && val.is_limited(counter, delta) {
                        first_limited = Some(Authorization::Limited(
                            counter.limit().name().map(|n| n.to_owned()),
                        ));
                    }
                    // `remaining` reflects the counter's actual current state, not a projection
                    // of `delta` having been applied.
                    counter.set_remaining(val.remaining(counter));
                    // A zero ttl means the previous window has already elapsed even though a
                    // stale entry is still cached - report a fresh full window, the same as a
                    // counter that was never cached at all.
                    let ttl = val.ttl();
                    let ttl = if ttl.is_zero() { counter.window() } else { ttl };
                    counter.set_expires_in(ttl);
                }
                _ => missing.push(idx),
            }
        }

        (first_limited, missing)
    }

    /// Determine whether `delta` more would keep every counter within its limit, annotating each
    /// with its `remaining`/`expires_in`. Cache hits are served from the local cache; cache misses
    /// are read live from Redis in one batched round trip. Reading the authoritative value on a
    /// miss (rather than assuming a fresh counter) avoids admitting an already-exhausted counter
    /// when the local cache is cold. Never mutates the cache.
    async fn check_reading_misses(
        &self,
        counters: &mut [Counter],
        delta: u64,
    ) -> Result<Authorization, StorageErr> {
        let (mut first_limited, missing) = self.annotate_cached(counters, delta);

        if !missing.is_empty() {
            let missing_counters: Vec<Counter> =
                missing.iter().map(|&i| counters[i].clone()).collect();
            let fetched = self
                .async_redis_storage
                .values_and_window_ttls(&missing_counters)
                .await?;
            for (&i, (value, ttl)) in missing.iter().zip(fetched) {
                let counter = &mut counters[i];
                if first_limited.is_none()
                    && counter
                        .max_value()
                        .checked_sub(value.saturating_add(delta))
                        .is_none()
                {
                    first_limited = Some(Authorization::Limited(
                        counter.limit().name().map(|n| n.to_owned()),
                    ));
                }
                counter.set_remaining(counter.max_value().saturating_sub(value));
                let ttl = if ttl.is_zero() { counter.window() } else { ttl };
                counter.set_expires_in(ttl);
            }
        }

        Ok(first_limited.unwrap_or(Authorization::Ok))
    }

    /// Determine whether `delta` more would keep every counter within its limit, annotating each
    /// with its `remaining`/`expires_in`. Cache hits are served from the local cache; a cache miss
    /// is assumed to be a fresh (`0`) counter without reading Redis. This trades accuracy for
    /// speed: an uncached counter that is actually over its limit elsewhere is admitted until the
    /// local cache learns its value. Synchronous - never touches Redis - and never mutates the
    /// cache.
    fn check_assuming_fresh_misses(&self, counters: &mut [Counter], delta: u64) -> Authorization {
        let (mut first_limited, missing) = self.annotate_cached(counters, delta);

        for &i in &missing {
            let counter = &mut counters[i];
            if first_limited.is_none() && counter.max_value().checked_sub(delta).is_none() {
                first_limited = Some(Authorization::Limited(
                    counter.limit().name().map(|n| n.to_owned()),
                ));
            }
            counter.set_remaining(counter.max_value());
            counter.set_expires_in(counter.window());
        }

        first_limited.unwrap_or(Authorization::Ok)
    }

    pub fn builder_with_provider(
        provider: Arc<dyn AsyncRedisConnectionProvider>,
    ) -> CachedRedisStorageProviderBuilder {
        CachedRedisStorageProviderBuilder {
            provider,
            batch_size: DEFAULT_BATCH_SIZE,
            flushing_period: Duration::from_secs(DEFAULT_FLUSHING_PERIOD_SEC),
            max_cached_counters: DEFAULT_MAX_CACHED_COUNTERS,
        }
    }

    fn start_worker(
        provider: Arc<dyn AsyncRedisConnectionProvider>,
        batch_size: usize,
        flushing_period: Duration,
        max_cached_counters: usize,
    ) -> Self {
        let cached_counters = Arc::new(
            CountersCacheBuilder::new()
                .max_cached_counters(max_cached_counters)
                .build(flushing_period),
        );
        let async_redis_storage = AsyncRedisStorage::from_provider(Arc::clone(&provider));
        let state = Arc::new(StorageState::default());
        let worker = spawn_flush_worker(
            provider,
            Arc::clone(&cached_counters),
            Arc::clone(&state),
            Arc::new(AtomicBool::new(false)),
            batch_size,
        );

        Self {
            cached_counters,
            async_redis_storage,
            state,
            worker: tokio::sync::Mutex::new(Some(worker)),
            reservations: LocalReservationRegistry::new(max_cached_counters as u64),
        }
    }
}

fn validate_cache_options(batch_size: usize, max_cached_counters: usize) -> Result<(), RedisError> {
    if batch_size == 0 {
        return Err((
            ErrorKind::InvalidClientConfig,
            "Redis cache batch size must be greater than zero",
        )
            .into());
    }
    if !(1..=Semaphore::MAX_PERMITS).contains(&max_cached_counters) {
        return Err((
            ErrorKind::InvalidClientConfig,
            "Redis cache capacity must be between 1 and the semaphore permit limit",
        )
            .into());
    }
    Ok(())
}

fn flip_partitioned(storage: &AtomicBool, partition: bool) -> bool {
    let we_flipped = storage
        .compare_exchange(!partition, partition, Ordering::Release, Ordering::Acquire)
        .is_ok();
    if we_flipped {
        if partition {
            gauge!("datastore_partitioned").set(1);
            error!("Partition to Redis detected!")
        } else {
            gauge!("datastore_partitioned").set(0);
            warn!("Partition to Redis resolved!");
        }
    }
    we_flipped
}

pub struct CachedRedisStorageProviderBuilder {
    provider: Arc<dyn AsyncRedisConnectionProvider>,
    batch_size: usize,
    flushing_period: Duration,
    max_cached_counters: usize,
}

impl CachedRedisStorageProviderBuilder {
    pub fn batch_size(mut self, batch_size: usize) -> Self {
        self.batch_size = batch_size;
        self
    }

    pub fn flushing_period(mut self, flushing_period: Duration) -> Self {
        self.flushing_period = flushing_period;
        self
    }

    pub fn max_cached_counters(mut self, max_cached_counters: usize) -> Self {
        self.max_cached_counters = max_cached_counters;
        self
    }

    pub fn build(self) -> Result<CachedRedisStorage, StorageErr> {
        validate_cache_options(self.batch_size, self.max_cached_counters)?;
        tokio::runtime::Handle::try_current().map_err(|error| {
            StorageErr::with_source(
                "cached Redis storage requires a Tokio runtime",
                error,
                false,
            )
        })?;
        Ok(CachedRedisStorage::start_worker(
            self.provider,
            self.batch_size,
            self.flushing_period,
            self.max_cached_counters,
        ))
    }

    pub async fn build_with_preloaded_scripts(self) -> Result<CachedRedisStorage, StorageErr> {
        validate_cache_options(self.batch_size, self.max_cached_counters)?;
        {
            let mut connection = self.provider.acquire().await?;
            load_scripts(
                &mut connection,
                ASYNC_SCRIPTS.into_iter().chain([BATCH_UPDATE_COUNTERS]),
            )
            .await?;
        }
        self.build()
    }
}

type CounterUpdates = Vec<(Counter, u64, u64, SystemTime)>;

#[derive(Debug)]
enum BatchUpdate {
    Applied(CounterUpdates),
    Uncertain(StorageErr),
}

#[derive(Debug)]
enum BatchError {
    Preparation(CounterUpdates, StorageErr),
    Terminal(StorageErr),
}

async fn update_counters<C: ConnectionLike>(
    redis_conn: &mut C,
    counters_and_deltas: HashMap<Counter, Arc<CachedCounterValue>>,
) -> Result<BatchUpdate, BatchError> {
    let redis_script = redis::Script::new(BATCH_UPDATE_COUNTERS);

    let res = if counters_and_deltas.is_empty() {
        Default::default()
    } else {
        let mut res: Vec<(Counter, u64, u64, SystemTime)> =
            Vec::with_capacity(counters_and_deltas.len());

        for (counter, value) in counters_and_deltas {
            let (delta, last_value_from_redis) = match value.pending_writes_and_value() {
                Ok(pending) => pending,
                Err(()) => {
                    return Err(BatchError::Terminal(StorageErr::internal(
                        "cached counter changed while collecting pending writes",
                    )))
                }
            };
            if delta > 0 {
                // We need to store the counter in the actual order we are sending it to the script
                res.push((counter, last_value_from_redis, delta, UNIX_EPOCH));
            }
        }

        if res.is_empty() {
            return Ok(BatchUpdate::Applied(res));
        }

        let mut command = redis::cmd("EVALSHA");
        command.arg(redis_script.get_hash()).arg(res.len() * 2);
        for (counter, _, _, _) in &res {
            command.arg(key_for_counter(counter));
            command.arg(key_for_counters_of_limit(counter.limit()));
        }
        for (counter, _, delta, _) in &res {
            command.arg(counter.window().as_secs()).arg(*delta);
        }
        let mut reply = command
            .query_async::<Vec<i64>>(redis_conn)
            .instrument(info_span!("datastore"))
            .await;
        if reply
            .as_ref()
            .is_err_and(|error| error.kind() == ErrorKind::Server(redis::ServerErrorKind::NoScript))
        {
            // NOSCRIPT proves no mutation occurred. Loading is preparation, so a
            // failed load can restore this snapshot for the existing safe retry.
            if let Err(error) = load_scripts(redis_conn, [BATCH_UPDATE_COUNTERS]).await {
                return Err(BatchError::Preparation(res, error.into()));
            }
            reply = command
                .query_async::<Vec<i64>>(redis_conn)
                .instrument(info_span!("datastore"))
                .await;
        }
        let script_res = match reply {
            Ok(reply) => reply,
            Err(error) => {
                let uncertain = error.is_timeout() || error.is_connection_dropped();
                let error: StorageErr = error.into();
                if uncertain {
                    // The write may have applied. Keep its claimed watermark and
                    // local usage, but never manufacture an authoritative reply.
                    return Ok(BatchUpdate::Uncertain(error));
                }
                return Err(BatchError::Terminal(error));
            }
        };

        let (results, remainder) = script_res.as_chunks::<2>();
        if !remainder.is_empty() || results.len() != res.len() {
            let error = RedisError::from((
                redis::ErrorKind::UnexpectedReturnType,
                "Redis batch script returned an unexpected number of values",
            ));
            return Err(BatchError::Terminal(error.into()));
        }

        for ((_, val, delta, expires_at), &[remote_value, expiry_ms]) in res.iter_mut().zip(results)
        {
            let remote_value = u64::try_from(remote_value).unwrap_or(0);
            *delta = remote_value.saturating_sub(*val);
            *val = remote_value;
            *expires_at = UNIX_EPOCH + Duration::from_millis(u64::try_from(expiry_ms).unwrap_or(0));
        }
        res
    };

    Ok(BatchUpdate::Applied(res))
}

enum FlushError {
    Acquire(StorageErr),
    Update(BatchError),
}

/// Whether the next flush attempt needs to wait before retrying.
#[derive(Debug, PartialEq, Eq)]
enum Flushed {
    Progress,
    NoProgress,
}

#[tracing::instrument(skip_all)]
async fn flush_batcher_and_update_counters(
    provider: &dyn AsyncRedisConnectionProvider,
    cached_counters: &CountersCache,
    partitioned: &AtomicBool,
    batch_size: usize,
) -> Result<Flushed, StorageErr> {
    let result = cached_counters
        .batcher()
        .consume(batch_size, |counters| async move {
            if counters.values().all(|value| value.no_pending_writes()) {
                return Ok(BatchUpdate::Applied(Vec::new()));
            }
            if !partitioned.load(Ordering::Acquire) {
                info!("Flushing {} counter updates", counters.len());
            }
            let mut connection = provider.acquire().await.map_err(FlushError::Acquire)?;
            update_counters(&mut connection, counters)
                .await
                .map_err(FlushError::Update)
        })
        .await;

    match result {
        Ok(BatchUpdate::Applied(updates)) => {
            if !updates.is_empty() {
                flip_partitioned(partitioned, false);
            }
            for (counter, new_value, remote_deltas, ttl) in updates {
                cached_counters.apply_remote_delta(counter, new_value, remote_deltas, ttl);
            }
        }
        Ok(BatchUpdate::Uncertain(error)) => {
            flip_partitioned(partitioned, true);
            warn!(%error, "Redis batch outcome unknown; discarding dispatched increments without replay; remote usage may be undercounted");
        }
        Err(FlushError::Acquire(error)) if error.is_transient() => {
            if flip_partitioned(partitioned, true) {
                warn!("Error acquiring Redis connection for flush: {}", error);
            }
            return Ok(Flushed::NoProgress);
        }
        Err(FlushError::Update(BatchError::Preparation(updates, error)))
            if error.is_transient() =>
        {
            let new_partition = flip_partitioned(partitioned, true);
            if new_partition {
                warn!("Error flushing {}", error);
            }
            let counters = updates.len();
            let mut reverted = 0;
            for (counter, old_value, pending_writes, _) in updates {
                if cached_counters
                    .return_pending_writes(&counter, old_value, pending_writes)
                    .is_err()
                {
                    error!("Couldn't revert writes back to {:?}", &counter);
                } else {
                    reverted += 1;
                }
            }
            if new_partition {
                warn!("Reverted {} of {} counter increments", reverted, counters);
            }
            return Ok(Flushed::NoProgress);
        }
        Err(
            FlushError::Acquire(error)
            | FlushError::Update(BatchError::Terminal(error) | BatchError::Preparation(_, error)),
        ) => return Err(error),
    }
    Ok(Flushed::Progress)
}

fn retry_delays(flushing_period: Duration) -> impl FnMut() -> Duration {
    const MIN_FLUSH_RETRY_DELAY: Duration = Duration::from_millis(10);
    const MAX_FLUSH_RETRY_DELAY: Duration = Duration::from_secs(1);
    let max_delay = flushing_period.clamp(MIN_FLUSH_RETRY_DELAY, MAX_FLUSH_RETRY_DELAY);
    let mut delays = ExponentialBuilder::new()
        .with_min_delay(MIN_FLUSH_RETRY_DELAY)
        .with_max_delay(max_delay / 2)
        .without_max_times()
        .with_jitter()
        .build();
    move || delays.next().unwrap_or(max_delay)
}

struct StorageState {
    health: watch::Sender<CachedRedisHealth>,
    failure: OnceLock<Arc<StorageErr>>,
    admission: Mutex<Admission>,
    operations_finished: Notify,
    shutdown_result: OnceLock<Result<(), Arc<StorageErr>>>,
}

impl Default for StorageState {
    fn default() -> Self {
        Self {
            health: watch::channel(CachedRedisHealth::Running).0,
            failure: OnceLock::new(),
            admission: Mutex::default(),
            operations_finished: Notify::new(),
            shutdown_result: OnceLock::new(),
        }
    }
}

#[derive(Default)]
struct Admission {
    closed: bool,
    active: usize,
}

struct Operation<'a>(&'a StorageState);

impl Drop for Operation<'_> {
    fn drop(&mut self) {
        let mut admission = self
            .0
            .admission
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        admission.active -= 1;
        if admission.active == 0 {
            self.0.operations_finished.notify_waiters();
        }
    }
}

impl StorageState {
    fn publish_health(&self, admission: &Admission) {
        self.health.send_if_modified(|health| {
            if matches!(
                health,
                CachedRedisHealth::Failed(_) | CachedRedisHealth::Stopped
            ) {
                return false;
            }
            if let Some(error) = self.failure.get() {
                *health = CachedRedisHealth::Failed(Arc::clone(error));
            } else if matches!(self.shutdown_result.get(), Some(Ok(()))) {
                *health = CachedRedisHealth::Stopped;
            } else if admission.closed && matches!(health, CachedRedisHealth::Running) {
                *health = CachedRedisHealth::Draining;
            } else {
                return false;
            }
            true
        });
    }

    fn enter(&self) -> Result<Operation<'_>, StorageErr> {
        let mut admission = self
            .admission
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.check()?;
        if admission.closed {
            return Err(StorageErr::internal(
                "cached Redis storage is shutting down",
            ));
        }
        admission.active += 1;
        Ok(Operation(self))
    }

    fn close_admission(&self) {
        let mut admission = self
            .admission
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        admission.closed = true;
        self.publish_health(&admission);
    }

    async fn wait_for_operations(&self) -> Result<(), StorageErr> {
        loop {
            let notified = self.operations_finished.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            self.check()?;
            if self
                .admission
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .active
                == 0
            {
                return Ok(());
            }
            notified.await;
        }
    }

    fn shutdown_outcome(&self) -> Option<Result<(), StorageErr>> {
        self.shutdown_result.get().map(|outcome| match outcome {
            Ok(()) => Ok(()),
            Err(error) => Err(StorageErr::with_source(
                "cached Redis shutdown failed",
                Arc::clone(error),
                false,
            )),
        })
    }

    fn stop(&self, cause: StorageErr, counters: &CountersCache) {
        {
            let mut admission = self
                .admission
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let _ = self.failure.set(Arc::new(cause));
            admission.closed = true;
            self.publish_health(&admission);
        }
        counters.close();
        self.operations_finished.notify_waiters();
    }

    fn explain(&self, error: AddError) -> StorageErr {
        match error {
            AddError::Closed => self.check().err().unwrap_or_else(|| {
                StorageErr::internal(
                    "cached counter queue closed without a recorded storage failure",
                )
            }),
            AddError::CounterChanged => {
                StorageErr::internal("cached counter changed while collecting pending writes")
            }
        }
    }

    fn check(&self) -> Result<(), StorageErr> {
        match self.failure.get() {
            Some(error) => Err(StorageErr::with_source(
                "cached Redis worker failed",
                Arc::clone(error),
                false,
            )),
            None => Ok(()),
        }
    }
}

impl Drop for CachedRedisStorage {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.get_mut() {
            worker.abort();
        }
    }
}

async fn join_worker(worker: &mut Option<JoinHandle<()>>) -> Result<(), StorageErr> {
    if let Some(task) = worker.as_mut() {
        let outcome = task.await;
        *worker = None;
        outcome.map_err(|error| {
            StorageErr::with_source("cached Redis worker did not exit normally", error, false)
        })?;
    }
    Ok(())
}

struct ShutdownAttempt {
    state: Arc<StorageState>,
    counters: Arc<CountersCache>,
    abort: AbortHandle,
    armed: bool,
}

impl Drop for ShutdownAttempt {
    fn drop(&mut self) {
        if self.armed {
            self.state.stop(
                StorageErr::internal("cached Redis shutdown cancelled; pending writes may be lost"),
                &self.counters,
            );
            self.abort.abort();
        }
    }
}

struct WorkerExitGuard {
    state: Arc<StorageState>,
    counters: Arc<CountersCache>,
    outcome: Option<Result<(), StorageErr>>,
}

impl WorkerExitGuard {
    fn fail(&mut self, cause: StorageErr) {
        self.outcome = Some(Err(cause));
    }

    fn drained(&mut self) {
        self.outcome = Some(Ok(()));
    }
}

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        match self.outcome.take().unwrap_or_else(|| {
            Err(StorageErr::internal(
                "cached Redis worker terminated unexpectedly",
            ))
        }) {
            Ok(()) => self.counters.close(),
            Err(cause) => self.state.stop(cause, &self.counters),
        }
    }
}

fn spawn_flush_worker(
    provider: Arc<dyn AsyncRedisConnectionProvider>,
    cached_counters: Arc<CountersCache>,
    state: Arc<StorageState>,
    partitioned: Arc<AtomicBool>,
    batch_size: usize,
) -> tokio::task::JoinHandle<()> {
    let mut guard = WorkerExitGuard {
        state,
        counters: Arc::clone(&cached_counters),
        outcome: None,
    };
    let flushing_period = cached_counters.batcher().flush_interval();
    let mut next_retry_delay = retry_delays(flushing_period);
    tokio::spawn(async move {
        loop {
            if cached_counters.batcher().is_drained() {
                guard.drained();
                return;
            }
            match flush_batcher_and_update_counters(
                provider.as_ref(),
                &cached_counters,
                &partitioned,
                batch_size,
            )
            .await
            {
                Err(error) => {
                    error!("Cached Redis worker stopped: {error}");
                    guard.fail(error);
                    return;
                }
                Ok(Flushed::NoProgress) => {
                    cached_counters
                        .batcher()
                        .wait_before_retry(next_retry_delay())
                        .await;
                }
                Ok(Flushed::Progress) => next_retry_delay = retry_delays(flushing_period),
            }
            tokio::task::yield_now().await;
        }
    })
}

#[cfg(test)]
mod tests {
    use crate::counter::Counter;
    use crate::limit::{Context, Expression, Limit};
    use crate::reservation::ReservationId;
    use crate::storage::keys::{key_for_counter, key_for_counters_of_limit};
    use crate::storage::redis::counters_cache::{
        CachedCounterValue, CountersCache, CountersCacheBuilder,
    };
    use crate::storage::redis::redis_cached::{
        flush_batcher_and_update_counters, update_counters, BatchUpdate, Flushed,
    };
    use crate::storage::redis::{AsyncRedisConnection, AsyncRedisConnectionProvider};
    use crate::storage::redis::{AsyncRedisStorage, CachedRedisStorage};
    use crate::storage::{AsyncCounterStorage, Authorization, StorageErr};
    use redis::aio::ConnectionLike;
    use redis::{Cmd, ErrorKind, RedisError, Value};
    use redis_test::{MockCmd, MockRedisConnection};
    use serial_test::serial;
    use std::collections::{HashMap, HashSet};
    use std::io;
    use std::ops::Add;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    struct TestProvider<C>(C);

    #[async_trait::async_trait]
    impl<C: ConnectionLike + Clone + Send + Sync + 'static> AsyncRedisConnectionProvider
        for TestProvider<C>
    {
        async fn acquire(&self) -> Result<AsyncRedisConnection<'_>, StorageErr> {
            Ok(AsyncRedisConnection::new(self.0.clone()))
        }
    }

    async fn test_provider() -> Arc<redis::aio::ConnectionManager> {
        let client = redis::Client::open("redis://127.0.0.1:6379").unwrap();
        Arc::new(redis::aio::ConnectionManager::new(client).await.unwrap())
    }

    fn counter(namespace: &str, max_value: u64) -> Counter {
        let limit = Limit::new(
            namespace,
            max_value,
            60,
            vec![],
            Vec::<Expression>::default(),
        );
        Counter::new(limit, &Context::default())
            .unwrap()
            .expect("must have a counter")
    }

    #[tokio::test]
    async fn rejects_invalid_cache_options_before_connection_setup() {
        for (batch_size, capacity, setting) in [
            (0, 1, "batch size"),
            (1, 0, "capacity"),
            (1, tokio::sync::Semaphore::MAX_PERMITS + 1, "capacity"),
        ] {
            let result = CachedRedisStorage::builder_with_provider(Arc::new(TestProvider(
                MockRedisConnection::new(vec![]),
            )))
            .batch_size(batch_size)
            .max_cached_counters(capacity)
            .build_with_preloaded_scripts()
            .await;
            let error = result.err().expect("invalid settings must fail");
            use std::error::Error;
            let cause = error
                .source()
                .unwrap()
                .downcast_ref::<RedisError>()
                .unwrap();
            assert_eq!(cause.kind(), ErrorKind::InvalidClientConfig);
            assert!(error.to_string().contains(setting), "{error}");
        }
    }

    #[tokio::test]
    async fn batch_update_counters() {
        const NEW_VALUE_FROM_REDIS: u64 = 10;
        const INITIAL_VALUE_FROM_REDIS: u64 = 1;
        const LOCAL_INCREMENTS: u64 = 2;

        let mut counters_and_deltas = HashMap::new();
        let map = HashMap::from([("app_id".to_string(), "foo".to_string())]);
        let ctx = map.into();
        let counter = Counter::new(
            Limit::new(
                "test_namespace",
                10,
                60,
                vec!["req_method == 'GET'".try_into().expect("failed parsing!")],
                vec!["app_id".try_into().expect("failed parsing!")],
            ),
            &ctx,
        )
        .expect("counter creation failed!")
        .expect("must have a counter");

        let arc = Arc::new(CachedCounterValue::from_authority(
            &counter,
            INITIAL_VALUE_FROM_REDIS,
        ));
        arc.delta(&counter, LOCAL_INCREMENTS);
        counters_and_deltas.insert(counter.clone(), arc);

        let one_sec_from_now = SystemTime::now().add(Duration::from_secs(1));
        let mock_response = Value::Array(vec![
            Value::Int(NEW_VALUE_FROM_REDIS as i64),
            Value::Int(
                one_sec_from_now
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as i64,
            ),
        ]);

        let mut mock_client = MockRedisConnection::new(vec![MockCmd::new(
            redis::cmd("EVALSHA")
                .arg("4ea27f5b6faf30153f9e26e4d685d40435f3cc1d")
                .arg("2")
                .arg(key_for_counter(&counter))
                .arg(key_for_counters_of_limit(counter.limit()))
                .arg(60)
                .arg(LOCAL_INCREMENTS),
            Ok(mock_response),
        )]);

        let BatchUpdate::Applied(mut result) =
            update_counters(&mut mock_client, counters_and_deltas)
                .await
                .unwrap()
        else {
            panic!("expected acknowledged updates");
        };

        let (c, new_value, remote_increments, expire_at) = result.remove(0);
        assert_eq!(key_for_counter(&counter), key_for_counter(&c));
        assert_eq!(NEW_VALUE_FROM_REDIS, new_value);
        assert_eq!(
            NEW_VALUE_FROM_REDIS - INITIAL_VALUE_FROM_REDIS - LOCAL_INCREMENTS,
            remote_increments
        );
        assert_eq!(
            one_sec_from_now
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis(),
            expire_at.duration_since(UNIX_EPOCH).unwrap().as_millis()
        );
    }

    #[tokio::test]
    async fn flush_batcher_and_update_counters_test() {
        let map = HashMap::from([("app_id".to_string(), "foo".to_string())]);
        let ctx = map.into();
        let counter = Counter::new(
            Limit::new(
                "test_namespace",
                10,
                60,
                vec!["req_method == 'POST'".try_into().expect("failed parsing!")],
                vec!["app_id".try_into().expect("failed parsing!")],
            ),
            &ctx,
        )
        .expect("counter creation failed!")
        .expect("must have a counter");

        let mock_response = Value::Array(vec![
            Value::Int(8),
            Value::Int(
                SystemTime::now()
                    .add(Duration::from_secs(1))
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as i64,
            ),
        ]);

        let mock_client = MockRedisConnection::new(vec![MockCmd::new(
            redis::cmd("EVALSHA")
                .arg("4ea27f5b6faf30153f9e26e4d685d40435f3cc1d")
                .arg("2")
                .arg(key_for_counter(&counter))
                .arg(key_for_counters_of_limit(counter.limit()))
                .arg(60)
                .arg(2),
            Ok(mock_response),
        )]);

        let cache = CountersCacheBuilder::new().build(Duration::from_millis(10));
        cache
            .batcher()
            .add(
                counter.clone(),
                Arc::new(CachedCounterValue::load_from_authority_asap(&counter, 2)),
            )
            .await
            .unwrap();

        let cached_counters: Arc<CountersCache> = Arc::new(cache);
        let partitioned = Arc::new(AtomicBool::new(false));

        if let Some(c) = cached_counters.get(&counter) {
            assert_eq!(c.hits(&counter), 2);
        }

        flush_batcher_and_update_counters(
            &TestProvider(mock_client),
            &cached_counters,
            &partitioned,
            100,
        )
        .await
        .unwrap();

        let c = cached_counters.get(&counter).unwrap();
        assert_eq!(c.hits(&counter), 8);
        assert_eq!(c.pending_writes(), Ok(0));
    }

    #[tokio::test]
    async fn repeated_noscript_is_terminal_without_another_retry() {
        use crate::storage::redis::scripts::BATCH_UPDATE_COUNTERS;
        let counter = counter("repeated_noscript", 10);
        let command = || {
            let mut cmd = redis::cmd("EVALSHA");
            cmd.arg("4ea27f5b6faf30153f9e26e4d685d40435f3cc1d")
                .arg(2)
                .arg(key_for_counter(&counter))
                .arg(key_for_counters_of_limit(counter.limit()))
                .arg(60)
                .arg(3);
            cmd
        };
        let no_script = || {
            RedisError::from((
                ErrorKind::Server(redis::ServerErrorKind::NoScript),
                "missing script",
            ))
        };
        let mut connection = MockRedisConnection::new(vec![
            MockCmd::new(command(), Err::<Value, _>(no_script())),
            MockCmd::new(
                redis::cmd("SCRIPT").arg("LOAD").arg(BATCH_UPDATE_COUNTERS),
                Ok("4ea27f5b6faf30153f9e26e4d685d40435f3cc1d"),
            ),
            MockCmd::new(command(), Err::<Value, _>(no_script())),
        ])
        .assert_all_commands_consumed();
        let value = Arc::new(CachedCounterValue::from_authority(&counter, 0));
        value.delta(&counter, 3);
        let result = update_counters(&mut connection, HashMap::from([(counter, value)])).await;
        let Err(super::BatchError::Terminal(error)) = result else {
            panic!("expected terminal NOSCRIPT");
        };
        assert!(error.to_string().contains("missing script"));
    }

    #[tokio::test]
    async fn script_loading_timeout_restores_only_undispatched_writes() {
        use crate::storage::redis::scripts::BATCH_UPDATE_COUNTERS;
        let counter = counter("safe_preparation", 10);
        let command = || {
            let mut cmd = redis::cmd("EVALSHA");
            cmd.arg("4ea27f5b6faf30153f9e26e4d685d40435f3cc1d")
                .arg(2)
                .arg(key_for_counter(&counter))
                .arg(key_for_counters_of_limit(counter.limit()))
                .arg(60)
                .arg(3);
            cmd
        };
        let no_script = || {
            RedisError::from((
                ErrorKind::Server(redis::ServerErrorKind::NoScript),
                "missing script",
            ))
        };
        let expiry = (SystemTime::now() + Duration::from_secs(30))
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let connection = MockRedisConnection::new(vec![
            MockCmd::new(command(), Err::<Value, _>(no_script())),
            MockCmd::new(
                redis::cmd("SCRIPT").arg("LOAD").arg(BATCH_UPDATE_COUNTERS),
                Err::<Value, _>(io::Error::new(io::ErrorKind::TimedOut, "load timeout").into()),
            ),
            MockCmd::new(command(), Err::<Value, _>(no_script())),
            MockCmd::new(
                redis::cmd("SCRIPT").arg("LOAD").arg(BATCH_UPDATE_COUNTERS),
                Ok("4ea27f5b6faf30153f9e26e4d685d40435f3cc1d"),
            ),
            MockCmd::new(command(), Ok(vec![Value::Int(3), Value::Int(expiry)])),
        ])
        .assert_all_commands_consumed();
        let cache = CountersCacheBuilder::new().build(Duration::from_secs(60));
        cache.increase_by(&counter, 3).await.unwrap();
        let provider = TestProvider(connection);
        let partitioned = AtomicBool::new(false);
        flush_batcher_and_update_counters(&provider, &cache, &partitioned, 1)
            .await
            .unwrap();
        assert_eq!(cache.get(&counter).unwrap().hits(&counter), 3);
        flush_batcher_and_update_counters(&provider, &cache, &partitioned, 1)
            .await
            .unwrap();
        assert_eq!(cache.get(&counter).unwrap().pending_writes(), Ok(0));
    }

    #[tokio::test]
    async fn flush_batcher_discards_uncertain_writes_without_reconciling() {
        let map = HashMap::from([("app_id".to_string(), "foo".to_string())]);
        let ctx = map.into();
        let counter = Counter::new(
            Limit::new(
                "test_namespace",
                10,
                60,
                vec!["req_method == 'POST'".try_into().expect("failed parsing!")],
                vec!["app_id".try_into().expect("failed parsing!")],
            ),
            &ctx,
        )
        .expect("counter creation failed!")
        .expect("must have a counter");

        let error: RedisError = io::Error::new(io::ErrorKind::TimedOut, "That was long!").into();
        assert!(error.is_timeout());
        let mock_client = MockRedisConnection::new(vec![MockCmd::new::<&mut Cmd, Value>(
            redis::cmd("EVALSHA")
                .arg("4ea27f5b6faf30153f9e26e4d685d40435f3cc1d")
                .arg("2")
                .arg(key_for_counter(&counter))
                .arg(key_for_counters_of_limit(counter.limit()))
                .arg(60)
                .arg(3),
            Err(error),
        )]);

        let cache = CountersCacheBuilder::new().build(Duration::from_millis(10));
        let value = Arc::new(CachedCounterValue::from_authority(&counter, 2));
        value.delta(&counter, 3);
        cache
            .batcher()
            .add(counter.clone(), value.clone())
            .await
            .unwrap();

        let cached_counters: Arc<CountersCache> = Arc::new(cache);
        let partitioned = Arc::new(AtomicBool::new(false));

        if let Some(c) = cached_counters.get(&counter) {
            assert_eq!(c.hits(&counter), 5);
        }

        flush_batcher_and_update_counters(
            &TestProvider(mock_client),
            &cached_counters,
            &partitioned,
            100,
        )
        .await
        .unwrap();

        assert_eq!(value.hits(&counter), 5);
        assert_eq!(value.pending_writes(), Ok(0));
    }

    // Regression test: `update_counter` (Report/Commit's path) must be visible to `check`/
    // `is_within_limits` on this same instance immediately, without waiting for the
    // background flush to Redis. Both sides must go through `cached_counters` - if
    // `update_counter` ever went back to writing straight to Redis while `check` reads the
    // local cache (or vice versa), this instance would give wrong admission decisions for
    // counters it had itself just reported usage against.
    #[tokio::test]
    #[serial]
    async fn update_counter_is_immediately_visible_to_check_and_is_within_limits() {
        let storage = CachedRedisStorage::builder_with_provider(test_provider().await)
            .build()
            .unwrap();
        let mut counters = vec![counter("cached_update_counter_visibility_test", 10)];

        assert!(
            matches!(
                storage.check(&mut counters, 0).await.unwrap(),
                Authorization::Ok
            ),
            "a fresh counter must be within limits"
        );

        storage.update_counter(&counters[0], 7).await.unwrap();

        // 7 (just reported) + 4 > 10 (max_value): only detectable if `check` observes the
        // `update_counter` call above without any wait for a background flush to Redis.
        assert!(
            matches!(
                storage.check(&mut counters, 4).await.unwrap(),
                Authorization::Limited(_)
            ),
            "check must immediately see usage reported via update_counter"
        );
        assert!(
            !storage.is_within_limits(&counters[0], 4).await.unwrap(),
            "is_within_limits must immediately see usage reported via update_counter"
        );
    }

    // Regression test: on a cache miss, a read-only `check` must read the authoritative value
    // from Redis rather than assuming a fresh (0) counter. A cold instance (one that never wrote
    // this counter itself) would otherwise keep admitting a counter other instances have already
    // exhausted in Redis - `check` never writes, so nothing would ever warm its local cache.
    #[tokio::test]
    #[serial]
    async fn check_reads_authoritative_value_on_cache_miss() {
        // Another instance exhausts the counter directly in Redis.
        let authority = AsyncRedisStorage::from_provider(test_provider().await);
        let seed = counter("cached_check_cold_miss_test", 10);
        authority.update_counter(&seed, 10).await.unwrap();

        // A brand-new instance has never cached this counter: its `check` must still observe the
        // exhausted Redis value.
        let cold = CachedRedisStorage::builder_with_provider(test_provider().await)
            .build()
            .unwrap();
        let mut counters = vec![counter("cached_check_cold_miss_test", 10)];
        assert!(
            matches!(
                cold.check(&mut counters, 1).await.unwrap(),
                Authorization::Limited(_)
            ),
            "a cold check must read the exhausted counter from Redis, not assume 0"
        );
        assert_eq!(
            counters[0].remaining(),
            Some(0),
            "remaining must reflect the authoritative Redis value on a cache miss"
        );
    }

    // Regression test: unlike the read-only `check`, `check_and_update` must NOT read Redis on a
    // cache miss - the enforcing path stays off Redis on the hot path and self-corrects via the
    // local write + next flush. A cold instance therefore admits a counter that is already
    // exhausted elsewhere in Redis (accuracy-for-speed), rather than blocking on a Redis round trip.
    #[tokio::test]
    #[serial]
    async fn check_and_update_assumes_fresh_on_cache_miss() {
        // Another instance exhausts the counter directly in Redis.
        let authority = AsyncRedisStorage::from_provider(test_provider().await);
        let seed = counter("cached_check_and_update_cold_miss_test", 10);
        authority.update_counter(&seed, 10).await.unwrap();

        // A brand-new instance has never cached this counter. `check_and_update` assumes a fresh
        // counter on the miss and admits, without reading the exhausted Redis value.
        let cold = CachedRedisStorage::builder_with_provider(test_provider().await)
            .build()
            .unwrap();
        let mut counters = vec![counter("cached_check_and_update_cold_miss_test", 10)];
        assert!(
            matches!(
                cold.check_and_update(&mut counters, 1).await.unwrap(),
                Authorization::Ok
            ),
            "a cold check_and_update must assume a fresh counter on a miss, not read Redis"
        );
    }

    // Cross-instance regression test: usage Reported through one cached instance (local cache +
    // background flush to Redis) must become visible to a *different*, cold instance's read-only
    // check, which now reads Redis on a cache miss. Exercises the full Report -> cache -> flush ->
    // Redis -> cold check path - both `Report` and `Check` previously went straight to Redis.
    #[tokio::test]
    #[serial]
    async fn report_on_one_instance_is_visible_to_check_on_another() {
        let limit = Arc::new(Limit::new(
            "cached_cross_instance_report_test",
            10,
            60,
            vec![],
            Vec::<Expression>::default(),
        ));
        let seed = Counter::new((*limit).clone(), &Context::default())
            .unwrap()
            .expect("must have a counter");

        // Reporting instance flushes to Redis quickly.
        let reporter = CachedRedisStorage::builder_with_provider(test_provider().await)
            .flushing_period(Duration::from_millis(10))
            .build()
            .unwrap();
        // Start from a clean counter so `remaining` is deterministic across reruns.
        reporter
            .delete_counters(&HashSet::from([limit.clone()]))
            .await
            .unwrap();
        reporter.update_counter(&seed, 7).await.unwrap();

        // Let the reporter's background flush push the usage to Redis.
        tokio::time::sleep(Duration::from_millis(500)).await;

        // A different instance that never cached this counter must observe the reported usage,
        // both in its admission decision and in the `remaining` it reports.
        let other = CachedRedisStorage::builder_with_provider(test_provider().await)
            .build()
            .unwrap();
        let mut counters = vec![Counter::new((*limit).clone(), &Context::default())
            .unwrap()
            .expect("must have a counter")];
        assert!(
            matches!(
                other.check(&mut counters, 1).await.unwrap(),
                Authorization::Ok
            ),
            "1 more is within the limit of 10 with 7 already used on another instance"
        );
        assert_eq!(
            counters[0].remaining(),
            Some(3),
            "a cold instance's check must see the 7 reported by another instance (10 - 7)"
        );
        assert!(
            matches!(
                other.check(&mut counters, 4).await.unwrap(),
                Authorization::Limited(_)
            ),
            "7 (reported elsewhere) + 4 exceeds the limit of 10"
        );
    }

    #[tokio::test]
    #[serial]
    async fn reserve_with_hold_amount_zero_creates_no_entry() {
        let storage = CachedRedisStorage::builder_with_provider(test_provider().await)
            .build()
            .unwrap();
        let mut counters = vec![counter("cached_reserve_hold_zero_test", 10)];
        let reservation_id = ReservationId::new();

        let auth = storage
            .reserve(
                &mut counters,
                &reservation_id,
                10,
                0,
                Duration::from_secs(60),
            )
            .await
            .unwrap();
        assert!(matches!(auth, Authorization::Ok));

        let released = storage
            .release_reservation(&counters, &reservation_id)
            .await
            .unwrap();
        assert!(!released, "nothing should have been held to release");
    }

    #[tokio::test]
    #[serial]
    async fn shutdown_drains_pending_writes_and_rejects_new_work() {
        let storage = CachedRedisStorage::builder_with_provider(test_provider().await)
            .flushing_period(Duration::from_secs(30))
            .batch_size(100)
            .build()
            .unwrap();
        let counter = counter("cached_shutdown_drain", 10);
        let mut observer = redis::Client::open("redis://127.0.0.1:6379")
            .unwrap()
            .get_multiplexed_async_connection()
            .await
            .unwrap();
        redis::cmd("DEL")
            .arg(key_for_counter(&counter))
            .query_async::<u64>(&mut observer)
            .await
            .unwrap();
        let storage = crate::storage::AsyncStorage::with_counter_storage(Box::new(storage));
        storage.update_counter(&counter, 3).await.unwrap();

        storage.shutdown(Duration::from_secs(1)).await.unwrap();

        let value: u64 = redis::cmd("GET")
            .arg(key_for_counter(&counter))
            .query_async(&mut observer)
            .await
            .unwrap();
        assert_eq!(value, 3);
        assert!(storage.update_counter(&counter, 1).await.is_err());
        storage.shutdown(Duration::from_secs(1)).await.unwrap();
    }

    #[tokio::test]
    #[serial]
    async fn injected_cached_storage_flushes_to_the_existing_redis_counter() {
        let url = "redis://127.0.0.1:6379";
        let client = redis::Client::open(url).unwrap();
        let manager = redis::aio::ConnectionManager::new(client).await.unwrap();
        let mut observer = manager.clone();
        let provider = Arc::new(manager);
        let ordinary = AsyncRedisStorage::from_provider(provider.clone());
        let counter = counter("injected_cached_storage", 10);
        let key = key_for_counter(&counter);
        redis::cmd("DEL")
            .arg(&key)
            .query_async::<u64>(&mut observer)
            .await
            .unwrap();
        ordinary.update_counter(&counter, 2).await.unwrap();
        let cached = CachedRedisStorage::builder_with_provider(provider)
            .build()
            .unwrap();
        assert!(!cached.is_within_limits(&counter, 9).await.unwrap());
        redis::cmd("SCRIPT")
            .arg("FLUSH")
            .query_async::<()>(&mut observer)
            .await
            .unwrap();
        cached.update_counter(&counter, 3).await.unwrap();
        cached.shutdown(Duration::from_secs(1)).await.unwrap();

        assert!(!ordinary.is_within_limits(&counter, 6).await.unwrap());
        let persisted: u64 = redis::cmd("GET")
            .arg(&key)
            .query_async(&mut observer)
            .await
            .unwrap();
        assert_eq!(persisted, 5);
    }

    mod worker_failure {
        use super::*;
        use crate::storage::local_reservations::LocalReservationRegistry;
        use crate::storage::redis::redis_cached::{spawn_flush_worker, StorageState};
        use crate::storage::redis::{AsyncRedisConnection, AsyncRedisConnectionProvider};
        use crate::storage::StorageErr;
        use redis::aio::ConnectionLike;
        use redis::{Pipeline, RedisFuture};
        use std::error::Error;
        use std::future::Future;
        use std::sync::atomic::Ordering;
        use std::task::Poll;

        #[async_trait::async_trait]
        impl AsyncRedisConnectionProvider for MockRedisConnection {
            async fn acquire(&self) -> Result<AsyncRedisConnection<'_>, StorageErr> {
                Ok(AsyncRedisConnection::new(self.clone()))
            }
        }

        struct StopDuringAcquire {
            state: Arc<StorageState>,
            counters: Arc<CountersCache>,
            connection: MockRedisConnection,
        }

        #[async_trait::async_trait]
        impl AsyncRedisConnectionProvider for StopDuringAcquire {
            async fn acquire(&self) -> Result<AsyncRedisConnection<'_>, StorageErr> {
                self.state.stop(
                    StorageErr::internal("flush worker stopped during acquisition"),
                    &self.counters,
                );
                Ok(AsyncRedisConnection::new(self.connection.clone()))
            }
        }

        fn storage_stopping_during_acquire(reply: Result<Value, RedisError>) -> CachedRedisStorage {
            let cached_counters =
                Arc::new(CountersCacheBuilder::new().build(Duration::from_secs(60)));
            let state = Arc::new(StorageState::default());
            let provider = StopDuringAcquire {
                state: Arc::clone(&state),
                counters: Arc::clone(&cached_counters),
                connection: MockRedisConnection::new(vec![MockCmd::new(
                    redis::cmd("FLUSHDB"),
                    reply,
                )]),
            };
            CachedRedisStorage {
                cached_counters,
                async_redis_storage: AsyncRedisStorage::from_provider(Arc::new(provider)),
                state,
                worker: tokio::sync::Mutex::new(None),
                reservations: LocalReservationRegistry::new(1),
            }
        }

        #[tokio::test]
        async fn in_flight_success_survives_worker_failure() {
            let storage = storage_stopping_during_acquire(Ok(Value::Okay));
            storage.clear().await.unwrap();
            assert!(storage.clear().await.is_err());
        }

        #[tokio::test]
        async fn in_flight_redis_error_retains_its_cause_and_classification() {
            let storage = storage_stopping_during_acquire(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "independent Redis timeout",
            )
            .into()));
            let error = storage.clear().await.unwrap_err();
            assert!(error.is_transient());
            let source = error
                .source()
                .unwrap()
                .downcast_ref::<RedisError>()
                .unwrap();
            assert!(source.is_timeout());
            assert!(source.to_string().contains("independent Redis timeout"));
            assert!(storage.state.check().is_err());
        }

        fn root_cause<'a>(mut error: &'a (dyn Error + 'static)) -> &'a (dyn Error + 'static) {
            while let Some(source) = error.source() {
                error = source;
            }
            error
        }

        async fn assert_worker_failure(
            start_worker: impl FnOnce(
                Arc<CountersCache>,
                Arc<StorageState>,
            ) -> tokio::task::JoinHandle<()>,
        ) -> (StorageErr, Result<(), tokio::task::JoinError>) {
            let storage = CachedRedisStorage {
                cached_counters: Arc::new(
                    CountersCacheBuilder::new()
                        .max_cached_counters(1)
                        .build(Duration::from_secs(60)),
                ),
                async_redis_storage: AsyncRedisStorage::from_provider(Arc::new(
                    MockRedisConnection::new(vec![]),
                )),
                state: Arc::new(StorageState::default()),
                worker: tokio::sync::Mutex::new(None),
                reservations: LocalReservationRegistry::new(1),
            };
            let first = counter("failed_worker", 10);
            storage.update_counter(&first, 1).await.unwrap();
            let original_value = storage.cached_counters.get(&first).unwrap();
            let next = counter("blocked_update", 10);
            let mut waiting = std::pin::pin!(storage.update_counter(&next, 1));
            std::future::poll_fn(|cx| {
                assert!(waiting.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;

            let worker = start_worker(
                Arc::clone(&storage.cached_counters),
                Arc::clone(&storage.state),
            );
            let outcome = tokio::time::timeout(Duration::from_secs(1), worker)
                .await
                .expect("worker must stop");
            let error = tokio::time::timeout(Duration::from_secs(1), waiting)
                .await
                .expect("blocked producer must wake")
                .unwrap_err();
            assert!(!error.is_transient());
            assert!(storage.update_counter(&first, 1).await.is_err());
            assert_eq!(original_value.hits(&first), 1);
            assert!(storage.is_within_limits(&first, 1).await.is_err());
            assert!(storage.check(&mut vec![first.clone()], 1).await.is_err());
            assert!(storage
                .check_and_update(&mut vec![first.clone()], 1)
                .await
                .is_err());
            assert!(storage.get_counters(&HashSet::new()).await.is_err());
            assert!(storage.delete_counters(&HashSet::new()).await.is_err());
            assert!(storage.clear().await.is_err());
            assert!(storage
                .reserve(
                    &mut vec![first.clone()],
                    &ReservationId::new(),
                    1,
                    1,
                    Duration::from_secs(1)
                )
                .await
                .is_err());
            assert!(storage
                .release_reservation(&[first], &ReservationId::new())
                .await
                .is_err());
            (error, outcome)
        }

        #[tokio::test]
        async fn terminal_flush_error_wakes_producers_and_preserves_cause() {
            let counter = counter("failed_worker", 10);
            let connection = MockRedisConnection::new(vec![MockCmd::new::<&mut Cmd, Value>(
                redis::cmd("EVALSHA")
                    .arg("4ea27f5b6faf30153f9e26e4d685d40435f3cc1d")
                    .arg(2)
                    .arg(key_for_counter(&counter))
                    .arg(key_for_counters_of_limit(counter.limit()))
                    .arg(60)
                    .arg(1),
                Err(RedisError::from((
                    ErrorKind::Client,
                    "permanent flush failure",
                ))),
            )]);
            let (error, outcome) = assert_worker_failure(|cache, state| {
                spawn_flush_worker(
                    Arc::new(TestProvider(connection)),
                    cache,
                    state,
                    Arc::new(AtomicBool::new(false)),
                    1,
                )
            })
            .await;
            outcome.unwrap();
            let cause = root_cause(&error).downcast_ref::<RedisError>().unwrap();
            assert!(cause.to_string().contains("permanent flush failure"));
        }

        #[tokio::test]
        async fn malformed_batch_reply_stops_worker_and_wakes_producers() {
            let counter = counter("failed_worker", 10);
            for reply_len in [0, 1, 3, 4] {
                let connection = MockRedisConnection::new(vec![MockCmd::new(
                    redis::cmd("EVALSHA")
                        .arg("4ea27f5b6faf30153f9e26e4d685d40435f3cc1d")
                        .arg(2)
                        .arg(key_for_counter(&counter))
                        .arg(key_for_counters_of_limit(counter.limit()))
                        .arg(60)
                        .arg(1),
                    Ok(Value::Array(vec![Value::Int(1); reply_len])),
                )]);
                let (error, outcome) = assert_worker_failure(|cache, state| {
                    spawn_flush_worker(
                        Arc::new(TestProvider(connection)),
                        cache,
                        state,
                        Arc::new(AtomicBool::new(false)),
                        1,
                    )
                })
                .await;
                outcome.unwrap();
                let cause = root_cause(&error).downcast_ref::<RedisError>().unwrap();
                assert_eq!(cause.kind(), ErrorKind::UnexpectedReturnType);
            }
        }

        #[derive(Clone)]
        struct LostReplyConnection {
            calls: Arc<std::sync::atomic::AtomicUsize>,
            remote: Arc<std::sync::atomic::AtomicU64>,
            dispatched: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
            apply_first: bool,
            counter: Counter,
        }

        impl ConnectionLike for LostReplyConnection {
            fn req_packed_command<'a>(&'a mut self, command: &'a Cmd) -> RedisFuture<'a, Value> {
                Box::pin(async move {
                    let call = self.calls.fetch_add(1, Ordering::SeqCst);
                    assert!(call < 2, "uncertain increments must never be replayed");
                    let delta = if call == 0 { 3 } else { 2 };
                    let mut expected = redis::cmd("EVALSHA");
                    expected
                        .arg("4ea27f5b6faf30153f9e26e4d685d40435f3cc1d")
                        .arg(2)
                        .arg(key_for_counter(&self.counter))
                        .arg(key_for_counters_of_limit(self.counter.limit()))
                        .arg(60)
                        .arg(delta);
                    assert_eq!(command.get_packed_command(), expected.get_packed_command());
                    if call == 0 {
                        if self.apply_first {
                            self.remote.fetch_add(delta, Ordering::SeqCst);
                        }
                        self.dispatched.notify_one();
                        self.release.notified().await;
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "reply lost after dispatch",
                        )
                        .into());
                    }
                    let value = self.remote.fetch_add(delta, Ordering::SeqCst) + delta;
                    let expiry = (SystemTime::now() + Duration::from_secs(30))
                        .duration_since(UNIX_EPOCH)
                        .unwrap()
                        .as_millis() as i64;
                    Ok(Value::Array(vec![
                        Value::Int(value as i64),
                        Value::Int(expiry),
                    ]))
                })
            }
            fn req_packed_commands<'a>(
                &'a mut self,
                _: &'a Pipeline,
                _: usize,
                _: usize,
            ) -> RedisFuture<'a, Vec<Value>> {
                panic!("batch flush uses one script command")
            }
            fn get_db(&self) -> i64 {
                0
            }
        }

        #[tokio::test]
        async fn uncertain_dispatch_is_never_replayed_and_new_writes_survive() {
            for apply_first in [false, true] {
                for concurrent in [false, true] {
                    let counter = counter("lost_reply", 10);
                    let connection = LostReplyConnection {
                        calls: Arc::default(),
                        remote: Arc::default(),
                        dispatched: Arc::default(),
                        release: Arc::default(),
                        apply_first,
                        counter: counter.clone(),
                    };
                    let storage = CachedRedisStorage::builder_with_provider(Arc::new(
                        TestProvider(connection.clone()),
                    ))
                    .batch_size(1)
                    .build()
                    .unwrap();
                    let health = storage.subscribe();
                    storage.update_counter(&counter, 3).await.unwrap();
                    connection.dispatched.notified().await;
                    if concurrent {
                        storage.update_counter(&counter, 2).await.unwrap();
                    }
                    connection.release.notify_one();
                    assert!(matches!(
                        health.current(),
                        crate::storage::redis::CachedRedisHealth::Running
                    ));
                    storage.shutdown(Duration::from_secs(1)).await.unwrap();
                    assert_eq!(
                        storage
                            .cached_counters
                            .get(&counter)
                            .unwrap()
                            .hits(&counter),
                        if concurrent { 5 } else { 3 }
                    );
                    assert_eq!(
                        connection.calls.load(Ordering::SeqCst),
                        if concurrent { 2 } else { 1 }
                    );
                    assert_eq!(
                        connection.remote.load(Ordering::SeqCst),
                        (if apply_first { 3 } else { 0 }) + if concurrent { 2 } else { 0 }
                    );
                }
            }
        }

        #[derive(Clone)]
        struct PanickingConnection;

        impl ConnectionLike for PanickingConnection {
            fn req_packed_command<'a>(&'a mut self, _: &'a Cmd) -> RedisFuture<'a, Value> {
                panic!("simulated worker panic")
            }
            fn req_packed_commands<'a>(
                &'a mut self,
                _: &'a Pipeline,
                _: usize,
                _: usize,
            ) -> RedisFuture<'a, Vec<Value>> {
                panic!("simulated worker panic")
            }
            fn get_db(&self) -> i64 {
                0
            }
        }

        #[tokio::test]
        async fn unexpected_worker_panic_wakes_producers() {
            let (_error, outcome) = assert_worker_failure(|cache, state| {
                spawn_flush_worker(
                    Arc::new(TestProvider(PanickingConnection)),
                    cache,
                    state,
                    Arc::new(AtomicBool::new(false)),
                    1,
                )
            })
            .await;
            assert!(outcome.unwrap_err().is_panic());
        }

        #[tokio::test]
        async fn abort_before_first_poll_wakes_producers() {
            let (_error, outcome) = assert_worker_failure(|cache, state| {
                let worker = spawn_flush_worker(
                    Arc::new(TestProvider(MockRedisConnection::new(vec![]))),
                    cache,
                    state,
                    Arc::new(AtomicBool::new(false)),
                    1,
                );
                worker.abort();
                worker
            })
            .await;
            assert!(outcome.unwrap_err().is_cancelled());
        }
        mod shutdown {
            use super::*;
            use crate::storage::redis::CachedRedisHealth;
            use std::sync::atomic::AtomicUsize;
            use tokio::sync::{Notify, Semaphore};

            fn storage<C: ConnectionLike + Clone + Send + Sync + 'static>(
                connection: C,
                capacity: usize,
            ) -> CachedRedisStorage {
                let cached_counters = Arc::new(
                    CountersCacheBuilder::new()
                        .max_cached_counters(capacity)
                        .build(Duration::from_secs(30)),
                );
                let state = Arc::new(StorageState::default());
                let worker = spawn_flush_worker(
                    Arc::new(TestProvider(connection)),
                    Arc::clone(&cached_counters),
                    Arc::clone(&state),
                    Arc::new(AtomicBool::new(false)),
                    100,
                );
                CachedRedisStorage {
                    cached_counters,
                    async_redis_storage: AsyncRedisStorage::from_provider(Arc::new(
                        MockRedisConnection::new(vec![]),
                    )),
                    state,
                    worker: tokio::sync::Mutex::new(Some(worker)),
                    reservations: LocalReservationRegistry::new(1),
                }
            }

            #[tokio::test]
            async fn health_observes_idle_worker_loss_and_late_subscription() {
                let storage = storage(MockRedisConnection::new(vec![]), 1);
                let mut health = storage.subscribe();
                assert!(matches!(health.current(), CachedRedisHealth::Running));
                storage.worker.lock().await.as_ref().unwrap().abort();
                assert!(matches!(
                    tokio::time::timeout(Duration::from_secs(1), health.changed())
                        .await
                        .unwrap(),
                    Some(CachedRedisHealth::Failed(_))
                ));
                assert!(matches!(
                    storage.subscribe().current(),
                    CachedRedisHealth::Failed(_)
                ));
                assert!(storage.shutdown(Duration::from_secs(1)).await.is_err());
                drop(storage);
                assert!(health.changed().await.is_none());
            }

            #[tokio::test]
            async fn health_preserves_first_failure_across_shutdown_and_later_errors() {
                let storage = storage(MockRedisConnection::new(vec![]), 1);
                let health = storage.subscribe();
                storage.state.stop(
                    StorageErr::with_source(
                        "pool closed",
                        io::Error::new(io::ErrorKind::BrokenPipe, "original cause"),
                        false,
                    ),
                    &storage.cached_counters,
                );
                let CachedRedisHealth::Failed(first) = health.current() else {
                    panic!("expected failure")
                };
                assert_eq!(
                    first
                        .source()
                        .unwrap()
                        .downcast_ref::<io::Error>()
                        .unwrap()
                        .kind(),
                    io::ErrorKind::BrokenPipe
                );
                storage.state.close_admission();
                storage.state.stop(
                    StorageErr::internal("later failure"),
                    &storage.cached_counters,
                );
                assert!(storage.shutdown(Duration::from_secs(1)).await.is_err());
                let CachedRedisHealth::Failed(last) = health.current() else {
                    panic!("failure overwritten")
                };
                assert!(Arc::ptr_eq(&first, &last));
            }

            #[tokio::test]
            async fn health_shutdown_and_cancelled_notification_preserve_transitions() {
                let storage = storage(MockRedisConnection::new(vec![]), 1);
                let mut health = storage.subscribe();
                {
                    let mut change = std::pin::pin!(health.changed());
                    assert_pending(change.as_mut()).await;
                }
                // Hold admission open long enough to observe draining deterministically.
                let operation = storage.state.enter().unwrap();
                let mut shutdown = std::pin::pin!(storage.shutdown(Duration::from_secs(1)));
                assert_pending(shutdown.as_mut()).await;
                assert!(matches!(
                    health.changed().await,
                    Some(CachedRedisHealth::Draining)
                ));
                drop(operation);
                shutdown.await.unwrap();
                assert!(matches!(
                    health.changed().await,
                    Some(CachedRedisHealth::Stopped)
                ));
                storage.shutdown(Duration::ZERO).await.unwrap();
                assert!(matches!(
                    storage.subscribe().current(),
                    CachedRedisHealth::Stopped
                ));
            }

            #[tokio::test]
            async fn health_transient_write_failure_remains_running() {
                let attempts = Arc::new(AtomicUsize::new(0));
                let storage = CachedRedisStorage::builder_with_provider(Arc::new(TestProvider(
                    UnavailableConnection(Arc::clone(&attempts)),
                )))
                .batch_size(1)
                .flushing_period(Duration::from_millis(1))
                .build()
                .unwrap();
                let health = storage.subscribe();
                storage
                    .update_counter(&counter("health_transient", 10), 3)
                    .await
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(1), async {
                    while attempts.load(std::sync::atomic::Ordering::SeqCst) < 1 {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                storage
                    .update_counter(&counter("health_transient", 10), 2)
                    .await
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(1), async {
                    while attempts.load(std::sync::atomic::Ordering::SeqCst) < 2 {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                assert!(matches!(health.current(), CachedRedisHealth::Running));
                storage.shutdown(Duration::from_secs(1)).await.unwrap();
                assert!(matches!(health.current(), CachedRedisHealth::Stopped));
            }

            fn flush_command(counter: &Counter, delta: u64) -> Cmd {
                let mut command = redis::cmd("EVALSHA");
                command
                    .arg("4ea27f5b6faf30153f9e26e4d685d40435f3cc1d")
                    .arg(2)
                    .arg(key_for_counter(counter))
                    .arg(key_for_counters_of_limit(counter.limit()))
                    .arg(counter.window().as_secs())
                    .arg(delta);
                command
            }

            fn flush(counter: &Counter, delta: u64) -> MockCmd {
                let expires_at = SystemTime::now()
                    .add(counter.window())
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as i64;
                MockCmd::new(
                    flush_command(counter, delta),
                    Ok(vec![Value::Int(delta as i64), Value::Int(expires_at)]),
                )
            }

            struct FailFirstCheckout {
                started: Notify,
                release: Notify,
                calls: AtomicUsize,
                connection: MockRedisConnection,
            }

            #[async_trait::async_trait]
            impl AsyncRedisConnectionProvider for FailFirstCheckout {
                async fn acquire(&self) -> Result<AsyncRedisConnection<'_>, StorageErr> {
                    if self
                        .calls
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                        == 0
                    {
                        self.started.notify_one();
                        self.release.notified().await;
                        return Err(StorageErr::with_source(
                            "test checkout timeout",
                            io::Error::from(io::ErrorKind::TimedOut),
                            true,
                        ));
                    }
                    Ok(AsyncRedisConnection::new(self.connection.clone()))
                }
            }

            #[test]
            fn provider_builder_requires_a_runtime() {
                let provider = Arc::new(TestProvider(MockRedisConnection::new(vec![])));
                let error = CachedRedisStorage::builder_with_provider(provider)
                    .build()
                    .err()
                    .expect("worker must be bound to a runtime");
                assert!(error
                    .source()
                    .is_some_and(|cause| cause.is::<tokio::runtime::TryCurrentError>()));
            }

            #[tokio::test]
            async fn zero_delta_drains_without_acquiring_a_connection() {
                let counter = counter("zero_delta_drain", 10);
                let provider = Arc::new(FailFirstCheckout {
                    started: Notify::new(),
                    release: Notify::new(),
                    calls: AtomicUsize::new(0),
                    connection: MockRedisConnection::new(vec![]),
                });
                let storage = CachedRedisStorage::builder_with_provider(provider.clone())
                    .batch_size(1)
                    .build()
                    .unwrap();

                storage.update_counter(&counter, 0).await.unwrap();
                storage.shutdown(Duration::from_secs(1)).await.unwrap();

                assert_eq!(provider.calls.load(std::sync::atomic::Ordering::Relaxed), 0);
            }

            #[tokio::test]
            async fn provider_build_is_lazy_and_failed_checkout_preserves_concurrent_updates() {
                let counter = counter("provider_checkout_retry", 10);
                let provider = Arc::new(FailFirstCheckout {
                    started: Notify::new(),
                    release: Notify::new(),
                    calls: AtomicUsize::new(0),
                    connection: MockRedisConnection::new(vec![flush(&counter, 5)]),
                });
                let storage = CachedRedisStorage::builder_with_provider(provider.clone())
                    .flushing_period(Duration::from_millis(5))
                    .batch_size(1)
                    .build()
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(15)).await;
                assert_eq!(provider.calls.load(std::sync::atomic::Ordering::Relaxed), 0);
                storage.update_counter(&counter, 2).await.unwrap();
                tokio::time::timeout(Duration::from_secs(1), provider.started.notified())
                    .await
                    .unwrap();
                storage.update_counter(&counter, 3).await.unwrap();
                provider.release.notify_one();
                storage.shutdown(Duration::from_secs(1)).await.unwrap();
                assert_eq!(provider.calls.load(std::sync::atomic::Ordering::Relaxed), 2);
            }

            fn warm_counter(storage: &CachedRedisStorage, counter: &Counter) {
                storage.cached_counters.apply_remote_delta(
                    counter.clone(),
                    0,
                    0,
                    SystemTime::now() + counter.window(),
                );
            }

            async fn assert_pending<F: Future>(future: std::pin::Pin<&mut F>) {
                let mut future = future;
                std::future::poll_fn(|cx| {
                    assert!(future.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
            }

            #[derive(Clone)]
            struct HeldConnection {
                connection: MockRedisConnection,
                release: Arc<Semaphore>,
                started: Arc<Notify>,
                in_flight: Arc<AtomicUsize>,
            }

            impl HeldConnection {
                fn new(counter: &Counter) -> Self {
                    Self {
                        connection: MockRedisConnection::new(vec![flush(counter, 3)]),
                        release: Arc::new(Semaphore::new(0)),
                        started: Arc::new(Notify::new()),
                        in_flight: Arc::new(AtomicUsize::new(0)),
                    }
                }
            }

            struct InFlight(Arc<AtomicUsize>);
            impl Drop for InFlight {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                }
            }

            impl ConnectionLike for HeldConnection {
                fn req_packed_command<'a>(
                    &'a mut self,
                    command: &'a Cmd,
                ) -> RedisFuture<'a, Value> {
                    let response = self.connection.req_packed_command(command);
                    Box::pin(async {
                        self.in_flight
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let _in_flight = InFlight(Arc::clone(&self.in_flight));
                        self.started.notify_one();
                        let _permit = self.release.acquire().await.unwrap();
                        response.await
                    })
                }

                fn req_packed_commands<'a>(
                    &'a mut self,
                    pipeline: &'a Pipeline,
                    offset: usize,
                    count: usize,
                ) -> RedisFuture<'a, Vec<Value>> {
                    self.connection.req_packed_commands(pipeline, offset, count)
                }

                fn get_db(&self) -> i64 {
                    0
                }
            }

            async fn held_storage(counter: &Counter) -> (CachedRedisStorage, HeldConnection) {
                let connection = HeldConnection::new(counter);
                let storage = storage(connection.clone(), 1);
                storage.update_counter(counter, 3).await.unwrap();
                tokio::time::timeout(Duration::from_secs(1), connection.started.notified())
                    .await
                    .unwrap();
                (storage, connection)
            }

            #[tokio::test]
            async fn drains_below_batch_threshold_and_repeats() {
                let counter = counter("shutdown_small_batch", 10);
                let storage = storage(MockRedisConnection::new(vec![flush(&counter, 3)]), 10);
                warm_counter(&storage, &counter);
                storage.update_counter(&counter, 3).await.unwrap();
                storage.shutdown(Duration::from_secs(1)).await.unwrap();
                assert!(storage.worker.lock().await.is_none());
                assert_eq!(
                    storage
                        .cached_counters
                        .get(&counter)
                        .unwrap()
                        .pending_writes(),
                    Ok(0)
                );
                assert!(storage.state.check().is_ok());
                assert!(storage.update_counter(&counter, 1).await.is_err());
                storage.shutdown(Duration::ZERO).await.unwrap();
            }

            #[tokio::test]
            async fn drains_while_an_admitted_producer_waits_for_capacity() {
                let first = counter("shutdown_first", 10);
                let second = counter("shutdown_second", 10);
                let storage = storage(
                    MockRedisConnection::new(vec![flush(&first, 3), flush(&second, 2)]),
                    1,
                );
                warm_counter(&storage, &first);
                storage.update_counter(&first, 3).await.unwrap();
                let mut waiting = std::pin::pin!(storage.update_counter(&second, 2));
                assert_pending(waiting.as_mut()).await;
                let (shutdown, update) = tokio::time::timeout(Duration::from_secs(1), async {
                    tokio::join!(storage.shutdown(Duration::from_secs(1)), waiting)
                })
                .await
                .unwrap();
                shutdown.unwrap();
                update.unwrap();
                assert!(storage.worker.lock().await.is_none());
                assert_eq!(
                    storage
                        .cached_counters
                        .get(&second)
                        .unwrap()
                        .pending_writes(),
                    Ok(0)
                );
            }

            #[tokio::test]
            async fn concurrent_callers_share_the_first_deadline() {
                let counter = counter("shutdown_concurrent", 10);
                let (storage, connection) = held_storage(&counter).await;
                let mut first = std::pin::pin!(storage.shutdown(Duration::from_secs(1)));
                assert_pending(first.as_mut()).await;
                let mut second = std::pin::pin!(storage.shutdown(Duration::ZERO));
                assert_pending(second.as_mut()).await;
                assert!(storage.clear().await.is_err());
                connection.release.add_permits(1);
                let (first, second) = tokio::time::timeout(Duration::from_secs(1), async {
                    tokio::join!(first, second)
                })
                .await
                .unwrap();
                first.unwrap();
                second.unwrap();
                assert_eq!(
                    connection
                        .in_flight
                        .load(std::sync::atomic::Ordering::SeqCst),
                    0
                );
                assert!(storage.worker.lock().await.is_none());
            }

            #[tokio::test]
            async fn cancelling_a_follower_does_not_cancel_shutdown() {
                let counter = counter("shutdown_follower", 10);
                let (storage, connection) = held_storage(&counter).await;
                let mut first = std::pin::pin!(storage.shutdown(Duration::from_secs(1)));
                assert_pending(first.as_mut()).await;
                {
                    let mut second = std::pin::pin!(storage.shutdown(Duration::ZERO));
                    assert_pending(second.as_mut()).await;
                }
                assert!(storage.state.check().is_ok());
                connection.release.add_permits(1);
                tokio::time::timeout(Duration::from_secs(1), first)
                    .await
                    .unwrap()
                    .unwrap();
            }

            #[tokio::test]
            async fn cancelled_driver_aborts_and_later_call_joins_cleanup() {
                let counter = counter("shutdown_cancel", 10);
                let (storage, connection) = held_storage(&counter).await;
                {
                    let mut shutdown = std::pin::pin!(storage.shutdown(Duration::from_secs(1)));
                    assert_pending(shutdown.as_mut()).await;
                }
                assert!(storage.update_counter(&counter, 1).await.is_err());
                let error = tokio::time::timeout(
                    Duration::from_secs(1),
                    storage.shutdown(Duration::from_secs(1)),
                )
                .await
                .unwrap()
                .unwrap_err();
                assert!(root_cause(&error).to_string().contains("cancelled"));
                assert!(storage.worker.lock().await.is_none());
                assert_eq!(
                    connection
                        .in_flight
                        .load(std::sync::atomic::Ordering::SeqCst),
                    0
                );
            }

            #[tokio::test]
            async fn timeout_covers_admission_wait_and_wakes_producers() {
                let first = counter("shutdown_timeout", 10);
                let second = counter("shutdown_timeout_waiter", 10);
                let (storage, connection) = held_storage(&first).await;
                let mut waiting = std::pin::pin!(storage.update_counter(&second, 1));
                assert_pending(waiting.as_mut()).await;
                let error = storage
                    .shutdown(Duration::from_millis(5))
                    .await
                    .unwrap_err();
                assert!(root_cause(&error).is::<tokio::time::error::Elapsed>());
                let producer_error = tokio::time::timeout(Duration::from_secs(1), waiting)
                    .await
                    .unwrap()
                    .unwrap_err();
                assert!(root_cause(&producer_error).is::<tokio::time::error::Elapsed>());
                assert!(storage.worker.lock().await.is_none());
                assert_eq!(
                    connection
                        .in_flight
                        .load(std::sync::atomic::Ordering::SeqCst),
                    0
                );
                let repeated = storage.shutdown(Duration::from_secs(1)).await.unwrap_err();
                assert!(root_cause(&repeated).is::<tokio::time::error::Elapsed>());
            }

            #[tokio::test]
            async fn terminal_worker_error_is_joined_and_preserved() {
                let counter = counter("shutdown_terminal_error", 10);
                let expected = MockCmd::new::<Cmd, Value>(
                    flush_command(&counter, 3),
                    Err(RedisError::from((ErrorKind::Client, "terminal error"))),
                );
                let storage = storage(MockRedisConnection::new(vec![expected]), 1);
                storage.update_counter(&counter, 3).await.unwrap();
                let error = storage.shutdown(Duration::from_secs(1)).await.unwrap_err();
                assert!(root_cause(&error).is::<RedisError>());
                assert!(storage.worker.lock().await.is_none());
                let repeated = storage.shutdown(Duration::ZERO).await.unwrap_err();
                assert!(root_cause(&repeated).is::<RedisError>());
            }

            #[tokio::test]
            async fn panicking_worker_is_joined_before_shutdown_returns() {
                let counter = counter("shutdown_panic", 10);
                let storage = storage(PanickingConnection, 1);
                storage.update_counter(&counter, 3).await.unwrap();
                assert!(storage.shutdown(Duration::from_secs(1)).await.is_err());
                assert!(storage.worker.lock().await.is_none());
            }

            #[tokio::test]
            async fn ordinary_redis_shutdown_leaves_the_provider_usable() {
                let storage =
                    AsyncRedisStorage::from_provider(Arc::new(MockRedisConnection::new(vec![
                        MockCmd::new(redis::cmd("FLUSHDB"), Ok(Value::Okay)),
                    ])));
                storage.shutdown(Duration::ZERO).await.unwrap();
                storage.clear().await.unwrap();
            }

            #[derive(Clone)]
            struct UnavailableConnection(Arc<AtomicUsize>);

            impl ConnectionLike for UnavailableConnection {
                fn req_packed_command<'a>(&'a mut self, _: &'a Cmd) -> RedisFuture<'a, Value> {
                    self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Box::pin(async {
                        Err(io::Error::new(io::ErrorKind::TimedOut, "Redis unavailable").into())
                    })
                }

                fn req_packed_commands<'a>(
                    &'a mut self,
                    _: &'a Pipeline,
                    _: usize,
                    _: usize,
                ) -> RedisFuture<'a, Vec<Value>> {
                    Box::pin(async {
                        Err(io::Error::new(io::ErrorKind::TimedOut, "Redis unavailable").into())
                    })
                }

                fn get_db(&self) -> i64 {
                    0
                }
            }

            // A failed flush must not wait inside the attempt itself: pacing belongs to the
            // worker loop, which is the only caller that knows whether to retry at all.
            #[tokio::test]
            async fn transient_flush_failure_reports_no_progress_without_waiting() {
                let counter = counter("shutdown_retry_delay", 10);
                let attempts = Arc::new(AtomicUsize::new(0));
                let provider = TestProvider(UnavailableConnection(Arc::clone(&attempts)));
                let cache = CountersCacheBuilder::new().build(Duration::from_secs(30));
                cache.increase_by(&counter, 3).await.unwrap();
                cache.batcher().start_draining();
                let partitioned = AtomicBool::new(false);

                let mut flush = std::pin::pin!(flush_batcher_and_update_counters(
                    &provider,
                    &cache,
                    &partitioned,
                    100,
                ));
                std::future::poll_fn(|cx| {
                    assert!(matches!(
                        flush.as_mut().poll(cx),
                        Poll::Ready(Ok(Flushed::NoProgress))
                    ));
                    Poll::Ready(())
                })
                .await;
                assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
                assert_eq!(cache.get(&counter).unwrap().pending_writes(), Ok(3));
            }

            // Regression test: `start_draining` makes the batcher permanently ready, so a flush
            // that keeps failing used to re-enter with no wait at all - thousands of attempts a
            // second against a Redis that is already in trouble.
            #[tokio::test]
            async fn drain_paces_retries_against_a_failing_redis() {
                let counter = counter("shutdown_retry_pacing", 10);
                let attempts = Arc::new(AtomicUsize::new(0));
                let storage = storage(UnavailableConnection(Arc::clone(&attempts)), 1);
                storage.update_counter(&counter, 3).await.unwrap();

                assert!(storage.shutdown(Duration::from_millis(200)).await.is_err());

                let attempts = attempts.load(std::sync::atomic::Ordering::SeqCst);
                assert!(attempts > 0, "the drain must still try to flush");
                assert!(
                    attempts < 32,
                    "backing off should bound retries during the drain, got {attempts}"
                );
            }

            #[tokio::test]
            async fn shutdown_discards_uncertain_write_and_joins_without_replay() {
                let counter = counter("shutdown_unavailable", 10);
                let attempts = Arc::new(AtomicUsize::new(0));
                let storage = storage(UnavailableConnection(Arc::clone(&attempts)), 1);
                storage.update_counter(&counter, 3).await.unwrap();
                storage.shutdown(Duration::from_secs(1)).await.unwrap();
                assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
                assert!(storage.worker.lock().await.is_none());
                let cached = storage.cached_counters.get(&counter).unwrap();
                assert_eq!(cached.hits(&counter), 3);
                assert_eq!(cached.pending_writes(), Ok(0));
            }

            #[tokio::test]
            async fn dropping_storage_cancels_an_in_flight_worker() {
                let counter = counter("shutdown_drop", 10);
                let (storage, connection) = held_storage(&counter).await;
                drop(storage);
                tokio::time::timeout(Duration::from_secs(1), async {
                    while connection
                        .in_flight
                        .load(std::sync::atomic::Ordering::SeqCst)
                        != 0
                    {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
            }

            #[tokio::test]
            async fn limiter_forwards_shutdown_to_boxed_storage() {
                let counter = counter("shutdown_limiter", 10);
                let storage = storage(MockRedisConnection::new(vec![]), 1);
                let limiter = crate::AsyncRateLimiter::new_with_storage(Box::new(storage));
                limiter.add_limit(counter.limit().clone());
                limiter.shutdown(Duration::from_secs(1)).await.unwrap();
                assert!(limiter
                    .update_counters(counter.namespace(), &Context::default(), 1)
                    .await
                    .is_err());
                limiter.shutdown(Duration::ZERO).await.unwrap();
            }
        }
    }
}
