//! Resource update watcher logic.
//!
//! [ResourceWatchers](ResourceWatcher) are used to notify resource [managers](super::manager)
//! when changes occur to resources that a [source](super::source) provides.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use educe::Educe;
use parking_lot::{Mutex, RwLock};
use smol::channel as sc;
use std::fmt::Debug;
use std::hash::BuildHasher;
use std::ops::{BitAnd, BitAndAssign, Deref};
use std::sync::{Arc, Weak};
use tracing::{trace, warn};

use crate::resource::id::ResourceId;
use crate::resource::source::ResourceUpdate;

/// Bulk collection of updates for a single update timestamp.
///
/// Can be easily created via `HashMap<ResourceId, ResourceUpdate>::into()`.
#[derive(Debug, Clone)]
pub struct BulkResourceUpdate {
    timestamp: DateTime<Utc>,
    updates: ahash::HashMap<ResourceId, ResourceUpdate>,
}

impl Default for BulkResourceUpdate {
    #[inline]
    fn default() -> Self {
        Self {
            timestamp: Utc::now(),
            updates: ahash::HashMap::default(),
        }
    }
}

impl Deref for BulkResourceUpdate {
    type Target = ahash::HashMap<ResourceId, ResourceUpdate>;

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        &self.updates
    }
}

impl BulkResourceUpdate {
    /// The timestamp of this bulk update.
    #[inline(always)]
    pub fn timestamp(&self) -> DateTime<Utc> {
        self.timestamp
    }

    /// Set the bulk update's timestamp.
    #[inline]
    pub fn set_timestamp(&mut self, timestamp: impl Into<DateTime<Utc>>) {
        self.timestamp = timestamp.into();
    }

    /// Set the bulk update's timestamp to [`Utc::now()`].
    #[inline]
    pub fn set_timestamp_now(&mut self) {
        self.timestamp = Utc::now();
    }

    /// Clear all updates.
    pub fn clear(&mut self) {
        self.updates.clear();
    }

    /// Get a mutable reference to a [ResourceUpdate].
    #[inline]
    pub fn get_mut(&mut self, id: &ResourceId) -> Option<&mut ResourceUpdate> {
        self.updates.get_mut(id)
    }

    /// Insert a [ResourceUpdate].
    ///
    /// If an update already exists for `id`, the new update will be merged into it, following these
    /// rules:
    ///  * If both the old update and new update are removals, merges into
    ///    [ResourceUpdate::MultiRemoved].
    ///  * If the old update is removal and the new update is addition, discards the old update and
    ///    keeps the new update, unless the hashes match in which case the update is nulled
    ///    entirely.
    ///  * If the old update is addition and the new update is removal, discards the new update.
    ///  * If both the old update and new update are addition, merges into
    ///    [ResourceUpdate::MultiAdded].
    pub fn insert(&mut self, id: ResourceId, mut update: ResourceUpdate) {
        if let Some(old_update) = self.updates.get_mut(&id) {
            let new_update = match (&old_update, &update) {
                (ResourceUpdate::Removed(old_hash), ResourceUpdate::Added(new_hash)) => {
                    if old_hash == new_hash {
                        None
                    } else {
                        Some(update.clone())
                    }
                },
                (ResourceUpdate::Removed(_) | ResourceUpdate::MultiRemoved, ResourceUpdate::Removed(_)) =>
                    Some(ResourceUpdate::MultiRemoved),
                (ResourceUpdate::Removed(_) | ResourceUpdate::MultiRemoved, _) =>
                    Some(update.clone()),
                (ResourceUpdate::Added(_) | ResourceUpdate::MultiAdded, ResourceUpdate::Removed(_) | ResourceUpdate::MultiRemoved) =>
                    Some(old_update.clone()),
                (ResourceUpdate::Added(_) | ResourceUpdate::MultiAdded, _) =>
                    Some(ResourceUpdate::MultiAdded),
            };
            if let Some(new_update) = new_update {
                update = new_update;
            }
        }
        self.updates.insert(id, update);
    }

    /// Remove an update.
    #[inline]
    pub fn remove(&mut self, id: &ResourceId) -> Option<ResourceUpdate> {
        self.updates.remove(id)
    }
}

