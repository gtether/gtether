//! Resource loading and management.
//!
//! This module contains all the logic needed to load, process, and centrally manage any amount
//! of arbitrary resources, such as textures, models, or any other data-based object.
//!
//! There are several subsections of this module, which are responsible for different parts of the
//! whole system:
//!  * [Resources][res], which wrap individual resource types, and provide read-only access.
//!  * [ResourceLoaders][rl], which are user-defined types that describe how to load resource types
//!    from raw byte data.
//!  * [ResourceSources][rs], which are user-defined types that provide raw byte data from a source,
//!    such as from disk or from a remote endpoint.
//!  * The [ResourceManager][rm], which is a centralized manager of all of the above. The
//!    [ResourceManager][rm] is usually accessed via a reference retrieved from the main
//!    [Engine][eng].
//!
//! [res]: Resource
//! [rl]: ResourceLoader
//! [rs]: source
//! [rm]: manager
//! [eng]: crate::Engine

use ahash::{HashSet, RandomState};
use async_trait::async_trait;
use educe::Educe;
use parking_lot::{MappedRwLockReadGuard, MappedRwLockWriteGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use smol::prelude::*;
use std::any::{Any, TypeId};
use std::collections::VecDeque;
use std::error::Error;
use std::fmt::{Debug, Display, Formatter};
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::io::IoSliceMut;
use std::iter::FusedIterator;
use std::marker::PhantomData;
use std::ops::Deref;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Weak};
use std::task::{Context, Poll, ready};
use tracing::trace;

use crate::resource::id::{ResourceId, ResourceIdChain, ResourceIdIndexedError};
use crate::resource::manager::ResourceLoadContext;
use crate::resource::source::{ResourceDataHandle, ResourceMetadata};

pub mod manager;
pub mod id;
pub mod source;
pub mod watcher;

/// Trait defining an update callback for [Resource].
///
/// This is implemented by `Fn(Arc<Resource<T>>) -> Future<Output=()>`, allowing a closure to be
/// used if a fully custom type is not required.
#[async_trait]
pub trait ResourceUpdateCallback<T: ?Sized + Send + Sync + 'static>: Send + Sync + 'static {
    async fn execute(&self, resource: Arc<Resource<T>>) -> bool;
}

#[async_trait]
impl<T, F, Fut> ResourceUpdateCallback<T> for F
where
    T: ?Sized + Send + Sync + 'static,
    F: (Fn(Arc<Resource<T>>) -> Fut) + Send + Sync + 'static,
    Fut: Future<Output = bool> + Send + 'static,
{
    #[inline]
    async fn execute(&self, resource: Arc<Resource<T>>) -> bool {
        Box::pin((*self)(resource)).await
    }
}

#[async_trait]
impl<T, C> ResourceUpdateCallback<T> for Arc<C>
where
    T: ?Sized + Send + Sync + 'static,
    C: ResourceUpdateCallback<T> + ?Sized,
{
    #[inline(always)]
    async fn execute(&self, resource: Arc<Resource<T>>) -> bool {
        self.deref().execute(resource).await
    }
}

#[async_trait]
impl<T, C> ResourceUpdateCallback<T> for Weak<C>
where
    T: ?Sized + Send + Sync + 'static,
    C: ResourceUpdateCallback<T> + ?Sized,
{
    #[inline]
    async fn execute(&self, resource: Arc<Resource<T>>) -> bool {
        match self.upgrade() {
            Some(callback) => callback.deref().execute(resource).await,
            None => false,
        }
    }
}

/// Read-only lock guard for getting [Resource] data.
///
/// Note: These locks are not async safe, and may result in deadlocks if held across an async await
/// point. It is recommended to only hold the lock within synchronous code.
pub type ResourceLock<'a, T> = MappedRwLockReadGuard<'a, T>;

/// Writeable lock guard for mutating [Resource] data.
///
/// Generally only accessible from within [ResourceLoader] update logic.
///
/// Note: These locks are not async safe, and may result in deadlocks if held across an async await
/// point. It is recommended to only hold the lock within synchronous code, and prepare any mutable
/// changes as much as possible before requiring write access to the resource.
///
/// # Example
/// ```
/// use gtether::resource::{ResourceLoadError, ResourceMut, ResourceLoadData};
/// use smol::prelude::*;
///
/// # struct Loader {}
/// # impl Loader {
/// async fn update(&self, resource: ResourceMut<String>, mut data: ResourceLoadData)
///         -> Result<(), ResourceLoadError> {
///     let mut output = String::new();
///     data.read_to_string(&mut output).await?;
///
///     // Grab the lock _after_ all async awaiting is done
///     *resource.write() = output;
///     Ok(())
/// }
/// # }
/// ```
pub type ResourceMutLock<'a, T> = MappedRwLockWriteGuard<'a, T>;

pub(in crate::resource) trait ResourceDropHandler<T: ?Sized + Send + Sync + 'static>: Send + Sync + 'static {
    fn handle_drop(&self, resource: &Resource<T>);
}

