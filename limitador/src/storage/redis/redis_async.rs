extern crate redis;

use self::redis::aio::{ConnectionManager, ConnectionManagerConfig};
use self::redis::ConnectionInfo;
use crate::counter::Counter;
use crate::limit::Limit;
use crate::reservation::ReservationId;
use crate::storage::keys::*;
use crate::storage::redis::scripts::{SCRIPT_RESERVE, SCRIPT_UPDATE_COUNTER, VALUES_AND_TTLS};
use crate::storage::redis::{is_limited, AsyncRedisConnectionProvider};
use crate::storage::{AsyncCounterStorage, Authorization, StorageErr};
use async_trait::async_trait;
use redis::aio::ConnectionLike;
use redis::{ErrorKind, RedisError, ServerErrorKind};
use std::collections::HashSet;
use std::ops::Deref;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{info_span, Instrument};

// Note: this implementation does not guarantee exact limits. Ensuring that we
// never go over the limits would hurt performance. This implementation
// sacrifices a bit of accuracy to be more performant.

// TODO: the code of this implementation is almost identical to the blocking
// one. The only exception is that the functions defined are "async" and all the
// calls to the client need to include ".await". We'll need to think about how
// to remove this duplication.

#[derive(Clone)]
pub struct AsyncRedisStorage {
    provider: Arc<dyn AsyncRedisConnectionProvider>,
}

#[async_trait]
impl AsyncCounterStorage for AsyncRedisStorage {
    #[tracing::instrument(skip_all)]
    async fn is_within_limits(&self, counter: &Counter, delta: u64) -> Result<bool, StorageErr> {
        let mut con = self.provider.acquire().await?;

        match redis::cmd("GET")
            .arg(key_for_counter(counter))
            .query_async::<Option<i64>>(&mut con)
            .instrument(info_span!("datastore"))
            .await?
        {
            Some(val) => {
                Ok(u64::try_from(val).unwrap_or(0).saturating_add(delta) <= counter.max_value())
            }
            None => Ok(counter.max_value().checked_sub(delta).is_some()),
        }
    }

    #[tracing::instrument(skip_all)]
    async fn update_counter(&self, counter: &Counter, delta: u64) -> Result<(), StorageErr> {
        let mut con = self.provider.acquire().await?;

        redis::Script::new(SCRIPT_UPDATE_COUNTER)
            .key(key_for_counter(counter))
            .key(key_for_counters_of_limit(counter.limit()))
            .arg(counter.window().as_secs())
            .arg(delta)
            .invoke_async::<()>(&mut con)
            .instrument(info_span!("datastore"))
            .await?;

        Ok(())
    }

