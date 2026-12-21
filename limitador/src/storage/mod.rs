use crate::counter::Counter;
use crate::limit::{Limit, Namespace};
use crate::reservation::ReservationId;
use crate::InMemoryStorage;
use async_trait::async_trait;
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt::{Display, Formatter};
use std::sync::{Arc, RwLock};
use std::time::Duration;

#[cfg(feature = "disk_storage")]
pub mod disk;
#[cfg(feature = "distributed_storage")]
pub mod distributed;
pub mod in_memory;

#[cfg(feature = "distributed_storage")]
pub use crate::storage::distributed::CrInMemoryStorage as DistributedInMemoryStorage;

#[cfg(feature = "redis_storage")]
pub mod redis;

mod atomic_expiring_value;
#[cfg(any(
    feature = "disk_storage",
    feature = "redis_storage",
    feature = "distributed_storage"
))]
mod keys;
// Used unconditionally by `in_memory` and, when enabled, by `disk`/`redis`.
mod local_reservations;

pub enum Authorization {
    Ok,
    Limited(Option<String>), // First counter found over the limits
}

pub struct Storage {
    limits: RwLock<HashMap<Namespace, HashSet<Arc<Limit>>>>,
    counters: Box<dyn CounterStorage>,
}

pub struct AsyncStorage {
    limits: RwLock<HashMap<Namespace, HashSet<Arc<Limit>>>>,
    counters: Box<dyn AsyncCounterStorage>,
}

impl Storage {
    pub fn new(cache_size: u64) -> Self {
        Self {
            limits: RwLock::new(HashMap::new()),
            counters: Box::new(InMemoryStorage::new(cache_size)),
        }
    }

    pub fn with_counter_storage(counters: Box<dyn CounterStorage>) -> Self {
        Self {
            limits: RwLock::new(HashMap::new()),
            counters,
        }
    }

    pub fn get_namespaces(&self) -> HashSet<Namespace> {
        self.limits.read().unwrap().keys().cloned().collect()
    }

    pub fn add_limit(&self, limit: Limit) -> bool {
        let namespace = limit.namespace().clone();
        let mut limits = self.limits.write().unwrap();
        self.counters.add_counter(&limit).unwrap();
        limits.entry(namespace).or_default().insert(Arc::new(limit))
    }

    pub fn update_limit(&self, update: &Limit) -> bool {
        let mut namespaces = self.limits.write().unwrap();
        let limits = namespaces.get_mut(update.namespace());
        if let Some(limits) = limits {
            let req_update = if let Some(limit) = limits.get(update) {
                limit.max_value() != update.max_value() || limit.name() != update.name()
            } else {
                false
            };
            if req_update {
                limits.remove(update);
                limits.insert(Arc::new(update.clone()));
                return true;
            }
        }
        false
    }

    pub fn get_limits(&self, namespace: &Namespace) -> HashSet<Arc<Limit>> {
        match self.limits.read().unwrap().get(namespace) {
            // todo revise typing here?
            Some(limits) => limits.iter().map(Arc::clone).collect(),
            None => HashSet::new(),
        }
    }

    pub fn delete_limit(&self, limit: &Limit) -> Result<(), StorageErr> {
        let arc = match self.limits.read().unwrap().get(limit.namespace()) {
            None => Arc::new(limit.clone()),
            Some(limits) => limits
                .iter()
                .find(|l| ***l == *limit)
                .cloned()
                .unwrap_or_else(|| Arc::new(limit.clone())),
        };
        let mut limits = HashSet::new();
        limits.insert(arc);
        self.counters.delete_counters(&limits)?;

        let mut limits = self.limits.write().unwrap();

        if let Some(limits_for_ns) = limits.get_mut(limit.namespace()) {
            limits_for_ns.remove(limit);

            if limits_for_ns.is_empty() {
                limits.remove(limit.namespace());
            }
        }
        Ok(())
    }

    pub fn delete_limits(&self, namespace: &Namespace) -> Result<(), StorageErr> {
        let mut limits = self.limits.write().unwrap();
        if let Some(namespace_limits) = limits.get(namespace) {
            self.counters.delete_counters(namespace_limits)?;
            limits.remove(namespace);
        }
        Ok(())
    }

