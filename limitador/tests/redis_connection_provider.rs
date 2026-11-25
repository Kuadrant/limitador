#![cfg(feature = "redis_storage")]

use async_trait::async_trait;
use deadpool::managed::{Manager, Metrics, Object, Pool, RecycleResult};
use limitador::storage::redis::{AsyncRedisConnection, AsyncRedisConnectionProvider};
use limitador::storage::StorageErr;
use redis::aio::ConnectionLike;
use redis::{Cmd, Pipeline, RedisFuture, Value};
use redis_test::{MockCmd, MockRedisConnection};
use std::cell::Cell;
use std::error::Error;
use std::io;
use std::sync::Arc;

struct MockManager;

impl Manager for MockManager {
    type Type = MockRedisConnection;
    type Error = io::Error;

    async fn create(&self) -> Result<Self::Type, Self::Error> {
        Ok(MockRedisConnection::new(vec![
            MockCmd::new(redis::cmd("PING"), Ok("PONG")),
            MockCmd::new(redis::cmd("GET").arg("key"), Ok("value")),
        ]))
    }

    async fn recycle(&self, _: &mut Self::Type, _: &Metrics) -> RecycleResult<Self::Error> {
        Ok(())
    }
}

struct PoolProvider {
    pool: Pool<MockManager>,
}

impl PoolProvider {
    fn new() -> Self {
        Self {
            pool: Pool::builder(MockManager).max_size(1).build().unwrap(),
        }
    }
}

struct PooledConnection<'a> {
    guard: Object<MockManager>,
    _provider: &'a PoolProvider,
    _not_sync: Cell<()>,
}

impl ConnectionLike for PooledConnection<'_> {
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
impl AsyncRedisConnectionProvider for PoolProvider {
    async fn acquire(&self) -> Result<AsyncRedisConnection<'_>, StorageErr> {
        let guard =
            self.pool.get().await.map_err(|error| {
                StorageErr::with_source("pool acquisition failed", error, false)
            })?;
        Ok(AsyncRedisConnection::new(PooledConnection {
            guard,
            _provider: self,
            _not_sync: Cell::new(()),
        }))
    }
}

#[tokio::test]
async fn lease_forwards_commands_and_retains_real_checkout() {
    let provider = PoolProvider::new();
    let source: &dyn AsyncRedisConnectionProvider = &provider;
    let mut lease = source.acquire().await.unwrap();
    assert_eq!(provider.pool.status().available, 0);

    assert_eq!(
        redis::cmd("PING")
            .query_async::<String>(&mut lease)
            .await
            .unwrap(),
        "PONG"
    );
    assert_eq!(
        redis::pipe()
            .cmd("GET")
            .arg("key")
            .query_async::<Vec<String>>(&mut lease)
            .await
            .unwrap(),
        vec!["value"]
    );
    assert_eq!(lease.get_db(), 0);

    drop(lease);
    assert_eq!(provider.pool.status().available, 1);
    drop(provider.pool.get().await.unwrap());
}

#[tokio::test]
async fn command_error_returns_checkout_on_drop() {
    let provider = PoolProvider::new();
    let mut lease = provider.acquire().await.unwrap();
    // The mock rejects a command that doesn't match its next expectation.
    assert!(redis::cmd("UNEXPECTED")
        .query_async::<()>(&mut lease)
        .await
        .is_err());
    drop(lease);
    assert_eq!(provider.pool.status().available, 1);
    drop(provider.pool.get().await.unwrap());
}

#[tokio::test]
async fn cancelled_operation_returns_checkout() {
    let provider = Arc::new(PoolProvider::new());
    let task_provider = provider.clone();
    let (ready, acquired) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let _lease = task_provider.acquire().await.unwrap();
        ready.send(()).unwrap();
        std::future::pending::<()>().await;
    });
    acquired.await.unwrap();
    assert_eq!(provider.pool.status().available, 0);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(provider.pool.status().available, 1);
    drop(provider.pool.get().await.unwrap());
}

#[tokio::test]
async fn acquisition_failure_preserves_pool_cause() {
    let provider = PoolProvider::new();
    provider.pool.close();
    let error = provider.acquire().await.unwrap_err();
    assert_eq!(error.msg(), "pool acquisition failed");
    assert!(!error.is_transient());
    assert!(error
        .source()
        .unwrap()
        .is::<deadpool::managed::PoolError<io::Error>>());
}

#[test]
fn external_error_preserves_message_cause_and_classification() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<StorageErr>();
    for transient in [false, true] {
        let error = StorageErr::with_source(
            "acquisition failed",
            io::Error::new(io::ErrorKind::TimedOut, "pool wait expired"),
            transient,
        );
        assert_eq!(error.msg(), "acquisition failed");
        assert_eq!(error.is_transient(), transient);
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