impl<T: ?Sized + Send + Sync + 'static> ResourceDropHandler<T> for () {
    fn handle_drop(&self, _: &Resource<T>) {}
}

/// Handle for an individual resource.
///
/// Resources wrap other data types, and provide read-only access through [Resource::read()]. The
/// vast majority of the time, Resource handles will be accessed through `Arc<Resource<T>>`, and
/// retrieved through a [ResourceManager][rm].
///
/// If the underlying data that a Resource is created from changes (e.g. by a file it was loaded
/// from changing its contents), then the [ResourceManager][rm] will update and swap out the data
/// that a Resource wraps. For this reason, it is not recommended to keep long-term read locks from
/// Resources.
///
/// If some sort of synchronization is required during a Resource update, that can be achieved via
/// the user-defined [ResourceLoader][rl] used to load Resources.
///
/// [rm]: manager::ResourceManager
/// [rl]: ResourceLoader
/// [srl]: SubResourceLoader
/// [ar]: Resource::attach_sub_resource
#[derive(Educe)]
#[educe(Debug)]
pub struct Resource<T: ?Sized + Send + Sync + 'static> {
    key: Box<dyn ResKey>,
    value: RwLock<Box<T>>,
    #[educe(Debug(ignore))]
    update_callbacks: smol::lock::Mutex<Vec<Box<dyn ResourceUpdateCallback<T>>>>,
    #[educe(Debug(ignore))]
    drop_handler: Box<dyn ResourceDropHandler<T>>,
}

impl<T: ?Sized + Send + Sync + 'static> Resource<T> {
    #[inline]
    pub(in crate::resource) fn new(
        key: impl Into<BoxedResKey>,
        value: Box<T>,
        drop_handler: impl ResourceDropHandler<T>,
    ) -> Self {
        Self {
            key: key.into(),
            value: RwLock::new(value),
            update_callbacks: smol::lock::Mutex::new(Vec::new()),
            drop_handler: Box::new(drop_handler),
        }
    }

    pub(in crate::resource) async fn execute_update_callbacks(self: &Arc<Self>) {
        let mut update_callbacks = self.update_callbacks.lock().await;
        let mut remove_indices = vec![];
        for (idx, update_callback) in update_callbacks.iter().enumerate() {
            if !update_callback.execute(self.clone()).await {
                remove_indices.push(idx);
            }
        }
        for idx in remove_indices.into_iter().rev() {
            // we don't care about ordering except that the correct indices are removed, and
            // swap_remove() only modifies order _past_ the removed index
            update_callbacks.swap_remove(idx);
        }
    }

    #[inline]
    pub fn key(&self) -> &dyn ResKey {
        &*self.key
    }

    /// Retrieve a read-only [lock guard][lg] for this Resource.
    ///
    /// [lg]: ResourceLock
    #[inline]
    pub fn read(&self) -> ResourceLock<'_, T> {
        RwLockReadGuard::map(self.value.read(), |b| b.as_ref())
    }

    /// Attach a callback to this resource, which is executed when this resource is updated.
    pub async fn attach_update_callback<C>(&self, callback: C)
    where
        C: ResourceUpdateCallback<T>,
    {
        let mut update_callbacks = self.update_callbacks.lock().await;
        update_callbacks.push(Box::new(callback));
    }

    /// Attach a callback to this resource, which is executed when this resource is updated.
    ///
    /// Same as [Self::attach_update_callback()], but blocking.
    #[inline]
    pub fn attach_update_callback_blocking<C>(&self, callback: C)
    where
        C: ResourceUpdateCallback<T>,
    {
        smol::future::block_on(self.attach_update_callback(callback))
    }
}

impl<T: ?Sized + Send + Sync + 'static> Drop for Resource<T> {
    fn drop(&mut self) {
        trace!(key = ?self.key, "Dropping resource");
        self.drop_handler.handle_drop(self)
    }
}

/// Mutable handle for a [Resource].
///
/// Mutable handles are created internally, and generally only accessible during resource update
/// logic. They _can_ be stored beyond update methods, but doing so holds the update lock for the
/// Resource, preventing further updates. It is only recommended to store a ResourceMut for very
/// temporary periods, such as when syncing an update to a particular point in a system loop.
///
/// The update lock is dropped when the ResourceMut is dropped.
///
/// [id]: ResourceId
/// [rm]: manager::ResourceManager
pub struct ResourceMut<T: ?Sized + Send + Sync + 'static> {
    inner: Arc<Resource<T>>,
    #[allow(dead_code)] // This is simply being held for the duration of this struct
    drop_notice: smol::channel::Sender<()>,
}