    pub fn is_within_limits(&self, counter: &Counter, delta: u64) -> Result<bool, StorageErr> {
        self.counters.is_within_limits(counter, delta)
    }

    pub fn update_counter(&self, counter: &Counter, delta: u64) -> Result<(), StorageErr> {
        self.counters.update_counter(counter, delta)
    }

    pub fn check(
        &self,
        counters: &mut Vec<Counter>,
        delta: u64,
    ) -> Result<Authorization, StorageErr> {
        self.counters.check(counters, delta)
    }

    pub fn check_and_update(
        &self,
        counters: &mut Vec<Counter>,
        delta: u64,
    ) -> Result<Authorization, StorageErr> {
        self.counters.check_and_update(counters, delta)
    }

    pub fn get_counters(&self, namespace: &Namespace) -> Result<HashSet<Counter>, StorageErr> {
        match self.limits.read().unwrap().get(namespace) {
            Some(limits) => self.counters.get_counters(limits),
            None => Ok(HashSet::new()),
        }
    }

    pub fn reserve(
        &self,
        counters: &mut Vec<Counter>,
        reservation_id: &ReservationId,
        check_amount: u64,
        hold_amount: u64,
        ttl: Duration,
    ) -> Result<Authorization, StorageErr> {
        self.counters
            .reserve(counters, reservation_id, check_amount, hold_amount, ttl)
    }

    pub fn release_reservation(
        &self,
        counters: &[Counter],
        reservation_id: &ReservationId,
    ) -> Result<bool, StorageErr> {
        self.counters.release_reservation(counters, reservation_id)
    }

    pub fn clear(&self) -> Result<(), StorageErr> {
        let snapshot = self.limits.read().unwrap().clone();
        self.counters.clear()?;

        let mut limits = self.limits.write().unwrap();
        for (namespace, deleted) in snapshot {
            remove_deleted_limits(&mut limits, &namespace, &deleted);
        }
        Ok(())
    }
}

impl AsyncStorage {
    pub fn with_counter_storage(counters: Box<dyn AsyncCounterStorage>) -> Self {
        Self {
            limits: RwLock::new(HashMap::new()),
            counters,
        }
    }

    pub fn get_namespaces(&self) -> HashSet<Namespace> {
        self.limits.read().unwrap().keys().cloned().collect()
    }

    pub fn add_limit(&self, limit: Limit) -> bool {
        let namespace = limit.namespace().clone();

        let mut limits_for_namespace = self.limits.write().unwrap();

        match limits_for_namespace.get_mut(&namespace) {
            Some(limits) => limits.insert(Arc::new(limit)),
            None => {
                let mut limits = HashSet::new();
                limits.insert(Arc::new(limit));
                limits_for_namespace.insert(namespace, limits);
                true
            }
        }
    }

    pub fn update_limit(&self, update: &Limit) -> bool {
        let mut namespaces = self.limits.write().unwrap();
        let limits = namespaces.get_mut(update.namespace());
        if let Some(limits) = limits {
            let req_update = if let Some(limit) = limits.get(update) {
                limit.max_value() != update.max_value() || limit.name() != update.name()
            } else {
                false
            };
            if req_update {
                limits.remove(update);
                limits.insert(Arc::new(update.clone()));
                return true;
            }
        }
        false
    }

    pub fn get_limits(&self, namespace: &Namespace) -> HashSet<Arc<Limit>> {
        match self.limits.read().unwrap().get(namespace) {
            Some(limits) => limits.iter().map(Arc::clone).collect(),
            None => HashSet::new(),
        }
    }

    pub async fn delete_limit(&self, limit: &Limit) -> Result<(), StorageErr> {
        let arc = match self.limits.read().unwrap().get(limit.namespace()) {
            None => Arc::new(limit.clone()),
            Some(limits) => limits
                .iter()
                .find(|l| ***l == *limit)
                .cloned()
                .unwrap_or_else(|| Arc::new(limit.clone())),
        };
        let mut limits = HashSet::new();
        limits.insert(arc);
        self.counters.delete_counters(&limits).await?;

        let mut limits_for_namespace = self.limits.write().unwrap();

        if let Some(counters_by_limit) = limits_for_namespace.get_mut(limit.namespace()) {
            counters_by_limit.remove(limit);

            if counters_by_limit.is_empty() {
                limits_for_namespace.remove(limit.namespace());
            }
        }
        Ok(())
    }

