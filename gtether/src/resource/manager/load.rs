use ahash::{HashMap, HashSet};
use async_trait::async_trait;
use educe::Educe;
use futures_core::future::BoxFuture;
use futures_util::task::AtomicWaker;
use parking_lot::{Mutex, RwLock, RwLockUpgradableReadGuard, RwLockWriteGuard};
use smol::future;
use smol::prelude::*;
use std::any::{Any, TypeId};
use std::cmp::Ordering;
use std::fmt::{Display, Formatter};
use std::marker::PhantomData;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::task::{Context, Poll, Waker, ready};
use tracing::{Instrument, debug, info_span, trace, warn};

use crate::resource::id::ResourceId;
use crate::resource::manager::dependency::{DependencyCheck, DependencyCheckBuilder, DependencyCheckReceiver, DependencyGraph, DependencyGraphLayer, DependencyType};
use crate::resource::manager::source::Sources;
use crate::resource::manager::task::{ManagerExecutor, TaskPriority};
use crate::resource::manager::update::UpdateLock;
use crate::resource::manager::{GetOrLoad, LoadConfig, LoadConfigOptions, ManagerTask, ResourceFuture};
use crate::resource::source::{ResourceMetadata, ResourceUpdate};
use crate::resource::{BoxedResKey, ResKey, Resource, ResourceDefaultLoader, ResourceDropHandler, ResourceLoadDataSet, ResourceLoadError, ResourceLoadResult, ResourceLoader, ResourceLoaderSourceType, ResourceMut, res_key};
use crate::util::waker::MultiWaker;

/// Priority for resource loading tasks.
///
/// Higher priorities will be chosen first when the internal async executor picks tasks to execute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadPriority {
    /// Load this resource as soon as possible.
    ///
    /// Use the `i64` value for more specific priority ordering. Higher values mean higher priority.
    Immediate(i64),

    /// This resource is not needed immediately, so load it when there is time.
    ///
    /// use the `i64` value for more specific priority ordering. Higher values mean higher priority.
    Delayed(i64),
}

impl LoadPriority {
    /// [Immediate](Self::Immediate) priority with a default sub-priority of `0`.
    #[inline]
    pub fn immediate() -> Self {
        Self::Immediate(0)
    }

    /// [Delayed](Self::Delayed) priority with a default sub-priority of `0`.
    #[inline]
    pub fn delayed() -> Self {
        Self::Delayed(0)
    }
}

impl Default for LoadPriority {
    #[inline]
    fn default() -> Self { LoadPriority::immediate() }
}

impl Display for LoadPriority {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            LoadPriority::Immediate(val) => write!(f, "Immediate({val})"),
            LoadPriority::Delayed(val) => write!(f, "Delayed({val})"),
        }
    }
}

impl PartialOrd for LoadPriority {
    #[inline(always)]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for LoadPriority {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Immediate(a), Self::Immediate(b)) |
            (Self::Delayed(a), Self::Delayed(b)) => {
                a.cmp(b)
            },
            (Self::Immediate(_), Self::Delayed(_)) => Ordering::Greater,
            (Self::Delayed(_), Self::Immediate(_)) => Ordering::Less,
        }
    }
}

impl From<(ResourceLoadOperation, LoadPriority)> for TaskPriority {
    fn from(pair: (ResourceLoadOperation, LoadPriority)) -> Self {
        match (pair.0, pair.1) {
            (ResourceLoadOperation::Load, LoadPriority::Immediate(val)) => Self::Immediate(val),
            (ResourceLoadOperation::Load, LoadPriority::Delayed(val)) => Self::Delayed(val),
            (ResourceLoadOperation::Update, _) => Self::Update,
        }
    }
}

// This exists primarily to keep duplicate loads from expiring during complex
// load dependency trees
pub type ResourceLoadContextCache = HashMap<Box<dyn ResKey>, Arc<dyn Any + Send + Sync + 'static>>;

/// Contextual data for loading [Resources](Resource).
///
/// This is created by the [ResourceManager], and passed to resource
/// [`load()`](ResourceLoader::load) methods. It provides information on the current load process,
/// and allows for loading sub-resources as dependencies.
pub struct ResourceLoadContext {
    cache: Arc<Cache>,
    key: Box<dyn ResKey>,
    config: LoadConfig,
    operation: ResourceLoadOperation,
    dependencies: RwLock<DependencyGraphLayer>,
    resource_cache: Arc<RwLock<ResourceLoadContextCache>>,
}

impl ResourceLoadContext {
    fn new(
        cache: Arc<Cache>,
        key: impl Into<Box<dyn ResKey>>,
        config: LoadConfig,
        operation: ResourceLoadOperation,
        parents: impl IntoIterator<Item=impl Into<Box<dyn ResKey>>>,
        resource_cache: Arc<RwLock<ResourceLoadContextCache>>,
    ) -> Self {
        let key = key.into();
        let dependencies = DependencyGraphLayer::new(key.clone(), parents);
        Self {
            cache,
            key,
            config,
            operation,
            dependencies: RwLock::new(dependencies),
            resource_cache,
        }
    }

    /// The resource [key](ResKey) that is currently being loaded.
    #[inline]
    pub fn key(&self) -> &dyn ResKey {
        &*self.key
    }

    /// The load configuration specified for the currently loading resource.
    pub fn config(&self) -> &LoadConfig {
        &self.config
    }

    /// Mark a [Resource] as a dependency of the currently loading Resource.
    ///
    /// Note that [`get()`](Self::get)/[`get_with_loader()`](Self::get_with_loader) automatically
    /// mark the loaded Resource as a dependency if it succeeds in loading.
    #[inline]
    pub fn add_dependency(&self, key: impl AsRef<dyn ResKey>, dep_type: DependencyType) {
        self.dependencies.write().insert(key.as_ref().to_box(), dep_type);
    }

    #[inline]
    pub(in crate::resource) fn cache_resource<T>(&self, resource: Arc<Resource<T>>)
    where
        T: ?Sized + Send + Sync + 'static,
    {
        self.resource_cache.write().insert(
            resource.key().to_box(),
            resource as Arc<dyn Any + Send + Sync + 'static>,
        );
    }

    /// Spawn a new async task on the ResourceManager's executor.
    ///
    /// The spawned task will use the same priority as the currently loading resource. This method
    /// is intended to allow for resource loading to branch into multiple async tasks for more
    /// efficiency.
    #[inline]
    pub fn spawn<T: Send + 'static>(
        &self,
        future: impl Future<Output = T> + Send + 'static,
    ) -> ManagerTask<T> {
        self.cache.executor.spawn(
            TaskPriority::from((self.operation, self.config.priority)),
            future,
        )
    }

    /// Get/load a [Resource] with a default [ResourceLoader] and [LoadConfig].
    ///
    /// Creates and uses the [ResourceLoader] specified by [ResourceDefaultLoader].
    ///
    /// See also: [ResourceManager#loading]
    #[inline]
    pub fn get<T>(
        &self,
        id: impl Into<ResourceId>,
    ) -> ResourceFuture<'_, GetOrLoad<T::Loader>>
    where
        T: ?Sized + ResourceDefaultLoader,
    {
        self.get_with_config::<T>(id, LoadConfigOptions::default())
    }

    /// Get/load a [Resource] with a default [ResourceLoader].
    ///
    /// Creates and uses the [ResourceLoader] specified by [ResourceDefaultLoader].
    ///
    /// /// See also: [ResourceManager#loading]
    #[inline]
    pub fn get_with_config<T>(
        &self,
        id: impl Into<ResourceId>,
        load_config: LoadConfigOptions,
    ) -> ResourceFuture<'_, GetOrLoad<T::Loader>>
    where
        T: ?Sized + ResourceDefaultLoader,
    {
        self.get_with_loader_config(id, T::default_loader(), load_config)
    }

    /// Get/load a [Resource] with a default [LoadConfig].
    ///
    /// See also: [ResourceManager#loading]
    #[inline]
    pub fn get_with_loader<L>(
        &self,
        id: impl Into<ResourceId>,
        loader: L,
    ) -> ResourceFuture<'_, GetOrLoad<L>>
    where
        L: ResourceLoader,
    {
        self.get_with_loader_config(id, loader, LoadConfigOptions::default())
    }

    /// Get/load a [Resource].
    ///
    /// See also: [ResourceManager#loading]
    pub fn get_with_loader_config<L>(
        &self,
        id: impl Into<ResourceId>,
        loader: L,
        load_config: LoadConfigOptions,
    ) -> ResourceFuture<'_, GetOrLoad<L>>
    where
        L: ResourceLoader,
    {
        let id = id.into();
        let key = res_key(id, &loader);
        let parents: HashSet<_> = {
            let deps = self.dependencies.read();
            deps.parents()
                .cloned()
                .chain([deps.key().to_box()])
                .collect()
        };

        let mut config = self.config.clone();
        if let Some(priority) = load_config.priority {
            if priority < config.priority {
                config.priority = priority;
            }
        }
        if let Some(selection) = load_config.selection {
            config.selection &= selection;
        }

        let dep_type = load_config.dependency_type.unwrap_or_default();

        let load_params = ResourceLoadParams {
            loader: Arc::new(loader),
            config,
            parents: parents.clone(),
            resource_cache: self.resource_cache.clone(),
            operation: ResourceLoadOperation::Load,
        };

        if parents.contains(&key) {
            let result = Err(ResourceLoadError::CyclicLoad {
                parents,
                key,
            });
            ResourceFuture::with_context(
                GetOrLoad::Cached(result),
                id,
                self.cache.clone(),
                load_params,
                dep_type,
                self,
            )
        } else {
            let future = self.cache.get_or_load(
                id,
                load_params.clone(),
            );
            ResourceFuture::with_context(
                future,
                id,
                self.cache.clone(),
                load_params,
                dep_type,
                self,
            )
        }
    }
}

#[derive(Educe)]
#[educe(Clone, Debug)]
pub struct ResourceLoadParams<L: ?Sized> {
    #[educe(Debug(ignore))]
    pub loader: Arc<L>,
    pub config: LoadConfig,
    pub parents: HashSet<Box<dyn ResKey>>,
    #[educe(Debug(ignore))]
    pub resource_cache: Arc<RwLock<ResourceLoadContextCache>>,
    pub operation: ResourceLoadOperation,
}

impl<L: ?Sized> ResourceLoadParams<L> {
    #[inline]
    pub fn with_loader<L2: ?Sized>(
        self,
        loader: Arc<L2>,
    ) -> ResourceLoadParams<L2> {
        ResourceLoadParams {
            loader,
            config: self.config,
            parents: self.parents,
            resource_cache: self.resource_cache,
            operation: self.operation,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceLoadOperation {
    Load,
    Update,
}

pub type ManagerLoadTask<T> = ManagerTask<ResourceTaskResult<T>>;
pub type ManagerUpdateTask = ManagerTask<()>;

pub struct ResourceTaskData<T: ?Sized + Send + Sync + 'static> {
    pub value: Box<T>,
    pub dependencies: DependencyGraphLayer,
}
pub type ResourceTaskResult<T> = Result<ResourceTaskData<T>, ResourceLoadError>;

#[async_trait]
trait LoadFn<T>: Send + Sync + 'static {
    async fn load(&self, ctx: ResourceLoadContext) -> T;
}

struct LoadDefaultFn<L: ?Sized, F> {
    id: ResourceId,
    load_params: ResourceLoadParams<L>,
    sources: Arc<Sources>,
    load_default_fn: F,
}

impl<L: ?Sized, F> LoadDefaultFn<L, F> {
    fn new(
        id: ResourceId,
        load_params: ResourceLoadParams<L>,
        sources: Arc<Sources>,
        load_default_fn: F,
    ) -> Self {
        Self {
            id,
            load_params,
            sources,
            load_default_fn,
        }
    }
}

#[async_trait]
impl<L, F> LoadFn<ResourceTaskResult<L::Output>> for LoadDefaultFn<L, F>
where
    L: ?Sized + ResourceLoader,
    for<'any> F: (Fn(&'any ResourceLoadContext)
        -> BoxFuture<'any, Result<Box<L::Output>, ResourceLoadError>>) + Send + Sync + 'static,
{
    async fn load(&self, ctx: ResourceLoadContext) -> ResourceTaskResult<L::Output> {
        if self.load_params.operation == ResourceLoadOperation::Load {
            // If this is the original load, we need to start watching for updates
            self.sources.watch(self.id).await;
        }

        match (self.load_default_fn)(&ctx).await {
            Ok(value) => {
                let dependencies = ctx.dependencies.into_inner();
                Ok(ResourceTaskData {
                    value,
                    dependencies,
                })
            },
            Err(e) => Err(e),
        }
    }
}