    #[tracing::instrument(skip_all)]
    async fn check<'a>(
        &self,
        counters: &mut Vec<Counter>,
        delta: u64,
    ) -> Result<Authorization, StorageErr> {
        let mut con = self.provider.acquire().await?;
        Ok(Self::evaluate(&mut con, counters, delta)
            .await?
            .unwrap_or(Authorization::Ok))
    }

    #[tracing::instrument(skip_all)]
    async fn check_and_update<'a>(
        &self,
        counters: &mut Vec<Counter>,
        delta: u64,
    ) -> Result<Authorization, StorageErr> {
        let mut con = self.provider.acquire().await?;
        let counter_keys: Vec<Vec<u8>> = counters.iter().map(key_for_counter).collect();

        if let Some(res) = Self::evaluate(&mut con, counters, delta).await? {
            return Ok(res);
        }

        let script = redis::Script::new(SCRIPT_UPDATE_COUNTER);
        let mut pipeline = redis::pipe();
        let mut pipeline = &mut pipeline;
        for (counter_idx, key) in counter_keys.iter().enumerate() {
            let counter = &counters[counter_idx];
            pipeline = pipeline
                .invoke_script(
                    script
                        .key(key)
                        .key(key_for_counters_of_limit(counter.limit()))
                        .arg(counter.window().as_secs())
                        .arg(delta),
                )
                .ignore()
        }
        if let Err(err) = pipeline
            .query_async::<()>(&mut con)
            .instrument(info_span!("datastore"))
            .await
        {
            if err.kind() == ErrorKind::Server(ServerErrorKind::NoScript) {
                script.prepare_invoke().load_async(&mut con).await?;
                pipeline
                    .query_async::<()>(&mut con)
                    .instrument(info_span!("datastore"))
                    .await?;
            } else {
                Err(err)?;
            }
        }

        Ok(Authorization::Ok)
    }

    #[tracing::instrument(skip_all)]
    async fn get_counters(
        &self,
        limits: &HashSet<Arc<Limit>>,
    ) -> Result<HashSet<Counter>, StorageErr> {
        let mut res = HashSet::new();
        let mut con = self.provider.acquire().await?;

        for limit in limits {
            let counter_keys = {
                redis::cmd("SMEMBERS")
                    .arg(key_for_counters_of_limit(limit))
                    .query_async::<HashSet<Vec<u8>>>(&mut con)
                    .instrument(info_span!("datastore"))
                    .await?
            };

            for counter_key in counter_keys {
                let mut counter: Counter =
                    counter_from_counter_key(&counter_key, Arc::clone(limit));

                // If the key does not exist, it means that the counter expired,
                // so we don't have to return it.
                // TODO: we should delete the counter from the set of counters
                // associated with the limit taking into account that we should
                // do the "get" + "delete if none" atomically.
                // This does not cause any bugs, but consumes memory
                // unnecessarily.
                let option = {
                    redis::cmd("GET")
                        .arg(&counter_key)
                        .query_async::<Option<i64>>(&mut con)
                        .instrument(info_span!("datastore"))
                        .await?
                };
                if let Some(val) = option {
                    counter.set_remaining(
                        limit
                            .max_value()
                            .saturating_sub(u64::try_from(val).unwrap_or(0)),
                    );
                    let ttl: i64 = {
                        redis::cmd("TTL")
                            .arg(&counter_key)
                            .query_async(&mut con)
                            .instrument(info_span!("datastore"))
                            .await?
                    };
                    counter.set_expires_in(Duration::from_secs(u64::try_from(ttl).unwrap_or(0)));

                    res.insert(counter);
                }
            }
        }

        Ok(res)
    }

    #[tracing::instrument(skip_all)]
    async fn delete_counters(&self, limits: &HashSet<Arc<Limit>>) -> Result<(), StorageErr> {
        for limit in limits {
            self.delete_counters_associated_with_limit(limit.deref())
                .instrument(info_span!("datastore"))
                .await?
        }
        Ok(())
    }

    #[tracing::instrument(skip_all)]
    async fn clear(&self) -> Result<(), StorageErr> {
        let mut con = self.provider.acquire().await?;
        redis::cmd("FLUSHDB")
            .query_async::<()>(&mut con)
            .instrument(info_span!("datastore"))
            .await?;
        Ok(())
    }

    #[tracing::instrument(skip_all)]
    async fn reserve(
        &self,
        counters: &mut Vec<Counter>,
        reservation_id: &ReservationId,
        check_amount: u64,
        hold_amount: u64,
        ttl: Duration,
    ) -> Result<Authorization, StorageErr> {
        debug_assert!(hold_amount <= check_amount);

        let mut con = self.provider.acquire().await?;

        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;

        let script = redis::Script::new(SCRIPT_RESERVE);
        let mut invocation = script.prepare_invoke();
        for counter in counters.iter() {
            invocation.key(key_for_counter(counter));
            invocation.key(key_for_reservations(counter));
            invocation.key(key_for_counters_of_limit(counter.limit()));
        }
        for counter in counters.iter() {
            invocation.arg(counter.window().as_secs());
            invocation.arg(counter.max_value());
        }
        invocation
            .arg(check_amount)
            .arg(hold_amount)
            .arg(ttl.as_millis() as i64)
            .arg(reservation_id.as_str())
            .arg(now_ms);

        let raw: Vec<i64> = invocation
            .invoke_async(&mut con)
            .instrument(info_span!("datastore"))
            .await?;
        let admitted = raw.last().copied().unwrap_or(0) == 1;

        let mut first_limited = None;
        for (i, counter) in counters.iter_mut().enumerate() {
            let value = raw[i * 3].max(0) as u64;
            let outstanding = raw[i * 3 + 1].max(0) as u64;
            let window_ttl_ms = raw[i * 3 + 2].max(0) as u64;
            // Admission is checked against `check_amount` (the raw, requested amount - see
            // `RateLimiter::reserve`'s doc comment), but `remaining` must reflect what's
            // actually held going forward, which is `hold_amount` - otherwise it understates
            // capacity whenever policy clamps the hold below what was requested. When denied,
            // `SCRIPT_RESERVE` never persists `hold_amount`, so it must be excluded here too.
            let total = value + outstanding + check_amount;
            let granted_hold = if admitted { hold_amount } else { 0 };

            let remaining = counter
                .max_value()
                .checked_sub(value + outstanding + granted_hold);
            counter.set_remaining(remaining.unwrap_or_default());
            counter.set_expires_in(Duration::from_millis(window_ttl_ms));
            if first_limited.is_none() && total > counter.max_value() {
                first_limited = Some(counter.limit().name().map(|n| n.to_owned()));
            }
        }

        if admitted {
            Ok(Authorization::Ok)
        } else {
            Ok(Authorization::Limited(first_limited.unwrap_or(None)))
        }
    }

    #[tracing::instrument(skip_all)]
    async fn release_reservation(
        &self,
        counters: &[Counter],
        reservation_id: &ReservationId,
    ) -> Result<bool, StorageErr> {
        if counters.is_empty() {
            return Ok(false);
        }

        let mut con = self.provider.acquire().await?;

        let mut pipeline = redis::pipe();
        for counter in counters {
            pipeline.hdel(key_for_reservations(counter), reservation_id.as_str());
        }

        let removed: Vec<i64> = pipeline
            .query_async(&mut con)
            .instrument(info_span!("datastore"))
            .await?;

        Ok(removed.into_iter().any(|removed| removed > 0))
    }
}

