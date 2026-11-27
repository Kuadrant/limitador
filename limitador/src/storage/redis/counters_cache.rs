use crate::counter::Counter;
use crate::storage::atomic_expiring_value::AtomicExpiringValue;
use crate::storage::redis::DEFAULT_MAX_CACHED_COUNTERS;
use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use metrics::{counter, gauge, histogram};
use moka::notification::RemovalCause;
use moka::sync::Cache;
use std::collections::HashMap;
use std::future::Future;
use std::ops::Not;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::select;
use tokio::sync::{Notify, Semaphore, SemaphorePermit};
use tracing::info;

#[derive(Debug)]
pub struct CachedCounterValue {
    value: AtomicExpiringValue,
    initial_value: AtomicU64,
    from_authority: AtomicBool,
}

impl CachedCounterValue {
    pub fn from_authority(counter: &Counter, value: u64) -> Self {
        let now = SystemTime::now();
        Self {
            value: AtomicExpiringValue::new(value, now + counter.window()),
            initial_value: AtomicU64::new(value),
            from_authority: AtomicBool::new(true),
        }
    }

    pub fn load_from_authority_asap(counter: &Counter, temp_value: u64) -> Self {
        let now = SystemTime::now();
        Self {
            value: AtomicExpiringValue::new(temp_value, now + counter.window()),
            initial_value: AtomicU64::new(0),
            from_authority: AtomicBool::new(false),
        }
    }

    #[cfg(feature = "redis_storage")]
    pub fn add_from_authority(&self, delta: u64, expire_at: SystemTime, max_value: u64) {
        let new_val = self.value.add_and_set_expiry(delta, expire_at);
        if new_val > max_value {
            histogram!("counter_overshoot").record((new_val - max_value) as f64);
        }
        self.initial_value.fetch_add(delta, Ordering::SeqCst);
        self.from_authority.store(true, Ordering::Release);
    }

    pub fn delta(&self, counter: &Counter, delta: u64) -> u64 {
        let value = self
            .value
            .update(delta, counter.window(), SystemTime::now());
        if value == delta {
            // new window, invalidate initial value
            // which happens _after_ the self.value was reset, see `pending_writes`
            self.initial_value.store(0, Ordering::SeqCst);
        }
        value
    }

    pub fn pending_writes(&self) -> Result<u64, ()> {
        self.pending_writes_and_value().map(|(writes, _)| writes)
    }

    pub fn pending_writes_and_value(&self) -> Result<(u64, u64), ()> {
        let start = self.initial_value.load(Ordering::SeqCst);
        let value = self.value.value_at(SystemTime::now());
        let offset = if start == 0 {
            value
        } else {
            let writes = value.checked_sub(start);
            // self.value expired, is now less than the writes of the previous window
            // which have not yet been reset... it'll be 0, so treat it as such.
            writes.unwrap_or(value)
        };
        match self
            .initial_value
            .compare_exchange(start, value, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => Ok((offset, value)),
            Err(newer) => {
                if newer == 0 {
                    // We got reset because of expiry, this fresh value can wait the next iteration
                    Ok((0, 0))
                } else {
                    // Concurrent call to this method?
                    // We could support that with a CAS loop in the future if needed
                    Err(())
                }
            }
        }
    }

    pub(super) fn no_pending_writes(&self) -> bool {
        let start = self.initial_value.load(Ordering::SeqCst);
        let value = self.value.value_at(SystemTime::now());
        value.checked_sub(start).unwrap_or(value) == 0
    }

    fn revert_writes(&self, writes: u64) -> Result<(), ()> {
        let newer = self.initial_value.load(Ordering::SeqCst);
        if newer >= writes {
            return match self.initial_value.compare_exchange(
                newer,
                newer - writes,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Err(expiry) if expiry != 0 => Err(()),
                _ => Ok(()),
            };
        }
        Ok(())
    }

    pub fn hits(&self, _: &Counter) -> u64 {
        self.value.value_at(SystemTime::now())
    }