enum ResourceLoadCachedData<L: ?Sized + ResourceLoader> {
    Loaded(ResourceTaskData<L::Output>),
    Cached,
}

#[async_trait]
trait FindAndLoadFnCacheType<L: ?Sized + ResourceLoader>: Send + Sync + 'static {
    type Output;

    async fn check_cache_output(&self, metadata: &ResourceMetadata) -> Option<Self::Output>;

    fn wrap_output(&self, value: Box<L::Output>, dependencies: DependencyGraphLayer) -> Self::Output;
}

#[derive(Educe)]
#[educe(Default)]
struct NoCache<L: ?Sized>(PhantomData<L>);

#[async_trait]
impl<L: ?Sized + ResourceLoader> FindAndLoadFnCacheType<L> for NoCache<L> {
    type Output = ResourceTaskData<L::Output>;

    async fn check_cache_output(&self, _metadata: &ResourceMetadata) -> Option<Self::Output> {
        None
    }

    fn wrap_output(&self, value: Box<L::Output>, dependencies: DependencyGraphLayer) -> Self::Output {
        ResourceTaskData {
            value,
            dependencies,
        }
    }
}

struct CheckCache<L: ?Sized> {
    first_hash: Option<String>,
    dep_check: Mutex<Option<DependencyCheckReceiver>>,
    _phantom: PhantomData<L>,
}

#[async_trait]
impl<L: ?Sized + ResourceLoader> FindAndLoadFnCacheType<L> for CheckCache<L> {
    type Output = ResourceLoadCachedData<L>;

    async fn check_cache_output(&self, metadata: &ResourceMetadata) -> Option<Self::Output> {
        if self.first_hash.as_ref() == Some(&metadata.hash) {
            let dep_check = self.dep_check.lock().take()
                .expect("FindAndLoadFn<L, CheckCache> can only be used once");
            let dep_triggered = dep_check.check().await;
            if !dep_triggered {
                trace!(%dep_triggered, "Yielding cached resource");
                Some(ResourceLoadCachedData::Cached)
            } else {
                trace!(%dep_triggered, "Dependency triggered new resource load");
                None
            }
        } else {
            None
        }
    }

    fn wrap_output(&self, value: Box<L::Output>, dependencies: DependencyGraphLayer) -> Self::Output {
        ResourceLoadCachedData::Loaded(ResourceTaskData {
            value,
            dependencies,
        })
    }
}

struct FindAndLoadFn<L: ?Sized, C> {
    id: ResourceId,
    load_params: ResourceLoadParams<L>,
    sources: Arc<Sources>,
    cache: Weak<Cache>,
    cache_type: C,
}

impl<L: ?Sized> FindAndLoadFn<L, NoCache<L>> {
    fn new(
        id: ResourceId,
        load_params: ResourceLoadParams<L>,
        cache: &Arc<Cache>,
    ) -> Self {
        Self {
            id,
            load_params,
            sources: cache.sources.clone(),
            cache: Arc::downgrade(cache),
            cache_type: NoCache::default(),
        }
    }
}

impl<L: ?Sized> FindAndLoadFn<L, CheckCache<L>> {
    fn new_cached(
        id: ResourceId,
        load_params: ResourceLoadParams<L>,
        first_hash: Option<String>,
        dep_check: DependencyCheckReceiver,
        cache: &Arc<Cache>,
    ) -> Self {
        Self {
            id,
            load_params,
            sources: cache.sources.clone(),
            cache: Arc::downgrade(cache),
            cache_type: CheckCache {
                first_hash,
                dep_check: Mutex::new(Some(dep_check)),
                _phantom: PhantomData,
            }
        }
    }
}

#[async_trait]
impl<L, C> LoadFn<Result<C::Output, ResourceLoadError>> for FindAndLoadFn<L, C>
where
    L: ?Sized + ResourceLoader,
    C: FindAndLoadFnCacheType<L>,
{
    async fn load(&self, ctx: ResourceLoadContext) -> Result<C::Output, ResourceLoadError> {
        let source_type = self.load_params.loader.source_type();
        let data = match source_type {
            ResourceLoaderSourceType::FirstFound | ResourceLoaderSourceType::All => {
                let metadata = self.sources.find_data(
                    self.id,
                    source_type,
                    self.load_params.config.selection.clone(),
                ).await?;
                trace!(?metadata, "Found source data");

                let first_metadata = metadata.first()
                    .ok_or("missing first metadata")?;

                if source_type == ResourceLoaderSourceType::FirstFound {
                    if let Some(cached) = self.cache_type.check_cache_output(first_metadata).await {
                        return Ok(cached)
                    }
                }

                if let Some(cache) = self.cache.upgrade() {
                    let entries = cache.entries_with_group(self.id).await;
                    let group_lock = entries.group(self.id).unwrap();
                    let mut group = group_lock.upgradable_read();
                    if group.first_hash.as_ref() != Some(&first_metadata.hash) {
                        group.with_upgraded(|group| {
                            group.first_hash = Some(first_metadata.hash.clone());
                        });
                    }
                }

                if self.load_params.operation == ResourceLoadOperation::Load {
                    // If this is the original load, we need to start watching for updates
                    self.sources.watch(self.id).await;
                }

                ResourceLoadDataSet::from_iter(metadata)
            },
            ResourceLoaderSourceType::Virtual => {
                ResourceLoadDataSet::default()
            },
        };

        match self.load_params.loader.load(data, &ctx).await {
            Ok(value) => {
                let dependencies = ctx.dependencies.into_inner();
                Ok(self.cache_type.wrap_output(
                    value,
                    dependencies,
                ))
            },
            Err(e) => Err(e),
        }
    }
}

struct UpdateWork<L: ?Sized + ResourceLoader> {
    id: ResourceId,
    load_params: ResourceLoadParams<L>,
    first_hash: Option<String>,
    cache: Weak<Cache>,
    wakers: Arc<MultiWaker>,
    dep_check: DependencyCheck,
    update_lock: Arc<UpdateLock>,
}

impl<L: ?Sized + ResourceLoader> UpdateWork<L> {
    fn new(
        id: ResourceId,
        loader: Arc<L>,
        load_config: LoadConfig,
        first_hash: Option<String>,
        cache: &Arc<Cache>,
        wakers: Arc<MultiWaker>,
        dep_check: DependencyCheck,
        update_lock: Arc<UpdateLock>,
    ) -> Self {
        let load_params = ResourceLoadParams {
            loader: loader.clone(),
            config: load_config,
            parents: HashSet::default(),
            resource_cache: Arc::new(RwLock::new(HashMap::default())),
            operation: ResourceLoadOperation::Update,
        };

        Self {
            id,
            load_params,
            first_hash,
            cache: Arc::downgrade(cache),
            wakers,
            dep_check,
            update_lock,
        }
    }

    fn check_output_requested(
        cache: &Arc<Cache>,
        group: &mut CacheGroup,
        id: ResourceId,
        loader: &Arc<L>,
        load_config: LoadConfig,
        task_data: ResourceTaskData<L::Output>,
        wakers: &Arc<MultiWaker>,
    ) {
        if !wakers.is_empty() {
            // Entry was expired, but there are update futures waiting on it, so re-cache
            let resource = Arc::new(Resource::new(
                (id, &**loader),
                task_data.value,
                CacheResourceDropHandler::from(cache),
            ));
            let entry = CacheEntryTyped::from_parts(
                id,
                loader.clone(),
                load_config,
                CacheEntryTypedInner::Loaded {
                    strong: resource,
                },
            );
            group.insert(entry);
        } else {
            group.remove(loader);
        }
    }

    fn handle_expired(
        cache: &Arc<Cache>,
        group: &mut CacheGroup,
        id: ResourceId,
        loader: &Arc<L>,
        load_config: LoadConfig,
        task_data: ResourceTaskData<L::Output>,
        wakers: &Arc<MultiWaker>,
    ) {
        debug!(%id, "Cache entry expired before resource finished updating");
        Self::check_output_requested(
            cache,
            group,
            id,
            loader,
            load_config,
            task_data,
            wakers,
        );
    }

    async fn reset_inner_state(
        cache: &Arc<Cache>,
        id: ResourceId,
        loader: &Arc<L>,
    ) {
        let entries = cache.entries.read().await;
        if let Some(group) = entries.group(id) {
            // check for cancellation before making a mutating change
            future::yield_now().await;
            let mut group = group.write();
            if let Some(entry) = group.get_mut(loader) {
                if let CacheEntryTypedInner::Updating { weak, .. } = &entry.inner {
                    entry.inner = CacheEntryTypedInner::Value { weak: weak.clone() };
                }
            }
        }
    }

