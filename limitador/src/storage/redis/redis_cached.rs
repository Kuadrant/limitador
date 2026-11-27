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
    DEFAULT_MAX_CACHED_COUNTERS, DEFAULT_RESPONSE_TIMEOUT_MS,
};
use crate::storage::{AsyncCounterStorage, Authorization, StorageErr};
use async_trait::async_trait;
use backon::{BackoffBuilder, ExponentialBuilder};
use metrics::gauge;
use redis::aio::{ConnectionLike, ConnectionManager, ConnectionManagerConfig};
use redis::{ConnectionInfo, ErrorKind, RedisError};
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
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
/// Dropping storage cancels the worker without guaranteeing a flush.
pub struct CachedRedisStorage {
    cached_counters: Arc<CountersCache>,
    async_redis_storage: AsyncRedisStorage,
    state: Arc<StorageState>,
    worker: JoinHandle<()>,
    // Local-memory only, not shared across processes - see `LocalReservationRegistry`'s docs.
    // A starting point, matching the accuracy trade-offs this backend already makes for
    // counters themselves; not meant for production multi-replica deployments yet.
    reservations: LocalReservationRegistry,
}

#[async_trait]
impl AsyncCounterStorage for CachedRedisStorage {
    // Read-only: a cache hit is served from the local cache, a cache miss reads the authoritative
    // value live from Redis (see `check_reading_misses`).
    #[tracing::instrument(skip_all)]
    async fn is_within_limits(&self, counter: &Counter, delta: u64) -> Result<bool, StorageErr> {
        self.state.check()?;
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
        self.state.check()?;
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
        self.state.check()?;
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
        self.state.check()?;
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
        self.state.check()?;
        self.async_redis_storage.get_counters(limits).await
    }

    #[tracing::instrument(skip_all)]
    async fn delete_counters(&self, limits: &HashSet<Arc<Limit>>) -> Result<(), StorageErr> {
        self.state.check()?;
        self.async_redis_storage.delete_counters(limits).await
    }

    #[tracing::instrument(skip_all)]
    async fn clear(&self) -> Result<(), StorageErr> {
        self.state.check()?;
        self.async_redis_storage.clear().await
    }

    // Local-memory only (see `LocalReservationRegistry`'s docs): admission is checked against
    // this instance's own cached view of each counter. A cache miss can't just default to 0.
    // Unlike `check_and_update` - which writes on every admitted call, so a wrong guess is
    // corrected in full by the very next flush (`apply_remote_delta` folds in whatever Redis has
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
        self.state.check()?;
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
        self.state.check()?;
        Ok(self.reservations.release(counters, reservation_id))
    }
}

impl CachedRedisStorage {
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

    pub async fn new(redis_url: &str) -> Result<Self, RedisError> {
        Self::new_with_options(
            redis_url,
            DEFAULT_BATCH_SIZE,
            Duration::from_secs(DEFAULT_FLUSHING_PERIOD_SEC),
            DEFAULT_MAX_CACHED_COUNTERS,
            Duration::from_millis(DEFAULT_RESPONSE_TIMEOUT_MS),
        )
        .await
    }