    pub async fn delete_limits(&self, namespace: &Namespace) -> Result<(), StorageErr> {
        let limits = self.get_limits(namespace);
        if !limits.is_empty() {
            self.counters.delete_counters(&limits).await?;
            remove_deleted_limits(&mut self.limits.write().unwrap(), namespace, &limits);
        }
        Ok(())
    }

    pub async fn is_within_limits(
        &self,
        counter: &Counter,
        delta: u64,
    ) -> Result<bool, StorageErr> {
        self.counters.is_within_limits(counter, delta).await
    }

    pub async fn update_counter(&self, counter: &Counter, delta: u64) -> Result<(), StorageErr> {
        self.counters.update_counter(counter, delta).await
    }

    pub async fn check(
        &self,
        counters: &mut Vec<Counter>,
        delta: u64,
    ) -> Result<Authorization, StorageErr> {
        self.counters.check(counters, delta).await
    }

    pub async fn check_and_update(
        &self,
        counters: &mut Vec<Counter>,
        delta: u64,
    ) -> Result<Authorization, StorageErr> {
        self.counters.check_and_update(counters, delta).await
    }

    pub async fn get_counters(
        &self,
        namespace: &Namespace,
    ) -> Result<HashSet<Counter>, StorageErr> {
        let limits = self.get_limits(namespace);
        self.counters.get_counters(&limits).await
    }

    pub async fn reserve(
        &self,
        counters: &mut Vec<Counter>,
        reservation_id: &ReservationId,
        check_amount: u64,
        hold_amount: u64,
        ttl: Duration,
    ) -> Result<Authorization, StorageErr> {
        self.counters
            .reserve(counters, reservation_id, check_amount, hold_amount, ttl)
            .await
    }

    pub async fn release_reservation(
        &self,
        counters: &[Counter],
        reservation_id: &ReservationId,
    ) -> Result<bool, StorageErr> {
        self.counters
            .release_reservation(counters, reservation_id)
            .await
    }

    pub async fn clear(&self) -> Result<(), StorageErr> {
        let snapshot = self.limits.read().unwrap().clone();
        self.counters.clear().await?;

        let mut limits = self.limits.write().unwrap();
        for (namespace, deleted) in snapshot {
            remove_deleted_limits(&mut limits, &namespace, &deleted);
        }
        Ok(())
    }
}

fn remove_deleted_limits(
    namespaces: &mut HashMap<Namespace, HashSet<Arc<Limit>>>,
    namespace: &Namespace,
    deleted: &HashSet<Arc<Limit>>,
) {
    if let Some(current) = namespaces.get_mut(namespace) {
        current.retain(|limit| {
            !deleted
                .get(limit)
                .is_some_and(|original| Arc::ptr_eq(original, limit))
        });
        if current.is_empty() {
            namespaces.remove(namespace);
        }
    }
}

pub trait CounterStorage: Sync + Send {
    fn is_within_limits(&self, counter: &Counter, delta: u64) -> Result<bool, StorageErr>;
    fn add_counter(&self, limit: &Limit) -> Result<(), StorageErr>;
    fn update_counter(&self, counter: &Counter, delta: u64) -> Result<(), StorageErr>;

    /// Checks whether `delta` more would keep every counter within its limit, annotating each
    /// counter with its current `remaining`/`expires_in` - but never persists anything, even
    /// when every counter is within limits. See [`Self::check_and_update`] for the persisting
    /// counterpart.
    fn check(&self, counters: &mut Vec<Counter>, delta: u64) -> Result<Authorization, StorageErr>;

    /// Same check as [`Self::check`], but when every counter is within limits, `delta` is
    /// also applied to each of them before returning.
    fn check_and_update(
        &self,
        counters: &mut Vec<Counter>,
        delta: u64,
    ) -> Result<Authorization, StorageErr>;
    fn get_counters(&self, limits: &HashSet<Arc<Limit>>) -> Result<HashSet<Counter>, StorageErr>; // todo revise typing here?
    fn delete_counters(&self, limits: &HashSet<Arc<Limit>>) -> Result<(), StorageErr>; // todo revise typing here?
    fn clear(&self) -> Result<(), StorageErr>;

