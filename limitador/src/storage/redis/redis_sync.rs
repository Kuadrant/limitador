extern crate redis;

use self::redis::{Commands, ConnectionInfo, ConnectionLike, IntoConnectionInfo, RedisError};
use crate::counter::Counter;
use crate::limit::Limit;
use crate::reservation::ReservationId;
use crate::storage::keys::*;
use crate::storage::redis::scripts::{SCRIPT_RESERVE, SCRIPT_UPDATE_COUNTER, VALUES_AND_TTLS};
use crate::storage::redis::{is_limited, SyncRedisConnection, SyncRedisConnectionProvider};
use crate::storage::{Authorization, CounterStorage, StorageErr};
use r2d2::{ManageConnection, Pool};
use std::collections::HashSet;
use std::ops::Deref;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DEFAULT_REDIS_URL: &str = "redis://127.0.0.1:6379";
const MAX_REDIS_CONNS: u32 = 20; // TODO: make it configurable

// Note: this implementation does no guarantee exact limits. Ensuring that we
// never go over the limits would hurt performance. This implementation
// sacrifices a bit of accuracy to be more performant.

pub struct RedisStorage {
    provider: Arc<dyn SyncRedisConnectionProvider>,
}

impl CounterStorage for RedisStorage {
    #[tracing::instrument(skip_all)]
    fn is_within_limits(&self, counter: &Counter, delta: u64) -> Result<bool, StorageErr> {
        let mut con = self.provider.acquire()?;

        match con.get::<Vec<u8>, Option<i64>>(key_for_counter(counter))? {
            Some(val) => {
                Ok(u64::try_from(val).unwrap_or(0).saturating_add(delta) <= counter.max_value())
            }
            None => Ok(counter.max_value().checked_sub(delta).is_some()),
        }
    }

    #[tracing::instrument(skip_all)]
    fn add_counter(&self, _limit: &Limit) -> Result<(), StorageErr> {
        Ok(())
    }

    #[tracing::instrument(skip_all)]
    fn update_counter(&self, counter: &Counter, delta: u64) -> Result<(), StorageErr> {
        let mut con = self.provider.acquire()?;

        redis::Script::new(SCRIPT_UPDATE_COUNTER)
            .key(key_for_counter(counter))
            .key(key_for_counters_of_limit(counter.limit()))
            .arg(counter.window().as_secs())
            .arg(delta)
            .invoke::<()>(&mut con)?;

        Ok(())
    }

    #[tracing::instrument(skip_all)]
    fn check(&self, counters: &mut Vec<Counter>, delta: u64) -> Result<Authorization, StorageErr> {
        let mut con = self.provider.acquire()?;
        Ok(Self::evaluate(&mut con, counters, delta)?.unwrap_or(Authorization::Ok))
    }

    #[tracing::instrument(skip_all)]
    fn check_and_update(
        &self,
        counters: &mut Vec<Counter>,
        delta: u64,
    ) -> Result<Authorization, StorageErr> {
        let mut con = self.provider.acquire()?;
        if let Some(res) = Self::evaluate(&mut con, counters, delta)? {
            return Ok(res);
        }

        // TODO: this can be optimized by using pipelines with multiple updates
        for counter in counters.iter() {
            redis::Script::new(SCRIPT_UPDATE_COUNTER)
                .key(key_for_counter(counter))
                .key(key_for_counters_of_limit(counter.limit()))
                .arg(counter.window().as_secs())
                .arg(delta)
                .invoke::<()>(&mut con)?;
        }

        Ok(Authorization::Ok)
    }

    #[tracing::instrument(skip_all)]
    fn get_counters(&self, limits: &HashSet<Arc<Limit>>) -> Result<HashSet<Counter>, StorageErr> {
        let mut res = HashSet::new();

        let mut con = self.provider.acquire()?;

        for limit in limits {
            let counter_keys =
                con.smembers::<Vec<u8>, HashSet<Vec<u8>>>(key_for_counters_of_limit(limit))?;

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
                if let Some(val) = con.get::<Vec<u8>, Option<i64>>(counter_key.clone())? {
                    counter.set_remaining(
                        limit
                            .max_value()
                            .saturating_sub(u64::try_from(val).unwrap_or(0)),
                    );
                    let ttl = con.ttl(&counter_key)?;
                    counter.set_expires_in(Duration::from_secs(ttl));

                    res.insert(counter);
                }
            }
        }