impl AsyncRedisStorage {
    /// Shared by [`AsyncCounterStorage::check`] and [`AsyncCounterStorage::check_and_update`]:
    /// reads every counter's current value and ttl in one round trip (`VALUES_AND_TTLS` is a
    /// read-only `GET`+`PTTL` per key), annotating each with its `remaining`/`expires_in`, and
    /// returns the first counter found over its limit, if any. Never mutates any stored value.
    async fn evaluate(
        con: &mut impl ConnectionLike,
        counters: &mut [Counter],
        delta: u64,
    ) -> Result<Option<Authorization>, StorageErr> {
        let counter_keys: Vec<Vec<u8>> = counters.iter().map(key_for_counter).collect();

        let script = redis::Script::new(VALUES_AND_TTLS);
        let mut script_invocation = script.prepare_invoke();
        for counter_key in &counter_keys {
            script_invocation.key(counter_key);
        }

        let script_res: Vec<Option<i64>> = script_invocation
            .invoke_async(con)
            .instrument(info_span!("datastore"))
            .await?;

        Ok(is_limited(counters, delta, script_res))
    }

    /// Use host-managed connections without connecting or preloading scripts.
    pub fn from_provider(provider: Arc<dyn AsyncRedisConnectionProvider>) -> Self {
        Self { provider }
    }

    pub async fn new(redis_url: &str) -> Result<Self, RedisError> {
        let info = ConnectionInfo::from_str(redis_url)?;
        Self::new_with_conn_manager(
            ConnectionManager::new_with_config(
                redis::Client::open(info)
                    .expect("This couldn't fail in the past, yet now it did somehow!"),
                ConnectionManagerConfig::default()
                    .set_connection_timeout(None)
                    .set_response_timeout(None),
            )
            .await?,
        )
        .await
    }

    pub async fn new_with_conn_manager(
        mut conn_manager: ConnectionManager,
    ) -> Result<Self, RedisError> {
        Self::load_script(&mut conn_manager, SCRIPT_UPDATE_COUNTER).await?;
        Self::load_script(&mut conn_manager, VALUES_AND_TTLS).await?;
        Self::load_script(&mut conn_manager, SCRIPT_RESERVE).await?;
        Ok(Self::from_provider(Arc::new(conn_manager)))
    }

    async fn delete_counters_associated_with_limit(&self, limit: &Limit) -> Result<(), StorageErr> {
        let mut con = self.provider.acquire().await?;
        let counter_keys = {
            redis::cmd("SMEMBERS")
                .arg(key_for_counters_of_limit(limit))
                .query_async::<HashSet<Vec<u8>>>(&mut con)
                .instrument(info_span!("datastore"))
                .await?
        };

        for counter_key in counter_keys {
            redis::cmd("DEL")
                .arg(counter_key)
                .query_async::<()>(&mut con)
                .instrument(info_span!("datastore"))
                .await?;
        }

        redis::cmd("DEL")
            .arg(key_for_counters_of_limit(limit))
            .query_async::<()>(&mut con)
            .await?;

        Ok(())
    }

