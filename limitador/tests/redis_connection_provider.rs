#![cfg(feature = "redis_storage")]

use async_trait::async_trait;
use deadpool::managed::{Manager, Metrics, Object, Pool, RecycleResult};
use limitador::counter::Counter;
use limitador::limit::{Context, Expression, Limit};
use limitador::storage::redis::{
    AsyncRedisConnection, AsyncRedisConnectionProvider, AsyncRedisStorage, CachedRedisStorage,
};
use limitador::storage::{AsyncCounterStorage, StorageErr};
use redis::aio::{ConnectionLike, MultiplexedConnection};
use redis::{Cmd, Pipeline, RedisFuture, Value};
use redis_test::{MockCmd, MockRedisConnection};
use std::cell::Cell;
use std::error::Error;
use std::io;
use std::sync::Arc;
use std::time::Duration;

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

struct PoolProvider<M: Manager = MockManager> {
    pool: Pool<M>,
}

impl PoolProvider {
    fn new() -> Self {
        Self {
            pool: Pool::builder(MockManager).max_size(1).build().unwrap(),
        }
    }
}

struct PooledConnection<'a, M: Manager> {
    guard: Object<M>,
    _provider: &'a PoolProvider<M>,
    _not_sync: Cell<()>,
}

impl<M: Manager<Type: ConnectionLike>> ConnectionLike for PooledConnection<'_, M> {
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
impl<M> AsyncRedisConnectionProvider for PoolProvider<M>
where
    M: Manager<Type: ConnectionLike>,
    M::Error: Error + Send + Sync + 'static,
{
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

struct LiveManager(redis::Client);

impl Manager for LiveManager {
    type Type = MultiplexedConnection;
    type Error = redis::RedisError;

    async fn create(&self) -> Result<Self::Type, Self::Error> {
        self.0.get_multiplexed_async_connection().await
    }

    async fn recycle(&self, _: &mut Self::Type, _: &Metrics) -> RecycleResult<Self::Error> {
        Ok(())
    }
}

#[tokio::test]
async fn cached_worker_and_foreground_share_one_pool_slot() {
    let client = redis::Client::open("redis://127.0.0.1:6379").unwrap();
    let provider = Arc::new(PoolProvider {
        pool: Pool::builder(LiveManager(client))
            .max_size(1)
            .build()
            .unwrap(),
    });
    let cached = CachedRedisStorage::builder_with_provider(provider.clone())
        .batch_size(1)
        .build()
        .unwrap();
    let ordinary = AsyncRedisStorage::from_provider(provider.clone());
    let counter = Counter::new(
        Limit::new(
            uuid::Uuid::new_v4().to_string(),
            10,
            60,
            vec![],
            Vec::<Expression>::new(),
        ),
        &Context::default(),
    )
    .unwrap()
    .unwrap();
    let held = provider.acquire().await.unwrap();
    cached.update_counter(&counter, 3).await.unwrap();
    let mut foreground = std::pin::pin!(ordinary.is_within_limits(&counter, 0));

    tokio::time::timeout(Duration::from_secs(2), async {
        std::future::poll_fn(|cx| {
            use std::future::Future;
            assert!(foreground.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        while provider.pool.status().waiting != 2 {
            tokio::task::yield_now().await;
        }
        drop(held);
        assert!(foreground.await.unwrap());
        while ordinary.is_within_limits(&counter, 8).await.unwrap() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(provider.pool.status().available, 1);
        assert!(ordinary.is_within_limits(&counter, 7).await.unwrap());
        assert!(!ordinary.is_within_limits(&counter, 8).await.unwrap());
    })
    .await
    .expect("foreground and flush must both make progress with one lease");
}
