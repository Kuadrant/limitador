use crate::storage::StorageErr;
use async_trait::async_trait;
use redis::aio::{ConnectionLike, ConnectionManager};
use redis::{
    Cmd, ConnectionLike as BlockingConnectionLike, Pipeline, RedisFuture, RedisResult, Value,
};
use std::fmt;

pub struct AsyncRedisConnection<'a> {
    inner: Box<dyn ConnectionLike + Send + 'a>,
}

impl<'a> AsyncRedisConnection<'a> {
    pub fn new<C>(connection: C) -> Self
    where
        C: ConnectionLike + Send + 'a,
    {
        Self {
            inner: Box::new(connection),
        }
    }
}

impl fmt::Debug for AsyncRedisConnection<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncRedisConnection")
            .finish_non_exhaustive()
    }
}

impl ConnectionLike for AsyncRedisConnection<'_> {
    fn req_packed_command<'a>(&'a mut self, cmd: &'a Cmd) -> RedisFuture<'a, Value> {
        self.inner.req_packed_command(cmd)
    }

    fn req_packed_commands<'a>(
        &'a mut self,
        pipeline: &'a Pipeline,
        offset: usize,
        count: usize,
    ) -> RedisFuture<'a, Vec<Value>> {
        self.inner.req_packed_commands(pipeline, offset, count)
    }

    fn get_db(&self) -> i64 {
        self.inner.get_db()
    }
}

/// Supplies connections to the same Limitador database, retaining any pool guards.
/// The provider manages connection setup, timeouts, and driver lifetimes.
///
/// Storage `clear()` uses FLUSHDB, deleting every key in the selected database.
#[async_trait]
pub trait AsyncRedisConnectionProvider: Send + Sync {
    /// Acquire a connection using the provider's timeout policy.
    ///
    /// # Errors
    /// Returns an error if acquisition fails.
    ///
    /// # Cancellation
    /// Dropping this future must release resources held during acquisition.
    async fn acquire(&self) -> Result<AsyncRedisConnection<'_>, StorageErr>;
}

#[async_trait]
impl AsyncRedisConnectionProvider for ConnectionManager {
    async fn acquire(&self) -> Result<AsyncRedisConnection<'_>, StorageErr> {
        Ok(AsyncRedisConnection::new(self.clone()))
    }
}

/// Supplies blocking connections to the same Limitador database.
/// The provider manages connection setup and timeouts.
/// Storage `clear()` uses FLUSHDB, deleting every key in the selected database.
pub trait SyncRedisConnectionProvider: Send + Sync {
    /// Acquire a blocking connection using the provider's timeout policy.
    fn acquire(&self) -> Result<SyncRedisConnection<'_>, StorageErr>;
}

/// A blocking connection lease that retains its pool guard.
///
/// Dropping the lease drops the wrapped value, which can return the connection
/// to its pool.
pub struct SyncRedisConnection<'a>(Box<dyn BlockingConnectionLike + Send + 'a>);

impl<'a> SyncRedisConnection<'a> {
    /// Wrap a connection or the owned guard returned by pool checkout.
    pub fn new<C: BlockingConnectionLike + Send + 'a>(connection: C) -> Self {
        Self(Box::new(connection))
    }
}

impl fmt::Debug for SyncRedisConnection<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SyncRedisConnection")
            .finish_non_exhaustive()
    }
}

impl BlockingConnectionLike for SyncRedisConnection<'_> {
    fn req_packed_command(&mut self, cmd: &[u8]) -> RedisResult<Value> {
        self.0.req_packed_command(cmd)
    }

    fn req_packed_commands(
        &mut self,
        cmd: &[u8],
        offset: usize,
        count: usize,
    ) -> RedisResult<Vec<Value>> {
        self.0.req_packed_commands(cmd, offset, count)
    }

    fn req_command(&mut self, cmd: &Cmd) -> RedisResult<Value> {
        self.0.req_command(cmd)
    }

    fn get_db(&self) -> i64 {
        self.0.get_db()
    }

    fn supports_pipelining(&self) -> bool {
        self.0.supports_pipelining()
    }

    fn check_connection(&mut self) -> bool {
        self.0.check_connection()
    }

    fn is_open(&self) -> bool {
        self.0.is_open()
    }
}