    async fn new_with_options(
        redis_url: &str,
        batch_size: usize,
        flushing_period: Duration,
        max_cached_counters: usize,
        response_timeout: Duration,
    ) -> Result<Self, RedisError> {
        validate_cache_options(batch_size, max_cached_counters)?;
        let info = ConnectionInfo::from_str(redis_url)?;
        let mut redis_conn_manager = ConnectionManager::new_with_config(
            redis::Client::open(info)
                .expect("This couldn't fail in the past, yet now it did somehow!"),
            ConnectionManagerConfig::default()
                .set_connection_timeout(Some((response_timeout * 3) + Duration::from_millis(50)))
                .set_response_timeout(Some(response_timeout))
                .set_number_of_retries(1),
        )
        .await?;

        load_scripts(
            &mut redis_conn_manager,
            ASYNC_SCRIPTS.into_iter().chain([BATCH_UPDATE_COUNTERS]),
        )
        .await?;
        Ok(Self::start_worker(
            Arc::new(redis_conn_manager),
            batch_size,
            flushing_period,
            max_cached_counters,
        ))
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
            worker,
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

pub struct CachedRedisStorageBuilder {
    redis_url: String,
    batch_size: usize,
    flushing_period: Duration,
    max_cached_counters: usize,
    response_timeout: Duration,
}

impl CachedRedisStorageBuilder {
    pub fn new(redis_url: &str) -> Self {
        Self {
            redis_url: redis_url.to_string(),
            batch_size: DEFAULT_BATCH_SIZE,
            flushing_period: Duration::from_secs(DEFAULT_FLUSHING_PERIOD_SEC),
            max_cached_counters: DEFAULT_MAX_CACHED_COUNTERS,
            response_timeout: Duration::from_millis(DEFAULT_RESPONSE_TIMEOUT_MS),
        }
    }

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

    pub fn response_timeout(mut self, response_timeout: Duration) -> Self {
        self.response_timeout = response_timeout;
        self
    }

    pub async fn build(self) -> Result<CachedRedisStorage, RedisError> {
        CachedRedisStorage::new_with_options(
            &self.redis_url,
            self.batch_size,
            self.flushing_period,
            self.max_cached_counters,
            self.response_timeout,
        )
        .await
    }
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

async fn update_counters<C: ConnectionLike>(
    redis_conn: &mut C,
    counters_and_deltas: HashMap<Counter, Arc<CachedCounterValue>>,
) -> Result<CounterUpdates, (CounterUpdates, StorageErr)> {
    let redis_script = redis::Script::new(BATCH_UPDATE_COUNTERS);
    let mut script_invocation = redis_script.prepare_invoke();

    let res = if counters_and_deltas.is_empty() {
        Default::default()
    } else {
        let mut res: Vec<(Counter, u64, u64, SystemTime)> =
            Vec::with_capacity(counters_and_deltas.len());

        for (counter, value) in counters_and_deltas {
            let (delta, last_value_from_redis) = match value.pending_writes_and_value() {
                Ok(pending) => pending,
                Err(()) => {
                    return Err((
                        res,
                        StorageErr::internal(
                            "cached counter changed while collecting pending writes",
                        ),
                    ))
                }
            };
            if delta > 0 {
                script_invocation.key(key_for_counter(&counter));
                script_invocation.key(key_for_counters_of_limit(counter.limit()));
                script_invocation.arg(counter.window().as_secs());
                script_invocation.arg(delta);
                // We need to store the counter in the actual order we are sending it to the script
                res.push((counter, last_value_from_redis, delta, UNIX_EPOCH));
            }
        }

        if res.is_empty() {
            return Ok(res);
        }

        // The redis crate is not working with tables, thus the response will be a Vec of counter values
        let script_res: Vec<i64> = match script_invocation
            .invoke_async(redis_conn)
            .instrument(info_span!("datastore"))
            .await
        {
            Ok(res) => res,
            Err(err) => {
                return Err((res, err.into()));
            }
        };

        let (results, remainder) = script_res.as_chunks::<2>();
        if !remainder.is_empty() || results.len() != res.len() {
            let error = RedisError::from((
                redis::ErrorKind::UnexpectedReturnType,
                "Redis batch script returned an unexpected number of values",
            ));
            return Err((res, error.into()));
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

    Ok(res)
}

enum FlushError {
    Acquire(StorageErr),
    Update(CounterUpdates, StorageErr),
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
                return Ok(Vec::new());
            }
            if !partitioned.load(Ordering::Acquire) {
                info!("Flushing {} counter updates", counters.len());
            }
            let mut connection = provider.acquire().await.map_err(FlushError::Acquire)?;
            update_counters(&mut connection, counters)
                .await
                .map_err(|(updates, error)| FlushError::Update(updates, error))
        })
        .await;

    match result {
        Ok(updates) => {
            if !updates.is_empty() {
                flip_partitioned(partitioned, false);
            }
            for (counter, new_value, remote_deltas, ttl) in updates {
                cached_counters.apply_remote_delta(counter, new_value, remote_deltas, ttl);
            }
        }
        Err(FlushError::Acquire(error)) if error.is_transient() => {
            if flip_partitioned(partitioned, true) {
                warn!("Error acquiring Redis connection for flush: {}", error);
            }
            return Ok(Flushed::NoProgress);
        }
        Err(FlushError::Update(updates, error)) if error.is_transient() => {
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
        Err(FlushError::Acquire(error) | FlushError::Update(_, error)) => return Err(error),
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

#[derive(Default)]
struct StorageState {
    failure: OnceLock<Arc<StorageErr>>,
}

impl StorageState {
    fn stop(&self, cause: StorageErr, counters: &CountersCache) {
        let _ = self.failure.set(Arc::new(cause));
        counters.close();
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

struct WorkerFailureGuard {
    state: Arc<StorageState>,
    counters: Arc<CountersCache>,
    cause: Option<StorageErr>,
}

impl WorkerFailureGuard {
    fn fail(&mut self, cause: StorageErr) {
        self.cause = Some(cause);
    }
}

impl Drop for WorkerFailureGuard {
    fn drop(&mut self) {
        let cause = self
            .cause
            .take()
            .unwrap_or_else(|| StorageErr::internal("cached Redis worker terminated unexpectedly"));
        self.state.stop(cause, &self.counters);
    }
}

impl Drop for CachedRedisStorage {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

fn spawn_flush_worker(
    provider: Arc<dyn AsyncRedisConnectionProvider>,
    cached_counters: Arc<CountersCache>,
    state: Arc<StorageState>,
    partitioned: Arc<AtomicBool>,
    batch_size: usize,
) -> tokio::task::JoinHandle<()> {
    let mut guard = WorkerFailureGuard {
        state,
        counters: Arc::clone(&cached_counters),
        cause: None,
    };
    let flushing_period = cached_counters.batcher().flush_interval();
    let mut next_retry_delay = retry_delays(flushing_period);
    tokio::spawn(async move {
        loop {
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
                Ok(Flushed::NoProgress) => tokio::time::sleep(next_retry_delay()).await,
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
        flush_batcher_and_update_counters, update_counters, Flushed,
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
    async fn errs_on_bad_url() {
        let result = CachedRedisStorage::new("cassandra://127.0.0.1:6379").await;
        assert!(result.is_err());
        assert_eq!(result.err().unwrap().kind(), ErrorKind::InvalidClientConfig);
    }

    #[tokio::test]
    async fn errs_on_connection_issue() {
        let result = CachedRedisStorage::new("redis://127.0.0.1:21").await;
        assert!(result.is_err());
        let error = result.err().unwrap();
        assert_eq!(error.kind(), ErrorKind::Io);
        assert!(error.is_connection_refusal())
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

        let mut result = update_counters(&mut mock_client, counters_and_deltas)
            .await
            .unwrap();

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
    async fn flush_batcher_reverts_on_err() {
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
        cache.batcher().add(counter.clone(), value).await.unwrap();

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

        let c = cached_counters.get(&counter).unwrap();
        assert_eq!(c.hits(&counter), 5);
        assert_eq!(c.pending_writes(), Ok(3));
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
            .batch_size(1)
            .build()
            .unwrap();
        assert!(!cached.is_within_limits(&counter, 9).await.unwrap());
        redis::cmd("SCRIPT")
            .arg("FLUSH")
            .query_async::<()>(&mut observer)
            .await
            .unwrap();
        cached.update_counter(&counter, 3).await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let persisted: u64 = redis::cmd("GET")
                    .arg(&key)
                    .query_async(&mut observer)
                    .await
                    .unwrap();
                if persisted == 5 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("cached writes must reach the existing Redis counter");
        assert!(!ordinary.is_within_limits(&counter, 6).await.unwrap());
    }

    mod worker_failure {
        use super::*;
        use crate::storage::local_reservations::LocalReservationRegistry;
        use crate::storage::redis::counters_cache::AddError;
        use crate::storage::redis::redis_cached::{spawn_flush_worker, StorageState};
        use crate::storage::redis::{AsyncRedisConnection, AsyncRedisConnectionProvider};
        use crate::storage::StorageErr;
        use redis::aio::ConnectionLike;
        use redis::{Pipeline, RedisFuture};
        use std::error::Error;
        use std::future::Future;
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
            let provider = Arc::new(StopDuringAcquire {
                state: Arc::clone(&state),
                counters: Arc::clone(&cached_counters),
                connection: MockRedisConnection::new(vec![MockCmd::new(
                    redis::cmd("FLUSHDB"),
                    reply,
                )]),
            });
            let worker = spawn_flush_worker(
                provider.clone(),
                Arc::clone(&cached_counters),
                Arc::clone(&state),
                Arc::new(AtomicBool::new(false)),
                1,
            );
            CachedRedisStorage {
                cached_counters,
                async_redis_storage: AsyncRedisStorage::from_provider(provider),
                state,
                worker,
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
            let cache = Arc::new(
                CountersCacheBuilder::new()
                    .max_cached_counters(1)
                    .build(Duration::from_secs(60)),
            );
            let state = Arc::new(StorageState::default());
            let first = counter("failed_worker", 10);
            cache.increase_by(&first, 1).await.unwrap();

            let worker = start_worker(Arc::clone(&cache), Arc::clone(&state));
            let outcome = tokio::time::timeout(Duration::from_secs(1), worker)
                .await
                .expect("worker must stop");
            let error = state.check().unwrap_err();
            assert!(!error.is_transient());
            let next = counter("blocked_update", 10);
            let result = tokio::time::timeout(Duration::from_secs(1), cache.increase_by(&next, 1))
                .await
                .expect("a stopped worker must reject new queue entries promptly");
            assert!(matches!(result, Err(AddError::Closed)));
            (error, outcome)
        }

        #[tokio::test]
        async fn recorded_worker_failure_wakes_a_producer_waiting_for_capacity() {
            let cache = CountersCacheBuilder::new()
                .max_cached_counters(1)
                .build(Duration::from_secs(60));
            let state = StorageState::default();
            cache.increase_by(&counter("queued", 10), 1).await.unwrap();
            let next = counter("blocked_update", 10);
            let mut waiting = std::pin::pin!(cache.increase_by(&next, 1));
            std::future::poll_fn(|cx| {
                assert!(waiting.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;

            state.stop(StorageErr::internal("test worker failure"), &cache);
            let error = tokio::time::timeout(Duration::from_secs(1), waiting)
                .await
                .expect("blocked producer must wake")
                .unwrap_err();
            let error = state.explain(error);
            assert!(root_cause(&error)
                .to_string()
                .contains("test worker failure"));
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

        #[tokio::test]
        async fn transient_flush_error_retries_without_failing_storage() {
            let counter = counter("transient_worker", 10);
            let cache = Arc::new(CountersCacheBuilder::new().build(Duration::from_secs(60)));
            cache.increase_by(&counter, 1).await.unwrap();
            let command = || {
                let mut command = redis::cmd("EVALSHA");
                command
                    .arg("4ea27f5b6faf30153f9e26e4d685d40435f3cc1d")
                    .arg(2)
                    .arg(key_for_counter(&counter))
                    .arg(key_for_counters_of_limit(counter.limit()))
                    .arg(60)
                    .arg(1);
                command
            };
            let expires_at = SystemTime::now()
                .add(Duration::from_secs(30))
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as i64;
            let connection = MockRedisConnection::new(vec![
                MockCmd::new(
                    command(),
                    Err::<Value, _>(
                        io::Error::new(io::ErrorKind::TimedOut, "temporary write failure").into(),
                    ),
                ),
                MockCmd::new(command(), Ok(vec![Value::Int(8), Value::Int(expires_at)])),
            ]);
            let partitioned = Arc::new(AtomicBool::new(false));
            let state = Arc::new(StorageState::default());
            let worker = spawn_flush_worker(
                Arc::new(TestProvider(connection)),
                Arc::clone(&cache),
                Arc::clone(&state),
                Arc::clone(&partitioned),
                1,
            );
            tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    state.check().unwrap();
                    if cache.get(&counter).unwrap().hits(&counter) == 8 {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("worker should retry and reconcile Redis usage");
            assert!(!partitioned.load(std::sync::atomic::Ordering::Acquire));
            assert_eq!(cache.get(&counter).unwrap().pending_writes(), Ok(0));
            worker.abort();
            assert!(worker.await.unwrap_err().is_cancelled());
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
    }

    mod provider {
        use super::*;
        use std::error::Error;
        use std::sync::atomic::AtomicUsize;
        use tokio::sync::Notify;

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

        fn flush(counter: &Counter, delta: u64, authoritative_hits: i64) -> MockCmd {
            let expires_at = SystemTime::now()
                .add(counter.window())
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as i64;
            MockCmd::new(
                flush_command(counter, delta),
                Ok(vec![Value::Int(authoritative_hits), Value::Int(expires_at)]),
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
        async fn zero_delta_flush_does_not_acquire_a_connection() {
            let counter = counter("zero_delta_drain", 10);
            let provider = Arc::new(FailFirstCheckout {
                started: Notify::new(),
                release: Notify::new(),
                calls: AtomicUsize::new(0),
                connection: MockRedisConnection::new(vec![]),
            });
            let cache = CountersCacheBuilder::new().build(Duration::from_secs(30));
            cache.increase_by(&counter, 0).await.unwrap();
            let result = flush_batcher_and_update_counters(
                provider.as_ref(),
                &cache,
                &AtomicBool::new(false),
                1,
            )
            .await
            .unwrap();
            assert_eq!(result, Flushed::Progress);

            assert_eq!(provider.calls.load(std::sync::atomic::Ordering::Relaxed), 0);
        }

        #[tokio::test]
        async fn provider_build_is_lazy_and_failed_checkout_preserves_concurrent_updates() {
            let counter = counter("provider_checkout_retry", 10);
            let provider = Arc::new(FailFirstCheckout {
                started: Notify::new(),
                release: Notify::new(),
                calls: AtomicUsize::new(0),
                connection: MockRedisConnection::new(vec![flush(&counter, 5, 8)]),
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
            tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    storage.state.check().unwrap();
                    if storage
                        .cached_counters
                        .get(&counter)
                        .unwrap()
                        .hits(&counter)
                        == 8
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("worker must retry the checkout and flush both reports");
            assert_eq!(provider.calls.load(std::sync::atomic::Ordering::Relaxed), 2);
        }

        struct ClosedProvider;

        #[async_trait::async_trait]
        impl AsyncRedisConnectionProvider for ClosedProvider {
            async fn acquire(&self) -> Result<AsyncRedisConnection<'_>, StorageErr> {
                Err(StorageErr::internal("test Redis pool is closed"))
            }
        }

        #[tokio::test]
        async fn terminal_checkout_failure_stops_cached_storage() {
            let storage = CachedRedisStorage::builder_with_provider(Arc::new(ClosedProvider))
                .batch_size(1)
                .build()
                .unwrap();
            let counter = counter("terminal_checkout_failure", 10);
            storage.update_counter(&counter, 3).await.unwrap();
            tokio::time::timeout(Duration::from_secs(1), async {
                while !storage.worker.is_finished() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("terminal checkout failure must stop the cached worker");

            let error = storage.update_counter(&counter, 1).await.unwrap_err();
            assert!(!error.is_transient());
            assert!(error
                .source()
                .unwrap()
                .to_string()
                .contains("test Redis pool is closed"));
            assert_eq!(
                storage
                    .cached_counters
                    .get(&counter)
                    .unwrap()
                    .pending_writes(),
                Ok(3)
            );
        }

        struct HeldCheckout(Arc<Notify>);

        #[async_trait::async_trait]
        impl AsyncRedisConnectionProvider for HeldCheckout {
            async fn acquire(&self) -> Result<AsyncRedisConnection<'_>, StorageErr> {
                self.0.notify_one();
                std::future::pending().await
            }
        }

        #[tokio::test]
        async fn dropping_storage_releases_worker_provider_during_checkout() {
            let started = Arc::new(Notify::new());
            let provider = Arc::new(HeldCheckout(started.clone()));
            let worker_provider = Arc::downgrade(&provider);
            let storage = CachedRedisStorage::builder_with_provider(provider)
                .batch_size(1)
                .build()
                .unwrap();
            storage
                .update_counter(&counter("drop_during_checkout", 10), 1)
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(1), started.notified())
                .await
                .unwrap();

            drop(storage);

            tokio::time::timeout(Duration::from_secs(1), async {
                while worker_provider.upgrade().is_some() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("dropping storage must abort checkout and release the provider");
        }
    }
}