    pub(super) async fn load_script(
        con: &mut impl ConnectionLike,
        script: &str,
    ) -> Result<(), RedisError> {
        let script = redis::Script::new(script);
        script.prepare_invoke().load_async(con).await?;
        Ok(())
    }

    // Used by `CachedRedisStorage::reserve` to prime its local cache on a miss with the real
    // value/ttl, the same way `check_and_update`'s own cache-miss path eventually reconciles
    // via `apply_remote_delta` - without this, a counter only ever touched through
    // Reserve/Commit would never get a cache entry at all, and `reserve` would always see it
    // as empty regardless of what's actually been committed to Redis.
    pub(super) async fn values_and_window_ttls(
        &self,
        counters: &[Counter],
    ) -> Result<Vec<(u64, Duration)>, StorageErr> {
        let mut con = self.provider.acquire().await?;

        let script = redis::Script::new(VALUES_AND_TTLS);
        let mut invocation = script.prepare_invoke();
        for counter in counters {
            invocation.key(key_for_counter(counter));
        }

        let raw: Vec<Option<i64>> = invocation
            .invoke_async(&mut con)
            .instrument(info_span!("datastore"))
            .await?;

        Ok(counters
            .iter()
            .zip(raw.chunks(2))
            .map(|(counter, pair)| {
                let value = pair[0].unwrap_or(0).max(0) as u64;
                let ttl = match pair[1] {
                    Some(ms) if ms >= 0 => Duration::from_millis(ms as u64),
                    _ => counter.window(),
                };
                (value, ttl)
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use crate::counter::Counter;
    use crate::limit::{Context, Expression, Limit};
    use crate::reservation::ReservationId;
    use crate::storage::keys::key_for_reservations;
    use crate::storage::redis::AsyncRedisStorage;
    use crate::storage::{AsyncCounterStorage, Authorization};
    use redis::ErrorKind;
    use serial_test::serial;
    use std::sync::Arc;
    use std::time::Duration;

    fn counter(namespace: &str, max_value: u64) -> Counter {
        let limit = Arc::new(Limit::new(
            namespace,
            max_value,
            60,
            vec![],
            Vec::<Expression>::default(),
        ));
        Counter::new(limit, &Context::default())
            .unwrap()
            .expect("must have a counter")
    }

    #[tokio::test]
    async fn errs_on_bad_url() {
        let result = AsyncRedisStorage::new("cassandra://127.0.0.1:6379").await;
        assert!(result.is_err());
        assert_eq!(result.err().unwrap().kind(), ErrorKind::InvalidClientConfig);
    }

    #[tokio::test]
    async fn errs_on_connection_issue() {
        let result = AsyncRedisStorage::new("redis://127.0.0.1:21").await;
        assert!(result.is_err());
        let error = result.err().unwrap();
        assert_eq!(error.kind(), ErrorKind::Io);
        assert!(error.is_connection_refusal())
    }

    #[tokio::test]
    #[serial]
    async fn does_not_apply_default_response_timeout() {
        let redis_url = "redis://127.0.0.1:6379";
        let storage = AsyncRedisStorage::new(redis_url).await.unwrap();
        let mut connection = redis::Client::open(redis_url)
            .unwrap()
            .get_multiplexed_async_connection()
            .await
            .unwrap();

        redis::cmd("CLIENT")
            .arg("PAUSE")
            .arg(1_000)
            .arg("ALL")
            .query_async::<()>(&mut connection)
            .await
            .unwrap();

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            storage.is_within_limits(&counter("async_slow_response", 10), 1),
        )
        .await
        .expect("Redis should resume after its one-second pause")
        .expect("ordinary async storage should allow responses slower than 500ms");
        assert!(result);
    }

    #[tokio::test]
    #[serial]
    async fn check_and_update_reloads_missing_script() {
        let storage = AsyncRedisStorage::new("redis://127.0.0.1:6379")
            .await
            .unwrap();
        storage.clear().await.unwrap();
        let mut counters = vec![counter("async_missing_script", 10)];
        let mut connection = storage.provider.acquire().await.unwrap();

        redis::cmd("SCRIPT")
            .arg("FLUSH")
            .query_async::<()>(&mut connection)
            .await
            .unwrap();

        let authorization = storage.check_and_update(&mut counters, 1).await.unwrap();
        assert!(matches!(authorization, Authorization::Ok));
        let value: u64 = redis::cmd("GET")
            .arg(crate::storage::keys::key_for_counter(&counters[0]))
            .query_async(&mut connection)
            .await
            .unwrap();
        assert_eq!(value, 1);
    }

    #[tokio::test]
    #[serial]
    async fn reserve_with_hold_amount_zero_creates_no_entry() {
        let storage = AsyncRedisStorage::new("redis://127.0.0.1:6379")
            .await
            .unwrap();
        storage.clear().await.unwrap();
        let mut counters = vec![counter("async_reserve_hold_zero_test", 10)];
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

        let mut con = storage.provider.acquire().await.unwrap();
        let reservations_key = key_for_reservations(&counters[0]);
        let exists: bool = redis::cmd("EXISTS")
            .arg(&reservations_key)
            .query_async(&mut con)
            .await
            .unwrap();
        assert!(!exists, "no reservation hash should have been written");

        let released = storage
            .release_reservation(&counters, &reservation_id)
            .await
            .unwrap();
        assert!(!released, "nothing should have been held to release");
    }

    #[tokio::test]
    #[serial]
    async fn reserve_with_check_amount_zero_creates_no_reservation_entry() {
        let storage = AsyncRedisStorage::new("redis://127.0.0.1:6379")
            .await
            .unwrap();
        storage.clear().await.unwrap();
        let mut counters = vec![counter("async_reserve_check_zero_test", 10)];
        let reservation_id = ReservationId::new();

        let auth = storage
            .reserve(
                &mut counters,
                &reservation_id,
                0,
                0,
                Duration::from_secs(60),
            )
            .await
            .unwrap();
        assert!(matches!(auth, Authorization::Ok));

        let mut con = storage.provider.acquire().await.unwrap();
        let reservations_key = key_for_reservations(&counters[0]);
        let exists: bool = redis::cmd("EXISTS")
            .arg(&reservations_key)
            .query_async(&mut con)
            .await
            .unwrap();
        assert!(!exists, "no reservation hash should have been written");

        let released = storage
            .release_reservation(&counters, &reservation_id)
            .await
            .unwrap();
        assert!(!released, "nothing should have been held to release");
    }

    #[tokio::test]
    #[serial]
    async fn remaining_reflects_hold_amount_not_check_amount() {
        let storage = AsyncRedisStorage::new("redis://127.0.0.1:6379")
            .await
            .unwrap();
        storage.clear().await.unwrap();
        // max_value=1000, requesting/checking 500 but policy (e.g. max_fraction) clamps
        // the actual hold down to 100.
        let mut counters = vec![counter("async_remaining_reflects_hold_amount_test", 1000)];
        let reservation_id = ReservationId::new();

        let auth = storage
            .reserve(
                &mut counters,
                &reservation_id,
                500,
                100,
                Duration::from_secs(60),
            )
            .await
            .unwrap();
        assert!(matches!(auth, Authorization::Ok));
        assert_eq!(
            counters[0].remaining(),
            Some(900),
            "remaining must reflect the 100 actually held, not the 500 that was checked"
        );

        // A second reservation for the remaining true capacity (900) must be admitted -
        // proving the backend's own admission math already agrees with `remaining`.
        let auth2 = storage
            .reserve(
                &mut counters,
                &ReservationId::new(),
                900,
                900,
                Duration::from_secs(60),
            )
            .await
            .unwrap();
        assert!(matches!(auth2, Authorization::Ok));
    }
    #[tokio::test]
    #[serial]
    async fn injected_storage_retains_existing_counters_with_new_maximum() {
        let original = AsyncRedisStorage::new("redis://127.0.0.1:6379")
            .await
            .unwrap();
        original.clear().await.unwrap();
        original
            .update_counter(&counter("provider_existing", 10), 7)
            .await
            .unwrap();

        let manager = redis::aio::ConnectionManager::new(
            redis::Client::open("redis://127.0.0.1:6379").unwrap(),
        )
        .await
        .unwrap();
        let injected = AsyncRedisStorage::from_provider(Arc::new(manager));
        let mut counters = vec![counter("provider_existing", 20)];
        assert!(matches!(
            injected.check(&mut counters, 0).await.unwrap(),
            Authorization::Ok
        ));
        assert_eq!(counters[0].remaining(), Some(13));
        assert_eq!(
            original
                .get_counters(&std::collections::HashSet::from([Arc::new(
                    counters[0].limit().clone()
                )]))
                .await
                .unwrap()
                .len(),
            1
        );
    }

    mod provider {
        use super::*;
        use crate::storage::keys::{key_for_counter, key_for_counters_of_limit};
        use crate::storage::redis::scripts::{SCRIPT_UPDATE_COUNTER, VALUES_AND_TTLS};
        use crate::storage::redis::{AsyncRedisConnection, AsyncRedisConnectionProvider};
        use async_trait::async_trait;
        use redis::aio::ConnectionLike;
        use redis::{Cmd, Pipeline, RedisFuture, Value};
        use redis_test::{MockCmd, MockRedisConnection};
        use std::error::Error;
        use std::io;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::{Mutex, MutexGuard};

        struct Provider {
            connection: Mutex<MockRedisConnection>,
            acquisitions: AtomicUsize,
        }

        impl Provider {
            fn new(commands: Vec<MockCmd>) -> Arc<Self> {
                Arc::new(Self {
                    connection: Mutex::new(
                        MockRedisConnection::new(commands).assert_all_commands_consumed(),
                    ),
                    acquisitions: AtomicUsize::new(0),
                })
            }
        }

        struct Lease<'a> {
            guard: MutexGuard<'a, MockRedisConnection>,
            _not_sync: std::cell::Cell<()>,
        }

        impl ConnectionLike for Lease<'_> {
            fn req_packed_command<'a>(&'a mut self, cmd: &'a Cmd) -> RedisFuture<'a, Value> {
                self.guard.req_packed_command(cmd)
            }

            fn req_packed_commands<'a>(
                &'a mut self,
                pipeline: &'a Pipeline,
                offset: usize,
                count: usize,
            ) -> RedisFuture<'a, Vec<Value>> {
                self.guard.req_packed_commands(pipeline, offset, count)
            }

            fn get_db(&self) -> i64 {
                self.guard.get_db()
            }
        }

