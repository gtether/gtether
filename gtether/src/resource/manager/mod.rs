//! The [ResourceManager] and any supporting logic.
//!
//! The [ResourceManager] can be considered the central system that ties all components of
//! [Resources][res] together.
//!
//! [Resources][res] managed in the [ResourceManager] are cached using weak references - if any
//! given [id][rp] is requested from the [ResourceManager] more than once, further requests will
//! yield a reference to the originally loaded [Resource][res], as long as at least one strong
//! reference to said [Resource][res] is maintained outside the [ResourceManager].
//!
//! # Loading
//!
//! When retrieving a [Resource] by [ID](ResourceId) and no existing value is already cached for
//! that ID, the given [ResourceLoader] will be used to load and cache a new [Resource]. Loading is
//! handled asynchronously, meaning an async task is enqueued to load the Resource via the internal
//! async executor. In the meantime, a [future](ResourceFuture) will be returned synchronously from
//! the relevant `get_*()` method. This future can be used to synchronously
//! [check](ResourceFuture::check) or asynchronously await the load result.
//!
//! If a [Resource] has already been loaded and cached, it will instead be returned wrapped in a
//! future that will immediately complete when polled.
//!
//! See also:
//!  * [`get()`](ResourceManager::get)
//!  * [`get_with_priority()`](ResourceManager::get_with_priority)
//!  * [`get_with_loader()`](ResourceManager::get_with_loader)
//!  * [`get_with_loader_priority()`](ResourceManager::get_with_loader_priority)
//!
//! ## Note around efficient loading
//!
//! [Resource futures](ResourceFuture) actually represent a load task that is enqueued in the
//! internal [ResourceManager] executor. This means that once the future is created, the work is
//! already concurrently started, even without awaiting the future. Because of this, when loading
//! multiple resources, it is more efficient to create all futures before awaiting any of them.
//!
//! For example, this loads resources sequentially:
//! ```
//! # use async_trait::async_trait;
//! # use smol::future;
//! # use gtether::resource::{ResourceLoadError, ResourceLoader, ResourceLoadDataSet};
//! # use gtether::resource::manager::{ResourceLoadContext, ResourceManager, ResourceManagerBuildError};
//! # use gtether::worker::WorkerPool;
//! #
//! # #[derive(Default)]
//! # struct MyLoader(());
//! # #[async_trait]
//! # impl ResourceLoader for MyLoader {
//! #     type Output = ();
//! #     type Key = ();
//! #     async fn load(&self, data: ResourceLoadDataSet, ctx: &ResourceLoadContext) -> Result<Box<()>, ResourceLoadError> {
//! #         Ok(Box::new(()))
//! #     }
//! #     fn key(&self) -> Self::Key { () }
//! # }
//! #
//! # let workers = WorkerPool::single().start();
//! # let manager = ResourceManager::builder().worker_config((), &workers).build()?;
//! #
//! # future::block_on(async move {
//! let res_a = manager.get_with_loader("a", MyLoader::default()).await;
//! let res_b = manager.get_with_loader("b", MyLoader::default()).await;
//! let res_c = manager.get_with_loader("c", MyLoader::default()).await;
//! # });
//! # Ok::<_, ResourceManagerBuildError>(())
//! ```
//!
//! Whereas this loads all three resources concurrently:
//! ```
//! # use async_trait::async_trait;
//! # use smol::future;
//! # use gtether::resource::{ResourceLoadError, ResourceLoader, ResourceLoadDataSet};
//! # use gtether::resource::manager::{ResourceLoadContext, ResourceManager, ResourceManagerBuildError};
//! # use gtether::worker::WorkerPool;
//! #
//! # #[derive(Default)]
//! # struct MyLoader(());
//! # #[async_trait]
//! # impl ResourceLoader for MyLoader {
//! #     type Output = ();
//! #     type Key = ();
//! #     async fn load(&self, data: ResourceLoadDataSet, ctx: &ResourceLoadContext) -> Result<Box<()>, ResourceLoadError> {
//! #         Ok(Box::new(()))
//! #     }
//! #     fn key(&self) -> Self::Key { () }
//! # }
//! #
//! # let workers = WorkerPool::single().start();
//! # let manager = ResourceManager::builder().worker_config((), &workers).build()?;
//! #
//! # future::block_on(async move {
//! let (res_a, res_b, res_c) = {
//!     let fut_a = manager.get_with_loader("a", MyLoader::default());
//!     let fut_b = manager.get_with_loader("b", MyLoader::default());
//!     let fut_c = manager.get_with_loader("c", MyLoader::default());
//!
//!     (fut_a.await, fut_b.await, fut_c.await)
//! };
//! # });
//! # Ok::<_, ResourceManagerBuildError>(())
//! ```
//!
//! # Examples
//! Load a [Resource][res]
//! ```
//! use gtether::resource::manager::LoadPriority;
//! # use gtether::resource::manager::ResourceManager;
//! # use gtether::resource::ResourceLoader;
//!
//! # async fn wrapper<T: Send + Sync + 'static>(manager: &ResourceManager, loader1: impl ResourceLoader<Output=T>, loader2: impl ResourceLoader<Output=T>) {
//! // Poll whether the resource is ready
//! let fut = manager.get_with_loader("key1", loader1);
//! match fut.check() {
//!     Ok(result) => { /* do something with the load result */ },
//!     Err(fut) => { /* do something with the unready handle */ },
//! }
//!
//! // Wait for the resource to be ready
//! let result = manager.get_with_loader("key2", loader2).await;
//! # }
//! ```
//!
//! Multiple handles to one resource
//! ```
//! use std::sync::Arc;
//! use gtether::resource::manager::LoadPriority;
//! # use gtether::resource::manager::ResourceManager;
//! # use gtether::resource::ResourceLoader;
//!
//! # async fn wrapper<R>(manager: &ResourceManager, loader1: R, loader2: R, loader3: R)
//! # where R: ResourceLoader {
//! let handle1 = manager.get_with_loader("key", loader1);
//! let handle2 = manager.get_with_loader("key", loader2);
//! let handle3 = manager.get_with_loader("key", loader3);
//!
//! // Multiple handles should refer to same resource
//! let res1 = handle1.await.unwrap();
//! let res2 = handle2.await.unwrap();
//! assert!(Arc::ptr_eq(&res1, &res2));
//!
//! // Dropping all strong references should cause remaining handles to trigger reloads
//! drop(res1);
//! drop(res2);
//! // This should trigger a new load
//! let res3 = handle3.await.unwrap();
//! # }
//! ```
//!
//! [res]: Resource
//! [rp]: ResourceId
//! [rf]: ResourceFutureOld
use ahash::{HashMap, HashSet};
use parking_lot::{RwLock, RwLockReadGuard};
use std::fmt::Debug;
use std::sync::Arc;

use crate::NonExhaustive;
use crate::resource::id::{ResourceId, ResourceIdSelection};
use crate::resource::manager::dependency::{DependencyGraph, DependencyType};
use crate::resource::manager::future::GetOrLoad;
use crate::resource::manager::load::{Cache, ResourceLoadOperation, ResourceLoadParams};
use crate::resource::manager::source::Sources;
use crate::resource::manager::task::ManagerExecutor;
use crate::resource::manager::update::UpdateManager;
use crate::resource::source::ResourceSource;
use crate::resource::{ResourceDefaultLoader, ResourceLoader};
use crate::util::priority::HasStaticPriority;
use crate::worker::WorkerPool;

pub mod dependency;
pub mod future;
mod load;
mod source;
mod task;
mod update;

pub use future::{
    ResourceFuture,
    ResourceFutureBoxed,
};
pub use load::{
    LoadPriority,
    ResourceLoadContext,
    ResourceLoadFuture,
};
pub use task::{FallibleManagerTask, ManagerTask};