impl From<ahash::HashMap<ResourceId, ResourceUpdate>> for BulkResourceUpdate {
    #[inline]
    fn from(updates: ahash::HashMap<ResourceId, ResourceUpdate>) -> Self {
        Self {
            timestamp: Utc::now(),
            updates,
        }
    }
}

impl From<(ResourceId, ResourceUpdate)> for BulkResourceUpdate {
    #[inline]
    fn from(value: (ResourceId, ResourceUpdate)) -> Self {
        let mut updates = ahash::HashMap::default();
        updates.insert(value.0, value.1);
        Self {
            timestamp: Utc::now(),
            updates,
        }
    }
}

impl FromIterator<(ResourceId, ResourceUpdate)> for BulkResourceUpdate {
    #[inline]
    fn from_iter<T: IntoIterator<Item=(ResourceId, ResourceUpdate)>>(iter: T) -> Self {
        Self {
            timestamp: Utc::now(),
            updates: iter.into_iter().collect(),
        }
    }
}

impl IntoIterator for BulkResourceUpdate {
    type Item = (ResourceId, ResourceUpdate);
    type IntoIter = <ahash::HashMap<ResourceId, ResourceUpdate> as IntoIterator>::IntoIter;

    #[inline(always)]
    fn into_iter(self) -> Self::IntoIter {
        self.updates.into_iter()
    }
}

impl Extend<(ResourceId, ResourceUpdate)> for BulkResourceUpdate {
    fn extend<T: IntoIterator<Item=(ResourceId, ResourceUpdate)>>(&mut self, iter: T) {
        for (id, update) in iter {
            self.insert(id, update);
        }
    }
}

impl<S: BuildHasher> BitAnd<&std::collections::HashSet<ResourceId, S>> for &BulkResourceUpdate {
    type Output = BulkResourceUpdate;

    fn bitand(self, rhs: &std::collections::HashSet<ResourceId, S>) -> Self::Output {
        let timestamp = self.timestamp;
        let updates = self.updates.iter()
            .filter_map(|(id, update)| {
                if rhs.contains(id) {
                    Some((*id, update.clone()))
                } else {
                    None
                }
            })
            .collect::<ahash::HashMap<_, _>>();
        BulkResourceUpdate {
            timestamp,
            updates,
        }
    }
}

impl<S: BuildHasher> BitAndAssign<&std::collections::HashSet<ResourceId, S>> for BulkResourceUpdate {
    #[inline]
    fn bitand_assign(&mut self, rhs: &std::collections::HashSet<ResourceId, S>) {
        for _ in self.updates.extract_if(|id, _| !rhs.contains(id)) {}
    }
}

/// Core logic for a [ResourceWatcher].
///
/// The core is responsible for handling aggregated resource updates, and providing information on
/// the actively watched IDs. In general, a core is usually paired with an attached
/// [configuration](ResourceWatcherConfiguration) - often the same underlying struct that implements
/// both traits.
///
/// The core is also the layer that is responsible for filtering down resource updates by removing
/// updates for IDs which are not currently watched, and discarding updates entirely if no included
/// IDs are watched.
pub trait ResourceWatcherCore: Debug + Send + Sync + 'static {
    /// Check if a given [ResourceId] is actively watched.
    fn is_watched(&self, id: ResourceId) -> bool;

    /// Get the list of actively watched [ResourceId]s.
    fn watched_ids(&self) -> Vec<ResourceId>;

    /// Handle an aggregate [BulkResourceUpdate].
    ///
    /// This method is responsible for filtering down the update by removing individual updates for
    /// IDs which are not currently watched.
    fn notify_bulk_update(&self, bulk_update: BulkResourceUpdate);
}