        #[async_trait]
        impl AsyncRedisConnectionProvider for Provider {
            async fn acquire(
                &self,
            ) -> Result<AsyncRedisConnection<'_>, crate::storage::StorageErr> {
                self.acquisitions.fetch_add(1, Ordering::SeqCst);
                let guard = self.connection.try_lock().map_err(|error| {
                    crate::storage::StorageErr::with_source(
                        "connection already leased",
                        error,
                        false,
                    )
                })?;
                Ok(AsyncRedisConnection::new(Lease {
                    guard,
                    _not_sync: std::cell::Cell::new(()),
                }))
            }
        }

        fn read(counter: &Counter) -> Cmd {
            let mut command = redis::cmd("EVALSHA");
            command
                .arg(redis::Script::new(VALUES_AND_TTLS).get_hash())
                .arg(1)
                .arg(key_for_counter(counter));
            command
        }

        fn write(counter: &Counter) -> Pipeline {
            let mut pipeline = redis::pipe();
            pipeline
                .invoke_script(
                    redis::Script::new(SCRIPT_UPDATE_COUNTER)
                        .key(key_for_counter(counter))
                        .key(key_for_counters_of_limit(counter.limit()))
                        .arg(60)
                        .arg(1),
                )
                .ignore();
            pipeline
        }

        #[test]
        fn construction_and_clone_do_not_acquire() {
            let provider = Provider::new(vec![]);
            let storage = AsyncRedisStorage::from_provider(provider.clone());
            let _clone = storage.clone();
            assert_eq!(provider.acquisitions.load(Ordering::SeqCst), 0);
        }

        #[tokio::test]
        async fn check_and_update_uses_one_lease_and_releases_on_error() {
            for fails in [false, true] {
                let counter = counter("provider_single_lease", 10);
                let response = if fails {
                    Err(io::Error::new(io::ErrorKind::TimedOut, "write timed out").into())
                } else {
                    Ok(Value::Nil)
                };
                let provider = Provider::new(vec![
                    MockCmd::new(read(&counter), Ok(vec![Value::Int(0), Value::Int(60_000)])),
                    MockCmd::with_values(write(&counter), response.map(|v| vec![v])),
                ]);
                let storage = AsyncRedisStorage::from_provider(provider.clone());
                let result = storage.check_and_update(&mut vec![counter], 1).await;
                if fails {
                    assert!(result.err().unwrap().is_transient());
                } else {
                    assert!(matches!(result.unwrap(), Authorization::Ok));
                }
                assert_eq!(provider.acquisitions.load(Ordering::SeqCst), 1);
                assert!(provider.connection.try_lock().is_ok());
            }
        }

        #[tokio::test]
        async fn update_recovers_missing_script_on_same_lease() {
            let counter = counter("provider_missing_script", 10);
            let script = redis::Script::new(SCRIPT_UPDATE_COUNTER);
            let mut eval = redis::cmd("EVALSHA");
            eval.arg(script.get_hash())
                .arg(2)
                .arg(key_for_counter(&counter))
                .arg(key_for_counters_of_limit(counter.limit()))
                .arg(60)
                .arg(1);
            let provider = Provider::new(vec![
                MockCmd::new(
                    eval.clone(),
                    Err::<Value, _>(redis::RedisError::from((
                        redis::ErrorKind::Server(redis::ServerErrorKind::NoScript),
                        "missing script",
                    ))),
                ),
                MockCmd::new(
                    redis::cmd("SCRIPT").arg("LOAD").arg(SCRIPT_UPDATE_COUNTER),
                    Ok(script.get_hash()),
                ),
                MockCmd::new(eval, Ok(Value::Nil)),
            ]);
            let storage = AsyncRedisStorage::from_provider(provider.clone());
            storage.update_counter(&counter, 1).await.unwrap();
            assert_eq!(provider.acquisitions.load(Ordering::SeqCst), 1);
            assert!(provider.connection.try_lock().is_ok());
        }

        #[tokio::test]
        async fn administrative_operations_return_leases() {
            let counter = counter("provider_admin", 10);
            let key = key_for_counter(&counter);
            let index = key_for_counters_of_limit(counter.limit());
            let members = || {
                MockCmd::new(
                    redis::cmd("SMEMBERS").arg(&index),
                    Ok(vec![Value::BulkString(key.clone())]),
                )
            };
            let provider = Provider::new(vec![
                members(),
                MockCmd::new(redis::cmd("GET").arg(&key), Ok(7_i64)),
                MockCmd::new(redis::cmd("TTL").arg(&key), Ok(30_i64)),
                members(),
                MockCmd::new(redis::cmd("DEL").arg(&key), Ok(1_i64)),
                MockCmd::new(redis::cmd("DEL").arg(&index), Ok(1_i64)),
            ]);
            let storage = AsyncRedisStorage::from_provider(provider.clone());
            let limits = std::collections::HashSet::from([Arc::new(counter.limit().clone())]);
            let counters = storage.get_counters(&limits).await.unwrap();
            assert_eq!(counters.len(), 1);
            assert_eq!(counters.iter().next().unwrap().remaining(), Some(3));
            assert_eq!(provider.acquisitions.load(Ordering::SeqCst), 1);
            storage.delete_counters(&limits).await.unwrap();
            assert_eq!(provider.acquisitions.load(Ordering::SeqCst), 2);
            assert!(provider.connection.try_lock().is_ok());
        }

        #[tokio::test]
        async fn acquisition_error_retains_cause_and_classification() {
            struct Unavailable;
            #[async_trait]
            impl AsyncRedisConnectionProvider for Unavailable {
                async fn acquire(
                    &self,
                ) -> Result<AsyncRedisConnection<'_>, crate::storage::StorageErr> {
                    Err(crate::storage::StorageErr::with_source(
                        "pool unavailable",
                        io::Error::new(io::ErrorKind::TimedOut, "acquisition timeout"),
                        true,
                    ))
                }
            }
            let storage = AsyncRedisStorage::from_provider(Arc::new(Unavailable));
            let error = storage.clear().await.unwrap_err();
            assert_eq!(error.msg(), "pool unavailable");
            assert!(error.is_transient());
            assert_eq!(
                error
                    .source()
                    .unwrap()
                    .downcast_ref::<io::Error>()
                    .unwrap()
                    .kind(),
                io::ErrorKind::TimedOut
            );
        }
    }
}