/// Input configuration options.
///
/// This struct is parallel to [LoadConfig], and will resolve to a [LoadConfig] during loading,
/// with all `None` values replaced by the proper defaults. Note that the defaults may change
/// depending on other loading context - such as whether it's a top-level load or a sub-load -
/// which is why this struct is separate from [LoadConfig].
#[derive(Debug, Clone)]
pub struct LoadConfigOptions {
    /// Execution priority for the load task.
    ///
    /// Defaults to [LoadPriority::Immediate], or to the parent load priority in a sub-load.
    pub priority: Option<LoadPriority>,

    /// Source selection filter.
    ///
    /// Only sources that fall within this selection will be queried for raw resource data.
    ///
    /// Defaults to all sources, narrowed by the parent selection in a sub-load.
    pub selection: Option<ResourceIdSelection>,

    /// Strictness of the dependency relation.
    ///
    /// Only applicable when loading from within an existing load context. This parameter is ignored
    /// when performing a top-level load from [ResourceManager].
    ///
    /// Defaults to [DependencyType::Strict].
    pub dependency_type: Option<DependencyType>,

    pub _ne: NonExhaustive,
}

impl Default for LoadConfigOptions {
    #[inline]
    fn default() -> Self {
        Self {
            priority: None,
            selection: None,
            dependency_type: None,
            _ne: NonExhaustive(()),
        }
    }
}

/// Configuration used to modify resource loading.
#[derive(Debug, Clone)]
pub struct LoadConfig {
    /// Execution priority for the load task.
    pub priority: LoadPriority,

    /// Source selection filter.
    ///
    /// Only sources that fall within this selection will be queried for raw resource data.
    pub selection: ResourceIdSelection,

    pub _ne: NonExhaustive,
}

/// Centralized management of resource loading and caching.
///
/// See [module-level documentation][mod] for more.
///
/// ResourceManagers are comprised of multiple [sources][src], and when loading new [Resources][res],
/// they will be searched through them in the order those sources were given to the ResourceManager
/// on construction.
///
/// ResourceManagers also contain an internal async executor, which runs its own thread/s. This
/// async executor will be spun up when the ResourceManager is created, and stopped when the
/// ResourceManager is dropped. Each ResourceManager would contain its own executor, so for that
/// and for caching reasons, it is recommended to have one global ResourceManager, usually owned
/// by the [Engine][eng] itself.
///
/// # Examples
/// ```
/// use gtether::resource::manager::ResourceManager;
/// # use gtether::resource::manager::ResourceManagerBuildError;
/// # use gtether::resource::source::constant::ConstantResourceSource;
/// use gtether::worker::WorkerPool;
/// #
/// # let source1 = ConstantResourceSource::builder().build();
/// # let source2 = ConstantResourceSource::builder().build();
///
/// let workers = WorkerPool::single().start();
/// let manager = ResourceManager::builder()
///     .worker_config((), &workers)
///     .source("source-1", source1)
///     .source("source-2", source2)
///     .build()?;
/// # Ok::<_, ResourceManagerBuildError>(())
/// ```
///
/// [res]: Resource
/// [src]: ResourceSource
/// [eng]: crate::Engine
/// [mod]: super::manager
pub struct ResourceManager {
    #[allow(unused)] // Used in e.g. tests
    executor: Arc<ManagerExecutor>,
    cache: Arc<Cache>,
    dependencies: Arc<RwLock<DependencyGraph>>,
    update_manager: UpdateManager,
    #[cfg(test)]
    test_ctx: tests::ResourceManagerTestContext,
}

impl ResourceManager {
    /// Create a [ResourceManagerBuilder].
    ///
    /// This is the preferred way to create a ResourceManager.
    #[inline]
    pub fn builder<'a>() -> ResourceManagerBuilder<'a> {
        ResourceManagerBuilder::default()
    }

    /// Get access to the [TestContext][tc].
    ///
    /// This is available when building with `cfg(test)` for unit tests, and can be used to validate
    /// behaviour for either the ResourceManager itself or user-defined [sources][src].
    ///
    /// [tc]: tests::ResourceManagerTestContext
    /// [src]: ResourceSource
    #[cfg(test)]
    #[inline]
    pub fn test_ctx(&self) -> &tests::ResourceManagerTestContext { &self.test_ctx }

    /// Graph of resource dependency relations in this ResourceManager.
    ///
    /// See the [dependency module](dependency) for more.
    #[inline]
    pub fn dependencies(&self) -> RwLockReadGuard<'_, DependencyGraph> {
        self.dependencies.read()
    }

    /// Get/load a [Resource] with a default [ResourceLoader] and [LoadConfig].
    ///
    /// Creates and uses the [ResourceLoader] specified by [ResourceDefaultLoader].
    ///
    /// See also: [Self#loading]
    #[inline]
    pub fn get<T>(
        &self,
        id: impl Into<ResourceId>,
    ) -> ResourceFuture<'static, GetOrLoad<T::Loader>>
    where
        T: ?Sized + ResourceDefaultLoader,
    {
        self.get_with_config::<T>(id, LoadConfigOptions::default())
    }

    /// Get/load a [Resource] with a default [ResourceLoader].
    ///
    /// Creates and uses the [ResourceLoader] specified by [ResourceDefaultLoader].
    ///
    /// See also: [Self#loading]
    #[inline]
    pub fn get_with_config<T>(
        &self,
        id: impl Into<ResourceId>,
        load_config: LoadConfigOptions,
    ) -> ResourceFuture<'static, GetOrLoad<T::Loader>>
    where
        T: ?Sized + ResourceDefaultLoader,
    {
        self.get_with_loader_config(id, T::default_loader(), load_config)
    }

    /// Get/load a [Resource] with a default [LoadConfig].
    ///
    /// See also: [Self#loading]
    #[inline]
    pub fn get_with_loader<L>(
        &self,
        id: impl Into<ResourceId>,
        loader: L,
    ) -> ResourceFuture<'static, GetOrLoad<L>>
    where
        L: ResourceLoader,
    {
        self.get_with_loader_config(id, loader, LoadConfigOptions::default())
    }

    /// Get/load a [Resource].
    ///
    /// See also: [Self#loading]
    pub fn get_with_loader_config<L>(
        &self,
        id: impl Into<ResourceId>,
        loader: L,
        load_config: LoadConfigOptions,
    ) -> ResourceFuture<'static, GetOrLoad<L>>
    where
        L: ResourceLoader,
    {
        let id = id.into();
        let config = LoadConfig {
            priority: load_config.priority.unwrap_or_else(LoadPriority::immediate),
            selection: load_config.selection.unwrap_or_else(ResourceIdSelection::all),
            _ne: NonExhaustive(()),
        };
        let load_params = ResourceLoadParams {
            loader: Arc::new(loader),
            config,
            parents: HashSet::default(),
            resource_cache: Arc::new(RwLock::new(HashMap::default())),
            operation: ResourceLoadOperation::Load,
        };

        let future = self.cache.get_or_load(
            id,
            load_params.clone(),
        );
        ResourceFuture::new(future, id, self.cache.clone(), load_params)
    }
}

impl Drop for ResourceManager {
    fn drop(&mut self) {
        // Stop any active updates first, so they can't queue any more load tasks
        self.update_manager.stop();
        // This will drop and cancel any active load tasks + their references, allowing subsystems
        // to properly drop and shutdown without waiting for all active tasks to complete.
        self.cache.clear();
    }
}

/// Priority configuration for [ResourceManager].
///
/// This allows the ability to configure custom worker priorities for the various resource loading
/// task priorities. This would allow, for example, configuring immediate load tasks to have the
/// same priority as other core tasks, while allowing delayed and update tasks to have lower
/// priorities than other tasks.
#[derive(Default, Debug)]
pub struct ResourceManagerWorkerPriorityConfig<PP: HasStaticPriority> {
    /// Worker priority for load tasks that are considered to have "immediate" priority.
    pub immediate: PP,

    /// Worker priority for load tasks that can be delayed for some time.
    ///
    /// This priority should be equal to or lower than the `immediate` priority.
    pub delayed: PP,

    /// Worker priority for load tasks that are used to update existing resources in the background.
    ///
    /// This priority should be equal to or lower than the `delayed` priority.
    pub update: PP,
}