/// Watch configuration for a [ResourceWatcher].
///
/// This configuration keeps track of which [ResourceId]s are currently watched. Whereas a
/// [ResourceWatcher] can only have one [core](ResourceWatcherCore), it can have many configurations
/// attached to it. Each configuration keeps separate track of its watched IDs, and the
/// [ResourceWatcher] will report any IDs for which at least one configuration is watching when
/// queried.
#[async_trait]
pub trait ResourceWatcherConfiguration: Send + Sync + 'static {
    /// Clear all active watches.
    async fn clear(&self);

    /// Begin watching a [ResourceId].
    async fn watch(&self, id: ResourceId);

    /// Stop watching a [ResourceId].
    async fn unwatch(&self, id: ResourceId);

    /// Begin watching several [ResourceId]s.
    ///
    /// May be more efficient than individual [`Self::watch()`] calls.
    async fn watch_bulk(&self, ids: Vec<ResourceId>) {
        for id in ids {
            self.watch(id).await;
        }
    }

    /// Stop watching several [ResourceId]s.
    ///
    /// May be more efficient than individual [`Self::unwatch()`] calls.
    async fn unwatch_bulk(&self, ids: Vec<ResourceId>) {
        for id in ids {
            self.unwatch(id).await;
        }
    }
}

/// Basic [ResourceWatcherCore] implementation using a single channel.
///
/// Will send resource updates to a paired [ResourceWatcherSingleChannelReceiver]. Also implements
/// [ResourceWatcherConfiguration], so it functions as an all-in-one core.
#[derive(Debug)]
pub struct ResourceWatcherSingleChannelCore {
    watched_ids: RwLock<ahash::HashSet<ResourceId>>,
    send: sc::Sender<BulkResourceUpdate>,
}

impl ResourceWatcherSingleChannelCore {
    /// Create a new pair of `(core, receiver)`.
    pub fn new() -> (Self, ResourceWatcherSingleChannelReceiver) {
        let watched_ids = RwLock::new(ahash::HashSet::default());
        let (send, recv) = sc::unbounded();
        let core = Self {
            watched_ids,
            send,
        };
        let receiver = ResourceWatcherSingleChannelReceiver(recv);
        (core, receiver)
    }
}

impl ResourceWatcherCore for ResourceWatcherSingleChannelCore {
    #[inline]
    fn is_watched(&self, id: ResourceId) -> bool {
        self.watched_ids.read().contains(&id)
    }

    #[inline]
    fn watched_ids(&self) -> Vec<ResourceId> {
        self.watched_ids.read()
            .iter()
            .cloned()
            .collect::<Vec<_>>()
    }

    fn notify_bulk_update(&self, mut bulk_update: BulkResourceUpdate) {
        bulk_update &= &*self.watched_ids.read();
        if !bulk_update.is_empty() {
            // Silently ignore if the channel is closed
            let _ = self.send.send_blocking(bulk_update);
        }
    }
}

#[async_trait]
impl ResourceWatcherConfiguration for ResourceWatcherSingleChannelCore {
    #[inline]
    async fn clear(&self) {
        self.watched_ids.write().clear();
    }

    #[inline]
    async fn watch(&self, id: ResourceId) {
        trace!(%id, "Watching resource");
        self.watched_ids.write().insert(id);
    }

    #[inline]
    async fn unwatch(&self, id: ResourceId) {
        trace!(%id, "Unwatching resource");
        self.watched_ids.write().remove(&id);
    }

    #[inline]
    async fn watch_bulk(&self, ids: Vec<ResourceId>) {
        let mut watched_ids = self.watched_ids.write();
        watched_ids.extend(ids);
    }

    #[inline]
    async fn unwatch_bulk(&self, ids: Vec<ResourceId>) {
        let ids = ids.into_iter().collect::<ahash::HashSet<_>>();
        let mut watched_ids = self.watched_ids.write();
        *watched_ids = &*watched_ids - &ids;
    }
}

/// Receiver for [ResourceWatcherSingleChannelCore].
///
/// Can be queried for received resource updates.
pub struct ResourceWatcherSingleChannelReceiver(sc::Receiver<BulkResourceUpdate>);

impl ResourceWatcherSingleChannelReceiver {
    /// Attempt to receive a [BulkResourceUpdate].
    ///
    /// This method does not block, and if there are no pending messages, it will yield `None`.
    ///
    /// # Errors
    ///
    /// Errors if all senders are already closed.
    pub fn try_recv(&self) -> Result<Option<BulkResourceUpdate>, ()> {
        match self.0.try_recv() {
            Ok(msg) => Ok(Some(msg)),
            Err(sc::TryRecvError::Empty) => Ok(None),
            Err(sc::TryRecvError::Closed) => Err(()),
        }
    }