        Ok(res)
    }

    #[tracing::instrument(skip_all)]
    fn delete_counters(&self, limits: &HashSet<Arc<Limit>>) -> Result<(), StorageErr> {
        let mut con = self.provider.acquire()?;

        for limit in limits {
            let counter_keys = con
                .smembers::<Vec<u8>, HashSet<Vec<u8>>>(key_for_counters_of_limit(limit.deref()))?;

            for counter_key in counter_keys {
                con.del::<_, ()>(counter_key)?;
            }
            con.del::<_, ()>(key_for_counters_of_limit(limit))?;
        }

        Ok(())
    }

    #[tracing::instrument(skip_all)]
    fn clear(&self) -> Result<(), StorageErr> {
        let mut con = self.provider.acquire()?;
        redis::cmd("FLUSHDB").exec(&mut con)?;
        Ok(())
    }

    #[tracing::instrument(skip_all)]
    fn reserve(
        &self,
        counters: &mut Vec<Counter>,
        reservation_id: &ReservationId,
        check_amount: u64,
        hold_amount: u64,
        ttl: Duration,
    ) -> Result<Authorization, StorageErr> {
        debug_assert!(hold_amount <= check_amount);

        let mut con = self.provider.acquire()?;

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

        let raw: Vec<i64> = invocation.invoke(&mut con)?;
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
    fn release_reservation(
        &self,
        counters: &[Counter],
        reservation_id: &ReservationId,
    ) -> Result<bool, StorageErr> {
        if counters.is_empty() {
            return Ok(false);
        }

        let mut con = self.provider.acquire()?;

        let mut pipeline = redis::pipe();
        for counter in counters {
            pipeline.hdel(key_for_reservations(counter), reservation_id.as_str());
        }

        let removed: Vec<i64> = pipeline.query(&mut con)?;

        Ok(removed.into_iter().any(|removed| removed > 0))
    }
}

impl RedisStorage {
    /// Use host-managed blocking connections without connecting or preloading scripts.
    pub fn from_provider(provider: Arc<dyn SyncRedisConnectionProvider>) -> Self {
        Self { provider }
    }

    /// Shared by [`CounterStorage::check`] and [`CounterStorage::check_and_update`]: reads
    /// every counter's current value and ttl in one round trip, annotating each with its
    /// `remaining`/`expires_in`, and returns the first counter found over its limit, if any.
    /// Never mutates any stored value.
    fn evaluate(
        con: &mut SyncRedisConnection<'_>,
        counters: &mut [Counter],
        delta: u64,
    ) -> Result<Option<Authorization>, StorageErr> {
        let counter_keys: Vec<Vec<u8>> = counters.iter().map(key_for_counter).collect();

        let script = redis::Script::new(VALUES_AND_TTLS);
        let mut script_invocation = script.prepare_invoke();
        for counter_key in &counter_keys {
            script_invocation.key(counter_key);
        }
        let script_res: Vec<Option<i64>> = script_invocation.invoke(con)?;

        Ok(is_limited(counters, delta, script_res))
    }

    pub fn new(redis_url: &str) -> Result<Self, String> {
        let conn_manager = match RedisConnectionManager::new(redis_url) {
            Ok(conn_manager) => conn_manager,
            Err(err) => {
                return Err(err.to_string());
            }
        };
        match Pool::builder()
            .connection_timeout(Duration::from_secs(3))
            .max_size(MAX_REDIS_CONNS)
            .build(conn_manager)
        {
            Ok(conn_pool) => Ok(Self::from_provider(Arc::new(conn_pool))),
            Err(err) => Err(err.to_string()),
        }
    }
}

impl<M> SyncRedisConnectionProvider for Pool<M>
where
    M: ManageConnection<Connection: ConnectionLike>,
{
    fn acquire(&self) -> Result<SyncRedisConnection<'_>, StorageErr> {
        Ok(SyncRedisConnection::new(self.get()?))
    }
}

// The RedisConnectionManager is very similar to the one found in the r2d2_redis
// crate. That crate has not been updated in a long time and depends on an old
// version of the Redis crate. That's why I decided not to import it.

#[derive(Debug)]
pub struct RedisConnectionManager {
    connection_info: ConnectionInfo,
}

impl RedisConnectionManager {
    pub fn new<T: IntoConnectionInfo>(params: T) -> Result<Self, RedisError> {
        Ok(Self {
            connection_info: params.into_connection_info()?,
        })
    }
}

impl ManageConnection for RedisConnectionManager {
    type Connection = redis::Connection;
    type Error = RedisError;

    fn connect(&self) -> Result<Self::Connection, Self::Error> {
        match redis::Client::open(self.connection_info.clone()) {
            Ok(client) => client.get_connection(),
            Err(err) => Err(err),
        }
    }

    fn is_valid(&self, conn: &mut Self::Connection) -> Result<(), Self::Error> {
        redis::cmd("PING").query(conn)
    }