impl<T: ?Sized + Send + Sync + 'static> ResourceMut<T> {
    // An instance of Arc<Resource> should not be allowed to be arbitrarily mutated, so getting
    //  mutable access like this is only allowed within this module for inner mechanisms.
    #[inline]
    pub(in crate::resource) fn from_resource(
        resource: Arc<Resource<T>>
    ) -> (Self, smol::channel::Receiver<()>) {
        let (drop_notice, drop_checker) = smol::channel::bounded(1);
        (Self {
            inner: resource,
            drop_notice,
        }, drop_checker)
    }

    /// The underlying read-only [Resource] handle.
    #[inline]
    pub fn resource(&self) -> &Arc<Resource<T>> {
        &self.inner
    }

    /// Retrieve a read-only [lock guard][lg] for this resource.
    ///
    /// Note: see the [lock guard][lg] docs for async safety.
    ///
    /// [lg]: ResourceLock
    #[inline]
    pub fn read(&self) -> ResourceLock<'_, T> {
        RwLockReadGuard::map(self.inner.value.read(), |b| b.as_ref())
    }

    /// Retrieve a writeable [lock guard][lg] for this resource.
    ///
    /// Note: see the [lock guard][lg] docs for async safety.
    ///
    /// [lg]: ResourceMutLock
    #[inline]
    pub fn write(&self) -> ResourceMutLock<'_, T> {
        RwLockWriteGuard::map(self.inner.value.write(), |b| b.as_mut())
    }

    /// Directly replace the value of this resource.
    ///
    /// Useful for if the value type is unsized, or a simple wholesale replacement is needed.
    #[inline]
    pub fn replace(&self, value: Box<T>) {
        *self.inner.value.write() = value;
    }
}

/// Errors that can occur while loading [Resources][res].
///
/// [res]: Resource
#[derive(Clone, Debug)]
pub enum ResourceLoadError {
    /// There was no resource or resource data found for the given [id].
    ///
    /// [id]: ResourceId
    NotFound(ResourceId),

    /// There was an attempt to create a cyclic load, which would have resulted in a deadlock.
    CyclicLoad {
        parents: HashSet<Box<dyn ResKey>>,
        key: Box<dyn ResKey>,
    },

    /// Some other error occurred while reading/loading resource data.
    ReadError(Arc<dyn Error + Send + Sync + 'static>),
}

impl ResourceLoadError {
    /// Convenience method for creating a [ResourceLoadError::ReadError].
    #[inline]
    pub fn from_error(e: impl Error + Send + Sync + 'static) -> Self {
        Self::ReadError(Arc::new(e))
    }
}

impl<'a> From<&'a str> for ResourceLoadError {
    #[inline]
    fn from(value: &'a str) -> Self {
        Self::ReadError(Box::<dyn Error + Send + Sync>::from(value).into())
    }
}

impl From<String> for ResourceLoadError {
    #[inline]
    fn from(value: String) -> Self {
        Self::ReadError(Box::<dyn Error + Send + Sync>::from(value).into())
    }
}

impl From<std::io::Error> for ResourceLoadError {
    #[inline]
    fn from(value: std::io::Error) -> Self {
        Self::ReadError(Arc::new(value))
    }
}

impl From<ResourceIdIndexedError> for ResourceLoadError {
    #[inline]
    fn from(error: ResourceIdIndexedError) -> Self {
        match error {
            ResourceIdIndexedError::LowerOutOfBounds(id) |
            ResourceIdIndexedError::UpperOutOfBounds(id) => {
                Self::NotFound(id)
            }
        }
    }
}

impl Display for ResourceLoadError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(id) =>
                write!(f, "No resource found that is associated with ID: '{id}'"),
            Self::CyclicLoad { parents, key } =>
                write!(f, "Cyclic load detected: {parents:?} => {key:?}"),
            Self::ReadError(err) =>
                Display::fmt(&err, f),
        }
    }
}

impl Error for ResourceLoadError {}

pub type ResourceLoadResult<T> = Result<Arc<Resource<T>>, ResourceLoadError>;
pub type ResourceReadData = Box<dyn AsyncRead + Send>;