impl<PP: HasStaticPriority + Clone> From<PP> for ResourceManagerWorkerPriorityConfig<PP> {
    #[inline]
    fn from(priority: PP) -> Self {
        Self {
            immediate: priority.clone(),
            delayed: priority.clone(),
            update: priority,
        }
    }
}

/// Errors that can occur when building a [ResourceManager].
#[derive(thiserror::Error, Debug)]
pub enum ResourceManagerBuildError {
    #[error("duplicate source ID: {0}")]
    DuplicateSourceId(ResourceId),
    #[error("'{0}' is required")]
    MissingParameter(String),
}

/// Builder pattern for [ResourceManager].
///
/// Recommended way to create is via [ResourceManager::builder()].
#[derive(Default)]
pub struct ResourceManagerBuilder<'a> {
    sources: Vec<(ResourceId, Box<dyn ResourceSource>)>,
    executor_builder: Option<Box<dyn (FnOnce() -> Arc<ManagerExecutor>) + 'a>>,
}

impl<'a> ResourceManagerBuilder<'a> {
    /// Add a [source][src].
    ///
    /// [Sources][src] added will be prioritized by the built [ResourceManager] in chronological
    /// order; [sources][src] added first will have higher priority for retrieving resource data
    /// from than [sources][src] added later.
    ///
    /// [src]: ResourceSource
    #[inline]
    pub fn source(mut self, src_id: impl Into<ResourceId>, source: impl ResourceSource) -> Self {
        self.sources.push((src_id.into(), Box::new(source)));
        self
    }

    /// Configure the workers used for internal async task execution.
    ///
    /// Load and update tasks will be executed by the worker pool with the given priority.
    pub fn worker_config<PP>(
        mut self,
        priority_config: impl Into<ResourceManagerWorkerPriorityConfig<PP>>,
        workers: &'a WorkerPool<PP>,
    ) -> Self
    where
        PP: HasStaticPriority + Send + Sync + 'static,
    {
        let priority_config = priority_config.into();
        self.executor_builder = Some(Box::new(move || {
            assert!(
                priority_config.immediate >= priority_config.delayed,
                "Immediate priority should be at least as high as Delayed priority"
            );
            assert!(
                priority_config.delayed >= priority_config.update,
                "Delayed priority should be at least as high as Update priority"
            );
            Arc::new(ManagerExecutor::new(
                priority_config,
                workers,
            ))
        }));
        self
    }

    /// Build the [ResourceManager].
    #[inline]
    pub fn build(self) -> Result<Arc<ResourceManager>, ResourceManagerBuildError> {
        let executor_builder = self.executor_builder
            .ok_or_else(|| ResourceManagerBuildError::MissingParameter(String::from("worker_config")))?;
        let executor = executor_builder();
        let dependencies = Arc::new(RwLock::new(DependencyGraph::default()));
        #[cfg(test)]
        let test_ctx = tests::ResourceManagerTestContext::default();

        let (sources, update_receiver) = {
            let mut src_ids = HashSet::default();
            for (id, _) in &self.sources {
                if !src_ids.insert(*id) {
                    return Err(ResourceManagerBuildError::DuplicateSourceId(*id))
                }
            }

            let (sources, update_receiver) = Sources::new(self.sources);
            (Arc::new(sources), update_receiver)
        };

        let mut update_manager = UpdateManager::new(update_receiver);

        let cache = Cache::new(
            executor.clone(),
            sources,
            dependencies.clone(),
            #[cfg(test)]
            test_ctx.sync_load.clone(),
            #[cfg(test)]
            test_ctx.sync_drop.clone(),
        );

        update_manager.start(
            cache.clone(),
            dependencies.clone(),
            #[cfg(test)]
            Arc::new(update::UpdateManagerSyncContext {
                load: test_ctx.sync_load.clone(),
                update_block: test_ctx.sync_update_block.clone(),
                update: test_ctx.sync_update.clone(),
            }),
        );

        Ok(Arc::new(ResourceManager {
            executor,
            cache,
            dependencies,
            update_manager,
            #[cfg(test)]
            test_ctx,
        }))
    }
}

/// Test-specific logic.
///
/// This module is public in order to provide common utilities that can be used to test resource
/// loading logic, such as custom implemented [sources](ResourceSource).
#[cfg(test)]
pub mod tests {
    use super::*;

    use ahash::HashMap;
    use async_trait::async_trait;
    use educe::Educe;
    use futures_core::future::BoxFuture;
    use itertools::Itertools;
    use macro_rules_attribute::apply;
    use ouroboros::self_referencing;
    use parking_lot::{Mutex, RwLock, RwLockWriteGuard};
    use rstest::{fixture, rstest};
    use smol::Timer;
    use smol::prelude::*;
    use smol_macros::test as smol_test;
    use std::borrow::Borrow;
    use std::hash::Hash;
    use std::ops::RangeBounds;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use test_log::test as test_log;
    use tracing::trace;

    use crate::resource::id::ResourceIdSelectSlice;
    use crate::resource::source::{ResourceMetadata, ResourceMetadataResult, ResourceSource, ResourceUpdate};
    use crate::resource::{BoxedResKey, Resource, ResourceLoadDataSet, ResourceLoadError, ResourceLoadResult, ResourceLoaderDefault, ResourceLoaderSourceType, res_key};

    pub(in crate::resource) struct TimeoutContext {
        current: Mutex<String>,
    }

    impl Default for TimeoutContext {
        #[inline]
        fn default() -> Self {
            Self {
                current: Mutex::new(String::new()),
            }
        }
    }

    impl TimeoutContext {
        #[inline]
        pub fn set_current(&self, action: impl Into<String>) {
            *self.current.lock() = action.into();
        }

        #[inline]
        pub fn get_current(&self) -> String {
            self.current.lock().clone()
        }
    }

    pub(in crate::resource) async fn timeout<F, Fut, T>(f: F, time: Duration) -> T
    where
        F: FnOnce(Arc<TimeoutContext>) -> Fut,
        Fut: Future<Output = T>,
    {
        let ctx = Arc::new(TimeoutContext::default());
        let timeout_fn = {
            let ctx = ctx.clone();
            async move {
                Timer::after(time).await;
                let current = ctx.get_current();
                panic!("Timeout reached: {time:?}, Context: {current}");
            }
        };
        f(ctx).or(timeout_fn).await
    }

    pub(in crate::resource) async fn assert_manager_drops(manager: Arc<ResourceManager>) {
        let weak_dependencies = Arc::downgrade(&manager.dependencies);
        let weak_cache = Arc::downgrade(&manager.cache);
        let weak_executor = Arc::downgrade(&manager.executor);
        let executor = manager.executor.clone();

        drop(manager);

        while !executor.is_empty() {
            Timer::after(Duration::from_millis(10)).await;
        }
        drop(executor);

        assert_eq!(weak_dependencies.strong_count(), 0);
        assert_eq!(weak_cache.strong_count(), 0);
        assert_eq!(weak_executor.strong_count(), 0);
    }