    pub fn remaining(&self, counter: &Counter) -> u64 {
        // Saturating: a counter can overshoot its limit (see `add_from_authority`'s
        // `counter_overshoot`, and uncapped `update_counter` deltas from Report/Commit), so
        // `hits` may exceed `max_value` - a plain subtraction would underflow.
        counter.max_value().saturating_sub(self.hits(counter))
    }

    pub fn is_limited(&self, counter: &Counter, delta: u64) -> bool {
        self.hits(counter) as i128 + delta as i128 > counter.max_value() as i128
    }

    pub fn ttl(&self) -> Duration {
        self.value.ttl()
    }

    pub fn requires_fast_flush(&self, within: &Duration) -> bool {
        self.from_authority.load(Ordering::Acquire).not() || &self.value.ttl() <= within
    }
}

pub struct Batcher {
    updates: DashMap<Counter, Arc<CachedCounterValue>>,
    notifier: Notify,
    counter_inserted: Notify,
    interval: Duration,
    priority_flush: AtomicBool,
    drain: DrainState,
    limiter: Semaphore,
}

#[derive(Debug)]
pub enum AddError {
    Closed,
    CounterChanged,
}

impl Batcher {
    fn new(period: Duration, max_cached_counters: usize) -> Self {
        Self {
            updates: Default::default(),
            notifier: Default::default(),
            counter_inserted: Notify::new(),
            interval: period,
            priority_flush: AtomicBool::new(false),
            drain: DrainState::default(),
            limiter: Semaphore::new(max_cached_counters),
        }
    }

    pub async fn add(
        &self,
        counter: Counter,
        value: Arc<CachedCounterValue>,
    ) -> Result<(), AddError> {
        let priority = value.requires_fast_flush(&self.interval);
        let capacity = self.limiter.acquire();
        tokio::pin!(capacity);
        let mut permit: Option<SemaphorePermit<'_>> = None;
        loop {
            // Register before checking the map so a concurrent insertion cannot be missed.
            let inserted = self.counter_inserted.notified();
            tokio::pin!(inserted);
            inserted.as_mut().enable();
            match self.updates.entry(counter.clone()) {
                Entry::Occupied(needs_merge) => {
                    let arc = needs_merge.get();
                    if !Arc::ptr_eq(arc, &value) {
                        let pending = value
                            .pending_writes()
                            .map_err(|()| AddError::CounterChanged)?;
                        arc.delta(&counter, pending);
                    }
                    break;
                }
                Entry::Vacant(miss) => {
                    if let Some(permit) = permit.take() {
                        gauge!("batcher_size").increment(1);
                        miss.insert_entry(value);
                        permit.forget();
                        self.counter_inserted.notify_waiters();
                        break;
                    }
                }
            }
            // Keep the capacity future queued when an insertion wakes us.
            select! {
                biased;
                permit_result = &mut capacity => permit = Some(permit_result.map_err(|_| AddError::Closed)?),
                _ = inserted => {}
            }
        }
        if priority {
            self.priority_flush.store(true, Ordering::Release);
        }
        self.notifier.notify_one();
        Ok(())
    }

