//! Logic related to loading raw resource data from user-defined sources.
//!
//! [ResourceSources][rs] are responsible for two main actions: providing [raw data][rd] in the form
//! of async data streams, and alerting upstream resource management when the underlying data they
//! are responsible for changes. The latter is done via [sources][rs] "watching" certain [ids][rp],
//! so that when the data for said [id][rp] changes - i.e. due to a file being modified or a remote
//! data source updating itself - the [source][rs] can notify upstream of said changes.
//!
//! [ResourceSources][rs] can be layered, with one source containing many others. In order to
//! facilitate this, sources use chained [IDs](ResourceIdChain) to represent what source any given
//! [raw data](ResourceReadData) came from.
//!
//! This module contains several pre-defined sources to use, covering cases such as sourcing from
//! static application data, or utility layers such as combining multiple sub-sources under one
//! sub-source.
//!
//! # Implementing a custom source
//!
//! All custom sources need to implement the async [ResourceSource::find_data()] method, which
//! yields [ResourceMetadata] about any raw data the source can provide. This method is not expected
//! to yield the raw data directly, but it will return a [handle](ResourceDataHandle) that can be
//! used to retrieve the raw data after the metadata has been inspected.
//!
//! If a given source does not have data for a given [id][rp], it is expected to output an `Err`
//! wrapping [ResourceLoadError::NotFound].
//!
//! Resource sources are also expected to keep a reference to a [ResourceWatcher], which they will
//! use to notify about any changes to the raw data they own.
//!
//! An example of a bare minimum source that simply yields the given id as raw bytes:
//! ```
//! use async_trait::async_trait;
//! use gtether::resource::ResourceLoaderSourceType;
//! use gtether::resource::id::{ResourceId, ResourceIdSelectSlice};
//! use gtether::resource::source::{ResourceMetadata, ResourceMetadataResult, ResourceSource};
//! use gtether::resource::watcher::ResourceWatcher;
//! use parking_lot::Mutex;
//! use smol::io::Cursor;
//! use std::sync::Arc;
//!
//! struct ReflectingSource {}
//!
//! #[async_trait]
//! impl ResourceSource for ReflectingSource {
//!     async fn find_data(
//!         &self,
//!         id: ResourceId,
//!         _src_type: ResourceLoaderSourceType,
//!         _src_select: ResourceIdSelectSlice<'_>,
//!     ) -> ResourceMetadataResult {
//!         Ok(vec![ResourceMetadata::new(
//!             Box::new(Cursor::new(id.to_string().into_bytes())),
//!             // The hash can simply be the ID, since the value won't change for the same ID
//!             id.to_string().clone(),
//!         )])
//!     }
//!
//!     fn set_watcher(&self, watcher: Option<Arc<ResourceWatcher>>) {
//!         // There is no actual raw data, so we can ignore the watcher
//!         // Normally, even in a source that contains constant data, you would want to notify any
//!         // old watcher that data has been removed and any new watcher that data has been added.
//!     }
//! }
//! ```
//!
//! <div class="warning">
//!
//! Note that implementations of [ResourceSource] must use the [async_trait] attribute macro. See
//! that crate for why this is needed.
//!
//! </div>
//!
//! # Implementing a middleware source
//!
//! Sometimes it may be useful to implement a middleware source, e.g. when extending the behavior of
//! another source. In this case, some extra logic may need to be implemented.
//!
//! Example wrapping a single sub-source:
//! ```
//! use ahash::HashSet;
//! use async_trait::async_trait;
//! use gtether::resource::ResourceLoaderSourceType;
//! use gtether::resource::id::{ResourceId, ResourceIdSelectSlice};
//! use gtether::resource::source::{ResourceSource, ResourceMetadataResult};
//! use gtether::resource::watcher::ResourceWatcher;
//! use std::sync::Arc;
//!
//! struct WrapperSource<S: ResourceSource> {
//!     inner: S,
//! }
//!
//! #[async_trait]
//! impl<S: ResourceSource> ResourceSource for WrapperSource<S> {
//!     async fn find_data(
//!         &self,
//!         id: ResourceId,
//!         src_type: ResourceLoaderSourceType,
//!         src_select: ResourceIdSelectSlice<'_>,
//!     ) -> ResourceMetadataResult {
//!         // Do any custom wrapper logic
//!         let result = self.inner.find_data(id, src_type, src_select).await;
//!         // Possibly modify result if necessary
//!         result
//!     }
//!
//!     fn set_watcher(&self, watcher: Option<Arc<ResourceWatcher>>) {
//!         self.inner.set_watcher(watcher);
//!     }
//! }
//! ```
//!
//! If wrapping multiple other sources, it is necessary to maintain [source IDs](self#source-ids)
//! for each sub-source, in order to distinguish between nested sources. Any metadata results need
//! to be wrapped with the relevant source ID.
//!
//! Example using source IDs with multiple sub-sources (this example uses
//! [OrderMap](ordermap::OrderMap) to keep track of source IDs):
//! ```
//! use async_trait::async_trait;
//! use gtether::resource::id::{ResourceId, ResourceIdIndexedExt, ResourceIdSelectSlice};
//! use gtether::resource::{ResourceLoadError, ResourceLoaderSourceType};
//! use gtether::resource::source::{ResourceMetadata, ResourceMetadataAggregate, ResourceMetadataResult, ResourceSource};
//! use ordermap::OrderMap;
//! use std::collections::HashMap;
//! use std::sync::Arc;
//!
//! use gtether::resource::watcher::ResourceWatcher;
//!
//! struct MultiSource<S: ResourceSource> {
//!     sources: OrderMap<ResourceId, S>,
//! }
//!
//! #[async_trait]
//! impl<S: ResourceSource> ResourceSource for MultiSource<S> {
//!     async fn find_data(
//!         &self,
//!         id: ResourceId,
//!         src_type: ResourceLoaderSourceType,
//!         src_select: ResourceIdSelectSlice<'_>
//!     ) -> ResourceMetadataResult {
//!         let mut output = vec![];
//!         // .iter_id_select() does the heavy lifting around iterating over a selection of IDs
//!         for (sub_select, _, src_id, source) in self.sources.iter_id_select(src_select)? {
//!             match source.find_data(id, src_type, sub_select).await {
//!                 Ok(metadata) => {
//!                     let metadata = metadata.into_iter()
//!                         // IMPORTANT: wrap the metadata with the appropriate sub-ID
//!                         .map(|m| m.wrap(src_id));
//!                     // ::aggregate() does the heavy lifting around aggregating metadata
//!                     match ResourceMetadata::aggregate(output, metadata, src_type) {
//!                         ResourceMetadataAggregate::Yield(result) => return result,
//!                         ResourceMetadataAggregate::Continue(aggregate) => {
//!                             output = aggregate;
//!                         },
//!                     }
//!                 },
//!                 Err(ResourceLoadError::NotFound(_)) => {},
//!                 Err(e) => return Err(e),
//!             }
//!         }
//!         if output.is_empty() {
//!             Err(ResourceLoadError::NotFound(id))
//!         } else {
//!             Ok(output)
//!         }
//!     }
//!
//!     fn set_watcher(&self, watcher: Option<Arc<ResourceWatcher>>) {
//!         // This ensures watcher updates are batched. See .lock_updates() for more
//!         let _update_lock = watcher.as_ref().map(|w| w.lock_updates());
//!         for source in self.sources.values() {
//!             source.set_watcher(watcher.clone());
//!         }
//!     }
//! }
//! ```
//! (This example is effectively what the [ResourceSourceList](list::ResourceSourceList) source is)
//!
//! Some notes on the above example:
//!  * [`ResourceIdIndexedExt::iter_id_select()`](super::id::ResourceIdIndexedExt::iter_id_select)
//!    does a lot of heavy lifting for determining which sub-sources need to be iterated over when
//!    selecting via [ResourceIdSelectSlice]. See [ResourceIdIndexed](super::id::ResourceIdIndexed)
//!    for more details, including what data structures implement it or how to implement it yourself.
//!  * [`ResourceMetadata::aggregate()`] does the heavy lifting around aggregating metadata; in
//!    particular it determines whether the metadata should be aggregated or yielded, based on the
//!    [ResourceLoaderSourceType]. See that method for more details.
//!
//! # Data Hashing
//!
//! Resource management uses hashing to identify raw data in a compact way. These hashes are used
//! for many parts of the resource management lifecycle, including determining if a notified update
//! can be ignored (i.e. if hashes match), or even for middleware caching (e.g. for a middleware
//! source that caches remote data on-disk to prevent repeated downloads).
//!
//! It is highly recommended that a consistent hashing scheme is kept across all sources that are
//! used. If two sources use a different hashing scheme for the same data, then that data will be
//! treated as two separate sets of data, one from each source, which can cause caching to not
//! function as well as it should.
//!
//! All pre-provided sources that this module provides use SHA256 hashing, encoded using base64 to
//! turn it into a String. At this point in time, there are no ways to tell these sources to use a
//! different hashing scheme, so it is recommended that all user-defined sources also use SHA256
//! with base64 encoding, unless all of your sources are custom, and you can ensure they use the
//! same hashing scheme.
//!
//! # Source IDs
//!
//! Sources are identified using a [ResourceIdChain], which specifies the full generational
//! relationship of that source. Sources do not inherently know what their ID is, and it is the
//! responsibility of the containing structure or source to keep track of it.
//!
//! For example, given the tree of sources `A -> B -> C`, where `A` contains source `B` and `B`
//! contains source `C`, `B` keeps track of the ID "C", and `A` keeps track of the ID "B". When `B`
//! is given metadata by `C`, it wraps that metadata with the ID "C". The same occurs for metadata
//! `A` receives from `B`. At the very top level, the internal resource management system keeps
//! track of the top-level ID.
//!
//! [rs]: ResourceSource
//! [rp]: ResourceId