    /// Admits, or not, based on `check_amount`: every counter in `counters` must stay
    /// within its limit if `check_amount` were held, once outstanding reservations are
    /// accounted for - all counters are admitted, or none are. If admitted, `hold_amount`
    /// (which may be less than `check_amount`, e.g. clamped by policy) is what actually
    /// gets held. Every counter is annotated with its current `remaining`/`expires_in`.
    ///
    /// Backends that don't yet support reservations can rely on this default, which
    /// always fails with a non-transient [`StorageErr`].
    fn reserve(
        &self,
        _counters: &mut Vec<Counter>,
        _reservation_id: &ReservationId,
        _check_amount: u64,
        _hold_amount: u64,
        _ttl: Duration,
    ) -> Result<Authorization, StorageErr> {
        Err(StorageErr::unsupported(
            "reservations are not supported by this storage backend",
        ))
    }

    /// Releases the reservation identified by `reservation_id` from every counter in
    /// `counters`, if a live entry is found. Returns whether anything was released.
    fn release_reservation(
        &self,
        _counters: &[Counter],
        _reservation_id: &ReservationId,
    ) -> Result<bool, StorageErr> {
        Err(StorageErr::unsupported(
            "reservations are not supported by this storage backend",
        ))
    }
}

// The `async_trait` macro expansion on this trait declaration trips clippy's
// `double_must_use` lint (the generated signature is flagged must-use twice:
// once by clippy's heuristic for boxed futures, once by the macro itself).
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait AsyncCounterStorage: Sync + Send {
    async fn is_within_limits(&self, counter: &Counter, delta: u64) -> Result<bool, StorageErr>;
    async fn update_counter(&self, counter: &Counter, delta: u64) -> Result<(), StorageErr>;

    /// See [`CounterStorage::check`].
    async fn check<'a>(
        &self,
        counters: &mut Vec<Counter>,
        delta: u64,
    ) -> Result<Authorization, StorageErr>;

    /// See [`CounterStorage::check_and_update`].
    async fn check_and_update<'a>(
        &self,
        counters: &mut Vec<Counter>,
        delta: u64,
    ) -> Result<Authorization, StorageErr>;
    async fn get_counters(
        &self,
        limits: &HashSet<Arc<Limit>>,
    ) -> Result<HashSet<Counter>, StorageErr>;
    async fn delete_counters(&self, limits: &HashSet<Arc<Limit>>) -> Result<(), StorageErr>;
    async fn clear(&self) -> Result<(), StorageErr>;

    /// See [`CounterStorage::reserve`].
    async fn reserve(
        &self,
        _counters: &mut Vec<Counter>,
        _reservation_id: &ReservationId,
        _check_amount: u64,
        _hold_amount: u64,
        _ttl: Duration,
    ) -> Result<Authorization, StorageErr> {
        Err(StorageErr::unsupported(
            "reservations are not supported by this storage backend",
        ))
    }

    /// See [`CounterStorage::release_reservation`].
    async fn release_reservation(
        &self,
        _counters: &[Counter],
        _reservation_id: &ReservationId,
    ) -> Result<bool, StorageErr> {
        Err(StorageErr::unsupported(
            "reservations are not supported by this storage backend",
        ))
    }
}

#[derive(Debug)]
pub struct StorageErr {
    msg: String,
    source: Option<Box<dyn Error + Send + Sync + 'static>>,
    transient: bool,
}

impl Display for StorageErr {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "counter storage error: {}", self.msg)
    }
}

impl Error for StorageErr {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.source
            .as_ref()
            .map(|source| source.as_ref() as &(dyn Error + 'static))
    }
}

impl StorageErr {
    /// Construct a storage error with a message, source, and transient classification.
    pub fn with_source(
        message: impl Into<String>,
        source: impl Error + Send + Sync + 'static,
        transient: bool,
    ) -> Self {
        Self {
            msg: message.into(),
            source: Some(Box::new(source)),
            transient,
        }
    }

    pub(crate) fn unsupported(msg: impl Into<String>) -> Self {
        Self {
            msg: msg.into(),
            source: None,
            transient: false,
        }
    }