    /// Await the receival of a [BulkResourceUpdate].
    ///
    /// This method will await until a message is sent if there are no pending messages.
    ///
    /// # Errors
    ///
    /// Errors if all senders are already closed.
    #[inline]
    pub async fn recv(&self) -> Result<BulkResourceUpdate, ()> {
        self.0.recv().await.map_err(|_| ())
    }
}

/// Watcher for resource change updates.
///
/// A reference to the watcher is given to resource [sources](super::source::ResourceSource) so that
/// they may report changes to their resource data.
///
/// # Reporting changes
///
/// Sources should report all changes to source data through [ResourceWatcher], regardless of
/// whether they are actively being watched. The inner mechanics of [ResourceWatcher] will filter
/// updates based on their active watched status, so sources do not need to worry about it.
///
/// Reporting a single change:
/// ```
/// use gtether::resource::id::ResourceId;
/// use gtether::resource::source::ResourceUpdate;
/// # use gtether::resource::watcher::{ResourceWatcher, ResourceWatcherSingleChannelCore};
/// # use std::sync::Arc;
/// #
/// # let (core, recv) = ResourceWatcherSingleChannelCore::new();
/// # let watcher = Arc::new(ResourceWatcher::new(core));
///
/// watcher.notify_update(
///     ResourceId::from("some-resource"),
///     ResourceUpdate::Added(String::from("some-hash")),
/// );
/// ```
///
/// Reporting bulk changes:
/// ```
/// use gtether::resource::id::ResourceId;
/// use gtether::resource::source::ResourceUpdate;
/// # use gtether::resource::watcher::{ResourceWatcher, ResourceWatcherSingleChannelCore};
/// # use std::sync::Arc;
/// #
/// # let (core, recv) = ResourceWatcherSingleChannelCore::new();
/// # let watcher = Arc::new(ResourceWatcher::new(core));
///
/// watcher.notify_bulk_update([
///     (ResourceId::from("a"), ResourceUpdate::Added(String::from("hash-a"))),
///     (ResourceId::from("b"), ResourceUpdate::Removed(String::from("hash-b"))),
///     (ResourceId::from("c"), ResourceUpdate::Removed(String::from("hash-c"))),
/// ]);
/// ```
///
/// ## Locking updates
///
/// In some cases, multiple updates may need to be reported in quick succession, but they should
/// all be processed as one bulk update. For this situation, you can lock the watcher such that all
/// updates will be queued and only sent as a bulk update once the lock is released.
///
/// ```
/// use gtether::resource::id::ResourceId;
/// use gtether::resource::source::ResourceUpdate;
/// # use gtether::resource::watcher::{ResourceWatcher, ResourceWatcherSingleChannelCore};
/// # use std::sync::Arc;
/// #
/// # let (core, recv) = ResourceWatcherSingleChannelCore::new();
/// # let watcher = Arc::new(ResourceWatcher::new(core));
///
/// // This:
/// {
///     let _lock = watcher.lock_updates();
///     watcher.notify_update(ResourceId::from("a"), ResourceUpdate::Added(String::from("hash-a")));
///     watcher.notify_update(ResourceId::from("b"), ResourceUpdate::Removed(String::from("hash-b")));
/// }
///
/// // Is the same as this:
/// watcher.notify_bulk_update([
///     (ResourceId::from("a"), ResourceUpdate::Added(String::from("hash-a"))),
///     (ResourceId::from("b"), ResourceUpdate::Removed(String::from("hash-b"))),
/// ]);
/// ```
///
/// # Custom cores / configurations
///
/// Most sources will receive an existing watcher reference to use, and will not need to create
/// their own watcher. However, it is sometimes necessary to create an intermediary ResourceWatcher
/// with a custom core and/or configurations.
///
/// One such example is when implementing a resource server that may serve resource data to multiple
/// clients. In this case, a custom core is required to send the resource updates to each individual
/// client, and custom configurations are required per-client, as each client may be watching
/// different resources at the same time.
///
/// The simplest way to create a new ResourceWatcher is the following:
/// ```
/// use gtether::resource::watcher::{ResourceWatcher, ResourceWatcherSingleChannelCore};
/// use std::sync::Arc;
///
/// let (core, recv) = ResourceWatcherSingleChannelCore::new();
/// // Arc is not *strictly* necessary, but most use-cases of ResourceWatcher will require it.
/// let watcher = Arc::new(ResourceWatcher::new(core));
/// ```
///
/// If you need something more custom, or need to use multiple configurations, it might look
/// something like this:
/// ```
/// use async_trait::async_trait;
/// use gtether::resource::id::ResourceId;
/// use gtether::resource::watcher::{BulkResourceUpdate, ResourceWatcher, ResourceWatcherConfiguration, ResourceWatcherCore};
/// use std::sync::Arc;
///
/// #[derive(Debug)]
/// struct CustomCore { /* implement your struct fields */ }
///
/// impl ResourceWatcherCore for CustomCore {
///     fn is_watched(&self, id: ResourceId) -> bool {
///         unimplemented!("implement your is_watched() functionality here")
///     }
///
///     fn watched_ids(&self) -> Vec<ResourceId> {
///         unimplemented!("implement your watched_ids() functionality here")
///     }
///
///     fn notify_bulk_update(&self, bulk_update: BulkResourceUpdate) {
///         unimplemented!("implement your notify_bulk_update() functionality here")
///     }
/// }
///
/// struct CustomConfiguration { /* implement your struct fields */ }
///
/// #[async_trait]
/// impl ResourceWatcherConfiguration for CustomConfiguration {
///     async fn clear(&self) {
///         unimplemented!("implement your clear() functionality here")
///     }
///
///     async fn watch(&self, id: ResourceId) {
///         unimplemented!("implement your watch() functionality here")
///     }
///
///     async fn unwatch(&self, id: ResourceId) {
///         unimplemented!("implement your unwatch() functionality here")
///     }
/// }
///
/// let core = CustomCore {};
/// // Arc is not *strictly* necessary, but most use-cases of ResourceWatcher will require it.
/// let watcher = Arc::new(ResourceWatcher::new_no_config(core));
///
/// let config_a = Arc::new(CustomConfiguration {});
/// watcher.add_config(&config_a);
///
/// let config_b = Arc::new(CustomConfiguration {});
/// watcher.add_config(&config_b);
/// ```
///
/// Note that ResourceWatchers also implement [ResourceWatcherConfiguration], and so can be used as
/// configs in other watchers.
#[derive(Educe)]
#[educe(Debug)]
pub struct ResourceWatcher {
    core: Arc<dyn ResourceWatcherCore>,
    #[educe(Debug(ignore))]
    configs: RwLock<Vec<Weak<dyn ResourceWatcherConfiguration>>>,
    partial_update: Mutex<Option<(usize, BulkResourceUpdate)>>,
}