use async_trait::async_trait;
use educe::Educe;
use smol::io::AsyncRead;
use std::sync::Arc;

use crate::resource::id::{ResourceId, ResourceIdChain, ResourceIdSelectSlice};
use crate::resource::watcher::ResourceWatcher;
use crate::resource::{ResourceLoadError, ResourceLoaderSourceType, ResourceReadData};

pub mod constant;
pub mod dynamic;
pub mod fs;
pub mod list;

/// Handle that can load [raw data](ResourceReadData) on demand.
///
/// This allows e.g. networked resource sources to provide the data stream only after the metadata
/// has been queried.
#[async_trait]
pub trait ResourceDataHandle: Send + Sync + 'static {
    /// Acquire the [raw data](ResourceReadData) stream.
    async fn load(self: Box<Self>) -> ResourceReadData;
}

#[async_trait]
impl<R> ResourceDataHandle for R
where
    R: AsyncRead + Unpin + Send + Sync + 'static
{
    #[inline]
    async fn load(self: Box<Self>) -> ResourceReadData {
        self
    }
}

/// Metadata about raw resource data.
///
/// This is a lightweight struct that provides an introspective on the resource data, allowing the
/// loading mechanisms to determine whether they want to continue with the more heavyweight loading
/// process.
#[derive(Educe)]
#[educe(Debug)]
pub struct ResourceMetadata {
    #[educe(Debug(ignore))]
    pub(crate) data_handle: Box<dyn ResourceDataHandle>,
    pub(crate) hash: String,
    #[educe(Debug(method(std::fmt::Display::fmt)))]
    pub(crate) source_id: ResourceIdChain,
}