    async fn execute(self) {
        let cache = match self.cache.upgrade() {
            Some(cache) => cache,
            None => {
                // no cache left; nothing to update
                return
            },
        };

        let key = res_key(self.id, &*self.load_params.loader);

        let _start_load_lock = self.update_lock.start_load().await;
        let (dep_trigger, dep_check) = self.dep_check.resolve().await;

        let result = {
            let load_fn = FindAndLoadFn::new_cached(
                self.id,
                self.load_params.clone(),
                self.first_hash,
                dep_check,
                &cache,
            );

            #[cfg(test)]
            let _load_lock = self.update_lock.sync.load.run(key.clone()).await;
            let ctx = ResourceLoadContext::new(
                cache.clone(),
                key.clone(),
                self.load_params.config.clone(),
                self.load_params.operation,
                self.load_params.parents,
                self.load_params.resource_cache,
            );
            load_fn.load(ctx).await
        };

        #[cfg(test)]
        let _update_lock = self.update_lock.sync.update.run(key).await;

        let task_data = match result {
            Ok(ResourceLoadCachedData::Loaded(task_data)) => task_data,
            Ok(ResourceLoadCachedData::Cached) => {
                trace!(id = %self.id, "Skipping update for cached data");
                // the found data matches what is cached, so no need to continue with the update
                Self::reset_inner_state(&cache, self.id, &self.load_params.loader).await;
                return
            },
            Err(error) => {
                warn!(
                    id = %self.id,
                    ?error,
                    "Resource failed to load while updating; will be left unchanged",
                );
                Self::reset_inner_state(&cache, self.id, &self.load_params.loader).await;
                return
            }
        };

        // At this point, we know the source data has changed, so regardless of what else happens,
        // notify dependencies
        dep_trigger.trigger();

        let resource = {
            let entries = cache.entries_with_group(self.id).await;
            let group_lock = entries.group(self.id).unwrap();
            // check for cancellation before making any mutating changes
            future::yield_now().await;
            let mut group = group_lock.write();
            let entry = match group.get_mut(&self.load_params.loader) {
                Some(entry) => entry,
                None => {
                    Self::handle_expired(
                        &cache,
                        &mut group,
                        self.id,
                        &self.load_params.loader,
                        self.load_params.config,
                        task_data,
                        &self.wakers,
                    );
                    return
                }
            };

            match &mut entry.inner {
                CacheEntryTypedInner::Loading { wakers, .. } => {
                    self.wakers.extend(wakers);
                    let resource = Arc::new(Resource::new(
                        (self.id, &*self.load_params.loader),
                        task_data.value,
                        CacheResourceDropHandler::from(&cache),
                    ));
                    entry.inner = CacheEntryTypedInner::Loaded {
                        strong: resource.clone(),
                    };
                    task_data.dependencies.apply(&mut cache.dependencies.write());

                    trace!(id = %self.id, "Replacing loading resource with loaded update");
                    entry.inner = if !self.wakers.is_empty() {
                        // at least one future is waiting on this, so we can set a strong reference
                        CacheEntryTypedInner::Loaded {
                            strong: resource,
                        }
                    } else {
                        CacheEntryTypedInner::Value {
                            weak: Arc::downgrade(&resource),
                        }
                    };

                    return
                },
                CacheEntryTypedInner::Loaded { strong } => {
                    strong.clone()
                },
                CacheEntryTypedInner::Value { weak } |
                CacheEntryTypedInner::Updating { weak, .. }=> {
                    if let Some(strong) = weak.upgrade() {
                        strong
                    } else {
                        Self::handle_expired(
                            &cache,
                            &mut group,
                            self.id,
                            &self.load_params.loader,
                            self.load_params.config,
                            task_data,
                            &self.wakers,
                        );
                        return
                    }
                },
                CacheEntryTypedInner::Error(_) => {
                    debug!(
                        id = %self.id,
                        "Tried to update errored Resource, ignoring",
                    );
                    Self::check_output_requested(
                        &cache,
                        &mut group,
                        self.id,
                        &self.load_params.loader,
                        self.load_params.config,
                        task_data,
                        &self.wakers,
                    );
                    return
                },
            }
        };

        task_data.dependencies.apply(&mut cache.dependencies.write());

        // TODO: technically, multiple updates could attempt to mutate the resource at the same time;
        //  need better locking here
        let (resource_mut, drop_checker) = ResourceMut::from_resource(resource.clone());
        self.load_params.loader.update(resource_mut, task_data.value).await;

        // Drop checker is used to wait until ResourceMut is no longer used, in case the update
        // needed to be delayed beyond the resolution of loader.update()
        match drop_checker.recv().await {
            Ok(_) => { debug!("Drop-checker received an unexpected message"); },
            Err(_) => { /* sender was dropped, this is expected */ },
        }

        resource.execute_update_callbacks().await;

        let entries = cache.entries_with_group(self.id).await;
        let group_lock = entries.group(self.id).unwrap();
        // check for cancellation before making a mutating change
        future::yield_now().await;
        let mut group = group_lock.write();

        let mut entry_inner = if !self.wakers.is_empty() {
            // at least one future is waiting on this, so we can insert a strong reference
            CacheEntryTypedInner::Loaded {
                strong: resource,
            }
        } else {
            CacheEntryTypedInner::Value {
                weak: Arc::downgrade(&resource),
            }
        };
        if let Some(entry) = group.get_mut(&self.load_params.loader) {
            std::mem::swap(&mut entry.inner, &mut entry_inner);
            if let CacheEntryTypedInner::Updating { task, .. } = entry_inner {
                // Let this task cleanly complete without being canceled.
                task.detach();
            }
        } else {
            group.insert(CacheEntryTyped::from_parts(
                self.id,
                self.load_params.loader,
                self.load_params.config,
                entry_inner,
            ));
        }
    }
}

enum EntryGetResult<T: ?Sized + Send + Sync + 'static> {
    Ok(Arc<Resource<T>>),
    Err(ResourceLoadError),
    Expired,
}

impl<T: ?Sized + Send + Sync + 'static> EntryGetResult<T> {
    #[inline]
    fn from_weak(weak: &Weak<Resource<T>>) -> Self {
        match weak.upgrade() {
            Some(strong) => Self::Ok(strong),
            None => Self::Expired,
        }
    }

    fn try_result(self, force_retry: bool) -> Option<ResourceLoadResult<T>> {
        match (self, force_retry) {
            (Self::Ok(resource), _) => Some(Ok(resource)),
            (Self::Err(error), false) => Some(Err(error)),
            (Self::Err(_), true) => None,
            (Self::Expired, _) => None,
        }
    }
}

impl<T: ?Sized + Send + Sync + 'static> From<ResourceLoadResult<T>> for EntryGetResult<T> {
    fn from(result: ResourceLoadResult<T>) -> Self {
        match result {
            Ok(resource) => Self::Ok(resource),
            Err(error) => Self::Err(error),
        }
    }
}

pub enum UpdateResult<T> {
    Started(T),
    Skipped,
    Cleanup,
}

enum CacheEntryTypedInner<L: ?Sized + ResourceLoader> {
    Loading {
        task: ManagerLoadTask<L::Output>, // Box<ManagerLoadTask<T>>
        wakers: Arc<MultiWaker>,
        dependencies: Arc<RwLock<DependencyGraph>>,
    },
    // This is a special edge-case state where loading has been completed, but a strong reference
    // has not yet been retrieved, so we need to keep one to keep it from being dropped. This mostly
    // only occurs during certain race conditions when updating an actively loading resource.
    Loaded {
        strong: Arc<Resource<L::Output>>, // Arc<Resource<T>>,
    },
    Value {
        weak: Weak<Resource<L::Output>>, // Weak<Resource<T>>,
    },
    Error(ResourceLoadError),
    Updating {
        weak: Weak<Resource<L::Output>>,
        task: ManagerUpdateTask,
        dep_type: Option<DependencyType>,
        wakers: Arc<MultiWaker>,
    }
}

pub struct CacheEntryTyped<L: ?Sized + ResourceLoader> {
    id: ResourceId,
    loader: Arc<L>,
    load_config: LoadConfig,
    inner: CacheEntryTypedInner<L>,
}

impl<L: ?Sized + ResourceLoader> CacheEntryTyped<L> {
    fn from_load_task(
        task: ManagerLoadTask<L::Output>,
        id: ResourceId,
        loader: Arc<L>,
        load_config: LoadConfig,
        dependencies: Arc<RwLock<DependencyGraph>>,
    ) -> Self {
        Self {
            id,
            loader,
            load_config,
            inner: CacheEntryTypedInner::Loading {
                task,
                wakers: Arc::new(MultiWaker::default()),
                dependencies,
            },
        }
    }

    fn from_parts(
        id: ResourceId,
        loader: Arc<L>,
        load_config: LoadConfig,
        inner: CacheEntryTypedInner<L>,
    ) -> Self {
        Self {
            id,
            loader,
            load_config,
            inner,
        }
    }

    fn try_get(&self) -> Option<EntryGetResult<L::Output>> {
        match &self.inner {
            CacheEntryTypedInner::Loading { .. } => None,
            CacheEntryTypedInner::Value{ weak, .. } =>
                Some(EntryGetResult::from_weak(weak)),
            CacheEntryTypedInner::Error(error) =>
                Some(EntryGetResult::Err(error.clone())),
            // Technically these can be polled, but we need them to be mutated to transform into ::Value
            CacheEntryTypedInner::Loaded { .. } | CacheEntryTypedInner::Updating { .. } => None,
        }
    }