impl ResourceWatcher {
    pub fn new<C>(core: C) -> Self
    where
        C: ResourceWatcherCore + ResourceWatcherConfiguration,
    {
        let core = Arc::new(core);
        Self {
            core: core.clone(),
            configs: RwLock::new(vec![Arc::downgrade(&core).clone()]),
            partial_update: Mutex::new(None),
        }
    }

    pub fn new_no_config<C>(core: C) -> Self
    where
        C: ResourceWatcherCore,
    {
        let core = Arc::new(core);
        Self {
            core: core.clone(),
            configs: RwLock::new(vec![]),
            partial_update: Mutex::new(None),
        }
    }

    pub fn add_config<C>(&self, config: &Arc<C>)
    where
        C: ResourceWatcherConfiguration,
    {
        self.configs.write().push(Arc::downgrade(config).clone());
    }

    async fn for_each_config_async<F, Fut>(&self, mut f: F)
    where
        F: FnMut(Arc<dyn ResourceWatcherConfiguration>) -> Fut,
        Fut: Future<Output=()>,
    {
        let mut expired = false;
        for config in &*self.configs.read() {
            if let Some(config) = config.upgrade() {
                f(config).await;
            } else {
                expired = true;
            }
        }
        if expired {
            let mut configs = self.configs.write();
            for _ in configs.extract_if(.., |config| {
                config.upgrade().is_none()
            }) {}
        }
    }

    /// Check if a [ResourceId] is actively being watched.
    #[inline]
    pub fn is_watched(&self, id: ResourceId) -> bool {
        self.core.is_watched(id)
    }