#[derive(Educe)]
#[educe(Debug)]
enum ResourceLoadDataState {
    Handle(#[educe(Debug(ignore))] Option<Box<dyn ResourceDataHandle>>),
    Loading(#[educe(Debug(ignore))] Pin<Box<dyn Future<Output=ResourceReadData> + Send + 'static>>),
    Loaded(#[educe(Debug(ignore))] Pin<ResourceReadData>),
}

impl ResourceLoadDataState {
    fn read_data(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<&mut Pin<ResourceReadData>> {
        match self {
            Self::Handle(handle) => {
                let fut = match handle.take() {
                    Some(handle) => {
                        Box::pin(handle.load()) as Pin<Box<dyn Future<Output=ResourceReadData> + Send + 'static>>
                    },
                    None => unreachable!("double handle consume"),
                };
                *self = Self::Loading(fut);
            },
            _ => {},
        }

        match self {
            Self::Handle(_) => unreachable!(),
            Self::Loading(fut) => {
                let read_data = ready!(fut.as_mut().poll(cx));
                *self = Self::Loaded(Box::into_pin(read_data));
            },
            Self::Loaded(_) => {},
        }

        match self {
            Self::Loaded(read_data) => Poll::Ready(read_data),
            _ => unreachable!(),
        }
    }
}

/// Individual raw data stream associated with a single resource [source](source::ResourceSource).
///
/// See [ResourceLoadDataSet] for more.
#[derive(Educe)]
#[educe(Debug)]
pub struct ResourceLoadData {
    state: ResourceLoadDataState,
    source_id: ResourceIdChain,
}

impl ResourceLoadData {
    /// ID of the source this data stream came from.
    #[inline(always)]
    pub fn source_id(&self) -> &ResourceIdChain {
        &self.source_id
    }
}

impl From<ResourceMetadata> for ResourceLoadData {
    #[inline]
    fn from(metadata: ResourceMetadata) -> Self {
        Self {
            state: ResourceLoadDataState::Handle(Some(metadata.data_handle)),
            source_id: metadata.source_id,
        }
    }
}

impl AsyncRead for ResourceLoadData {
    #[inline]
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        let read_data = ready!(self.state.read_data(cx));
        read_data.as_mut().poll_read(cx, buf)
    }

    #[inline]
    fn poll_read_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
    ) -> Poll<std::io::Result<usize>> {
        let read_data = ready!(self.state.read_data(cx));
        read_data.as_mut().poll_read_vectored(cx, bufs)
    }
}

/// Raw data stream/s consumed by [ResourceLoaders](ResourceLoader).
///
/// This struct consists of a collection of separate streams, one per
/// [source](source::ResourceSource) that is contributing to the current resource load. Reading data
/// from the main struct will aggregate the data from all sub-streams, but the sub-streams can also
/// be read from independently.
///
/// # Examples
///
/// Empty data set, e.g. from a [virtual](ResourceLoaderSourceType::Virtual) source:
/// ```
/// use gtether::resource::ResourceLoadDataSet;
/// use smol::prelude::*;
///
/// let mut data = ResourceLoadDataSet::default();
///
/// let mut out = vec![];
/// # smol::future::block_on(async {
/// data.read_to_end(&mut out).await?;
/// # Ok::<_, std::io::Error>(())
/// # })?;
/// assert_eq!(&out, b"");
/// # Ok::<_, std::io::Error>(())
/// ```
///
/// Single data source:
/// ```
/// use gtether::resource::ResourceLoadDataSet;
/// use gtether::resource::source::ResourceMetadata;
/// use smol::io::Cursor;
/// use smol::prelude::*;
///
/// let mut data = [
///     ResourceMetadata::new(Cursor::new(b"value"), String::from("h_value")),
/// ].into_iter().collect::<ResourceLoadDataSet>();
///
/// let mut out = vec![];
/// # smol::future::block_on(async {
/// data.read_to_end(&mut out).await?;
/// # Ok::<_, std::io::Error>(())
/// # })?;
/// assert_eq!(&out, b"value");
/// # Ok::<_, std::io::Error>(())
/// ```
///
/// Multiple data sources chained together:
/// ```
/// use gtether::resource::ResourceLoadDataSet;
/// use gtether::resource::source::ResourceMetadata;
/// use smol::io::Cursor;
/// use smol::prelude::*;
///
/// let mut data = [
///     ResourceMetadata::new(Cursor::new(b"a"), String::from("h_a")),
///     ResourceMetadata::new(Cursor::new(b"b"), String::from("h_b")),
///     ResourceMetadata::new(Cursor::new(b"c"), String::from("h_c")),
/// ].into_iter().collect::<ResourceLoadDataSet>();
///
/// let mut out = vec![];
/// # smol::future::block_on(async {
/// data.read_to_end(&mut out).await?;
/// # Ok::<_, std::io::Error>(())
/// # })?;
/// assert_eq!(&out, b"abc");
/// # Ok::<_, std::io::Error>(())
/// ```
///
/// Multiple data sources, but reading each one individually:
/// ```
/// use gtether::resource::ResourceLoadDataSet;
/// use gtether::resource::id::{ResourceId, ResourceIdChain};
/// use gtether::resource::source::ResourceMetadata;
/// use smol::io::Cursor;
/// use smol::prelude::*;
///
/// let mut data = [
///     ResourceMetadata::new(Cursor::new(b"a"), String::from("h_a")).wrap(ResourceId::from("source-a")),
///     ResourceMetadata::new(Cursor::new(b"b"), String::from("h_b")).wrap(ResourceId::from("source-b")),
///     ResourceMetadata::new(Cursor::new(b"c"), String::from("h_c")).wrap(ResourceId::from("source-c")),
/// ].into_iter().collect::<ResourceLoadDataSet>();
///
/// # smol::future::block_on(async {
/// let mut out = vec![];
/// let mut a = data.next().expect("first element should exist");
/// assert_eq!(a.source_id(), &ResourceIdChain::new("source-a"));
/// a.read_to_end(&mut out).await?;
/// assert_eq!(&out, b"a");
///
/// let mut out = vec![];
/// let mut b = data.next().expect("second element should exist");
/// assert_eq!(b.source_id(), &ResourceIdChain::new("source-b"));
/// b.read_to_end(&mut out).await?;
/// assert_eq!(&out, b"b");
///
/// let mut out = vec![];
/// let mut c = data.next().expect("third element should exist");
/// assert_eq!(c.source_id(), &ResourceIdChain::new("source-c"));
/// c.read_to_end(&mut out).await?;
/// assert_eq!(&out, b"c");
///
/// assert!(data.next().is_none());
/// # Ok::<_, std::io::Error>(())
/// # })?;
/// # Ok::<_, std::io::Error>(())
/// ```
#[derive(Educe)]
#[educe(Default)]
pub struct ResourceLoadDataSet {
    current: Option<Pin<Box<ResourceLoadData>>>,
    data: VecDeque<ResourceLoadData>,
}

impl<D: Into<ResourceLoadData>> FromIterator<D> for ResourceLoadDataSet {
    #[inline]
    fn from_iter<T: IntoIterator<Item=D>>(iter: T) -> Self {
        let data = iter.into_iter()
            .map(Into::into)
            .collect();
        Self {
            current: None,
            data,
        }
    }
}

impl Iterator for ResourceLoadDataSet {
    type Item = ResourceLoadData;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.data.pop_front()
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let len = self.data.len();
        (len, Some(len))
    }
}

impl DoubleEndedIterator for ResourceLoadDataSet {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        self.data.pop_back()
    }
}