    fn has_broken(&self, conn: &mut Self::Connection) -> bool {
        !conn.is_open()
    }
}

impl Default for RedisStorage {
    fn default() -> Self {
        Self::new(DEFAULT_REDIS_URL).unwrap()
    }
}

impl From<::r2d2::Error> for StorageErr {
    fn from(e: ::r2d2::Error) -> Self {
        Self {
            msg: e.to_string(),
            source: Some(Box::new(e)),
            transient: false,
        }
    }
}

#[cfg(test)]
mod test {
    use crate::counter::Counter;
    use crate::limit::{Context, Expression, Limit};
    use crate::reservation::ReservationId;
    use crate::storage::keys::key_for_counter;
    use crate::storage::keys::key_for_reservations;
    use crate::storage::redis::RedisStorage;
    use crate::storage::{Authorization, CounterStorage};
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

    #[test]
    fn check_and_update_uses_one_blocking_lease() {
        use crate::storage::keys::key_for_counters_of_limit;
        use crate::storage::redis::scripts::{SCRIPT_UPDATE_COUNTER, VALUES_AND_TTLS};
        use crate::storage::redis::{SyncRedisConnection, SyncRedisConnectionProvider};
        use crate::storage::StorageErr;
        use r2d2::{ManageConnection, Pool};
        use redis::{RedisError, Script, Value};
        use redis_test::{MockCmd, MockRedisConnection};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct MockManager(MockRedisConnection);
        impl ManageConnection for MockManager {
            type Connection = MockRedisConnection;
            type Error = RedisError;

            fn connect(&self) -> Result<Self::Connection, Self::Error> {
                Ok(self.0.clone())
            }

            fn is_valid(&self, _: &mut Self::Connection) -> Result<(), Self::Error> {
                Ok(())
            }

            fn has_broken(&self, _: &mut Self::Connection) -> bool {
                false
            }
        }

        struct CountingProvider {
            pool: Pool<MockManager>,
            checkouts: AtomicUsize,
        }

        impl SyncRedisConnectionProvider for CountingProvider {
            fn acquire(&self) -> Result<SyncRedisConnection<'_>, StorageErr> {
                self.checkouts.fetch_add(1, Ordering::Relaxed);
                self.pool.acquire()
            }
        }