    fn poll(
        &mut self,
        cache: &Arc<Cache>,
        new_waker: Option<&Arc<AtomicWaker>>,
    ) -> Poll<EntryGetResult<L::Output>> {
        match &mut self.inner {
            CacheEntryTypedInner::Loading {
                task,
                wakers,
                dependencies,
                ..
            } => {
                if let Some(new_waker) = new_waker {
                    wakers.push(new_waker);
                }
                let waker = wakers.clone().into();
                let mut cx = Context::from_waker(&waker);
                match task.poll(&mut cx) {
                    Poll::Ready(result) => {
                        match result {
                            Ok(data) => {
                                let resource = Arc::new(Resource::new(
                                    (self.id, &*self.loader),
                                    data.value,
                                    CacheResourceDropHandler::from(cache),
                                ));
                                data.dependencies.apply(&mut dependencies.write());
                                self.inner = CacheEntryTypedInner::Value {
                                    weak: Arc::downgrade(&resource),
                                };
                                Poll::Ready(EntryGetResult::Ok(resource))
                            },
                            Err(error) => {
                                self.inner = CacheEntryTypedInner::Error(error.clone());
                                Poll::Ready(EntryGetResult::Err(error))
                            },
                        }
                    },
                    Poll::Pending => Poll::Pending,
                }
            },
            CacheEntryTypedInner::Loaded {
                strong,
            } => {
                let strong = strong.clone();
                self.inner = CacheEntryTypedInner::Value {
                    weak: Arc::downgrade(&strong),
                };
                Poll::Ready(EntryGetResult::Ok(strong))
            },
            CacheEntryTypedInner::Value{ weak, .. } =>
                Poll::Ready(EntryGetResult::from_weak(weak)),
            CacheEntryTypedInner::Error(error) =>
                Poll::Ready(EntryGetResult::Err(error.clone())),
            CacheEntryTypedInner::Updating {
                weak,
                task,
                dep_type,
                wakers,
            } => {
                if let Some(new_waker) = new_waker {
                    wakers.push(new_waker);
                }
                let waker = wakers.clone().into();
                let mut cx = Context::from_waker(&waker);
                match task.poll(&mut cx) {
                    Poll::Ready(()) => {
                        // The task itself should replace the inner type with a different one, so
                        // this should never be reachable
                        unreachable!("update task should be replaced before completing")
                    },
                    Poll::Pending => {
                        match dep_type {
                            None | Some(DependencyType::Strict) => Poll::Pending,
                            Some(DependencyType::Relaxed | DependencyType::RelaxedTrigger) => {
                                match weak.upgrade() {
                                    Some(resource)
                                        => Poll::Ready(EntryGetResult::Ok(resource)),
                                    None => Poll::Pending,
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    fn should_drop(&self) -> bool {
        match &self.inner {
            CacheEntryTypedInner::Loading { .. } |
            CacheEntryTypedInner::Loaded { .. } => false,
            CacheEntryTypedInner::Value { weak } |
            CacheEntryTypedInner::Updating { weak, .. }=> {
                match weak.upgrade() {
                    Some(_) => false,
                    None => true,
                }
            },
            CacheEntryTypedInner::Error(_) => true,
        }
    }
}

pub trait CacheEntry: Send + Sync + 'static {
    fn start_update(
        &mut self,
        first_hash: Option<String>,
        cache: &Arc<Cache>,
        update_lock: Arc<UpdateLock>,
        dep_check: DependencyCheck,
        dep_type: Option<DependencyType>,
    ) -> UpdateResult<()>;
}

impl<L: ?Sized + ResourceLoader> CacheEntry for CacheEntryTyped<L> {
    fn start_update(
        &mut self,
        first_hash: Option<String>,
        cache: &Arc<Cache>,
        update_lock: Arc<UpdateLock>,
        dep_check: DependencyCheck,
        dep_type: Option<DependencyType>,
    ) -> UpdateResult<()> {
        // Use an empty "Value" as a placeholder
        let mut inner = CacheEntryTypedInner::Value { weak: Weak::default() };
        std::mem::swap(&mut inner, &mut self.inner);

        let (weak, prev_task, wakers) = match inner {
            CacheEntryTypedInner::Loading { wakers, .. } =>
                (Weak::default(), None, wakers),
            CacheEntryTypedInner::Loaded { strong } =>
                (Arc::downgrade(&strong), None, Arc::new(MultiWaker::default())),
            CacheEntryTypedInner::Value { weak } => {
                if let Some(_) = weak.upgrade() {
                    (weak, None, Arc::new(MultiWaker::default()))
                } else {
                    // Nothing to update, but entry will be cleared
                    self.inner = CacheEntryTypedInner::Value { weak };
                    #[cfg(test)]
                    update_lock.sync.update.mark_attempt(res_key(self.id, &*self.loader));
                    return UpdateResult::Cleanup
                }
            },
            CacheEntryTypedInner::Error(error) => {
                // Nothing to update, but entry will be cleared
                self.inner = CacheEntryTypedInner::Error(error);
                #[cfg(test)]
                update_lock.sync.update.mark_attempt(res_key(self.id, &*self.loader));
                return UpdateResult::Cleanup
            },
            CacheEntryTypedInner::Updating { weak, task, wakers, .. }
                => (weak, Some(task), wakers),
        };

        let cancel_fut = match prev_task {
            Some(prev_task) => {
                let mut fut = Box::pin(prev_task.cancel());
                let mut cx = Context::from_waker(Waker::noop());
                // Poll once to ensure that the cancellation has been triggered while there is still
                // a mutable lock on the entry (implied by this method taking `&mut self`)
                match fut.poll(&mut cx) {
                    Poll::Ready(_) => None,
                    Poll::Pending => Some(fut),
                }
            },
            None => None,
        };

        let work = UpdateWork::new(
            self.id,
            self.loader.clone(),
            self.load_config.clone(),
            first_hash,
            cache,
            wakers.clone(),
            dep_check,
            update_lock,
        );

        let task = cache.executor.spawn(
            TaskPriority::Update,
            async move {
                if let Some(cancel_fut) = cancel_fut {
                    cancel_fut.await;
                }
                work.execute().await;
            }.instrument(info_span!("resource_update", id = %self.id))
        );

        self.inner = CacheEntryTypedInner::Updating {
            weak,
            task,
            dep_type,
            wakers
        };

        UpdateResult::Started(())
    }
}

#[derive(Educe)]
#[educe(Default)]
pub struct CacheSubGroupTyped<L: ?Sized + ResourceLoader> {
    entries: HashMap<L::Key, CacheEntryTyped<L>>,
}

impl<L: ?Sized + ResourceLoader> CacheSubGroupTyped<L> {
    #[inline]
    pub fn get(&self, loader: &Arc<L>) -> Option<&CacheEntryTyped<L>> {
        let key = loader.key();
        self.entries.get(&key)
    }

    #[inline]
    pub fn get_mut(&mut self, loader: &Arc<L>) -> Option<&mut CacheEntryTyped<L>> {
        let key = loader.key();
        self.entries.get_mut(&key)
    }

    #[inline]
    pub fn insert(&mut self, new_entry: CacheEntryTyped<L>) -> Option<CacheEntryTyped<L>> {
        let key = new_entry.loader.key();
        self.entries.insert(key, new_entry)
    }

    #[inline]
    pub fn remove(&mut self, loader: &Arc<L>) -> Option<CacheEntryTyped<L>> {
        let key = loader.key();
        self.entries.remove(&key)
    }
}

pub trait CacheSubGroup: Any + Send + Sync + 'static {
    fn start_update(
        &mut self,
        first_hash: Option<&String>,
        cache: &Arc<Cache>,
        update_lock: &Arc<UpdateLock>,
        update_type: CacheGroupUpdateType,
        dep_map: &mut HashMap<BoxedResKey, DependencyCheckBuilder>,
        stale_keys: &mut HashSet<BoxedResKey>,
    ) -> UpdateResult<NonZeroUsize>;

    fn start_dependent_update(
        &mut self,
        key: &dyn ResKey,
        cache: &Arc<Cache>,
        update_lock: &Arc<UpdateLock>,
        dep_type: DependencyType,
    ) -> UpdateResult<DependencyCheckBuilder>;

    fn try_drop_entry(
        &mut self,
        key: BoxedResKey,
    ) -> bool;

    fn contains(
        &self,
        key: &dyn ResKey,
    ) -> bool;
}

impl<L: ?Sized + ResourceLoader> CacheSubGroup for CacheSubGroupTyped<L> {
    fn start_update(
        &mut self,
        first_hash: Option<&String>,
        cache: &Arc<Cache>,
        update_lock: &Arc<UpdateLock>,
        update_type: CacheGroupUpdateType,
        dep_map: &mut HashMap<BoxedResKey, DependencyCheckBuilder>,
        stale_keys: &mut HashSet<BoxedResKey>,
    ) -> UpdateResult<NonZeroUsize> {
        let mut count = 0;
        let mut remove = HashSet::default();
        for (k, entry) in self.entries.iter_mut() {
            match (update_type, entry.loader.source_type()) {
                (CacheGroupUpdateType::SkipFirstFound, ResourceLoaderSourceType::FirstFound) |
                (_, ResourceLoaderSourceType::Virtual) => {
                    #[cfg(test)]
                    update_lock.sync.update.mark_attempt(res_key(entry.id, &*entry.loader));
                    continue
                },
                (CacheGroupUpdateType::All, ResourceLoaderSourceType::FirstFound) |
                (_, ResourceLoaderSourceType::All) => {
                    let (dep_check_builder, dep_check) = DependencyCheck::new();
                    let result = entry.start_update(
                        first_hash.cloned(),
                        cache,
                        update_lock.clone(),
                        dep_check,
                        None,
                    );
                    match result {
                        UpdateResult::Started(()) => {
                            let key = res_key(entry.id, &*entry.loader);
                            trace!(?key, "Starting resource update");
                            count += 1;
                            dep_map.insert(key, dep_check_builder);
                        },
                        UpdateResult::Skipped => {},
                        UpdateResult::Cleanup => {
                            stale_keys.insert(res_key(entry.id, &*entry.loader));
                            remove.insert(k.clone());
                        },
                    }
                }
            }
        }

        for k in remove {
            self.entries.remove(&k);
        }

        if self.entries.is_empty() {
            // This sub-group now needs to be cleaned up
            UpdateResult::Cleanup
        } else if count == 0 {
            UpdateResult::Skipped
        } else {
            // SAFETY: we just checked for '0' in the other branch
            UpdateResult::Started(unsafe { NonZeroUsize::new_unchecked(count) })
        }
    }

    fn start_dependent_update(
        &mut self,
        key: &dyn ResKey,
        cache: &Arc<Cache>,
        update_lock: &Arc<UpdateLock>,
        dep_type: DependencyType,
    ) -> UpdateResult<DependencyCheckBuilder> {
        let t_key = match key.try_key::<L>() {
            Some(k) => k,
            None => return UpdateResult::Skipped,
        };
        let entry = match self.entries.get_mut(t_key) {
            Some(e) => e,
            None => return UpdateResult::Skipped,
        };

        let (dep_check_builder, dep_check) = DependencyCheck::new();
        let result = entry.start_update(
            None,
            cache,
            update_lock.clone(),
            dep_check,
            Some(dep_type),
        );
        match result {
            UpdateResult::Started(()) => {
                trace!(?key, "Starting dependent resource update");
                UpdateResult::Started(dep_check_builder)
            },
            UpdateResult::Cleanup => {
                self.entries.remove(t_key);
                if self.entries.is_empty() {
                    UpdateResult::Cleanup
                } else {
                    UpdateResult::Skipped
                }
            },
            UpdateResult::Skipped => UpdateResult::Skipped,
        }
    }

    fn try_drop_entry(&mut self, key: BoxedResKey) -> bool {
        if let Some(key) = key.try_key::<L>() {
            if let Some(entry) = self.entries.get(key) && entry.should_drop() {
                self.entries.remove(key);
            }
        }
        self.entries.is_empty()
    }

    #[inline]
    fn contains(&self, key: &dyn ResKey) -> bool {
        if let Some(key) = key.try_key::<L>() {
            self.entries.contains_key(key)
        } else {
            false
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheGroupUpdateType {
    SkipFirstFound,
    All,
}

#[derive(Default)]
pub struct CacheGroup {
    first_hash: Option<String>,
    sub_groups: HashMap<TypeId, Box<dyn CacheSubGroup>>,
}

impl CacheGroup {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.sub_groups.is_empty()
    }

    pub fn sub_group<L>(&self) -> Option<&CacheSubGroupTyped<L>>
    where
        L: ?Sized + ResourceLoader,
    {
        if let Some(sub_group) = self.sub_groups.get(&TypeId::of::<L>()) {
            let sub_group = (&**sub_group as &dyn Any)
                .downcast_ref::<CacheSubGroupTyped<L>>()
                .expect("Cache entry type should match key type");
            Some(sub_group)
        } else {
            None
        }
    }

    pub fn sub_group_mut<L>(&mut self) -> Option<&mut CacheSubGroupTyped<L>>
    where
        L: ?Sized + ResourceLoader,
    {
        if let Some(sub_group) = self.sub_groups.get_mut(&TypeId::of::<L>()) {
            let sub_group = (&mut **sub_group as &mut dyn Any)
                .downcast_mut::<CacheSubGroupTyped<L>>()
                .expect("Cache entry type should match key type");
            Some(sub_group)
        } else {
            None
        }
    }

    #[inline]
    pub fn get<L>(&self, loader: &Arc<L>) -> Option<&CacheEntryTyped<L>>
    where
        L: ?Sized + ResourceLoader,
    {
        self.sub_group::<L>()
            .and_then(|sub_group| sub_group.get(loader))
    }

    #[inline]
    pub fn get_mut<L>(&mut self, loader: &Arc<L>) -> Option<&mut CacheEntryTyped<L>>
    where
        L: ?Sized + ResourceLoader,
    {
        self.sub_group_mut::<L>()
            .and_then(|sub_group| sub_group.get_mut(loader))
    }

    pub fn insert<L: ?Sized + ResourceLoader>(
        &mut self,
        new_entry: CacheEntryTyped<L>,
    ) -> Option<CacheEntryTyped<L>> {
        let sub_group = self.sub_groups.entry(TypeId::of::<L>())
            .or_insert_with(|| Box::new(CacheSubGroupTyped::<L>::default()));
        let sub_group = (&mut **sub_group as &mut dyn Any)
            .downcast_mut::<CacheSubGroupTyped<L>>()
            .expect("Cache entry type should match key type");
        sub_group.insert(new_entry)
    }

    pub fn remove<L>(&mut self, loader: &Arc<L>) -> Option<CacheEntryTyped<L>>
    where
        L: ?Sized + ResourceLoader
    {
        if let Some(sub_group) = self.sub_group_mut::<L>() {
            sub_group.remove(loader)
        } else {
            None
        }
    }

    #[inline]
    fn contains(&self, key: &dyn ResKey) -> bool {
        if let Some(sub_group) = self.sub_groups.get(&key.loader_type()) {
            sub_group.contains(key)
        } else {
            false
        }
    }

    pub fn start_update(
        &mut self,
        update: ResourceUpdate,
        update_lock: &Arc<UpdateLock>,
        dep_map: &mut HashMap<BoxedResKey, DependencyCheckBuilder>,
        stale_keys: &mut HashSet<BoxedResKey>,
        cache: &Arc<Cache>,
    ) -> UpdateResult<NonZeroUsize> {
        let update_type = match update {
            ResourceUpdate::Removed(hash) => {
                if let Some(first_hash) = &self.first_hash && first_hash != &hash {
                    CacheGroupUpdateType::SkipFirstFound
                } else {
                    CacheGroupUpdateType::All
                }
            },
            ResourceUpdate::MultiRemoved => CacheGroupUpdateType::All,
            ResourceUpdate::Added(hash) => {
                if let Some(first_hash) = &self.first_hash && first_hash == &hash {
                    CacheGroupUpdateType::SkipFirstFound
                } else {
                    CacheGroupUpdateType::All
                }
            },
            ResourceUpdate::MultiAdded => CacheGroupUpdateType::All,
        };

        let mut count = 0;
        let mut remove = HashSet::default();
        for (k, sub_group) in self.sub_groups.iter_mut() {
            let result = sub_group.start_update(
                self.first_hash.as_ref(),
                cache,
                update_lock,
                update_type,
                dep_map,
                stale_keys,
            );
            match result {
                UpdateResult::Started(c) => {
                    count += c.get()
                },
                UpdateResult::Skipped => {},
                UpdateResult::Cleanup => {
                    remove.insert(*k);
                }
            }
        }

        for k in remove {
            self.sub_groups.remove(&k);
        }

        if self.sub_groups.is_empty() {
            self.first_hash = None;
            UpdateResult::Cleanup
        } else if count == 0 {
            UpdateResult::Skipped
        } else {
            // SAFETY: we just checked for '0' in the other branch
            UpdateResult::Started(unsafe { NonZeroUsize::new_unchecked(count) })
        }
    }

    pub fn start_dependent_update(
        &mut self,
        key: &dyn ResKey,
        update_lock: &Arc<UpdateLock>,
        dep_type: DependencyType,
        cache: &Arc<Cache>,
    ) -> UpdateResult<DependencyCheckBuilder> {
        let loader_type = key.loader_type();
        if let Some(sub_group) = self.sub_groups.get_mut(&loader_type) {
            match sub_group.start_dependent_update(key, cache, update_lock, dep_type) {
                UpdateResult::Cleanup => {
                    self.sub_groups.remove(&loader_type);
                    if self.sub_groups.is_empty() {
                        self.first_hash = None;
                        UpdateResult::Cleanup
                    } else {
                        UpdateResult::Skipped
                    }
                },
                result => result,
            }
        } else {
            UpdateResult::Skipped
        }
    }
}

#[derive(Default)]
pub struct CacheEntries(HashMap<ResourceId, RwLock<CacheGroup>>);

impl CacheEntries {
    #[inline]
    pub fn group(&self, id: ResourceId) -> Option<&RwLock<CacheGroup>> {
        self.0.get(&id)
    }

    #[inline]
    pub fn init_group(&mut self, id: ResourceId) {
        self.0.entry(id).or_default();
    }

    #[inline]
    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn contains(&self, key: impl AsRef<dyn ResKey>) -> bool {
        let key = key.as_ref();
        if let Some(group) = self.0.get(&key.id()) {
            group.read().contains(key)
        } else {
            false
        }
    }

    #[inline]
    pub fn remove_group(&mut self, id: ResourceId) -> bool {
        self.0.remove(&id).is_some()
    }
}

pub(in crate::resource) struct Cache {
    entries: smol::lock::RwLock<CacheEntries>,
    executor: Arc<ManagerExecutor>,
    sources: Arc<Sources>,
    dependencies: Arc<RwLock<DependencyGraph>>,
    #[cfg(test)]
    sync_load: Arc<super::tests::SyncContext<BoxedResKey>>,
    #[cfg(test)]
    sync_drop: Arc<super::tests::SyncContext<BoxedResKey>>,
}

impl Cache {
    #[inline]
    pub fn new(
        executor: Arc<ManagerExecutor>,
        sources: Arc<Sources>,
        dependencies: Arc<RwLock<DependencyGraph>>,
        #[cfg(test)]
        sync_load: Arc<super::tests::SyncContext<BoxedResKey>>,
        #[cfg(test)]
        sync_drop: Arc<super::tests::SyncContext<BoxedResKey>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            entries: smol::lock::RwLock::new(CacheEntries::default()),
            executor,
            sources,
            dependencies,
            #[cfg(test)]
            sync_load,
            #[cfg(test)]
            sync_drop,
        })
    }

    #[inline(always)]
    pub fn sources(&self) -> &Arc<Sources> {
        &self.sources
    }

    #[inline]
    pub fn entries(&self) -> &smol::lock::RwLock<CacheEntries> {
        &self.entries
    }

    pub async fn entries_with_group(
        &self,
        id: ResourceId,
    ) -> smol::lock::RwLockReadGuard<'_, CacheEntries> {
        let entries = self.entries.upgradable_read().await;
        match entries.group(id) {
            Some(_) => smol::lock::RwLockUpgradableReadGuard::downgrade(entries),
            None => {
                let mut entries = smol::lock::RwLockUpgradableReadGuard::upgrade(entries).await;
                entries.init_group(id);
                smol::lock::RwLockWriteGuard::downgrade(entries)
            }
        }
    }

    pub fn entries_with_group_blocking(
        &self,
        id: ResourceId,
    ) -> smol::lock::RwLockReadGuard<'_, CacheEntries> {
        let entries = self.entries.upgradable_read_blocking();
        match entries.group(id) {
            Some(_) => smol::lock::RwLockUpgradableReadGuard::downgrade(entries),
            None => {
                let mut entries = smol::lock::RwLockUpgradableReadGuard::upgrade_blocking(entries);
                entries.init_group(id);
                smol::lock::RwLockWriteGuard::downgrade(entries)
            }
        }
    }

    fn get<'lock, L>(
        self: &Arc<Self>,
        id: ResourceId,
        load_fn: &Arc<impl LoadFn<ResourceTaskResult<L::Output>>>,
        load_params: &ResourceLoadParams<L>,
        force_retry: bool,
        group: RwLockUpgradableReadGuard<'lock, CacheGroup>,
    ) -> Result<GetOrLoad<L>, RwLockWriteGuard<'lock, CacheGroup>>
    where
        L: ?Sized + ResourceLoader,
    {
        if let Some(entry) = group.get(&load_params.loader) {
            if let Some(get_result) = entry.try_get() {
                if let Some(result) = get_result.try_result(force_retry) {
                    return Ok(GetOrLoad::Cached(result))
                } // else expired, start a new load task
            } else {
                // Entry exists, but needs to be mutated or is still loading
                let waker = Arc::new(AtomicWaker::new());
                let mut group = RwLockUpgradableReadGuard::upgrade(group);
                let entry = group.get_mut(&load_params.loader).unwrap();
                match entry.poll(self, Some(&waker)) {
                    Poll::Ready(get_result) => {
                        if let Some(result) = get_result.try_result(force_retry) {
                            return Ok(GetOrLoad::Cached(result))
                        } // else expired, start a new load task
                    },
                    Poll::Pending => {
                        // Yield future for existing load task
                        return Ok(GetOrLoad::Loading(ResourceLoadFuture {
                            cache: self.clone(),
                            id,
                            load_fn: load_fn.clone(),
                            load_params: load_params.clone(),
                            waker,
                        }))
                    },
                }
                return Err(group)
            }
        }

        Err(RwLockUpgradableReadGuard::upgrade(group))
    }

    pub fn get_or_load<L>(
        self: &Arc<Self>,
        id: ResourceId,
        load_params: ResourceLoadParams<L>,
    ) -> GetOrLoad<L>
    where
        L: ?Sized + ResourceLoader,
    {
        let load_fn = FindAndLoadFn::new(
            id,
            load_params.clone(),
            self,
        );
        self.get_or_load_impl(id, load_params, load_fn, false)
    }

    pub fn load_default<L, DefaultFn>(
        self: &Arc<Self>,
        id: ResourceId,
        load_params: ResourceLoadParams<L>,
        default_fn: DefaultFn,
    ) -> GetOrLoad<L>
    where
        L: ?Sized + ResourceLoader,
        for<'any> DefaultFn: (Fn(&'any ResourceLoadContext)
            -> BoxFuture<'any, Result<Box<L::Output>, ResourceLoadError>>) + Send + Sync + 'static,
    {
        let load_fn = LoadDefaultFn::new(
            id,
            load_params.clone(),
            self.sources.clone(),
            default_fn,
        );
        self.get_or_load_impl(id, load_params, load_fn, true)
    }

    fn get_or_load_impl<L>(
        self: &Arc<Self>,
        id: ResourceId,
        load_params: ResourceLoadParams<L>,
        load_fn: impl LoadFn<ResourceTaskResult<L::Output>>,
        force_retry: bool,
    ) -> GetOrLoad<L>
    where
        L: ?Sized + ResourceLoader,
    {
        let entries = self.entries_with_group_blocking(id);

        let load_fn = Arc::new(load_fn);

        let group = entries.group(id).unwrap();
        let mut group_lock = match self.get(
            id,
            &load_fn,
            &load_params,
            force_retry,
            group.upgradable_read(),
        ) {
            Ok(future) => return future,
            Err(group) => group,
        };

        // Expired or otherwise doesn't exist, start a new load task
        let waker = Arc::new(AtomicWaker::new());
        let poll = self.start_load_task(
            id,
            load_params.clone(),
            load_fn.clone(),
            &waker,
            &mut group_lock,
        );

        match poll {
            Poll::Ready(result) => GetOrLoad::Cached(result),
            Poll::Pending => GetOrLoad::Loading(ResourceLoadFuture {
                cache: self.clone(),
                id,
                load_fn: load_fn.clone(),
                load_params,
                waker,
            })
        }
    }

    fn create_load_task<L>(
        self: &Arc<Self>,
        id: ResourceId,
        load_params: ResourceLoadParams<L>,
        load_fn: Arc<impl LoadFn<ResourceTaskResult<L::Output>> + ?Sized>,
    ) -> ManagerLoadTask<L::Output>
    where
        L: ?Sized + ResourceLoader,
    {
        trace!(%id, "Creating load task");

        let cache = self.clone();
        #[cfg(test)]
        let sync_load = self.sync_load.clone();

        let task_priority = TaskPriority::from((load_params.operation, load_params.config.priority));

        let span = if load_params.parents.is_empty() {
            info_span!("resource_load", id = %id, priority = %task_priority)
        } else {
            info_span!("sub_load", id = %id)
        };

        self.executor.spawn(task_priority, async move {
            let key = res_key(id, &*load_params.loader);
            #[cfg(test)]
            let _test_ctx_lock = sync_load.run(key.clone()).await;

            let ctx = ResourceLoadContext::new(
                cache,
                key,
                load_params.config,
                load_params.operation,
                load_params.parents,
                load_params.resource_cache,
            );

            load_fn.load(ctx).await
        }.instrument(span))
    }

    fn start_load_task<L>(
        self: &Arc<Self>,
        id: ResourceId,
        load_params: ResourceLoadParams<L>,
        load_fn: Arc<impl LoadFn<ResourceTaskResult<L::Output>> + ?Sized>,
        waker: &Arc<AtomicWaker>,
        group: &mut CacheGroup,
    ) -> Poll<ResourceLoadResult<L::Output>>
    where
        L: ?Sized + ResourceLoader,
    {
        let loader = load_params.loader.clone();
        let load_config = load_params.config.clone();
        let task = self.create_load_task(
            id,
            load_params,
            load_fn,
        );

        let mut entry = CacheEntryTyped::<L>::from_load_task(
            task,
            id,
            loader,
            load_config,
            self.dependencies.clone(),
        );

        // Poll immediately so that the waker can be properly installed in the LoadTask
        let poll_result = entry.poll(self, Some(waker));
        group.insert(entry);

        match poll_result {
            Poll::Ready(get_result) => Poll::Ready(get_result.try_result(false)
                .expect("Resource load task should not expire before first poll()")),
            Poll::Pending => Poll::Pending,
        }
    }

    pub fn clear_unused_dependencies(
        self: &Arc<Self>,
        key: BoxedResKey,
        entries: &CacheEntries,
        dependencies: &mut DependencyGraph,
    ) -> HashSet<ResourceId> {
        let mut queue = HashSet::from_iter([key]);
        let mut checked = HashSet::default();
        let mut unwatches = HashSet::default();

        while let Some(key) = queue.extract_if(|_| true).next() {
            if entries.contains(&key) {
                // still used
                checked.insert(key);
                continue
            }

            if let Some(dep_node) = dependencies.get(&key) {
                if !dep_node.is_root() {
                    // still used
                    checked.insert(key);
                    continue
                }

                for (dependency, _) in dep_node.dependencies() {
                    let dep_key = dependency.key();
                    if !checked.contains(dep_key) {
                        queue.insert(dep_key.to_box());
                    }
                }

                dependencies.clear_dependencies(&key);
            }

            unwatches.insert(key.id());
            checked.insert(key.clone());
        }

        // only unwatch IDs that are actually unused
        unwatches.retain(|id| {
            if entries.group(*id).is_some() {
                return false
            }

            for dep_node in dependencies.nodes_for_id(*id) {
                if !dep_node.is_root() {
                    return false
                }
            }

            true
        });

        unwatches
    }

    fn start_drop_task(
        self: &Arc<Self>,
        key: BoxedResKey,
    ) {
        let task = {
            let cache = Arc::downgrade(self);
            let key = key.clone();
            let id = key.id();
            let loader_type = key.loader_type();

            async move {
                let cache = match cache.upgrade() {
                    Some(cache) => cache,
                    None => return,
                };
                #[cfg(test)]
                let _drop_lock = cache.sync_drop.run(key.clone()).await;

                let mut remove_group = false;
                {
                    let entries = cache.entries.read().await;
                    if let Some(group) = entries.group(id) {
                        let mut group = group.write();
                        if let Some(sub_group) = group.sub_groups.get_mut(&loader_type) {
                            if sub_group.try_drop_entry(key.clone()) {
                                group.sub_groups.remove(&loader_type);
                            }
                        }
                        if group.sub_groups.is_empty() {
                            remove_group = true;
                        }
                    }
                }

                let entries = if remove_group {
                    let mut entries = cache.entries.write().await;
                    if let Some(group) = entries.0.get(&id) {
                        if group.read().is_empty() {
                            trace!(%id, "Clearing empty resource group");
                            entries.remove_group(id);
                        }
                    }
                    smol::lock::RwLockWriteGuard::downgrade(entries)
                } else {
                    cache.entries.read().await
                };

                let unwatches = cache.clear_unused_dependencies(
                    key,
                    &entries,
                    &mut cache.dependencies.write(),
                );
                cache.sources.unwatch_bulk(unwatches).await;
            }
        }.instrument(info_span!("resource_drop", ?key));

        self.executor.spawn(TaskPriority::Delayed(i64::MIN), task).detach();
    }

    #[inline]
    pub fn clear(&self) {
        self.entries.write_blocking().clear();
    }
}

struct CacheResourceDropHandler(Weak<Cache>);

impl From<&Arc<Cache>> for CacheResourceDropHandler {
    #[inline(always)]
    fn from(value: &Arc<Cache>) -> Self {
        Self(Arc::downgrade(&value))
    }
}

impl<T: ?Sized + Send + Sync + 'static> ResourceDropHandler<T> for CacheResourceDropHandler {
    fn handle_drop(&self, resource: &Resource<T>) {
        if let Some(cache) = self.0.upgrade() {
            cache.start_drop_task(resource.key().to_box());
        }
    }
}

/// Future for awaiting a [Resource] load operation.
pub struct ResourceLoadFuture<L: ?Sized + ResourceLoader> {
    cache: Arc<Cache>,
    id: ResourceId,
    load_fn: Arc<dyn LoadFn<ResourceTaskResult<L::Output>>>,
    load_params: ResourceLoadParams<L>,
    waker: Arc<AtomicWaker>,
}

impl<L> Future for ResourceLoadFuture<L>
where
    L: ?Sized + ResourceLoader,
{
    type Output = ResourceLoadResult<L::Output>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.waker.register(cx.waker());

        let entries = self.cache.entries_with_group_blocking(self.id);
        let group_lock = entries.group(self.id).unwrap();
        let group = group_lock.upgradable_read();

        let maybe_result = match group.get(&self.load_params.loader) {
            Some(entry) => entry.try_get(),
            None => Some(EntryGetResult::Expired),
        };

        let (group, result) = match maybe_result {
            Some(result) => (group, result),
            None => {
                let mut group = RwLockUpgradableReadGuard::upgrade(group);
                let poll_result = match group.get_mut(&self.load_params.loader) {
                    Some(entry) => entry.poll(&self.cache, None),
                    None => Poll::Ready(EntryGetResult::Expired),
                };
                let result = ready!(poll_result);
                (RwLockWriteGuard::downgrade_to_upgradable(group), result)
            }
        };

        match result.try_result(false) {
            Some(result) => Poll::Ready(result),
            None => {
                trace!(
                    id = %self.id,
                    "Entry expired, starting new load task",
                );
                // Expired, start a new load task
                let mut group = RwLockUpgradableReadGuard::upgrade(group);
                self.cache.start_load_task(
                    self.id,
                    self.load_params.clone(),
                    self.load_fn.clone(),
                    &self.waker,
                    &mut group,
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use async_trait::async_trait;
    use macro_rules_attribute::apply;
    use rstest::rstest;
    use smol::io::AsyncReadExt;
    use smol_macros::test as smol_test;
    use std::fmt::Debug;
    use std::ops::Bound;
    use std::time::Duration;
    use test_log::test as test_log;

    use crate::resource::IdentityLoader;
    use crate::resource::id::{ResourceIdChain, ResourceIdSelection};
    use crate::resource::manager::tests::prelude::*;

    #[rstest]
    #[test_attr(test_log(apply(smol_test)))]
    async fn test_manager_can_drop_while_loading(
        test_resource_ctx: TestResourceContext<1>,
    ) {
        test_resource_ctx.data_maps[0].lock().insert("key", b"value", "h_value");

        let sync_load = test_resource_ctx.manager.test_ctx().sync_load.clone();
        let _lock = sync_load.block().await;
        let fut = test_resource_ctx.manager.get_with_loader(
            "key",
            TestResLoader::new("key"),
        );
        drop(fut);

        timeout(
            |ctx| {
                ctx.set_current("manager-drop");
                assert_manager_drops(test_resource_ctx.manager)
            },
            Duration::from_secs(5),
        ).await;
    }

    #[rstest]
    #[case::not_found(
        None,
        ExpectedLoadInfo {
            load_info: TestLoadInfo::new("key", TestResLoader::new("key")),
            expected: ExpectedLoadResult::<String>::NotFound(ResourceId::from("key")),
        },
        0,
    )]
    #[case::error(
        Some(TestDataEntry::new("invalid", b"\xC0", "h_invalid")),
        ExpectedLoadInfo {
            load_info: TestLoadInfo::new("invalid", TestResLoader::new("invalid")),
            expected: ExpectedLoadResult::<String>::ReadErr,
        },
        1,
    )]
    #[case::ok(
        Some(TestDataEntry::new("key", b"value", "h_value")),
        ExpectedLoadInfo {
            load_info: TestLoadInfo::new("key", TestResLoader::new("key")),
            expected: ExpectedLoadResult::Ok(String::from("value")),
        },
        1,
    )]
    #[case::ok_virtual(
        None,
        ExpectedLoadInfo {
            load_info: TestLoadInfo::new("key", TestVirtualLoader::new(String::from("value"))),
            expected: ExpectedLoadResult::Ok(String::from("value"))
        },
        0,
    )]
    #[test_attr(test_log(apply(smol_test)))]
    async fn test_load<L, A>(
        test_resource_ctx: TestResourceContext<1>,
        #[case] start_data: Option<TestDataEntry>,
        #[case] expected_entry: ExpectedLoadInfo<L, A>,
        #[case] expected_load_count: usize,
    )
    where
        L: ResourceLoader + Clone,
        L::Output: Debug + Sized,
        A: Debug + PartialEq<L::Output>,
    {
        if let Some(start_data) = start_data {
            test_resource_ctx.data_maps[0].lock().insert(start_data.id, start_data.data, start_data.hash);
        }

        let key = expected_entry.load_info.key();
        let fut = {
            let _lock = test_resource_ctx.manager.test_ctx().sync_load.block().await;
            let fut = test_resource_ctx.manager.get_with_loader(
                expected_entry.load_info.id,
                expected_entry.load_info.loader.clone(),
            );
            fut.check().expect_err("Resource should not be loaded yet")
        };

        let result = fut.await;
        // Hold a reference to keep possibly loaded values from expiring
        let _maybe_value = expected_entry.expected.assert_matches(result);
        test_resource_ctx.manager.test_ctx().sync_load.assert_count(&key, 1);
        test_resource_ctx.data_maps[0].assert_load_count(
            expected_entry.load_info.id,
            expected_load_count,
        );

        let result = test_resource_ctx.manager.get_with_loader(
            expected_entry.load_info.id,
            expected_entry.load_info.loader.clone(),
        )
            .check()
            .expect("Result should be cached and pollable");
        expected_entry.expected.assert_matches(result);
        // No extra loads should have been made
        test_resource_ctx.manager.test_ctx().sync_load.assert_count(&key, 1);
        test_resource_ctx.data_maps[0].assert_load_count(
            expected_entry.load_info.id,
            expected_load_count,
        );
    }

    #[rstest]
    #[test_attr(test_log(apply(smol_test)))]
    async fn test_load_expired(
        test_resource_ctx: TestResourceContext<1>,
    ) {
        test_resource_ctx.data_maps[0].lock().insert("key", b"value", "h_value");

        test_resource_ctx.data_maps[0].assert_watch("key", false);
        let key = res_key("key", &TestResLoader::new("key"));
        let (fut1, fut2) = {
            let _lock = test_resource_ctx.manager.test_ctx().sync_load.block().await;
            let fut1 = test_resource_ctx.manager.get_with_loader("key", TestResLoader::new("key"));
            let fut2 = test_resource_ctx.manager.get_with_loader("key", TestResLoader::new("key"));
            (fut1, fut2)
        };

        let value = fut1.await.expect("Resource should load for 'key'");
        assert_eq!(*value.read(), "value".to_owned());
        test_resource_ctx.data_maps[0].assert_watch("key", true);
        test_resource_ctx.manager.test_ctx().sync_load.assert_count(&key, 1);

        drop(value);

        let value = fut2.await.expect("Resource should reload for 'key' after first handle was dropped");
        assert_eq!(*value.read(), "value".to_owned());
        test_resource_ctx.manager.test_ctx().sync_load.assert_count(&key, 2);
    }

    #[rstest]
    #[test_attr(test_log(apply(smol_test)))]
    async fn test_load_source_order(
        test_resource_ctx: TestResourceContext<3>,
    ) {
        test_resource_ctx.data_maps[1].lock().insert("key", b"value_1", "h_value_1");
        test_resource_ctx.data_maps[2].lock().insert("key", b"value_2", "h_value_2");

        // Load should retrieve "value_1", as it's earlier in the priority chain
        let value = test_resource_ctx.manager.get_with_loader(
            "key",
            TestResLoader::new("key"),
        ).await.expect("Resource should load for 'key'");
        assert_eq!(*value.read(), "value_1".to_owned());
        test_resource_ctx.data_maps[0].assert_watch("key", true);
        test_resource_ctx.data_maps[1].assert_watch("key", true);
        test_resource_ctx.data_maps[2].assert_watch("key", true);
    }

    #[rstest]
    #[test_attr(test_log(apply(smol_test)))]
    async fn test_load_multiple_types(
        test_resource_ctx: TestResourceContext<1>,
    ) {
        test_resource_ctx.data_maps[0].lock().insert("key", b"value", "h_value");

        let string_value = test_resource_ctx.manager.get_with_loader(
            "key",
            TestResLoader::new("key"),
        ).await.expect("String resource should load for 'key'");
        let id_value = test_resource_ctx.manager.get::<ResourceId>("key")
            .await.expect("ResourceId resource should load for 'key'");
        let virtual_value = test_resource_ctx.manager.get_with_loader(
            "key",
            TestVirtualLoader::new(String::from("value")),
        ).await.expect("Virtual String resource should load for 'key'");

        assert_eq!(*string_value.read(), String::from("value"));
        assert_eq!(*id_value.read(), ResourceId::from("key"));
        assert_eq!(*virtual_value.read(), String::from("value"));

        let string_loader_key = res_key("key", &TestResLoader::new("key"));
        let id_loader_key = res_key("key", &IdentityLoader);
        let virtual_loader_key = res_key("key", &TestVirtualLoader::new(String::from("value")));
        test_resource_ctx.manager.test_ctx().sync_load.assert_count(&string_loader_key, 1);
        test_resource_ctx.manager.test_ctx().sync_load.assert_count(&id_loader_key, 1);
        test_resource_ctx.manager.test_ctx().sync_load.assert_count(&virtual_loader_key, 1);
        test_resource_ctx.data_maps[0].assert_load_count("key", 2);
    }

    #[rstest]
    #[case::first_found_all(
        TestResLoader::new("key"),
        ..,
        "a",
    )]
    #[case::all_all(
        TestResLoader::new_all("key"),
        ..,
        "abc",
    )]
    #[case::first_found_exact(
        TestResLoader::new("key"),
        ResourceIdChain::new("source-1"),
        "b",
    )]
    #[case::all_exact(
        TestResLoader::new_all("key"),
        ResourceIdChain::new("source-1"),
        "b",
    )]
    #[case::first_found_less_than(
        TestResLoader::new("key"),
        ..ResourceIdChain::new("source-1"),
        "a",
    )]
    #[case::all_less_than(
        TestResLoader::new_all("key"),
        ..ResourceIdChain::new("source-1"),
        "a",
    )]
    #[case::first_found_less_than_equal_to(
        TestResLoader::new("key"),
        ..=ResourceIdChain::new("source-1"),
        "a",
    )]
    #[case::all_less_than_equal_to(
        TestResLoader::new_all("key"),
        ..=ResourceIdChain::new("source-1"),
        "ab",
    )]
    #[case::first_found_greater_than(
        TestResLoader::new("key"),
        (Bound::Excluded(ResourceIdChain::new("source-1")), Bound::Unbounded),
        "c",
    )]
    #[case::all_greater_than(
        TestResLoader::new_all("key"),
        (Bound::Excluded(ResourceIdChain::new("source-1")), Bound::Unbounded),
        "c",
    )]
    #[case::first_found_greater_than_equal_to(
        TestResLoader::new("key"),
        ResourceIdChain::new("source-1")..,
        "b",
    )]
    #[case::all_greater_than_equal_to(
        TestResLoader::new_all("key"),
        ResourceIdChain::new("source-1")..,
        "bc",
    )]
    #[case::first_found_double_bounded(
        TestResLoader::new("key"),
        ResourceIdChain::new("source-1")..=ResourceIdChain::new("source-2"),
        "b",
    )]
    #[case::all_double_bounded(
        TestResLoader::new_all("key"),
        ResourceIdChain::new("source-1")..=ResourceIdChain::new("source-2"),
        "bc",
    )]
    #[test_attr(test_log(apply(smol_test)))]
    async fn test_load_selection(
        test_resource_ctx: TestResourceContext<3>,
        #[case] loader: TestResLoader,
        #[case] selection: impl Into<ResourceIdSelection>,
        #[case] expected_value: impl Into<String>,
    ) {
        let id = loader.expected_id();

        test_resource_ctx.data_maps[0].lock().insert(id, b"a", "h_a");
        test_resource_ctx.data_maps[1].lock().insert(id, b"b", "h_b");
        test_resource_ctx.data_maps[2].lock().insert(id, b"c", "h_c");
        for data_map in &test_resource_ctx.data_maps {
            data_map.assert_watch(id, false);
        }

        let value = test_resource_ctx.manager.get_with_loader_config(
            id,
            loader,
            LoadConfigOptions {
                selection: Some(selection.into()),
                ..Default::default()
            },
        ).await.expect("Resource should load for 'key'");

        assert_eq!(*value.read(), expected_value.into());

        for data_map in &test_resource_ctx.data_maps {
            data_map.assert_watch(id, true);
        }
    }

    #[rstest]
    #[case::single(
        true, DependencyGraph::builder()
            .add(
                res_key("a", &ref_loader!(():TestResLoader::new("b"))),
                [(res_key("b", &TestResLoader::new("b")), DependencyType::Relaxed)]
            )
            .build(),
        [TestDataEntry::new("b", b"value", "h_value")],
        [ExpectedLoadInfo {
            load_info: TestLoadInfo::new("a", ref_loader!(():TestResLoader::new("b"))),
            expected: ExpectedLoadResult::Ok(ExpectedResourceRef::new(vec!["value"])),
        }],
        [
            (res_key("a", &ref_loader!(():TestResLoader::new("b"))), 1),
            (res_key("b", &TestResLoader::new("b")), 1),
        ],
        [("a", 1), ("b", 1)],
        [res_key("a", &ref_loader!(():TestResLoader::new("b")))],
    )]
    #[case::single_virtual(
        false, DependencyGraph::builder()
            .add(
                res_key("a", &ref_loader!(VRef("b"):TestResLoader::new("b"))),
                [(res_key("b", &TestResLoader::new("b")), DependencyType::Relaxed)]
            )
            .build(),
        [TestDataEntry::new("b", b"value", "h_value")],
        [ExpectedLoadInfo {
            load_info: TestLoadInfo::new("a", ref_loader!(VRef("b"):TestResLoader::new("b"))),
            expected: ExpectedLoadResult::Ok(ExpectedResourceRef::new(vec!["value"])),
        }],
        [
            (res_key("a", &ref_loader!(VRef("b"):TestResLoader::new("b"))), 1),
            (res_key("b", &TestResLoader::new("b")), 1),
        ],
        [("a", 0), ("b", 1)],
        [res_key("a", &ref_loader!(VRef("b"):TestResLoader::new("b")))],
    )]
    #[case::linear(
        true, DependencyGraph::builder()
            .add(
                res_key("a", &ref_loader!(Ref:Ref:TestResLoader::new("c"))),
                [(res_key("b", &ref_loader!(():TestResLoader::new("c"))), DependencyType::Relaxed)]
            )
            .add(
                res_key("b", &ref_loader!(():TestResLoader::new("c"))),
                [(res_key("c", &TestResLoader::new("c")), DependencyType::Relaxed)]
            )
            .build(),
        [TestDataEntry::new("c", b"value", "h_value")],
        [ExpectedLoadInfo {
            load_info: TestLoadInfo::new("a", ref_loader!(():():TestResLoader::new("c"))),
            expected: ExpectedLoadResult::Ok(ExpectedResourceRef::new(vec![
                ExpectedResourceRef::new(vec!["value"]),
            ])),
        }],
        [
            (res_key("a", &ref_loader!(():():TestResLoader::new("c"))), 1),
            (res_key("b", &ref_loader!(():TestResLoader::new("c"))), 1),
            (res_key("c", &TestResLoader::new("c")), 1),
        ],
        [("a", 1), ("b", 1), ("c", 1)],
        [
            res_key("a", &ref_loader!(Ref:Ref:TestResLoader::new("c"))),
            res_key("b", &ref_loader!(():TestResLoader::new("c"))),
        ],
    )]
    #[case::tree(
        true, DependencyGraph::builder()
            .add(
                res_key("a1", &ref_loader!(():():StringLoader)),
                [
                    (res_key("b1", &ref_loader!(():StringLoader)), DependencyType::Relaxed),
                    (res_key("b2", &ref_loader!(():StringLoader)), DependencyType::Relaxed),
                ],
            )
            .add(
                res_key("a2", &ref_loader!(():():StringLoader)),
                [
                    (res_key("b1", &ref_loader!(():StringLoader)), DependencyType::Relaxed),
                    (res_key("b2", &ref_loader!(():StringLoader)), DependencyType::Relaxed),
                ],
            )
            .add(
                res_key("b1", &ref_loader!(():StringLoader)),
                [
                    (res_key("c1", &StringLoader), DependencyType::Relaxed),
                    (res_key("c2", &StringLoader), DependencyType::Relaxed),
                ],
            )
            .add(
                res_key("b2", &ref_loader!(():StringLoader)),
                [
                    (res_key("c2", &StringLoader), DependencyType::Relaxed),
                    (res_key("c3", &StringLoader), DependencyType::Relaxed),
                ],
            )
            .build(),
        [
            TestDataEntry::new("c1", b"value1", "h_c1"),
            TestDataEntry::new("c2", b"value2", "h_c2"),
            TestDataEntry::new("c3", b"value3", "h_c3"),
        ],
        [
            ExpectedLoadInfo {
                load_info: TestLoadInfo::new("a1", ref_loader!(():():StringLoader)),
                expected: ExpectedLoadResult::Ok(ExpectedResourceRef::new(vec![
                    ExpectedResourceRef::new(vec!["value1", "value2"]),
                    ExpectedResourceRef::new(vec!["value2", "value3"]),
                ])),
            },
            ExpectedLoadInfo {
                load_info: TestLoadInfo::new("a2", ref_loader!(():():StringLoader)),
                expected: ExpectedLoadResult::Ok(ExpectedResourceRef::new(vec![
                    ExpectedResourceRef::new(vec!["value1", "value2"]),
                    ExpectedResourceRef::new(vec!["value2", "value3"]),
                ])),
            },
        ],
        [
            // TestRefLoader returns resources that hold a reference to their sub-resource,
            // preventing them from expiring. This means all loads should be cached.
            (res_key("a1", &ref_loader!(():():StringLoader)), 1),
            (res_key("a2", &ref_loader!(():():StringLoader)), 1),
            (res_key("b1", &ref_loader!(():StringLoader)), 1),
            (res_key("b2", &ref_loader!(():StringLoader)), 1),
            (res_key("c1", &StringLoader), 1),
            (res_key("c2", &StringLoader), 1),
            (res_key("c3", &StringLoader), 1),
        ],
        [("a1", 1), ("a2", 1), ("b1", 1), ("b2", 1), ("c1", 1), ("c2", 1), ("c3", 1)],
        [
            res_key("a1", &ref_loader!(():():StringLoader)),
            res_key("a2", &ref_loader!(():():StringLoader)),
            res_key("b1", &ref_loader!(():StringLoader)),
            res_key("b2", &ref_loader!(():StringLoader)),
        ],
    )]
    #[case::diamond(
        true, DependencyGraph::builder()
            .add(
                res_key("a", &TestResChainLoader),
                [
                    res_key("b1", &TestResChainLoader),
                    res_key("b2", &TestResChainLoader),
                    res_key("b3", &TestResChainLoader),
                ],
            )
            .add(res_key("b1", &TestResChainLoader), [res_key("c", &TestResChainLoader)])
            .add(res_key("b2", &TestResChainLoader), [res_key("c", &TestResChainLoader)])
            .add(res_key("b3", &TestResChainLoader), [res_key("c", &TestResChainLoader)])
            .build(),
        [TestDataEntry::new("c", b"value", "h_c")],
        [ExpectedLoadInfo {
            load_info: TestLoadInfo::new("a", TestResChainLoader::default()),
            expected: ExpectedLoadResult::Ok(vec![
                "a:b1:c:value",
                "a:b2:c:value",
                "a:b3:c:value",
            ]),
        }],
        [
            (res_key("a", &TestResChainLoader), 1),
            (res_key("b1", &TestResChainLoader), 1),
            (res_key("b2", &TestResChainLoader), 1),
            (res_key("b3", &TestResChainLoader), 1),
            // Even though b1..b3 loads this, it _should_ be cached during the overall "a" load
            (res_key("c", &TestResChainLoader), 1),
        ],
        [("a", 1), ("b1", 1), ("b2", 1), ("b3", 1), ("c", 1)],
        [res_key("a", &TestResChainLoader)],
    )]
    #[test_attr(test_log(apply(smol_test)))]
    async fn test_load_dependencies<L, A>(
        test_resource_ctx: TestResourceContext<1>,
        #[case] insert_dependency_data: bool,
        #[case] expected_graph: DependencyGraph,
        #[case] data_entries: impl IntoIterator<Item=TestDataEntry>,
        #[case] expected_entries: impl IntoIterator<Item=ExpectedLoadInfo<L, A>>,
        #[case] expected_load_counts: impl IntoIterator<Item=(BoxedResKey, usize)>,
        #[case] expected_data_load_counts: impl IntoIterator<Item=(impl Into<ResourceId>, usize)>,
        #[case] wait_drops: impl IntoIterator<Item=BoxedResKey>,
    )
    where
        L: ResourceLoader,
        L::Output: Debug + Sized,
        A: Debug + PartialEq<L::Output>,
    {
        if insert_dependency_data {
            setup_dependency_data(&test_resource_ctx.data_maps[0], &expected_graph);
        }
        {
            let mut data_map = test_resource_ctx.data_maps[0].lock();
            for entry in data_entries.into_iter() {
                data_map.insert(entry.id, entry.data, entry.hash);
            }
        }

        let mut values = Vec::new();
        for entry in expected_entries.into_iter() {
            let result = test_resource_ctx.manager.get_with_loader(
                entry.load_info.id,
                entry.load_info.loader,
            ).await;
            values.push(entry.expected.assert_matches(result));
        }

        assert_eq!(&*test_resource_ctx.manager.dependencies.read(), &expected_graph);
        for (key, expected_count) in expected_load_counts.into_iter() {
            test_resource_ctx.manager.test_ctx().sync_load.assert_count(&key, expected_count);
        }
        for (id, expected_count) in expected_data_load_counts.into_iter() {
            test_resource_ctx.data_maps[0].assert_load_count(id, expected_count);
        }

        // Drop any held resources and check again
        drop(values);
        timeout(|ctx| async {
            let ctx = ctx;
            for key in wait_drops {
                ctx.set_current(format!("wait-drop-{key:?}"));
                test_resource_ctx.manager.test_ctx().sync_drop.wait_count(&key, 1).await;
            }
        }, Duration::from_millis(500)).await;
        assert_eq!(&*test_resource_ctx.manager.dependencies.read(), &DependencyGraph::default());
    }

    #[rstest]
    #[case::single_all(
        [
            (0, DependencyGraph::builder()
                .add(
                    res_key("a", &ref_loader!(ARef:StringLoader)),
                    [res_key("b", &StringLoader)]
                )
                .build()),
            (1, DependencyGraph::builder()
                .add(
                    res_key("a", &ref_loader!(ARef:StringLoader)),
                    [res_key("c", &StringLoader)]
                )
                .build()),
            (2, DependencyGraph::builder()
                .add(
                    res_key("a", &ref_loader!(ARef:StringLoader)),
                    [res_key("d", &StringLoader)]
                )
                .build()),
        ],
        [
            (1, TestDataEntry::new("b", b"vB", "h_vB")),
            (1, TestDataEntry::new("c", b"vC", "h_vC")),
            (2, TestDataEntry::new("d", b"vD", "h_vD")),
        ],
        [ExpectedLoadInfo {
            load_info: TestLoadInfo::new("a", ref_loader!(ARef:StringLoader)),
            expected: ExpectedLoadResult::Ok(ExpectedResourceRef::new(vec![
                "vB", "vC", "vD",
            ])),
        }],
        [
            (res_key("a", &ref_loader!(ARef:StringLoader)), 1),
            (res_key("b", &StringLoader), 1),
            (res_key("c", &StringLoader), 1),
            (res_key("d", &StringLoader), 1),
        ],
        [
            (0, "a", 1), (1, "a", 1), (2, "a", 1),
            (1, "b", 1),
            (1, "c", 1),
            (2, "d", 1),
        ],
    )]
    #[case::complex_all(
        [
            (0, DependencyGraph::builder()
                .add(
                    res_key("a", &TestAllResChainLoader),
                    [
                        res_key("b1", &TestAllResChainLoader),
                        res_key("b3", &TestAllResChainLoader)
                    ]
                )
                .build()),
            (1, DependencyGraph::builder()
                .add(
                    res_key("a", &TestAllResChainLoader),
                    [res_key("b2", &TestAllResChainLoader)]
                )
                .add(
                    res_key("b2", &TestAllResChainLoader),
                    [res_key("c", &TestAllResChainLoader)]
                )
                .build()),
            (2, DependencyGraph::builder()
                .add(
                    res_key("b1", &TestAllResChainLoader),
                    [res_key("d", &TestAllResChainLoader)]
                )
                .add(
                    res_key("b3", &TestAllResChainLoader),
                    [res_key("d", &TestAllResChainLoader)]
                )
                .build()),
        ],
        [
            (2, TestDataEntry::new("c", b"vC", "h_vC")),
            (0, TestDataEntry::new("d", b"vD", "h_vD")),
        ],
        [ExpectedLoadInfo {
            load_info: TestLoadInfo::new("a", TestAllResChainLoader),
            expected: ExpectedLoadResult::Ok(vec![
                "a:b1:d:vD",
                "a:b3:d:vD",
                "a:b2:c:vC",
            ]),
        }],
        [
            (res_key("a", &TestAllResChainLoader), 1),
            (res_key("b1", &TestAllResChainLoader), 1),
            (res_key("b2", &TestAllResChainLoader), 1),
            (res_key("b3", &TestAllResChainLoader), 1),
            (res_key("c", &TestAllResChainLoader), 1),
            (res_key("d", &TestAllResChainLoader), 1),
        ],
        [
            (0, "a", 1), (1, "a", 1),
            (2, "b1", 1),
            (1, "b2", 1),
            (2, "b3", 1),
            (2, "c", 1),
            (0, "d", 1),
        ],
    )]
    #[test_attr(test_log(apply(smol_test)))]
    async fn test_load_dependencies_multi_source<L, A>(
        test_resource_ctx: TestResourceContext<3>,
        #[case] dependency_graphs: impl IntoIterator<Item=(usize, DependencyGraph)>,
        #[case] data_entries: impl IntoIterator<Item=(usize, TestDataEntry)>,
        #[case] expected_entries: impl IntoIterator<Item=ExpectedLoadInfo<L, A>>,
        #[case] expected_load_counts: impl IntoIterator<Item=(BoxedResKey, usize)>,
        #[case] expected_data_load_counts: impl IntoIterator<Item=(usize, impl Into<ResourceId>, usize)>,
    )
    where
        L: ResourceLoader,
        L::Output: Debug + Sized,
        A: Debug + PartialEq<L::Output>,
    {
        for (idx, dependency_graph) in dependency_graphs {
            setup_dependency_data(&test_resource_ctx.data_maps[idx], &dependency_graph);
        }
        for (idx, entry) in data_entries {
            let mut data_map = test_resource_ctx.data_maps[idx].lock();
            data_map.insert(entry.id, entry.data, entry.hash);
        }

        let mut values = Vec::new();
        for entry in expected_entries.into_iter() {
            let result = test_resource_ctx.manager.get_with_loader(
                entry.load_info.id,
                entry.load_info.loader,
            ).await;
            values.push(entry.expected.assert_matches(result));
        }

        for (key, expected_count) in expected_load_counts.into_iter() {
            test_resource_ctx.manager.test_ctx().sync_load.assert_count(&key, expected_count);
        }
        for (idx, id, expected_count) in expected_data_load_counts.into_iter() {
            test_resource_ctx.data_maps[idx].assert_load_count(id, expected_count);
        }
    }

    #[derive(Default)]
    pub struct TestResourceCyclicRefLoader;

    #[async_trait]
    impl ResourceLoader for TestResourceCyclicRefLoader {
        type Output = ();
        type Key = ();

        async fn load(
            &self,
            mut data: ResourceLoadDataSet,
            ctx: &ResourceLoadContext,
        ) -> Result<Box<()>, ResourceLoadError> {
            let mut id_str = String::new();
            data.read_to_string(&mut id_str).await?;

            let _res = ctx.get_with_loader(
                id_str,
                TestResourceCyclicRefLoader::default(),
            ).await?;

            Ok(Box::new(()))
        }

        #[inline(always)]
        fn key(&self) -> Self::Key { () }
    }

    #[rstest]
    #[test_attr(test_log(apply(smol_test)))]
    async fn test_load_cyclic(
        test_resource_ctx: TestResourceContext<1>,
    ) {
        {
            let mut data_map = test_resource_ctx.data_maps[0].lock();
            data_map.insert("a", b"b", "h_a");
            data_map.insert("b", b"c", "h_b");
            data_map.insert("c", b"d", "h_c");
            data_map.insert("d", b"b", "h_d");
        }

        let err = test_resource_ctx.manager.get_with_loader("a", TestResourceCyclicRefLoader).await
            .expect_err("Cyclic load should be detected");
        let expected_key = res_key("b", &TestResourceCyclicRefLoader);
        let expected_parents = [
            res_key("a", &TestResourceCyclicRefLoader),
            res_key("b", &TestResourceCyclicRefLoader),
            res_key("c", &TestResourceCyclicRefLoader),
            res_key("d", &TestResourceCyclicRefLoader),
        ].into_iter().collect::<HashSet<_>>();
        assert_matches!(err, ResourceLoadError::CyclicLoad { parents, key } => {
            assert_eq!(&key, &expected_key);
            assert_eq!(parents, expected_parents);
        });
    }
}