impl ResourceMetadata {
    /// Create ResourceMetadata from raw data.
    ///
    /// It is recommended to use a SHA256 hash of the data as the hash. See
    /// [module-level documentation][mod] for more.
    ///
    /// [mod]: super::source#data-hashing
    pub fn new(data_handle: impl ResourceDataHandle, hash: String) -> Self {
        Self {
            data_handle: Box::new(data_handle),
            hash,
            source_id: ResourceIdChain::default(),
        }
    }

    /// Wrap this ResourceData with another [source ID](super::source#source-ids).
    ///
    /// The resulting ResourceData will use the given [source ID](super::source#source-ids) as its
    /// top-level ID in [ResourceIdChain].
    #[inline]
    pub fn wrap(mut self, src_id: ResourceId) -> Self {
        self.source_id.push_parent(src_id);
        self
    }

    /// Acquire the [raw data](ResourceReadData) stream from the internal [handle](ResourceDataHandle).
    #[inline]
    pub async fn load(self) -> ResourceReadData {
        self.data_handle.load().await
    }

    /// Helper method to aggregate metadata from sub-sources.
    ///
    /// Returns a result that determines whether aggregation should continue or immediately yield.
    pub fn aggregate(
        mut total_metadata: Vec<ResourceMetadata>,
        new_metadata: impl IntoIterator<Item=ResourceMetadata>,
        src_type: ResourceLoaderSourceType,
    ) -> ResourceMetadataAggregate {
        total_metadata.extend(new_metadata.into_iter());
        match src_type {
            ResourceLoaderSourceType::FirstFound => ResourceMetadataAggregate::Yield(Ok(total_metadata)),
            ResourceLoaderSourceType::All => ResourceMetadataAggregate::Continue(total_metadata),
            ResourceLoaderSourceType::Virtual => ResourceMetadataAggregate::Yield(Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "cannot yield data for virtual source type",
            ).into())),
        }
    }
}