    pub struct SyncContextReadGuard<'a, K: Debug + Clone + Eq + Hash>{
        name: &'a str,
        key: K,
        #[allow(unused)]
        inner: smol::lock::RwLockReadGuard<'a, ()>,
        counts: &'a Mutex<HashMap<K, (usize, usize)>>,
    }

    impl<K: Debug + Clone + Eq + Hash> Drop for SyncContextReadGuard<'_, K> {
        fn drop(&mut self) {
            let mut counts = self.counts.lock();
            let count = counts.entry(self.key.clone())
                .or_default();
            count.0 += 1;
            count.1 += 1;
            trace!(
                name = ?self.name,
                key = ?self.key,
                attempts = %count.1,
                count = %count.0,
                "Incrementing SyncContext",
            );
        }
    }

    pub struct SyncContextWriteGuard<'a>(
        #[allow(unused)]
        smol::lock::RwLockWriteGuard<'a, ()>
    );

    /// Context used to synchronize access to a particular code segment.
    ///
    /// This is useful for e.g. blocking a load task until a test reaches a certain point.
    ///
    /// Keeps track of both 'attempts' and 'counts'. An 'attempt' is where a code block would
    /// execute, but otherwise bails (e.g. the resource doesn't need to be updated because hashes
    /// are the same). A 'count' is where a code block actually executes. Each 'count' also
    /// generates an 'attempt'.
    pub struct SyncContext<K> {
        name: String,
        inner: smol::lock::RwLock<()>,
        counts: Mutex<HashMap<K, (usize, usize)>>,
    }

    impl<K: Debug + Clone + Eq + Hash> SyncContext<K> {
        pub fn new(name: impl Into<String>) -> Self {
            Self {
                name: name.into(),
                inner: smol::lock::RwLock::new(()),
                counts: Default::default(),
            }
        }

        /// Marks where the code segment is intended to run.
        ///
        /// The returned guard should be held for the duration of the code segment. When the guard
        /// is dropped, both 'count' and 'attempts' will be incremented.
        ///
        /// ```
        /// use std::sync::Arc;
        /// use gtether::resource::manager::tests::SyncContext;
        ///
        /// let sync_context = Arc::new(SyncContext::<String>::new("some-context"));
        /// let async_sync_ctx = sync_context.clone();
        /// let fut = async move {
        ///     let _guard = async_sync_ctx.run("section-a").await;
        ///
        ///     // execute relevant code...
        /// };
        /// ```
        pub async fn run(&self, key: impl Into<K>) -> SyncContextReadGuard<'_, K> {
            SyncContextReadGuard {
                name: &self.name,
                key: key.into(),
                inner: self.inner.read().await,
                counts: &self.counts,
            }
        }

        /// Block a sync context until a test is ready for it to execute.
        ///
        /// ```
        /// use std::sync::Arc;
        /// use gtether::resource::manager::tests::SyncContext;
        ///
        /// let sync_context = Arc::new(SyncContext::new("some-context"));
        /// // Give a copy of `sync_context` to logic that needs to be tested...
        ///
        /// // In the test:
        /// async {
        ///     let _guard = sync_context.block().await;
        ///     // Do some prep work
        /// }
        ///
        /// // After awaiting the above, check your assertions / etc
        /// ```
        #[inline]
        pub async fn block(&self) -> SyncContextWriteGuard<'_> {
            SyncContextWriteGuard(self.inner.write().await)
        }

        /// Mark that an 'attempt' has been tried.
        #[inline]
        pub fn mark_attempt(&self, key: impl Into<K>) {
            self.counts.lock().entry(key.into())
                .or_default()
                .1 += 1;
        }

        /// Assert that 'count' equals a certain amount.
        #[inline]
        pub fn assert_count<Q>(&self, k: &Q, count: usize)
        where
            K: Borrow<Q>,
            Q: Debug + Eq + Hash + ?Sized,
        {
            let actual = self.counts.lock().get(k).cloned().unwrap_or_default().0;
            assert_eq!(
                actual, count,
                "Expected {} \"{}\" executions for {:?}; was actually {}",
                count,
                &self.name,
                k,
                actual,
            );
        }

        #[inline]
        pub fn assert_count_range<Q>(&self, k: &Q, range: impl RangeBounds<usize> + Debug)
        where
            K: Borrow<Q>,
            Q: Debug + Eq + Hash + ?Sized,
        {
            let actual = self.counts.lock().get(k).cloned().unwrap_or_default().0;
            assert!(
                range.contains(&actual),
                "Expected {:?} \"{}\" executions for {:?}; was actually {}",
                range,
                &self.name,
                k,
                actual,
            );
        }

        /// Assert that 'attempts' equals a certain amount.
        #[inline]
        pub fn assert_attempts<Q>(&self, k: &Q, attempts: usize)
        where
            K: Borrow<Q>,
            Q: Debug + Eq + Hash + ?Sized,
        {
            let actual = self.counts.lock().get(k).cloned().unwrap_or_default().1;
            assert_eq!(
                actual, attempts,
                "Expected {} \"{}\" attempts for {:?}; was actually {}",
                attempts,
                &self.name,
                k,
                actual,
            );
        }

        #[inline]
        pub fn assert_attempts_range<Q>(&self, k: &Q, range: impl RangeBounds<usize> + Debug)
        where
            K: Borrow<Q>,
            Q: Debug + Eq + Hash + ?Sized,
        {
            let actual = self.counts.lock().get(k).cloned().unwrap_or_default().1;
            assert!(
                range.contains(&actual),
                "Expected {:?} \"{}\" attempts for {:?}; was actually {}",
                range,
                &self.name,
                k,
                actual,
            );
        }

        /// Wait for 'count' to reach at least the given amount.
        pub async fn wait_count<Q>(&self, k: &Q, count: usize)
        where
            K: Borrow<Q>,
            Q: Eq + Hash + ?Sized,
        {
            while self.counts.lock().get(k).cloned().unwrap_or_default().0 < count {
                Timer::after(Duration::from_millis(50)).await;
            }
        }

        /// Wait for 'attempts' to reach at least the given amount.
        pub async fn wait_attempts<Q>(&self, k: &Q, attempts: usize)
        where
            K: Borrow<Q>,
            Q: Eq + Hash + ?Sized,
        {
            while self.counts.lock().get(k).cloned().unwrap_or_default().1 < attempts {
                Timer::after(Duration::from_millis(50)).await;
            }
        }

        /// Clear both 'count' and 'attempts'.
        #[inline]
        pub fn clear(&self) {
            self.counts.lock().clear();
        }
    }

    /// Test context for the [ResourceManager].
    ///
    /// Bundles both a 'load' and 'update' [SyncContext].
    pub struct ResourceManagerTestContext {
        pub sync_load: Arc<SyncContext<BoxedResKey>>,
        pub sync_update_block: Arc<SyncContext<()>>,
        pub sync_update: Arc<SyncContext<BoxedResKey>>,
        pub sync_drop: Arc<SyncContext<BoxedResKey>>,
    }

    impl Default for ResourceManagerTestContext {
        fn default() -> Self {
            Self {
                sync_load: Arc::new(SyncContext::new("load")),
                sync_update_block: Arc::new(SyncContext::new("update-block")),
                sync_update: Arc::new(SyncContext::new("update")),
                sync_drop: Arc::new(SyncContext::new("drop")),
            }
        }
    }

    impl ResourceManagerTestContext {
        /// Clear all [SyncContexts](SyncContext).
        pub fn clear(&self) {
            self.sync_load.clear();
            self.sync_update_block.clear();
            self.sync_update.clear();
            self.sync_drop.clear();
        }
    }

    #[derive(Default, Clone)]
    pub(in crate::resource) struct StringLoader;

    #[async_trait]
    impl ResourceLoader for StringLoader {
        type Output = String;
        type Key = ();

        async fn load(
            &self,
            mut data: ResourceLoadDataSet,
            _ctx: &ResourceLoadContext,
        ) -> Result<Box<String>, ResourceLoadError> {
            let mut output = String::new();
            data.read_to_string(&mut output).await?;
            Ok(Box::new(output))
        }

        #[inline(always)]
        fn key(&self) -> Self::Key { () }
    }

    #[derive(Clone)]
    pub(in crate::resource) struct TestResLoader {
        expected_id: ResourceId,
        load_all: bool,
    }

    impl TestResLoader {
        #[inline]
        pub fn new(expected_id: impl Into<ResourceId>) -> Self {
            Self {
                expected_id: expected_id.into(),
                load_all: false,
            }
        }

        pub fn new_all(expected_id: impl Into<ResourceId>) -> Self {
            Self {
                expected_id: expected_id.into(),
                load_all: true,
            }
        }

        #[inline]
        pub fn expected_id(&self) -> ResourceId {
            self.expected_id
        }
    }

    #[async_trait]
    impl ResourceLoader for TestResLoader {
        type Output = String;
        type Key = (ResourceId, bool);

        async fn load(
            &self,
            data: ResourceLoadDataSet,
            ctx: &ResourceLoadContext,
        ) -> Result<Box<String>, ResourceLoadError> {
            assert_eq!(ctx.key().id(), self.expected_id);
            StringLoader::default().load(data, ctx).await
        }

        #[inline]
        fn key(&self) -> Self::Key {
            (self.expected_id, self.load_all)
        }

        #[inline]
        fn source_type(&self) -> ResourceLoaderSourceType {
            if self.load_all {
                ResourceLoaderSourceType::All
            } else {
                ResourceLoaderSourceType::FirstFound
            }
        }
    }

    #[async_trait]
    impl ResourceLoaderDefault for TestResLoader {
        async fn load_default(
            &self,
            _ctx: &ResourceLoadContext,
        ) -> Result<Box<Self::Output>, ResourceLoadError> {
            Ok(Box::new(String::default()))
        }
    }

    #[derive(Clone)]
    pub(in crate::resource) struct TestVirtualLoader<T> {
        pub value: T,
    }

    impl<T> TestVirtualLoader<T> {
        pub fn new(value: T) -> Self {
            Self {
                value,
            }
        }
    }

    #[async_trait]
    impl<T: Clone + Send + Sync + 'static> ResourceLoader for TestVirtualLoader<T> {
        type Output = T;
        type Key = ();

        async fn load(
            &self,
            _data: ResourceLoadDataSet,
            _ctx: &ResourceLoadContext
        ) -> Result<Box<Self::Output>, ResourceLoadError> {
            Ok(Box::new(self.value.clone()))
        }

        #[inline]
        fn key(&self) -> Self::Key {
            ()
        }

        #[inline]
        fn source_type(&self) -> ResourceLoaderSourceType {
            ResourceLoaderSourceType::Virtual
        }
    }

    #[derive(Debug)]
    pub(in crate::resource) struct TestResRef<T: ?Sized + Send + Sync + 'static> {
        pub resources: Vec<Arc<Resource<T>>>,
    }

    #[derive(Clone)]
    pub(in crate::resource) struct TestRefLoader<L: ResourceLoader> {
        loader: L,
        load_all: bool,
    }

    impl<L: ResourceLoader> TestRefLoader<L> {
        #[inline]
        pub fn new(loader: L) -> Self {
            Self {
                loader,
                load_all: false,
            }
        }

        #[inline]
        pub fn new_all(loader: L) -> Self {
            Self {
                loader,
                load_all: true,
            }
        }
    }

    #[async_trait]
    impl<L> ResourceLoader for TestRefLoader<L>
    where
        L: ResourceLoader + Clone,
    {
        type Output = TestResRef<L::Output>;
        type Key = (L::Key, bool);

        async fn load(
            &self,
            data: ResourceLoadDataSet,
            ctx: &ResourceLoadContext,
        ) -> Result<Box<TestResRef<L::Output>>, ResourceLoadError> {
            let mut ids = String::new();
            for mut datum in data {
                if !ids.is_empty() {
                    ids.push(':');
                }
                let mut sub_ids = String::new();
                datum.read_to_string(&mut sub_ids).await?;
                ids += &sub_ids;
            }

            let futs = ids.split(':')
                .map(|id| ctx.get_with_loader_config(
                    id,
                    self.loader.clone(),
                    LoadConfigOptions {
                        dependency_type: Some(DependencyType::Relaxed),
                        ..Default::default()
                    }
                ))
                .collect::<Vec<_>>();
            let mut resources = Vec::with_capacity(futs.len());
            for fut in futs {
                resources.push(fut.await?);
            }

            Ok(Box::new(TestResRef {
                resources,
            }))
        }

        #[inline]
        fn key(&self) -> Self::Key {
            (self.loader.key(), self.load_all)
        }

        #[inline]
        fn source_type(&self) -> ResourceLoaderSourceType {
            if self.load_all {
                ResourceLoaderSourceType::All
            } else {
                ResourceLoaderSourceType::FirstFound
            }
        }
    }

    #[derive(Educe)]
    #[educe(Debug, Clone)]
    pub(in crate::resource) struct TestCachedRef<T: Clone + ?Sized + Send + Sync + 'static> {
        pub resources: Vec<(T, Arc<Resource<T>>)>,
    }

    #[derive(Clone)]
    pub(in crate::resource) struct TestCachedRefLoader<L: ResourceLoader> {
        loader: L,
    }

    impl<L: ResourceLoader> TestCachedRefLoader<L> {
        #[inline]
        pub fn new(loader: L) -> Self {
            Self {
                loader,
            }
        }
    }

    #[async_trait]
    impl<L> ResourceLoader for TestCachedRefLoader<L>
    where
        L: ResourceLoader + Clone,
        L::Output: Clone,
    {
        type Output = TestCachedRef<L::Output>;
        type Key = L::Key;

        async fn load(
            &self,
            mut data: ResourceLoadDataSet,
            ctx: &ResourceLoadContext,
        ) -> Result<Box<Self::Output>, ResourceLoadError> {
            let mut ids = String::new();
            data.read_to_string(&mut ids).await?;

            let futs = ids.split(':')
                .map(|id| ctx.get_with_loader(id, self.loader.clone()))
                .collect::<Vec<_>>();
            let mut resources = Vec::with_capacity(futs.len());
            for fut in futs {
                let resource = fut.await?;
                let value = resource.read().clone();
                resources.push((value, resource));
            }

            Ok(Box::new(TestCachedRef {
                resources,
            }))
        }

        #[inline]
        fn key(&self) -> Self::Key {
            self.loader.key()
        }
    }

    #[derive(Clone)]
    pub(in crate::resource) struct TestVirtualRefLoader<L: ResourceLoader> {
        ids: Vec<ResourceId>,
        loader: L,
    }

    impl<L: ResourceLoader> TestVirtualRefLoader<L> {
        #[inline]
        pub fn new(ids: impl Into<String>, loader: L) -> Self {
            let ids = ids.into().split(':')
                .map(|id| ResourceId::from(id))
                .collect();
            Self {
                ids,
                loader,
            }
        }
    }

    #[async_trait]
    impl<L> ResourceLoader for TestVirtualRefLoader<L>
    where
        L: ResourceLoader + Clone,
    {
        type Output = TestResRef<L::Output>;
        type Key = (Vec<ResourceId>, L::Key);

        async fn load(
            &self,
            _data: ResourceLoadDataSet,
            ctx: &ResourceLoadContext,
        ) -> Result<Box<Self::Output>, ResourceLoadError> {
            let futs = self.ids.iter()
                .cloned()
                .map(|id| {
                    ctx.get_with_loader_config(
                        id,
                        self.loader.clone(),
                        LoadConfigOptions {
                            dependency_type: Some(DependencyType::Relaxed),
                            ..Default::default()
                        },
                    )
                })
                .collect::<Vec<_>>();
            let mut resources = Vec::with_capacity(futs.len());
            for fut in futs {
                resources.push(fut.await?);
            }

            Ok(Box::new(TestResRef {
                resources,
            }))
        }

        #[inline]
        fn key(&self) -> Self::Key {
            (self.ids.clone(), self.loader.key())
        }

        fn source_type(&self) -> ResourceLoaderSourceType {
            ResourceLoaderSourceType::Virtual
        }
    }

    macro_rules! ref_loader {
        ( $final:expr ) => { $final };
        ( ():$($rem:tt)* ) => { crate::resource::manager::tests::TestRefLoader::new(ref_loader!($($rem)*)) };
        ( Ref:$($rem:tt)* ) => { crate::resource::manager::tests::TestRefLoader::new(ref_loader!($($rem)*)) };
        ( ARef:$($rem:tt)* ) => { crate::resource::manager::tests::TestRefLoader::new_all(ref_loader!($($rem)*)) };
        ( CRef:$($rem:tt)* ) => { crate::resource::manager::tests::TestCachedRefLoader::new(ref_loader!($($rem)*)) };
        ( VRef($id:literal):$($rem:tt)* ) => { crate::resource::manager::tests::TestVirtualRefLoader::new($id, ref_loader!($($rem)*)) };
    }
    use crate::resource::watcher::{ResourceWatcher, ResourceWatcherUpdateLock};
    pub(in crate::resource) use ref_loader;

    #[derive(Default, Clone)]
    pub(in crate::resource) struct TestResChainLoader;

    #[async_trait]
    impl ResourceLoader for TestResChainLoader {
        type Output = Vec<String>;
        type Key = ();

        async fn load(
            &self,
            mut data: ResourceLoadDataSet,
            ctx: &ResourceLoadContext,
        ) -> Result<Box<Vec<String>>, ResourceLoadError> {
            let mut values_str = String::new();
            data.read_to_string(&mut values_str).await?;

            let mut values = Vec::new();
            for value in values_str.split(':') {
                match ctx.get_with_loader(value, Self::default()).await {
                    Ok(resource) => {
                        for sub_value in &*resource.read() {
                            values.push(ctx.key().id().to_string() + ":" + sub_value);
                        }
                    },
                    Err(ResourceLoadError::NotFound(_)) => {
                        values.push(ctx.key().id().to_string() + ":" + value);
                    },
                    Err(error) => return Err(error),
                }
            }

            Ok(Box::new(values))
        }

        #[inline(always)]
        fn key(&self) -> Self::Key { () }
    }

    #[derive(Default, Clone)]
    pub(in crate::resource) struct TestAllResChainLoader;

    #[async_trait]
    impl ResourceLoader for TestAllResChainLoader {
        type Output = Vec<String>;
        type Key = ();

        async fn load(
            &self,
            data: ResourceLoadDataSet,
            ctx: &ResourceLoadContext,
        ) -> Result<Box<Vec<String>>, ResourceLoadError> {
            let mut values_str = String::new();
            for mut datum in data {
                if !values_str.is_empty() {
                    values_str.push(':');
                }
                let mut sub_values_str = String::new();
                datum.read_to_string(&mut sub_values_str).await?;
                values_str += &sub_values_str;
            }

            let mut values = Vec::new();
            for value in values_str.split(':') {
                match ctx.get_with_loader(value, Self::default()).await {
                    Ok(resource) => {
                        for sub_value in &*resource.read() {
                            values.push(ctx.key().id().to_string() + ":" + sub_value);
                        }
                    },
                    Err(ResourceLoadError::NotFound(_)) => {
                        values.push(ctx.key().id().to_string() + ":" + value);
                    },
                    Err(error) => return Err(error),
                }
            }

            Ok(Box::new(values))
        }

        #[inline(always)]
        fn key(&self) -> Self::Key { () }

        #[inline(always)]
        fn source_type(&self) -> ResourceLoaderSourceType {
            ResourceLoaderSourceType::All
        }
    }

    #[derive(Debug)]
    pub(in crate::resource) struct ExpectedResourceRef<A> {
        pub expected_resources: Vec<A>,
    }

    impl<A> ExpectedResourceRef<A> {
        #[inline]
        pub fn new(expected_resources: impl IntoIterator<Item=A>) -> Self {
            Self {
                expected_resources: expected_resources.into_iter().collect(),
            }
        }
    }

    impl<T: Send + Sync + 'static, A: PartialEq<T>> PartialEq<TestResRef<T>> for ExpectedResourceRef<A> {
        fn eq(&self, other: &TestResRef<T>) -> bool {
            if other.resources.len() != self.expected_resources.len() {
                return false
            }
            for (idx, res) in other.resources.iter().enumerate() {
                let expected = &self.expected_resources[idx];
                let lock = res.read();
                if expected != &*lock {
                    return false
                }
            }
            true
        }
    }

    impl<T: Clone + Send + Sync + 'static, A: PartialEq<T>> PartialEq<TestCachedRef<T>> for ExpectedResourceRef<A> {
        fn eq(&self, other: &TestCachedRef<T>) -> bool {
            if other.resources.len() != self.expected_resources.len() {
                return false
            }
            for (idx, (cached, _)) in other.resources.iter().enumerate() {
                let expected = &self.expected_resources[idx];
                if expected != cached {
                    return false
                }
            }
            true
        }
    }

    #[derive(Default)]
    struct ResourceDataMapRaw {
        data: HashMap<ResourceId, (Vec<u8>, String)>,
        load_counts: HashMap<ResourceId, AtomicUsize>,
    }

    /// Underlying raw data for [TestResourceSource].
    pub struct ResourceDataMap {
        raw: Arc<RwLock<ResourceDataMapRaw>>,
        watcher: RwLock<Option<Arc<ResourceWatcher>>>
    }

    impl ResourceDataMap {
        fn new() -> Self {
            let raw = Arc::new(RwLock::new(ResourceDataMapRaw::default()));
            let watcher = RwLock::new(None);
            Self {
                raw,
                watcher,
            }
        }

        fn get(&self, id: &ResourceId) -> Option<(Vec<u8>, String)> {
            let raw = self.raw.read();
            if let Some((data, hash)) = raw.data.get(id) {
                raw.load_counts.get(id)
                    .expect("load count should be initialized")
                    .fetch_add(1, Ordering::Relaxed);
                Some((data.clone(), hash.clone()))
            } else {
                None
            }
        }

        /// Lock this data map to allow mutations.
        ///
        /// When the lock is dropped, a
        /// [BulkResourceUpdate](crate::resource::source::BulkResourceUpdate) will be generated with
        /// any changes that were made.
        pub fn lock(&self) -> ResourceDataMapLock<'_> {
            ResourceDataMapLock::new(
                self.raw.write(),
                self.watcher.read(),
            )
        }

        /// Assert that a given [ResourceId] is being watched or not.
        pub fn assert_watch(&self, id: impl Into<ResourceId>, should_watch: bool) {
            let m = match should_watch {
                true => "",
                false => "NOT ",
            };
            let id = id.into();
            let watcher_lock = self.watcher.read();
            let watched = match watcher_lock.as_ref() {
                Some(watcher) => watcher.is_watched(id),
                None => false,
            };
            assert_eq!(
                watched,
                should_watch,
                "Resource '{id}' should {m}be watched by: {:?}", self.watcher,
            );
        }

        /// Assert that a given [ResourceId]'s data was retrieved `expected_count` times.
        pub fn assert_load_count(&self, id: impl Into<ResourceId>, expected_count: usize) {
            let id = id.into();
            let raw = self.raw.read();
            let actual = match raw.load_counts.get(&id) {
                Some(count) => count.load(Ordering::Relaxed),
                None => 0,
            };
            assert_eq!(
                actual,
                expected_count,
                "Resource '{id}' should be loaded {expected_count} times; was only loaded {actual} times",
            );
        }
    }

    /// Mutable lock on a [ResourceDataMap].
    #[self_referencing]
    struct ResourceDataMapLockInner<'a> {
        raw: RwLockWriteGuard<'a, ResourceDataMapRaw>,
        watcher: RwLockReadGuard<'a, Option<Arc<ResourceWatcher>>>,
        #[borrows(watcher)]
        #[covariant]
        #[allow(unused)]
        update_lock: Option<ResourceWatcherUpdateLock<'this>>,
    }

    pub struct ResourceDataMapLock<'a>(ResourceDataMapLockInner<'a>);

    impl<'a> ResourceDataMapLock<'a> {
        fn new(
            raw: RwLockWriteGuard<'a, ResourceDataMapRaw>,
            watcher: RwLockReadGuard<'a, Option<Arc<ResourceWatcher>>>,
        ) -> Self {
            Self(ResourceDataMapLockInnerBuilder {
                raw,
                watcher,
                update_lock_builder: |watcher| {
                    watcher.as_ref().map(|w| w.lock_updates())
                },
            }.build())
        }

        /// Insert the given raw data entry.
        pub fn insert(
            &mut self,
            id: impl Into<ResourceId>,
            data: &[u8],
            hash: impl Into<String>,
        ) {
            let id = id.into();
            let hash = hash.into();
            self.0.with_mut(|fields| {
                fields.raw.data.insert(id, (Vec::from(data), hash.clone()));
                fields.raw.load_counts.entry(id).or_default();
                fields.watcher.as_ref().map(|w| w.notify_update(id, ResourceUpdate::Added(hash)));
            });
        }

        /// Remove the entry specified by the given `id`, if it exists.
        pub fn remove(&mut self, id: impl Into<ResourceId>) {
            let id = id.into();
            self.0.with_mut(|fields| {
                if let Some((_, hash)) = fields.raw.data.remove(&id) {
                    fields.watcher.as_ref().map(|w| w.notify_update(id, ResourceUpdate::Removed(hash)));
                }
            });
        }
    }

    /// Simple [ResourceSource] suitable for use in testcases.
    pub struct TestResourceSource {
        inner: Arc<ResourceDataMap>,
    }

    impl TestResourceSource {
        /// Create a new TestResourceSource and the accompanying [ResourceDataMap].
        #[inline]
        pub fn new() -> (Self, Arc<ResourceDataMap>) {
            let data_map = Arc::new(ResourceDataMap::new());
            let source = Self {
                inner: data_map.clone(),
            };
            (source, data_map)
        }
    }

    #[async_trait]
    impl ResourceSource for TestResourceSource {
        async fn find_data(
            &self,
            id: ResourceId,
            _src_type: ResourceLoaderSourceType,
            _src_select: ResourceIdSelectSlice<'_>,
        ) -> ResourceMetadataResult {
            if let Some((data, hash)) = self.inner.get(&id) {
                Ok(vec![ResourceMetadata::new(Box::new(smol::io::Cursor::new(data)), hash)])
            } else {
                Err(ResourceLoadError::NotFound(id.clone()))
            }
        }

        fn set_watcher(&self, new_watcher: Option<Arc<ResourceWatcher>>) {
            let raw = self.inner.raw.read();
            let mut watcher = self.inner.watcher.write();

            if let Some(watcher) = &*watcher {
                let mut updates = HashMap::default();
                for id in watcher.watched_ids() {
                    if let Some((_, hash)) = raw.data.get(&id) {
                        updates.insert(id, ResourceUpdate::Removed(hash.clone()));
                    }
                }
                watcher.notify_bulk_update(updates);
            }

            *watcher = new_watcher;

            if let Some(watcher) = &*watcher {
                let mut updates = HashMap::default();
                for id in watcher.watched_ids() {
                    if let Some((_, hash)) = raw.data.get(&id) {
                        updates.insert(id, ResourceUpdate::Added(hash.clone()));
                    }
                }
                watcher.notify_bulk_update(updates);
            }
        }
    }

    pub struct TestResourceContext<const N: usize> {
        pub manager: Arc<ResourceManager>,
        pub data_maps: [Arc<ResourceDataMap>; N],
        pub worker_pool: WorkerPool<isize>,
    }

    /// Commonly used fixture to create a [ResourceManager] and any accompanying
    /// [ResourceDataMaps](ResourceDataMap).
    #[fixture]
    pub fn test_resource_ctx<const N: usize>() -> TestResourceContext<N> {
        let worker_pool = WorkerPool::<isize>::builder()
            // 1 worker is important, as it allows us to avoid race conditions when checking
            // specific details
            .worker_count(1.try_into().unwrap())
            .start();

        let mut builder = ResourceManager::builder()
            .worker_config(
                ResourceManagerWorkerPriorityConfig {
                    immediate: 2,
                    delayed: 1,
                    update: 0,
                },
                &worker_pool,
            );
        let tuples = core::array::from_fn::<_, N, _>(|_| TestResourceSource::new());
        let data_maps = core::array::from_fn::<_, N, _>(|idx| {
            tuples[idx].1.clone()
        });
        for (idx, tuple) in tuples.into_iter().enumerate() {
            builder = builder.source(format!("source-{idx}"), tuple.0);
        }
        let manager = builder.build()
            .expect("ResourceManager should build");

        TestResourceContext {
            manager,
            data_maps,
            worker_pool,
        }
    }

    #[derive(Clone)]
    pub(in crate::resource) struct TestDataEntry {
        pub id: ResourceId,
        pub data: &'static [u8],
        pub hash: String,
    }

    impl TestDataEntry {
        #[inline]
        pub fn new(
            id: impl Into<ResourceId>,
            data: &'static [u8],
            hash: impl Into<String>,
        ) -> Self {
            Self {
                id: id.into(),
                data,
                hash: hash.into(),
            }
        }

        #[inline]
        pub fn value(id: impl Into<ResourceId>) -> Self {
            Self {
                id: id.into(),
                data: b"value",
                hash: String::from("h_value"),
            }
        }

        #[inline]
        pub fn new_value(id: impl Into<ResourceId>) -> Self {
            Self {
                id: id.into(),
                data: b"new_value",
                hash: String::from("h_new_value"),
            }
        }

        #[inline]
        pub fn invalid(id: impl Into<ResourceId>) -> Self {
            Self {
                id: id.into(),
                data: b"\xC0",
                hash: String::from("h_invalid"),
            }
        }

        #[inline]
        pub fn new_invalid(id: impl Into<ResourceId>) -> Self {
            Self {
                id: id.into(),
                data: b"new_\xC0",
                hash: String::from("h_new_invalid"),
            }
        }
    }

    pub(in crate::resource) struct TestLoadInfo<L: ResourceLoader> {
        pub id: ResourceId,
        pub loader: L,
    }

    impl<L: ResourceLoader> TestLoadInfo<L> {
        #[inline]
        pub fn new(id: impl Into<ResourceId>, loader: L) -> Self {
            Self {
                id: id.into(),
                loader,
            }
        }

        #[inline]
        pub fn key(&self) -> BoxedResKey {
            res_key(self.id, &self.loader)
        }
    }

    pub(in crate::resource) enum ExpectedLoadResult<T> {
        Ok(T),
        NotFound(ResourceId),
        ReadErr,
    }

    impl<T> ExpectedLoadResult<T> {
        pub fn assert_matches<V>(&self, result: ResourceLoadResult<V>) -> Option<Arc<Resource<V>>>
        where
            T: Debug + PartialEq<V>,
            V: Debug + Send + Sync + 'static,
        {
            match self {
                Self::Ok(expected_value) => {
                    let value = result
                        .expect("Resource should load");
                    assert_eq!(expected_value, &*value.read());
                    Some(value)
                },
                Self::NotFound(expected_id) => {
                    let error = result
                        .expect_err("Resource should fail to load");
                    assert_matches!(error, ResourceLoadError::NotFound(id) => {
                        assert_eq!(&id, expected_id);
                    });
                    None
                }
                Self::ReadErr => {
                    let error = result
                        .expect_err("Resource should fail to load");
                    assert_matches!(error, ResourceLoadError::ReadError(_));
                    None
                }
            }
        }
    }

    pub(in crate::resource) struct ExpectedDataEntry<T> {
        pub entry: TestDataEntry,
        pub expected: ExpectedLoadResult<T>,
    }

    impl ExpectedDataEntry<String> {
        #[inline]
        pub fn ok(id: impl Into<ResourceId>) -> Self {
            Self {
                entry: TestDataEntry::value(id),
                expected: ExpectedLoadResult::Ok("value".to_string()),
            }
        }

        #[inline]
        pub fn ok_new(id: impl Into<ResourceId>) -> Self {
            Self {
                entry: TestDataEntry::new_value(id),
                expected: ExpectedLoadResult::Ok("new_value".to_string()),
            }
        }

        #[inline]
        pub fn read_error(id: impl Into<ResourceId>) -> Self {
            Self {
                entry: TestDataEntry::invalid(id),
                expected: ExpectedLoadResult::ReadErr,
            }
        }

        #[inline]
        pub fn read_error_new(id: impl Into<ResourceId>) -> Self {
            Self {
                entry: TestDataEntry::new_invalid(id),
                expected: ExpectedLoadResult::ReadErr,
            }
        }
    }

    pub(in crate::resource) struct ExpectedLoadInfo<L, A>
    where
        L: ResourceLoader,
        A: PartialEq<L::Output>,
    {
        pub load_info: TestLoadInfo<L>,
        pub expected: ExpectedLoadResult<A>,
    }

    pub(in crate::resource) fn setup_dependency_data(
        data_map: &Arc<ResourceDataMap>,
        dependency_graph: &DependencyGraph,
    ) {
        let mut data_map = data_map.lock();

        for node in dependency_graph.iter() {
            let dep_str = node.dependencies()
                .map(|(n, _)| n.key().id())
                .sorted()
                .join(":");
            data_map.insert(node.key().id(), dep_str.as_bytes(), format!("h_{}", node.key().id()));
        }
    }

    #[derive(Clone)]
    pub(in crate::resource) enum Update {
        Insert(TestDataEntry),
        Remove(ResourceId),
    }

    impl Update {
        pub fn apply(self, data_map: &mut ResourceDataMapLock<'_>) {
            match self {
                Self::Insert(entry) =>
                    data_map.insert(entry.id, entry.data, entry.hash),
                Self::Remove(id) =>
                    data_map.remove(id),
            }
        }
    }

    pub(in crate::resource) struct BulkUpdate {
        pub idx: usize,
        pub updates: Vec<Update>,
    }

    impl BulkUpdate {
        pub fn new(idx: usize, updates: impl IntoIterator<Item=Update>) -> Self {
            Self {
                idx,
                updates: updates.into_iter().collect(),
            }
        }

        pub fn apply(self, data_maps: &[Arc<ResourceDataMap>]) {
            let mut data_map = data_maps[self.idx].lock();
            for update in self.updates {
                update.apply(&mut data_map);
            }
        }

        pub fn apply_locked(self, data_maps: &mut [ResourceDataMapLock]) {
            for update in self.updates {
                update.apply(&mut data_maps[self.idx]);
            }
        }
    }

    #[rstest]
    #[test_attr(test_log(apply(smol_test)))]
    async fn test_manager_can_drop(
        test_resource_ctx: TestResourceContext<1>,
    ) {
        timeout(
            |ctx| {
                ctx.set_current("manager-drop");
                assert_manager_drops(test_resource_ctx.manager)
            },
            Duration::from_secs(5),
        ).await;
    }

    enum AdapterInfo<L: ResourceLoader> {
        OrGetOrLoad(TestLoadInfo<L>),
        OrDefault,
        OrLoaderDefault,
        OrDefaultWith(Arc<dyn (Fn() -> BoxFuture<'static, Result<Box<L::Output>, ResourceLoadError>>) + Send + Sync + 'static>),
    }

    #[rstest]
    #[case::first_ok(
        [
            TestDataEntry::new("a", b"value1", "h_a"),
            TestDataEntry::new("b", b"value2", "h_b"),
            TestDataEntry::new("c", b"value3", "h_c"),
        ],
        TestLoadInfo::new("a", TestResLoader::new("a")),
        [
            AdapterInfo::OrGetOrLoad(TestLoadInfo::new("b", TestResLoader::new("b"))),
            AdapterInfo::OrGetOrLoad(TestLoadInfo::new("c", TestResLoader::new("c"))),
        ],
        ExpectedLoadResult::Ok("value1".to_string()),
    )]
    #[case::first_not_found(
        [
            TestDataEntry::new("b", b"value2", "h_b"),
            TestDataEntry::new("c", b"value3", "h_c"),
        ],
        TestLoadInfo::new("a", TestResLoader::new("a")),
        [
            AdapterInfo::OrGetOrLoad(TestLoadInfo::new("b", TestResLoader::new("b"))),
            AdapterInfo::OrGetOrLoad(TestLoadInfo::new("c", TestResLoader::new("c"))),
        ],
        ExpectedLoadResult::Ok("value2".to_string()),
    )]
    #[case::nested_not_found(
        [
            TestDataEntry::new("c", b"value3", "h_c"),
        ],
        TestLoadInfo::new("a", TestResLoader::new("a")),
        [
            AdapterInfo::OrGetOrLoad(TestLoadInfo::new("b", TestResLoader::new("b"))),
            AdapterInfo::OrGetOrLoad(TestLoadInfo::new("c", TestResLoader::new("c"))),
        ],
        ExpectedLoadResult::Ok("value3".to_string()),
    )]
    #[case::none_found(
        [],
        TestLoadInfo::new("a", TestResLoader::new("a")),
        [
            AdapterInfo::OrGetOrLoad(TestLoadInfo::new("b", TestResLoader::new("b"))),
            AdapterInfo::OrGetOrLoad(TestLoadInfo::new("c", TestResLoader::new("c"))),
        ],
        ExpectedLoadResult::NotFound(ResourceId::from("c")),
    )]
    #[case::default(
        [],
        TestLoadInfo::new("a", TestResLoader::new("a")),
        [
            AdapterInfo::OrDefault,
            //AdapterInfo::OrGetOrLoad(TestLoadInfo::new("b", TestResLoader::new("b"))),
        ],
        ExpectedLoadResult::Ok("".to_string()),
    )]
    #[case::loader_default(
        [],
        TestLoadInfo::new("a", TestResLoader::new("a")),
        [
            AdapterInfo::OrLoaderDefault,
            AdapterInfo::OrGetOrLoad(TestLoadInfo::new("b", TestResLoader::new("b"))),
        ],
        ExpectedLoadResult::Ok("".to_string()),
    )]
    #[case::default_with(
        [],
        TestLoadInfo::new("a", TestResLoader::new("a")),
        [
            AdapterInfo::OrDefaultWith(Arc::new(|| async move {
                Ok(Box::new("default".to_string()))
            }.boxed())),
            AdapterInfo::OrGetOrLoad(TestLoadInfo::new("b", TestResLoader::new("b"))),
        ],
        ExpectedLoadResult::Ok("default".to_string()),
    )]
    #[test_attr(test_log(apply(smol_test)))]
    async fn test_future_or_get(
        test_resource_ctx: TestResourceContext<1>,
        #[case] initial_data: impl IntoIterator<Item=TestDataEntry>,
        #[case] load_info: TestLoadInfo<TestResLoader>,
        #[case] adapter_info: impl IntoIterator<Item=AdapterInfo<TestResLoader>>,
        #[case] expected_load_result: ExpectedLoadResult<String>,
    ) {
        {
            let mut lock = test_resource_ctx.data_maps[0].lock();
            for data in initial_data {
                lock.insert(data.id, data.data, data.hash);
            }
        }

        let mut fut = test_resource_ctx.manager
            .get_with_loader(load_info.id, load_info.loader)
            .to_boxed();

        for adapter_info in adapter_info {
            fut = match adapter_info {
                AdapterInfo::OrGetOrLoad(load_info) => {
                    fut.or_get_with_loader(load_info.id, load_info.loader).to_boxed()
                },
                AdapterInfo::OrDefault => {
                    fut.or_default().to_boxed()
                },
                AdapterInfo::OrLoaderDefault => {
                    fut.or_loader_default().to_boxed()
                },
                AdapterInfo::OrDefaultWith(f) => {
                    fut.or_default_with(move |_| {
                        let f = f.clone();
                        async move {
                            f().await
                        }.boxed()
                    }).to_boxed()
                },
            };
        };

        let result = fut.await;
        expected_load_result.assert_matches(result);
    }

    pub mod prelude {
        pub use super::{
            test_resource_ctx,
            ResourceDataMap,
            ResourceDataMapLock,
            TestResourceContext,
        };

        pub(in crate::resource) use super::{
            BulkUpdate,
            ExpectedLoadInfo,
            ExpectedLoadResult,
            ExpectedResourceRef,
            StringLoader,
            TestAllResChainLoader,
            TestDataEntry,
            TestLoadInfo,
            TestResChainLoader,
            TestResLoader,
            TestVirtualLoader,
            Update,
            assert_manager_drops,
            ref_loader,
            setup_dependency_data,
            timeout,
        };
    }
}