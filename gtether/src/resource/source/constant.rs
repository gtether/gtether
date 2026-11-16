use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;

use crate::resource::id::{ResourceId, ResourceIdSelectSlice};
use crate::resource::source::{ResourceMetadata, ResourceMetadataResult, ResourceSource, ResourceUpdate};
use crate::resource::watcher::ResourceWatcher;
use crate::resource::{ResourceLoadError, ResourceLoaderSourceType};

/// [ResourceSource][rs] that contains static global data.
///
/// This source contains static byte data references, that never change. This is useful for
/// embedding resource data in built binaries, and can often be used for defaults or error-condition
/// resources if proper resource data can't be found or loaded.
///
/// [rs]: ResourceSource
pub struct ConstantResourceSource {
    raw: HashMap<ResourceId, (&'static [u8], String)>,
    watcher: Mutex<Option<Arc<ResourceWatcher>>>,
}

impl ConstantResourceSource {
    /// Create a new ConstantResourceSource from a pre-built hashmap of static data.
    ///
    /// The values of the hashmap are expected to be pairs of static data references and string
    /// hashes. See the [source module-level documentation][smod] for more info on hashing.
    ///
    /// It is recommended to instead use [Self::builder()] to create new ConstantResourceSources.
    ///
    /// [smod]: super#data-hashing
    #[inline]
    pub fn new(raw: HashMap<ResourceId, (&'static [u8], String)>) -> Self {
        Self {
            raw,
            watcher: Mutex::new(None),
        }
    }

    /// Create a ConstantResourceSourceBuilder, used to build a ConstantResourceSource.
    ///
    /// This is the recommended way to create ConstantResourceSources.
    #[inline]
    pub fn builder() -> ConstantResourceSourceBuilder {
        ConstantResourceSourceBuilder::new()
    }
}

#[async_trait]
impl ResourceSource for ConstantResourceSource {
    async fn find_data(
        &self,
        id: ResourceId,
        _src_type: ResourceLoaderSourceType,
        _select: ResourceIdSelectSlice<'_>,
    ) -> ResourceMetadataResult {
        if let Some((data, hash)) = self.raw.get(&id) {
            Ok(vec![ResourceMetadata::new(*data, hash.clone())])
        } else {
            Err(ResourceLoadError::NotFound(id))
        }
    }

    fn set_watcher(&self, watcher: Option<Arc<ResourceWatcher>>) {
        let mut watcher_lock = self.watcher.lock();

        if let Some(old_watcher) = watcher_lock.take() {
            let watched_ids = old_watcher.watched_ids();
            let updates = watched_ids.into_iter()
                .filter_map(|id| {
                    let (_, hash) = self.raw.get(&id)?;
                    Some((id, ResourceUpdate::Removed(hash.clone())))
                });
            old_watcher.notify_bulk_update(updates);
        }

        if let Some(new_watcher) = watcher.as_ref() {
            let watched_ids = new_watcher.watched_ids();
            let updates = watched_ids.into_iter()
                .filter_map(|id| {
                    let (_, hash) = self.raw.get(&id)?;
                    Some((id, ResourceUpdate::Added(hash.clone())))
                });
            new_watcher.notify_bulk_update(updates);
        }
        *watcher_lock = watcher;
    }
}

/// Builder pattern for [ConstantResourceSources][crs].
///
/// This builder allows defining static data for individual resources at a time, using
/// [ConstantResourceSource::resource()].
///
/// [crs]: ConstantResourceSource
pub struct ConstantResourceSourceBuilder {
    raw: HashMap<ResourceId, (&'static [u8], String)>,
}

impl ConstantResourceSourceBuilder {
    /// Create a new builder.
    ///
    /// The recommended way to create new builders is to use [ConstantResourceSource::builder()].
    #[inline]
    pub fn new() -> Self {
        Self {
            raw: HashMap::new(),
        }
    }

    /// Define an individual resource's static data.
    #[inline]
    pub fn resource(mut self, id: impl Into<ResourceId>, data: &'static [u8]) -> Self {
        let hash = STANDARD.encode(&Sha256::digest(data));
        self.raw.insert(id.into(), (data, hash));
        self
    }

    #[inline]
    pub fn build(self) -> ConstantResourceSource {
        ConstantResourceSource::new(self.raw)
    }
}