pub type ResourceMetadataResult = Result<Vec<ResourceMetadata>, ResourceLoadError>;

/// Whether an aggregation should continue or immediately yield.
pub enum ResourceMetadataAggregate {
    /// This result should be immediately yielded.
    Yield(ResourceMetadataResult),

    /// Aggregation can continue.
    Continue(Vec<ResourceMetadata>),
}

/// Update type for [ResourceUpdaters](ResourceUpdaterTrait).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceUpdate {
    /// A resource was removed, and is no longer available.
    Removed(String),

    /// A resource was removed multiple times with different hashes.
    ///
    /// This kind of update is not usually directly generated, but instead created via merging bulk
    /// updates.
    MultiRemoved,

    /// A resource was added with the specified [hash](super::source#data-hashing).
    ///
    /// This takes priority over any "remove" updates.
    Added(String),

    /// A resource was added multiple times with different hashes.
    ///
    /// This takes priority over any "remove" updates.
    ///
    /// This kind of update is not usually directly generated, but instead created via merging bulk
    /// updates.
    MultiAdded,
}

/// User-defined source of [raw resource data][rd].
///
/// See [module-level][mod] docs for more details.
///
/// [rd]: ResourceReadData
/// [mod]: super::source
#[async_trait]
pub trait ResourceSource: Send + Sync + 'static {
    /// Given an [id](ResourceId), attempt to find [metadata](ResourceMetadata) associated with it.
    async fn find_data(
        &self,
        id: ResourceId,
        src_type: ResourceLoaderSourceType,
        src_select: ResourceIdSelectSlice<'_>,
    ) -> ResourceMetadataResult;

    /// Set the watcher that should be used by this source.
    ///
    /// If this source contains data that is actively being watched by the new watcher, it should
    /// immediately notify the new watcher of that data as if it was added. Similarly, if there is
    /// already a watcher that is being replaced, any data that is actively watched by the old
    /// watcher should be notified to said old watcher that it is being removed.
    fn set_watcher(&self, watcher: Option<Arc<ResourceWatcher>>);
}

#[async_trait]
impl<S: ResourceSource + ?Sized> ResourceSource for Box<S> {
    #[inline(always)]
    async fn find_data(
        &self,
        id: ResourceId,
        src_type: ResourceLoaderSourceType,
        src_select: ResourceIdSelectSlice<'_>,
    ) -> ResourceMetadataResult {
        (**self).find_data(id, src_type, src_select).await
    }

    #[inline(always)]
    fn set_watcher(&self, watcher: Option<Arc<ResourceWatcher>>) {
        (**self).set_watcher(watcher)
    }
}