        let counter = counter("sync_provider", 10);
        let key = key_for_counter(&counter);
        let limit_key = key_for_counters_of_limit(counter.limit());
        let connection = MockRedisConnection::new([
            MockCmd::new(
                redis::cmd("EVALSHA")
                    .arg(Script::new(VALUES_AND_TTLS).get_hash())
                    .arg(1)
                    .arg(&key),
                Ok(Value::Array(vec![Value::Nil, Value::Int(-2)])),
            ),
            MockCmd::new(
                redis::cmd("EVALSHA")
                    .arg(Script::new(SCRIPT_UPDATE_COUNTER).get_hash())
                    .arg(2)
                    .arg(&key)
                    .arg(&limit_key)
                    .arg(60)
                    .arg(1),
                Ok(Value::Int(1)),
            ),
        ]);
        let provider = Arc::new(CountingProvider {
            pool: Pool::builder()
                .max_size(1)
                .connection_timeout(Duration::from_secs(1))
                .build(MockManager(connection.clone()))
                .unwrap(),
            checkouts: AtomicUsize::new(0),
        });
        let storage = RedisStorage::from_provider(provider.clone());
        assert_eq!(provider.checkouts.load(Ordering::Relaxed), 0);
        assert!(matches!(
            storage.check_and_update(&mut vec![counter], 1).unwrap(),
            Authorization::Ok
        ));
        assert_eq!(provider.checkouts.load(Ordering::Relaxed), 1);
        let guard = provider
            .pool
            .try_get()
            .expect("lease must return to the pool");
        assert!(guard.is_empty());
    }

    // Regression test for the bug fixed by adding `NX` to `SCRIPT_UPDATE_COUNTER`'s
    // `expire` call: `Reserve` pre-creates a counter's key at value 0 to start its window,
    // so the first real `update_counter` after it (here, via `Commit`) must not treat that
    // as "a fresh key" and re-anchor the TTL - the window `Reserve` already started must be
    // preserved.
    #[test]
    #[serial]
    fn reserve_then_update_counter_does_not_extend_the_ttl() {
        let storage = RedisStorage::default();
        storage.clear().unwrap();

        let namespace = "reserve_then_update_ttl_test";
        let limit = Arc::new(Limit::new(
            namespace,
            10,
            60,
            vec![],
            Vec::<Expression>::default(),
        ));
        let ctx = Context::default();
        let mut counters = vec![Counter::new(limit, &ctx).unwrap().unwrap()];

        let reservation_id = ReservationId::new();
        let auth = storage
            .reserve(
                &mut counters,
                &reservation_id,
                1,
                1,
                Duration::from_secs(60),
            )
            .unwrap();
        assert!(matches!(auth, Authorization::Ok));

        let key = key_for_counter(&counters[0]);
        let mut con = storage.provider.acquire().unwrap();
        let ttl_after_reserve: i64 = redis::cmd("PTTL").arg(&key).query(&mut con).unwrap();
        assert!(
            ttl_after_reserve > 0,
            "expected Reserve to have already started the counter's window"
        );

        // A real, if brief, sleep so a "window reset" would show up as the TTL going back up
        // towards the full 60s, not just measurement noise around an unchanged value.
        std::thread::sleep(Duration::from_millis(50));

        storage.update_counter(&counters[0], 1).unwrap();

        let ttl_after_update: i64 = redis::cmd("PTTL").arg(&key).query(&mut con).unwrap();
        assert!(
            ttl_after_update <= ttl_after_reserve,
            "the counter's real first update must not re-anchor the window Reserve already \
             started: ttl_after_reserve={ttl_after_reserve}ms, ttl_after_update={ttl_after_update}ms"
        );
    }

    #[test]
    #[serial]
    fn reserve_with_hold_amount_zero_creates_no_entry() {
        let storage = RedisStorage::default();
        storage.clear().unwrap();
        let mut counters = vec![counter("reserve_hold_zero_test", 10)];
        let reservation_id = ReservationId::new();

        let auth = storage
            .reserve(
                &mut counters,
                &reservation_id,
                10,
                0,
                Duration::from_secs(60),
            )
            .unwrap();
        assert!(matches!(auth, Authorization::Ok));

        let mut con = storage.provider.acquire().unwrap();
        let reservations_key = key_for_reservations(&counters[0]);
        let exists: bool = redis::cmd("EXISTS")
            .arg(&reservations_key)
            .query(&mut con)
            .unwrap();
        assert!(!exists, "no reservation hash should have been written");

        let released = storage
            .release_reservation(&counters, &reservation_id)
            .unwrap();
        assert!(!released, "nothing should have been held to release");
    }

    #[test]
    #[serial]
    fn reserve_with_check_amount_zero_creates_no_reservation_entry() {
        let storage = RedisStorage::default();
        storage.clear().unwrap();
        let mut counters = vec![counter("reserve_check_zero_test", 10)];
        let reservation_id = ReservationId::new();

        let auth = storage
            .reserve(
                &mut counters,
                &reservation_id,
                0,
                0,
                Duration::from_secs(60),
            )
            .unwrap();
        assert!(matches!(auth, Authorization::Ok));

        let mut con = storage.provider.acquire().unwrap();
        let reservations_key = key_for_reservations(&counters[0]);
        let exists: bool = redis::cmd("EXISTS")
            .arg(&reservations_key)
            .query(&mut con)
            .unwrap();
        assert!(!exists, "no reservation hash should have been written");

        let released = storage
            .release_reservation(&counters, &reservation_id)
            .unwrap();
        assert!(!released, "nothing should have been held to release");
    }

    #[test]
    #[serial]
    fn remaining_reflects_hold_amount_not_check_amount() {
        let storage = RedisStorage::default();
        storage.clear().unwrap();
        // max_value=1000, requesting/checking 500 but policy (e.g. max_fraction) clamps
        // the actual hold down to 100.
        let mut counters = vec![counter("remaining_reflects_hold_amount_test", 1000)];
        let reservation_id = ReservationId::new();

        let auth = storage
            .reserve(
                &mut counters,
                &reservation_id,
                500,
                100,
                Duration::from_secs(60),
            )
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
            .unwrap();
        assert!(matches!(auth2, Authorization::Ok));
    }

    #[test]
    fn errs_on_bad_url() {
        let result = RedisStorage::new("cassandra://127.0.0.1:6379");
        assert!(result.is_err());
        assert_eq!(
            result.err().unwrap(),
            "Redis URL did not parse - InvalidClientConfig".to_string()
        )
    }

    #[test]
    fn errs_on_connection_issue() {
        // this used to panic! And I really don't see how to bubble the redis error back up:
        // r2d2 consumes it
        // RedisError are not publicly constructable
        // So using String as error type… sad
        let result = RedisStorage::new("redis://127.0.0.1:21");
        assert!(result.is_err());
        assert!(result.err().unwrap().contains("Connection refused"));
    }

    #[test]
    #[ignore]
    fn create_storage_with_custom_url() {
        let _r = RedisStorage::new("redis://127.0.0.1:6379");
    }
}