impl ExactSizeIterator for ResourceLoadDataSet {}
impl FusedIterator for ResourceLoadDataSet {}

impl AsyncRead for ResourceLoadDataSet {
    #[inline]
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        let mut read_count = 0;
        while read_count == 0 && !(self.current.is_none() && self.data.is_empty()) {
            let current = match &mut self.current {
                Some(current) => current,
                None => {
                    let next = self.data.pop_front().unwrap();
                    self.current.insert(Box::pin(next))
                }
            };
            match ready!(current.as_mut().poll_read(cx, buf)) {
                Ok(count) => {
                    read_count = count;
                    if read_count == 0 {
                        self.current.take();
                    }
                },
                result => return Poll::Ready(result),
            }
        }
        Poll::Ready(Ok(read_count))
    }

    #[inline]
    fn poll_read_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
    ) -> Poll<std::io::Result<usize>> {
        let mut read_count = 0;
        while read_count == 0 && !(self.current.is_none() && self.data.is_empty()) {
            let current = match &mut self.current {
                Some(current) => current,
                None => {
                    let next = self.data.pop_front().unwrap();
                    self.current.insert(Box::pin(next))
                }
            };
            match ready!(current.as_mut().poll_read_vectored(cx, bufs)) {
                Ok(count) => {
                    read_count = count;
                    if read_count == 0 {
                        self.current.take();
                    }
                },
                result => return Poll::Ready(result),
            }
        }
        Poll::Ready(Ok(read_count))
    }
}

/// The method by which a resource loader expects its source data to be gathered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResourceLoaderSourceType {
    /// The first source that contains data for the specified [ID](ResourceId) will be used.
    FirstFound,

    /// Aggregate data from all sources that can provide it for the specified [ID](ResourceId).
    All,

    /// No resource sources will be used.
    ///
    /// This is useful for resource loaders that don't rely on data themselves, such as composite
    /// loaders that chain load via other loaders.
    ///
    /// The `data` passed to [`ResourceLoader::load()`] will be a "no-op" that immediately yields
    /// "end-of-file".
    ///
    /// Resources loaded via a virtual loader will not be updated when the data associated with
    /// their ID is updated. They _will_ however still be updated when one of their dependencies
    /// is updated.
    Virtual,
}