    pub async fn consume<F, Fut, T, E>(&self, max: usize, consumer: F) -> Result<T, E>
    where
        F: FnOnce(HashMap<Counter, Arc<CachedCounterValue>>) -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        let mut ready = self.batch_ready(max);
        loop {
            if ready {
                let mut batch = Vec::with_capacity(max);
                batch.extend(
                    self.updates
                        .iter()
                        .filter(|entry| entry.value().requires_fast_flush(&self.interval))
                        .take(max)
                        .map(|e| e.key().clone()),
                );
                if let Some(remaining) = max.checked_sub(batch.len()) {
                    batch.extend(self.updates.iter().take(remaining).map(|e| e.key().clone()));
                }
                let mut result = HashMap::new();
                for counter in &batch {
                    let value = self.updates.get(counter).unwrap().clone();
                    result.insert(counter.clone(), value);
                }
                histogram!("batcher_flush_size").record(result.len() as f64);
                let result = consumer(result).await;
                if result.is_ok() {
                    batch.iter().for_each(|counter| {
                        let prev = self
                            .updates
                            .remove_if(counter, |_, v| v.no_pending_writes());
                        if prev.is_some() {
                            self.limiter.add_permits(1);
                            gauge!("batcher_size").decrement(1);
                        }
                    });
                }
                return result;
            } else {
                ready = select! {
                    _ = async {
                        loop {
                            self.notifier.notified().await;
                            if self.batch_ready(max) {
                                break;
                            }
                        }
                    } => {
                        info!("Priority flush!");
                        true
                    },
                    _ = tokio::time::sleep(self.interval) => true,
                }
            }
        }
    }

    pub fn flush_interval(&self) -> Duration {
        self.interval
    }

    pub fn start_draining(&self) {
        self.drain.start();
        self.notifier.notify_one();
    }

    pub(super) async fn wait_before_retry(&self, delay: Duration) {
        self.drain.wait_before_retry(delay).await;
    }

    pub fn finish_draining(&self) {
        self.drain.finish();
        self.notifier.notify_one();
    }

    pub fn is_drained(&self) -> bool {
        self.drain.is_finished() && self.updates.is_empty()
    }

    fn batch_ready(&self, size: usize) -> bool {
        self.drain.is_finished()
            || (self.drain.is_started() && !self.updates.is_empty())
            || self.updates.len() >= size
            || self
                .priority_flush
                .compare_exchange(true, false, Ordering::Release, Ordering::Acquire)
                .is_ok()
    }
}

impl Default for Batcher {
    fn default() -> Self {
        Self::new(Duration::from_millis(100), DEFAULT_MAX_CACHED_COUNTERS)
    }
}

#[derive(Default)]
struct DrainState {
    started: AtomicBool,
    finished: AtomicBool,
    started_notification: Notify,
}

impl DrainState {
    fn start(&self) {
        if !self.started.swap(true, Ordering::Release) {
            self.started_notification.notify_one();
        }
    }

    fn finish(&self) {
        self.finished.store(true, Ordering::Release);
    }

    fn is_started(&self) -> bool {
        self.started.load(Ordering::Acquire)
    }

    fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    async fn wait_before_retry(&self, delay: Duration) {
        select! {
            _ = tokio::time::sleep(delay) => {},
            _ = self.started_notification.notified() => {},
        }
    }
}

pub struct CountersCache {
    cache: Cache<Counter, Arc<CachedCounterValue>>,
    batcher: Batcher,
}

impl CountersCache {
    pub fn close(&self) {
        self.batcher.limiter.close();
    }

    pub fn get(&self, counter: &Counter) -> Option<Arc<CachedCounterValue>> {
        let option = self.cache.get(counter);
        if option.is_none() {
            let from_queue = self.batcher.updates.get(counter);
            if let Some(entry) = from_queue {
                gauge!("cache_size").increment(1);
                self.cache.insert(counter.clone(), entry.value().clone());
                return Some(entry.value().clone());
            }
        }
        option
    }

    pub fn batcher(&self) -> &Batcher {
        &self.batcher
    }

    pub fn return_pending_writes(
        &self,
        counter: &Counter,
        value: u64,
        writes: u64,
    ) -> Result<(), ()> {
        if writes != 0 {
            let mut miss = false;
            let value = self.cache.get_with_by_ref(counter, || {
                if let Some(entry) = self.batcher.updates.get(counter) {
                    entry.value().clone()
                } else {
                    miss = true;
                    let value = Arc::new(CachedCounterValue::from_authority(counter, value));
                    value.delta(counter, writes);
                    value
                }
            });
            if miss.not() {
                return value.revert_writes(writes);
            }
        }
        Ok(())
    }