    pub fn msg(&self) -> &str {
        &self.msg
    }

    pub fn is_transient(&self) -> bool {
        self.transient
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::{mpsc, oneshot};

    struct AdminBackend(mpsc::UnboundedSender<oneshot::Sender<bool>>);

    impl AdminBackend {
        fn request(&self) -> oneshot::Receiver<bool> {
            let (reply, outcome) = oneshot::channel();
            self.0.send(reply).unwrap();
            outcome
        }

        fn result(succeeded: bool) -> Result<(), StorageErr> {
            if succeeded {
                Ok(())
            } else {
                Err(StorageErr::unsupported("backend deletion failed"))
            }
        }
    }

    async fn next_admin_request(
        requests: &mut mpsc::UnboundedReceiver<oneshot::Sender<bool>>,
    ) -> oneshot::Sender<bool> {
        tokio::time::timeout(Duration::from_secs(1), requests.recv())
            .await
            .expect("storage must call the backend")
            .unwrap()
    }

    #[async_trait]
    impl AsyncCounterStorage for AdminBackend {
        async fn is_within_limits(&self, _: &Counter, _: u64) -> Result<bool, StorageErr> {
            unreachable!()
        }

        async fn update_counter(&self, _: &Counter, _: u64) -> Result<(), StorageErr> {
            unreachable!()
        }

        async fn check<'a>(
            &self,
            _: &mut Vec<Counter>,
            _: u64,
        ) -> Result<Authorization, StorageErr> {
            unreachable!()
        }

        async fn check_and_update<'a>(
            &self,
            _: &mut Vec<Counter>,
            _: u64,
        ) -> Result<Authorization, StorageErr> {
            unreachable!()
        }

        async fn get_counters(
            &self,
            _: &HashSet<Arc<Limit>>,
        ) -> Result<HashSet<Counter>, StorageErr> {
            unreachable!()
        }

        async fn delete_counters(&self, _: &HashSet<Arc<Limit>>) -> Result<(), StorageErr> {
            Self::result(self.request().await.unwrap())
        }

        async fn clear(&self) -> Result<(), StorageErr> {
            Self::result(self.request().await.unwrap())
        }
    }

    impl CounterStorage for AdminBackend {
        fn is_within_limits(&self, _: &Counter, _: u64) -> Result<bool, StorageErr> {
            unreachable!()
        }

        fn add_counter(&self, _: &Limit) -> Result<(), StorageErr> {
            Ok(())
        }

        fn update_counter(&self, _: &Counter, _: u64) -> Result<(), StorageErr> {
            unreachable!()
        }

        fn check(&self, _: &mut Vec<Counter>, _: u64) -> Result<Authorization, StorageErr> {
            unreachable!()
        }

        fn check_and_update(
            &self,
            _: &mut Vec<Counter>,
            _: u64,
        ) -> Result<Authorization, StorageErr> {
            unreachable!()
        }

        fn get_counters(&self, _: &HashSet<Arc<Limit>>) -> Result<HashSet<Counter>, StorageErr> {
            unreachable!()
        }

        fn delete_counters(&self, _: &HashSet<Arc<Limit>>) -> Result<(), StorageErr> {
            CounterStorage::clear(self)
        }

        fn clear(&self) -> Result<(), StorageErr> {
            Self::result(self.request().blocking_recv().unwrap())
        }
    }

    async fn blocking_admin_request(
        storage: &Arc<Storage>,
        requests: &mut mpsc::UnboundedReceiver<oneshot::Sender<bool>>,
        operation: impl FnOnce(&Storage) -> Result<(), StorageErr> + Send + 'static,
        succeeded: bool,
    ) -> Result<(), String> {
        let storage = Arc::clone(storage);
        let task = tokio::task::spawn_blocking(move || {
            operation(&storage).map_err(|error| error.msg().to_owned())
        });
        next_admin_request(requests).await.send(succeeded).unwrap();
        task.await.unwrap()
    }