/// User-defined interface for loading [Resources][res] from [raw data][rd].
///
/// ResourceLoaders are used to define the behavior for loading and updating [Resources][res] from
/// [raw data][rd]. ResourceLoaders are given to the [ResourceManager][rm] when a [Resource][res]
/// load is requested, and the [ResourceManager][rm] will utilize the ResourceLoader as needed
/// during its lifecycle.
///
/// The [ResourceManager][rm] takes sole ownership of the ResourceLoader, which should be kept in
/// mind when implementing a ResourceLoader. In addition, the [ResourceManager][rm] may call both
/// [ResourceLoader::load()] and [ResourceLoader::update()] multiple times during its lifecycle,
/// so both should be idempotent actions.
///
/// # Examples
///
/// Basic String-based resource loader.
/// ```
/// use async_trait::async_trait;
/// use gtether::resource::{ResourceLoadError, ResourceLoader, ResourceLoadDataSet};
/// use gtether::resource::manager::{ResourceLoadContext, ResourceManager};
/// use smol::prelude::*;
///
/// struct StringLoader;
///
/// #[async_trait]
/// impl ResourceLoader for StringLoader {
///     type Output = String;
///     type Key = ();
///
///     async fn load(
///         &self,
///         mut data: ResourceLoadDataSet,
///         _ctx: &ResourceLoadContext,
///     ) -> Result<Box<String>, ResourceLoadError> {
///         let mut output = String::new();
///         data.read_to_string(&mut output).await?;
///         Ok(Box::new(output))
///     }
///
///     // update() does not need to be implemented if you don't have any custom synchronization logic
///
///     #[inline(always)]
///     fn key(&self) -> Self::Key { () }
/// }
/// ```
///
/// Resource loader that utilizes `Key` due to having different behavior with different loaders.
/// ```
/// use async_trait::async_trait;
/// use gtether::resource::{ResourceLoadError, ResourceLoader, ResourceLoadDataSet};
/// use gtether::resource::manager::{ResourceLoadContext, ResourceManager};
/// use smol::prelude::*;
///
/// #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
/// enum Case {
///     Unchanged,
///     Lower,
///     Upper,
/// }
///
/// struct CasedStringLoader(Case);
///
/// #[async_trait]
/// impl ResourceLoader for CasedStringLoader {
///     type Output = String;
///     // This loader yields different values based on `Case`, so it must use it as the key
///     type Key = Case;
///
///     async fn load(
///         &self,
///         mut data: ResourceLoadDataSet,
///         _ctx: &ResourceLoadContext,
///     ) -> Result<Box<String>, ResourceLoadError> {
///         let mut output = String::new();
///         data.read_to_string(&mut output).await?;
///         let output = match self.0 {
///             Case::Unchanged => output,
///             Case::Lower => output.to_lowercase(),
///             Case::Upper => output.to_uppercase(),
///         };
///         Ok(Box::new(output))
///     }
///
///     #[inline(always)]
///     fn key(&self) -> Self::Key { self.0 }
/// }
/// ```
///
/// [res]: Resource
/// [rd]: ResourceReadData
/// [rm]: manager::ResourceManager
#[async_trait]
pub trait ResourceLoader: Send + Sync + 'static {
    type Output: ?Sized + Send + Sync + 'static;
    type Key: Debug + Clone + PartialEq + Eq + Hash + Send + Sync + 'static;

    /// Load and create a value from [raw data][rd].
    ///
    /// [rd]: ResourceReadData
    async fn load(
        &self,
        data: ResourceLoadDataSet,
        ctx: &ResourceLoadContext,
    ) -> Result<Box<Self::Output>, ResourceLoadError>;

    /// Given a [mutable resource handle][rm], update a resource from a [loaded](Self::load) value.
    ///
    /// The default implementation simply replaces the resource value with the new value, but this
    /// can be overridden to allow e.g. synchronization with other threads (such as updating render
    /// resources between frames).
    ///
    /// [rm]: ResourceMut
    /// [rd]: ResourceReadData
    async fn update(
        &self,
        resource: ResourceMut<Self::Output>,
        new_value: Box<Self::Output>,
    ) {
        resource.replace(new_value);
    }

    fn key(&self) -> Self::Key;

    /// The method that is used to find source data for this resource loader.
    ///
    /// This value should not change once a loader has been handed off to the resource manager.
    /// Changing this value in such a situation (such as with interior mutability) will cause
    /// undefined behavior.
    ///
    /// See [ResourceLoaderSourceType] for more on the available methods.
    ///
    /// The default value is [ResourceLoaderSourceType::FirstFound].
    fn source_type(&self) -> ResourceLoaderSourceType {
        ResourceLoaderSourceType::FirstFound
    }
}

/// Simple [ResourceLoader] that yields the [ID](ResourceLoader) that was used to find data.
///
/// This resource loader is not often useful in practical applications, but can be used in doctests
/// or other such examples where a placeholder resource loader is required.
#[derive(Debug, Default, Copy, Clone)]
pub struct IdentityLoader;

#[async_trait]
impl ResourceLoader for IdentityLoader {
    type Output = ResourceId;
    type Key = ();

    #[inline]
    async fn load(
        &self,
        _data: ResourceLoadDataSet,
        ctx: &ResourceLoadContext,
    ) -> Result<Box<Self::Output>, ResourceLoadError> {
        Ok(Box::new(ctx.key().id()))
    }

    #[inline(always)]
    fn key(&self) -> Self::Key { () }
}

/// Simple [ResourceLoader] that always yield a [ReadError](ResourceLoadError::ReadError).
///
/// This resource loader is not often useful in practical applications, but can be used in doctests
/// or other such examples where a placeholder resource loader is required.
#[derive(Educe)]
#[educe(Default, Debug, Copy, Clone)]
pub struct ErrorLoader<T: ?Sized + Send + Sync + 'static>(#[educe(Debug(ignore))] PhantomData<T>);