    pub fn apply_remote_delta(
        &self,
        counter: Counter,
        redis_val: u64,
        remote_deltas: u64,
        expiry: SystemTime,
    ) -> Arc<CachedCounterValue> {
        if expiry > SystemTime::now() {
            let mut from_cache = true;
            let cached = self.cache.get_with(counter.clone(), || {
                from_cache = false;
                if let Some(entry) = self.batcher.updates.get(&counter) {
                    gauge!("cache_size").increment(1);
                    let cached_value = entry.value();
                    cached_value.add_from_authority(remote_deltas, expiry, counter.max_value());
                    cached_value.clone()
                } else {
                    Arc::new(CachedCounterValue::from_authority(&counter, redis_val))
                }
            });
            if from_cache {
                cached.add_from_authority(remote_deltas, expiry, counter.max_value());
            }
            return cached;
        }
        Arc::new(CachedCounterValue::load_from_authority_asap(
            &counter, redis_val,
        ))
    }

    pub async fn increase_by(&self, counter: &Counter, delta: u64) -> Result<(), AddError> {
        let val = self.cache.get_with_by_ref(counter, || {
            gauge!("cache_size").increment(1);
            if let Some(entry) = self.batcher.updates.get(counter) {
                entry.value().clone()
            } else {
                Arc::new(CachedCounterValue::load_from_authority_asap(counter, 0))
            }
        });
        val.delta(counter, delta);
        self.batcher.add(counter.clone(), val.clone()).await
    }
}

pub struct CountersCacheBuilder {
    max_cached_counters: usize,
}

impl CountersCacheBuilder {
    pub fn new() -> Self {
        Self {
            max_cached_counters: DEFAULT_MAX_CACHED_COUNTERS,
        }
    }

    pub fn max_cached_counters(mut self, max_cached_counters: usize) -> Self {
        self.max_cached_counters = max_cached_counters;
        self
    }

    fn eviction_listener(
        _key: Arc<Counter>,
        value: Arc<CachedCounterValue>,
        _removal_cause: RemovalCause,
    ) {
        gauge!("cache_size").decrement(1);
        if value.no_pending_writes().not() {
            counter!("evicted_pending_writes").increment(1);
        }
    }