    #[tokio::test]
    async fn failed_blocking_namespace_deletion_preserves_limits_for_retry() {
        let (backend, mut requests) = mpsc::unbounded_channel();
        let storage = Arc::new(Storage::with_counter_storage(Box::new(AdminBackend(
            backend,
        ))));
        let namespace = Namespace::from("selected");
        storage.add_limit(Limit::new(namespace.clone(), 10, 60, vec![], vec![]));
        storage.add_limit(Limit::new("other", 10, 60, vec![], vec![]));
        let delete = |storage: &Storage| storage.delete_limits(&Namespace::from("selected"));

        let result = blocking_admin_request(&storage, &mut requests, delete, false).await;
        assert_eq!(result.unwrap_err(), "backend deletion failed");
        assert_eq!(storage.get_limits(&namespace).len(), 1);

        blocking_admin_request(&storage, &mut requests, delete, true)
            .await
            .unwrap();
        assert!(storage.get_limits(&namespace).is_empty());
        assert_eq!(storage.get_limits(&Namespace::from("other")).len(), 1);
    }

    #[tokio::test]
    async fn failed_blocking_clear_preserves_limits_for_retry() {
        let (backend, mut requests) = mpsc::unbounded_channel();
        let storage = Arc::new(Storage::with_counter_storage(Box::new(AdminBackend(
            backend,
        ))));
        storage.add_limit(Limit::new("first", 10, 60, vec![], vec![]));
        storage.add_limit(Limit::new("second", 10, 60, vec![], vec![]));

        let result = blocking_admin_request(&storage, &mut requests, Storage::clear, false).await;
        assert_eq!(result.unwrap_err(), "backend deletion failed");
        assert_eq!(storage.get_namespaces().len(), 2);

        blocking_admin_request(&storage, &mut requests, Storage::clear, true)
            .await
            .unwrap();
        assert!(storage.get_namespaces().is_empty());
    }

    #[tokio::test]
    async fn failed_namespace_deletion_preserves_limits_for_retry() {
        let (backend, mut requests) = mpsc::unbounded_channel();
        let storage = AsyncStorage::with_counter_storage(Box::new(AdminBackend(backend)));
        let namespace = Namespace::from("selected");
        storage.add_limit(Limit::new(namespace.clone(), 10, 60, vec![], vec![]));
        storage.add_limit(Limit::new("other", 10, 60, vec![], vec![]));

        let (result, ()) = tokio::join!(storage.delete_limits(&namespace), async {
            next_admin_request(&mut requests).await.send(false).unwrap();
        });
        assert_eq!(result.unwrap_err().msg(), "backend deletion failed");
        assert_eq!(storage.get_limits(&namespace).len(), 1);

        let (result, ()) = tokio::join!(storage.delete_limits(&namespace), async {
            let reply = next_admin_request(&mut requests).await;
            storage.add_limit(Limit::new(namespace.clone(), 20, 120, vec![], vec![]));
            reply.send(true).unwrap();
        });
        result.unwrap();
        let remaining = storage.get_limits(&namespace);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining.iter().next().unwrap().max_value(), 20);
        assert_eq!(storage.get_limits(&Namespace::from("other")).len(), 1);
    }

    #[tokio::test]
    async fn failed_clear_preserves_limits_for_retry() {
        let (backend, mut requests) = mpsc::unbounded_channel();
        let storage = AsyncStorage::with_counter_storage(Box::new(AdminBackend(backend)));
        let original = Limit::new("updated", 10, 60, vec![], vec![]);
        let replacement = Limit::new("updated", 20, 60, vec![], vec![]);
        storage.add_limit(original);
        storage.add_limit(Limit::new("removed", 10, 60, vec![], vec![]));

        let (result, ()) = tokio::join!(storage.clear(), async {
            next_admin_request(&mut requests).await.send(false).unwrap();
        });
        assert_eq!(result.unwrap_err().msg(), "backend deletion failed");
        assert_eq!(storage.get_namespaces().len(), 2);

        let (result, ()) = tokio::join!(storage.clear(), async {
            let reply = next_admin_request(&mut requests).await;
            assert!(storage.update_limit(&replacement));
            reply.send(true).unwrap();
        });
        result.unwrap();
        assert_eq!(
            storage.get_namespaces(),
            HashSet::from([Namespace::from("updated")])
        );
        let remaining = storage.get_limits(&Namespace::from("updated"));
        assert_eq!(remaining.iter().next().unwrap().max_value(), 20);
    }
}