#[async_trait]
impl<T: ?Sized + Send + Sync + 'static> ResourceLoader for ErrorLoader<T> {
    type Output = T;
    type Key = ();

    #[inline]
    async fn load(
        &self,
        _data: ResourceLoadDataSet,
        _ctx: &ResourceLoadContext,
    ) -> Result<Box<Self::Output>, ResourceLoadError> {
        Err(ResourceLoadError::from("ErrorLoader"))
    }

    #[inline(always)]
    fn key(&self) -> Self::Key { () }
}

impl ResourceDefaultLoader for ResourceId {
    type Loader = IdentityLoader;

    #[inline]
    fn default_loader() -> Self::Loader {
        IdentityLoader
    }
}

/// Trait used to define a "default" [ResourceLoader] for a resource type.
///
/// Any resource type that implements ResourceDefaultLoader can be loaded via
/// [`ResourceManager::get()`](manager::ResourceManager::get), where the used [ResourceLoader] is
/// automatically determined and created.
///
/// Note that ResourceLoaders created by this trait must be able to do so without any extra
/// arguments.
pub trait ResourceDefaultLoader: Send + Sync + 'static {
    /// The concrete default [ResourceLoader] type.
    type Loader: ResourceLoader<Output=Self>;

    /// Create a default [ResourceLoader] for this resource type.
    fn default_loader() -> Self::Loader;
}

/// Extension trait for defining a [ResourceLoader] that can provide a default value.
///
/// This trait is used with some resource loading [adapters](manager::future::OrLoaderDefault) in
/// order to load a default value for a [resource ID](ResourceId) when no backing data can be found.
#[async_trait]
pub trait ResourceLoaderDefault: ResourceLoader {
    /// Create a new default value using nothing but the [context](ResourceLoadContext).
    async fn load_default(
        &self,
        ctx: &ResourceLoadContext,
    ) -> Result<Box<Self::Output>, ResourceLoadError>;
}

/// Simple [ResourceLoader] that yields the [ID](ResourceLoader) that was used to find data, or
/// `None`.
///
/// This loader functions identically to [IdentityLoader], except it yields IDs wrapped in an
/// `Option<>`, which allows [ResourceLoaderDefault] to be implemented by yielding `None`.
#[derive(Debug, Default, Copy, Clone)]
pub struct MaybeIdentityLoader;

#[async_trait]
impl ResourceLoader for MaybeIdentityLoader {
    type Output = Option<ResourceId>;
    type Key = ();

    #[inline]
    async fn load(
        &self,
        _data: ResourceLoadDataSet,
        ctx: &ResourceLoadContext,
    ) -> Result<Box<Self::Output>, ResourceLoadError> {
        Ok(Box::new(Some(ctx.key().id())))
    }

    #[inline(always)]
    fn key(&self) -> Self::Key { () }
}

#[async_trait]
impl ResourceLoaderDefault for MaybeIdentityLoader {
    #[inline]
    async fn load_default(
        &self,
        _ctx: &ResourceLoadContext,
    ) -> Result<Box<Self::Output>, ResourceLoadError> {
        Ok(Box::new(None))
    }
}

/// Type-erased fully qualified [Resource] key.
///
/// In contrast to a [ResourceId], this key also identifies the [ResourceLoader] used to load the
/// resource.
pub trait ResKey: Any + Debug + Send + Sync + 'static {
    /// Resource's [ID](ResourceId).
    fn id(&self) -> ResourceId;

    /// The type information of the [ResourceLoader] used to the load the resource.
    fn loader_type(&self) -> TypeId;

    /// A cached hash of the key.
    ///
    /// In `dyn ResKey` form, the key is type-erased, so this can be used to still provide a [Hash]
    /// implementation.
    fn key_hash(&self) -> u64;

    /// Equality comparison for two `dyn ResKey` items.
    ///
    /// This allows [PartialEq] to be implemented for `dyn ResKey`.
    fn eq_dyn(&self, other: &dyn ResKey) -> bool;

    /// Create a boxed form of `dyn ResKey`.
    fn to_box(&self) -> Box<dyn ResKey>;
}

impl PartialEq for dyn ResKey {
    #[inline(always)]
    fn eq(&self, other: &Self) -> bool {
        self.eq_dyn(other)
    }
}

impl Eq for dyn ResKey {}

impl Hash for dyn ResKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id().hash(state);
        self.loader_type().hash(state);
        self.key_hash().hash(state);
    }
}

impl AsRef<dyn ResKey> for dyn ResKey {
    #[inline(always)]
    fn as_ref(&self) -> &dyn ResKey {
        self
    }
}

impl Clone for Box<dyn ResKey> {
    #[inline(always)]
    fn clone(&self) -> Self {
        self.to_box()
    }
}

impl dyn ResKey {
    /// Attempt to typecast the `dyn ResKey`'s loader key.
    ///
    /// If the underlying value matches the requested type, yields it typecasted. Otherwise, yields
    /// `None`.
    #[inline]
    pub fn try_key<L>(&self) -> Option<&L::Key>
    where
        L: ?Sized + ResourceLoader,
    {
        (self as &dyn Any)
            .downcast_ref::<ResKeyTyped<L>>()
            .map(|k| &k.key)
    }
}

