use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use ordermap::OrderMap;
use std::sync::Arc;
use tracing::trace;

use crate::resource::id::{ResourceId, ResourceIdIndexedExt, ResourceIdSelection};
use crate::resource::source::{ResourceMetadataResult, ResourceSource};
use crate::resource::watcher::{ResourceWatcher, ResourceWatcherConfiguration, ResourceWatcherSingleChannelCore, ResourceWatcherSingleChannelReceiver};
use crate::resource::{ResourceLoadError, ResourceLoaderSourceType};

pub(in crate::resource) struct Sources {
    watcher: Arc<ResourceWatcher>,
    sources: OrderMap<ResourceId, Box<dyn ResourceSource>>,
}

impl Sources {
    #[inline]
    pub fn new(
        iter: impl IntoIterator<Item=(ResourceId, Box<dyn ResourceSource>)>
    ) -> (Self, ResourceWatcherSingleChannelReceiver) {
        let (watcher_core, receiver) = ResourceWatcherSingleChannelCore::new();
        let watcher = Arc::new(ResourceWatcher::new(watcher_core));

        let mut sources = OrderMap::from_iter(iter);
        for source in sources.values_mut() {
            source.set_watcher(Some(watcher.clone()));
        }

        let sources = Self {
            watcher,
            sources,
        };

        (sources, receiver)
    }

    pub async fn watch(&self, id: ResourceId) {
        trace!(?id, "Watching resource ID");
        self.watcher.watch(id).await;
    }

    #[allow(unused)]
    pub async fn watch_bulk(&self, ids: impl IntoIterator<Item=ResourceId>) {
        let mut futures = ids.into_iter()
            .map(|id| self.watch(id))
            .collect::<FuturesUnordered<_>>();
        while let Some(_) = futures.next().await {}
    }

    pub async fn unwatch(&self, id: ResourceId) {
        trace!(?id, "UN-Watching resource ID");
        self.watcher.unwatch(id).await;
    }

    pub async fn unwatch_bulk(&self, ids: impl IntoIterator<Item=ResourceId>) {
        let mut futures = ids.into_iter()
            .map(|id| self.unwatch(id))
            .collect::<FuturesUnordered<_>>();
        while let Some(_) = futures.next().await {}
    }

    pub async fn find_data(
        &self,
        id: ResourceId,
        src_type: ResourceLoaderSourceType,
        selection: ResourceIdSelection,
    ) -> ResourceMetadataResult {
        let mut output = vec![];
        let select = selection.to_slice();
        let iter = self.sources.iter_id_select(select)?;
        for (sub_select, _, src_id, source) in iter {
            match source.find_data(id, src_type, sub_select).await {
                Ok(metadata) => {
                    output.extend(
                        metadata.into_iter()
                            .map(|metadata| metadata.wrap(src_id))
                    );
                    match src_type {
                        ResourceLoaderSourceType::FirstFound => return Ok(output),
                        ResourceLoaderSourceType::Virtual => return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "cannot yield data for virtual source type",
                        ).into()),
                    }
                },
                Err(ResourceLoadError::NotFound(_)) => {},
                Err(e) => return Err(e),
            }
        }
        Err(ResourceLoadError::NotFound(id))
    }
}