    pub fn build(&self, period: Duration) -> CountersCache {
        CountersCache {
            cache: Cache::builder()
                .max_capacity(self.max_cached_counters as u64)
                .eviction_listener(Self::eviction_listener)
                .build(),
            batcher: Batcher::new(period, self.max_cached_counters),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::ops::Add;

    use crate::limit::Limit;

    use super::*;

    mod cached_counter_value {
        use std::ops::{Add, Not};
        use std::time::{Duration, SystemTime};

        use crate::storage::redis::counters_cache::tests::test_counter;
        use crate::storage::redis::counters_cache::CachedCounterValue;

        #[test]
        fn records_pending_writes() {
            let counter = test_counter(10, None);
            let value = CachedCounterValue::from_authority(&counter, 0);
            assert_eq!(value.pending_writes(), Ok(0));
            value.delta(&counter, 5);
            assert_eq!(value.pending_writes(), Ok(5));
        }

        #[test]
        fn consumes_pending_writes() {
            let counter = test_counter(10, None);
            let value = CachedCounterValue::from_authority(&counter, 0);
            value.delta(&counter, 5);
            assert_eq!(value.pending_writes(), Ok(5));
            assert_eq!(value.pending_writes(), Ok(0));
        }

        #[test]
        fn restores_pending_writes_after_failed_flush() {
            for initial_value in [0, 7] {
                for additional_writes in [0, 2] {
                    let counter = test_counter(20, None);
                    let value = CachedCounterValue::from_authority(&counter, initial_value);
                    value.delta(&counter, 3);
                    assert_eq!(value.pending_writes(), Ok(3));

                    value.delta(&counter, additional_writes);
                    assert_eq!(value.revert_writes(3), Ok(()));

                    assert_eq!(value.hits(&counter), initial_value + 3 + additional_writes);
                    assert_eq!(value.pending_writes(), Ok(3 + additional_writes));
                    assert_eq!(value.pending_writes(), Ok(0));
                }
            }
        }

        #[test]
        fn rollback_does_not_restore_writes_from_previous_window() {
            let counter = test_counter(20, None);
            let value = CachedCounterValue::from_authority(&counter, 0);
            value.delta(&counter, 3);
            assert_eq!(value.pending_writes(), Ok(3));

            value.add_from_authority(
                0,
                SystemTime::now() - Duration::from_secs(1),
                counter.max_value(),
            );
            value.delta(&counter, 2);
            assert_eq!(value.revert_writes(3), Ok(()));

            assert_eq!(value.hits(&counter), 2);
            assert_eq!(value.pending_writes(), Ok(2));
        }

        #[test]
        fn no_pending_writes() {
            let counter = test_counter(10, None);
            let value = CachedCounterValue::from_authority(&counter, 0);
            value.delta(&counter, 5);
            assert!(value.no_pending_writes().not());
            assert!(value.pending_writes().is_ok());
            assert!(value.no_pending_writes());
        }

        #[test]
        fn no_pending_writes_once_the_window_elapsed() {
            let counter = test_counter(10, None);
            let value = CachedCounterValue::from_authority(&counter, 0);
            value.delta(&counter, 5);
            assert!(value.pending_writes().is_ok()); // flushed: initial_value -> 5
            assert!(value.no_pending_writes());

            // the window elapses: self.value reads 0 again, while initial_value
            // still holds the writes of the window that just ended
            value.add_from_authority(
                0,
                SystemTime::now() - Duration::from_secs(1),
                counter.max_value(),
            );
            assert_eq!(value.hits(&counter), 0);
            assert!(value.no_pending_writes());
            assert_eq!(value.pending_writes_and_value(), Ok((0, 0)));
        }

        #[test]
        fn adding_from_auth_not_affecting_pending_writes() {
            let counter = test_counter(10, None);
            let value = CachedCounterValue::from_authority(&counter, 0);
            value.delta(&counter, 5);
            assert!(value.no_pending_writes().not());
            value.add_from_authority(
                6,
                SystemTime::now().add(Duration::from_secs(1)),
                counter.max_value(),
            );
            assert!(value.no_pending_writes().not());
            assert_eq!(value.pending_writes(), Ok(5));
        }

        #[test]
        fn from_authority_no_need_to_flush() {
            let counter = test_counter(10, None);
            let value = CachedCounterValue::from_authority(&counter, 0);
            assert!(value.requires_fast_flush(&Duration::from_secs(30)).not());
        }

        #[test]
        fn from_authority_needs_to_flush_within_ttl() {
            let counter = test_counter(10, None);
            let value = CachedCounterValue::from_authority(&counter, 0);
            assert!(value.requires_fast_flush(&Duration::from_secs(90)));
        }

        #[test]
        fn fake_needs_to_flush_within_ttl() {
            let counter = test_counter(10, None);
            let value = CachedCounterValue::load_from_authority_asap(&counter, 0);
            assert!(value.requires_fast_flush(&Duration::from_secs(30)));
        }

        #[test]
        fn delegates_to_underlying_value() {
            let hits = 4;

            let counter = test_counter(10, None);
            let value = CachedCounterValue::from_authority(&counter, 0);
            value.delta(&counter, hits);
            assert!(value.ttl() > Duration::from_millis(59999));
            assert_eq!(value.hits(&counter), hits);
            let remaining = counter.max_value() - hits;
            assert_eq!(value.remaining(&counter), remaining);
            assert!(value.is_limited(&counter, 1).not());
            assert!(value.is_limited(&counter, remaining).not());
            assert!(value.is_limited(&counter, remaining + 1));
        }

        // Regression test: a counter can overshoot its limit (uncapped `update_counter` deltas
        // from Report/Commit, or an over-limit value folded in by `add_from_authority`), so
        // `hits` may exceed `max_value`. `remaining` must saturate to 0 rather than underflow -
        // which would panic in debug builds and wrap to a huge value in release.
        #[test]
        fn remaining_saturates_when_overshooting_the_limit() {
            let counter = test_counter(10, None);
            let value = CachedCounterValue::from_authority(&counter, 0);
            value.delta(&counter, 15);
            assert_eq!(value.hits(&counter), 15);
            assert_eq!(value.remaining(&counter), 0);
        }
    }

    mod batcher {
        use std::sync::Arc;
        use std::time::{Duration, SystemTime};

        use crate::storage::redis::counters_cache::tests::test_counter;
        use crate::storage::redis::counters_cache::{Batcher, CachedCounterValue};
        use crate::storage::redis::DEFAULT_MAX_CACHED_COUNTERS;

        #[tokio::test]
        async fn starting_drain_interrupts_retry_backoff_once() {
            use std::future::{poll_fn, Future};
            use std::task::Poll;

            let delay = Duration::from_secs(60);
            let batcher = Batcher::new(delay, 1);
            let mut retry = std::pin::pin!(batcher.wait_before_retry(delay));
            poll_fn(|cx| {
                assert!(retry.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;

            batcher.start_draining();
            tokio::time::timeout(Duration::from_secs(1), retry)
                .await
                .expect("starting shutdown must wake the retry");

            let mut retry = std::pin::pin!(batcher.wait_before_retry(delay));
            poll_fn(|cx| {
                assert!(retry.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
        }

        #[tokio::test]
        async fn waiting_for_capacity_does_not_lock_the_batch() {
            use std::future::Future;
            use std::task::Poll;

            let batcher = Batcher::new(Duration::from_secs(60), 1);
            let first = test_counter(10, None);
            batcher
                .add(
                    first.clone(),
                    Arc::new(CachedCounterValue::load_from_authority_asap(&first, 1)),
                )
                .await
                .unwrap();
            let second = test_counter(
                10,
                Some(std::collections::HashMap::from([(
                    "app_id".to_string(),
                    "2".to_string(),
                )])),
            );
            let mut waiting = std::pin::pin!(batcher.add(
                second.clone(),
                Arc::new(CachedCounterValue::load_from_authority_asap(&second, 1))
            ));
            std::future::poll_fn(|cx| {
                assert!(waiting.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;

            // Use a nonblocking lookup so the regression fails instead of deadlocking.
            assert!(batcher.updates.try_get(&second).is_absent());
            batcher
                .consume(1, |items| {
                    for value in items.values() {
                        assert_eq!(value.pending_writes(), Ok(1));
                    }
                    async { Ok::<(), ()>(()) }
                })
                .await
                .unwrap();
            waiting.await.unwrap();
            assert!(batcher.updates.contains_key(&second));
        }

        #[tokio::test]
        async fn inserting_a_counter_wakes_other_producers_even_when_the_batch_is_full() {
            use std::future::Future;
            use std::sync::atomic::{AtomicBool, Ordering};
            use std::task::{Context, Poll, Wake, Waker};

            struct Woken(AtomicBool);

            impl Wake for Woken {
                fn wake(self: Arc<Self>) {
                    self.0.store(true, Ordering::Relaxed);
                }
            }

            let batcher = Batcher::new(Duration::from_secs(60), 1);
            let held = batcher.limiter.acquire().await.unwrap();
            let counter = test_counter(10, None);
            let mut first = std::pin::pin!(batcher.add(
                counter.clone(),
                Arc::new(CachedCounterValue::load_from_authority_asap(&counter, 2))
            ));
            let mut second = std::pin::pin!(batcher.add(
                counter.clone(),
                Arc::new(CachedCounterValue::load_from_authority_asap(&counter, 3))
            ));
            std::future::poll_fn(|cx| {
                assert!(first.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            let second_woken = Arc::new(Woken(AtomicBool::new(false)));
            let waker = Waker::from(second_woken.clone());
            let mut cx = Context::from_waker(&waker);
            assert!(second.as_mut().poll(&mut cx).is_pending());

            drop(held);
            first.await.unwrap();

            assert_eq!(batcher.limiter.available_permits(), 0);
            assert!(second_woken.0.load(Ordering::Relaxed));
            assert!(matches!(second.as_mut().poll(&mut cx), Poll::Ready(Ok(()))));
            assert_eq!(batcher.updates.get(&counter).unwrap().hits(&counter), 5);
        }

        #[tokio::test]
        async fn concurrent_insert_returns_unused_capacity() {
            use std::future::Future;
            use std::task::Poll;

            let batcher = Batcher::new(Duration::from_secs(60), 2);
            let capacity = batcher.limiter.acquire_many(2).await.unwrap();
            let counter = test_counter(10, None);
            let mut first = std::pin::pin!(batcher.add(
                counter.clone(),
                Arc::new(CachedCounterValue::load_from_authority_asap(&counter, 1))
            ));
            let mut second = std::pin::pin!(batcher.add(
                counter.clone(),
                Arc::new(CachedCounterValue::load_from_authority_asap(&counter, 1))
            ));
            for mut adding in [first.as_mut(), second.as_mut()] {
                std::future::poll_fn(|cx| {
                    assert!(adding.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                assert!(batcher.updates.try_get(&counter).is_absent());
            }
            drop(capacity);
            first.await.unwrap();
            second.await.unwrap();

            assert_eq!(batcher.updates.len(), 1);
            assert_eq!(batcher.updates.get(&counter).unwrap().hits(&counter), 2);
            assert_eq!(batcher.limiter.available_permits(), 1);
        }

        #[tokio::test]
        async fn consume_waits_when_empty() {
            let duration = Duration::from_millis(100);
            let batcher = Batcher::new(duration, DEFAULT_MAX_CACHED_COUNTERS);
            let start = SystemTime::now();
            batcher
                .consume(2, |items| {
                    assert!(items.is_empty());
                    assert!(SystemTime::now().duration_since(start).unwrap() >= duration);
                    async { Ok::<(), ()>(()) }
                })
                .await
                .expect("Always Ok!");
        }

        #[tokio::test]
        async fn consume_waits_when_batch_not_filled() {
            let duration = Duration::from_millis(100);
            let batcher = Arc::new(Batcher::new(duration, DEFAULT_MAX_CACHED_COUNTERS));
            let start = SystemTime::now();
            {
                let batcher = Arc::clone(&batcher);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    let counter = test_counter(6, None);
                    let arc = Arc::new(CachedCounterValue::from_authority(&counter, 0));
                    batcher.add(counter, arc).await.unwrap();
                });
            }
            batcher
                .consume(2, |items| {
                    assert_eq!(items.len(), 1);
                    assert!(
                        SystemTime::now().duration_since(start).unwrap()
                            >= Duration::from_millis(100)
                    );
                    async { Ok::<(), ()>(()) }
                })
                .await
                .expect("Always Ok!");
        }

        #[tokio::test]
        async fn consume_waits_until_batch_is_filled() {
            let duration = Duration::from_millis(100);
            let batcher = Arc::new(Batcher::new(duration, DEFAULT_MAX_CACHED_COUNTERS));
            let start = SystemTime::now();
            {
                let batcher = Arc::clone(&batcher);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    let counter = test_counter(6, None);
                    let arc = Arc::new(CachedCounterValue::from_authority(&counter, 0));
                    batcher.add(counter, arc).await.unwrap();
                });
            }
            batcher
                .consume(1, |items| {
                    assert_eq!(items.len(), 1);
                    let wait_period = SystemTime::now().duration_since(start).unwrap();
                    assert!(wait_period >= Duration::from_millis(40));
                    assert!(wait_period < Duration::from_millis(50));
                    async { Ok::<(), ()>(()) }
                })
                .await
                .expect("Always Ok!");
        }

        #[tokio::test]
        async fn consume_immediately_when_batch_is_filled() {
            let duration = Duration::from_millis(100);
            let batcher = Arc::new(Batcher::new(duration, DEFAULT_MAX_CACHED_COUNTERS));
            let start = SystemTime::now();
            {
                let counter = test_counter(6, None);
                let arc = Arc::new(CachedCounterValue::from_authority(&counter, 0));
                batcher.add(counter, arc).await.unwrap();
            }
            batcher
                .consume(1, |items| {
                    assert_eq!(items.len(), 1);
                    assert!(
                        SystemTime::now().duration_since(start).unwrap()
                            < Duration::from_millis(10)
                    );
                    async { Ok::<(), ()>(()) }
                })
                .await
                .expect("Always Ok!");
        }

        #[tokio::test]
        async fn consume_triggers_on_fast_flush() {
            let duration = Duration::from_millis(100);
            let batcher = Arc::new(Batcher::new(duration, DEFAULT_MAX_CACHED_COUNTERS));
            let start = SystemTime::now();
            {
                let batcher = Arc::clone(&batcher);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    let counter = test_counter(6, None);
                    let arc = Arc::new(CachedCounterValue::load_from_authority_asap(&counter, 0));
                    batcher.add(counter, arc).await.unwrap();
                });
            }
            batcher
                .consume(2, |items| {
                    assert_eq!(items.len(), 1);
                    let wait_period = SystemTime::now().duration_since(start).unwrap();
                    assert!(wait_period >= Duration::from_millis(40));
                    assert!(wait_period < Duration::from_millis(50));
                    async { Ok::<(), ()>(()) }
                })
                .await
                .expect("Always Ok!");
        }
    }

    #[test]
    fn get_existing_counter() {
        let counter = test_counter(10, None);

        let cache = CountersCacheBuilder::new().build(Duration::default());
        cache.apply_remote_delta(
            counter.clone(),
            10,
            0,
            SystemTime::now().add(Duration::from_secs(1)),
        );

        assert!(cache.get(&counter).is_some());
    }

    #[test]
    fn get_non_existing_counter() {
        let counter = test_counter(10, None);

        let cache = CountersCacheBuilder::new().build(Duration::default());

        assert!(cache.get(&counter).is_none());
    }

    #[test]
    fn insert_saves_the_given_value_when_is_some() {
        let max_val = 10;
        let current_value = max_val / 2;
        let counter = test_counter(max_val, None);

        let cache = CountersCacheBuilder::new().build(Duration::default());
        cache.apply_remote_delta(
            counter.clone(),
            current_value,
            0,
            SystemTime::now().add(Duration::from_secs(1)),
        );

        assert_eq!(
            cache.get(&counter).map(|e| e.hits(&counter)).unwrap(),
            current_value
        );
    }

    #[tokio::test]
    async fn increase_by() {
        let current_val = 10;
        let increase_by = 8;
        let counter = test_counter(current_val, None);

        let cache = CountersCacheBuilder::new().build(Duration::default());
        cache.apply_remote_delta(
            counter.clone(),
            current_val,
            0,
            SystemTime::now().add(Duration::from_secs(1)),
        );
        cache.increase_by(&counter, increase_by).await.unwrap();

        assert_eq!(
            cache.get(&counter).map(|e| e.hits(&counter)).unwrap(),
            (current_val + increase_by)
        );
    }

    fn test_counter(max_val: u64, other_values: Option<HashMap<String, String>>) -> Counter {
        let mut values = HashMap::new();
        values.insert("app_id".to_string(), "1".to_string());
        if let Some(overrides) = other_values {
            values.extend(overrides);
        }
        Counter::new(
            Limit::new(
                "test_namespace",
                max_val,
                60,
                vec!["req_method == 'POST'".try_into().expect("failed parsing!")],
                vec!["app_id".try_into().expect("failed parsing!")],
            ),
            &values.into(),
        )
        .expect("failed creating counter")
        .expect("Should have a counter")
    }
}