#[derive(Educe, Eq, Hash)]
#[educe(Clone, PartialEq)]
struct ResKeyTyped<L: ?Sized + ResourceLoader> {
    id: ResourceId,
    key: L::Key,
    key_hash: u64,
}

impl<L: ?Sized + ResourceLoader> Debug for ResKeyTyped<L> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResKeyTyped")
            .field("id", &self.id.as_str())
            .field("loader_type", &TypeId::of::<L>())
            .field("key", &self.key)
            .field("key_hash", &self.key_hash)
            .finish()
    }
}

impl<L: ?Sized + ResourceLoader> PartialEq<dyn ResKey> for ResKeyTyped<L> {
    fn eq(&self, other: &dyn ResKey) -> bool {
        if let Some(other) = (other as &dyn Any).downcast_ref::<Self>() {
            <Self as PartialEq<Self>>::eq(self, other)
        } else {
            false
        }
    }
}

impl<L: ?Sized + ResourceLoader> AsRef<dyn ResKey> for ResKeyTyped<L> {
    #[inline(always)]
    fn as_ref(&self) -> &dyn ResKey {
        self
    }
}

impl<L: ?Sized + ResourceLoader> ResKey for ResKeyTyped<L> {
    #[inline(always)]
    fn id(&self) -> ResourceId {
        self.id
    }

    #[inline(always)]
    fn loader_type(&self) -> TypeId {
        TypeId::of::<L>()
    }

    #[inline(always)]
    fn key_hash(&self) -> u64 {
        self.key_hash
    }

    #[inline(always)]
    fn eq_dyn(&self, other: &dyn ResKey) -> bool {
        self.eq(other)
    }

    #[inline(always)]
    fn to_box(&self) -> Box<dyn ResKey> {
        Box::new(self.clone())
    }
}

pub type BoxedResKey = Box<dyn ResKey>;

impl<L: ?Sized + ResourceLoader> From<ResKeyTyped<L>> for BoxedResKey {
    #[inline(always)]
    fn from(value: ResKeyTyped<L>) -> Self {
        Box::new(value)
    }
}

impl<L: ?Sized + ResourceLoader> From<(ResourceId, &L)> for BoxedResKey {
    #[inline(always)]
    fn from(pair: (ResourceId, &L)) -> Self {
        res_key(pair.0, pair.1)
    }
}

impl From<&dyn ResKey> for BoxedResKey {
    #[inline(always)]
    fn from(value: &dyn ResKey) -> Self {
        value.to_box()
    }
}

impl From<&BoxedResKey> for BoxedResKey {
    #[inline(always)]
    fn from(value: &BoxedResKey) -> Self {
        value.clone()
    }
}

/// Create a [ResKey] from a [ResourceId] and a [ResourceLoader] reference.
pub fn res_key<L>(id: impl Into<ResourceId>, loader: &L) -> BoxedResKey
where
    L: ?Sized + ResourceLoader,
{
    // Use a static RandomState to ensure hashing is consistent across a program's execution.
    // This is required in order for PartialEq/Hash implementations to be consistent
    static RANDOM_STATE: LazyLock<RandomState> = LazyLock::new(RandomState::new);
    let id = id.into();
    let key = loader.key();
    let key_hash = RANDOM_STATE.hash_one(&key);
    Box::new(ResKeyTyped::<L> {
        id,
        key,
        key_hash,
    })
}

#[cfg(test)]
mod tests {
    use super::manager::tests::*;
    use super::*;

    use macro_rules_attribute::apply;
    use rstest::rstest;
    use smol_macros::test as smol_test;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use test_log::test as test_log;

    #[rstest]
    #[test_attr(test_log(apply(smol_test)))]
    async fn test_update_callback(
        test_resource_ctx: TestResourceContext<1>,
    ) {
        test_resource_ctx.data_maps[0].lock().insert("key", b"value", "h_value");

        let resource = test_resource_ctx.manager.get_with_loader("key", TestResLoader::new("key")).await
            .expect("Resource should load");

        let updated = Arc::new(AtomicBool::new(false));
        let updated_cb = updated.clone();

        resource.attach_update_callback(move |_| {
            let updated_cb = updated_cb.clone();
            async move {
                updated_cb.store(true, Ordering::Relaxed);
                true
            }
        }).await;

        let key = res_key("key", &TestResLoader::new("key"));
        test_resource_ctx.data_maps[0].lock().insert("key", b"new_value", "h_new_value");
        timeout(
            |ctx| async {
                let ctx = ctx;
                ctx.set_current(format!("sync-update-{key:?}"));
                test_resource_ctx.manager.test_ctx().sync_update.wait_count(&key, 1).await;
            },
            Duration::from_millis(200),
        ).await;

        assert_eq!(updated.load(Ordering::Relaxed), true);
    }
}