    /// Get a list of the [ResourceId]s that are actively being watched.
    pub fn watched_ids(&self) -> Vec<ResourceId> {
        self.core.watched_ids()
    }

    /// Notify the watcher of a resource update.
    ///
    /// If the watcher is [locked](Self::lock_updates), this adds the update to the pending bulk
    /// update. Otherwise, this creates a new bulk update consisting of just this update, and sends
    /// it.
    ///
    /// See also: [`Self::notify_bulk_update()`]
    pub fn notify_update(&self, id: ResourceId, update: ResourceUpdate) {
        let mut partial_update = self.partial_update.lock();
        if let Some((_, partial_update)) = partial_update.as_mut() {
            partial_update.insert(id, update);
        } else {
            drop(partial_update);
            self.core.notify_bulk_update((id, update).into());
        }
    }

    /// Notify the watcher of multiple resource updates.
    ///
    /// If the watcher is [locked](Self::lock_updates), this adds the updates to the pending bulk
    /// update. Otherwise, this creates a new bulk udpate consisting of just these updates, and
    /// sends it.
    ///
    /// See also: [`Self::notify_update()`]
    pub fn notify_bulk_update(&self, updates: impl IntoIterator<Item=(ResourceId, ResourceUpdate)>) {
        let mut partial_update = self.partial_update.lock();
        if let Some((_, partial_update)) = partial_update.as_mut() {
            partial_update.extend(updates);
        } else {
            drop(partial_update);
            self.core.notify_bulk_update(updates.into_iter().collect());
        }
    }

    /// Locks the watcher in order to aggregate incoming updates.
    ///
    /// While the watcher is locked, all updates notified via [`Self::notify_update()`] or
    /// [`Self::notify_bulk_update()`] will be aggregated into one bulk update. Once the lock is
    /// dropped, the aggregated bulk update will be sent.
    ///
    /// The watcher can be locked multiple times, and will only send the aggregate bulk update once
    /// the final lock is dropped.
    pub fn lock_updates(&self) -> ResourceWatcherUpdateLock<'_> {
        let mut partial_update = self.partial_update.lock();
        let (count, _) = partial_update.get_or_insert_with(|| {
            (0, BulkResourceUpdate::default())
        });
        *count += 1;
        ResourceWatcherUpdateLock {
            watcher: self,
        }
    }
}

#[async_trait]
impl ResourceWatcherConfiguration for ResourceWatcher {
    #[inline]
    async fn clear(&self) {
        self.for_each_config_async(|config| async move {
            config.clear().await
        }).await;
    }

    #[inline]
    async fn watch(&self, id: ResourceId) {
        self.for_each_config_async(|config| async move {
            config.watch(id).await
        }).await;
    }

    #[inline]
    async fn unwatch(&self, id: ResourceId) {
        self.for_each_config_async(|config| async move {
            config.unwatch(id).await
        }).await;
    }

    #[inline]
    async fn watch_bulk(&self, ids: Vec<ResourceId>) {
        self.for_each_config_async(|config| {
            let ids = ids.clone();
            async move {
                config.watch_bulk(ids).await
            }
        }).await;
    }

    #[inline]
    async fn unwatch_bulk(&self, ids: Vec<ResourceId>) {
        self.for_each_config_async(|config| {
            let ids = ids.clone();
            async move {
                config.unwatch_bulk(ids).await
            }
        }).await;
    }
}

/// Lock for a [ResourceWatcher].
///
/// See [`ResourceWatcher::lock_updates()`] for more.
pub struct ResourceWatcherUpdateLock<'a> {
    watcher: &'a ResourceWatcher,
}

impl<'a> Drop for ResourceWatcherUpdateLock<'a> {
    fn drop(&mut self) {
        let mut partial_update = self.watcher.partial_update.lock();
        if let Some((count, _)) = partial_update.as_mut() {
            *count = count.saturating_sub(1);
            if *count == 0 {
                let (_, mut partial_update) = partial_update.take().unwrap();
                partial_update.set_timestamp_now();
                self.watcher.core.notify_bulk_update(partial_update);
            }
        } else {
            warn!(watcher = ?self.watcher, "partial update handle count mismatch");
        }
    }
}