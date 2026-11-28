//! [ResourceSource] that dynamically wraps a changing set of sub-sources.
//!
//! The [ResourceSourceDynamic] found in this module allows dynamically changing the set of resource
//! sources at runtime. This is useful for when e.g. a user connects to a server that provides its
//! own resources, or otherwise interacts in a way that changes the set of resource sources.
//!
//! Mutating the sources of a [ResourceSourceDynamic] occurs through the cheaply cloneable [handle]
//! that can be [retrieved from a dynamic source](ResourceSourceDynamic::handle).

use async_trait::async_trait;
use educe::Educe;
use ordermap::OrderMap;
use ouroboros::self_referencing;
use parking_lot::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::ops::Deref;
use std::sync::Arc;

use crate::resource::id::{ResourceId, ResourceIdIndexedExt, ResourceIdSelectSlice};
use crate::resource::source::{ResourceMetadata, ResourceMetadataAggregate, ResourceMetadataResult, ResourceSource};
use crate::resource::watcher::{ResourceWatcher, ResourceWatcherUpdateLock};
use crate::resource::{ResourceLoadError, ResourceLoaderSourceType};

struct ResourceSourceDynamicState<S> {
    data: RwLock<OrderMap<ResourceId, S>>,
    watcher: RwLock<Option<Arc<ResourceWatcher>>>,
}

/// Read guard for [ResourceSourceDynamic].
///
/// Provides a read-only dereference to the [`OrderMap`] of children sources.
pub struct ResourceSourceDynamicReadGuard<'a, S>(RwLockReadGuard<'a, OrderMap<ResourceId, S>>);

impl<'a, S> Deref for ResourceSourceDynamicReadGuard<'a, S> {
    type Target = OrderMap<ResourceId, S>;

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        &*self.0
    }
}

#[self_referencing]
struct ResourceSourceDynamicWriteGuardInner<'a, S> {
    data: RwLockWriteGuard<'a, OrderMap<ResourceId, S>>,
    watcher: RwLockReadGuard<'a, Option<Arc<ResourceWatcher>>>,
    #[borrows(watcher)]
    #[covariant]
    #[allow(unused)]
    update_lock: Option<ResourceWatcherUpdateLock<'this>>,
}

/// Write guard for [ResourceSourceDynamic].
///
/// In addition to providing a read-only dereference to the [`OrderMap`] of children sources, this
/// guard also provides specific `mut` methods for inserting, pushing, and removing children.
pub struct ResourceSourceDynamicWriteGuard<'a, S>(ResourceSourceDynamicWriteGuardInner<'a, S>);

impl<'a, S> Deref for ResourceSourceDynamicWriteGuard<'a, S> {
    type Target = OrderMap<ResourceId, S>;

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        &**self.0.borrow_data()
    }
}

impl<'a, S: ResourceSource> ResourceSourceDynamicWriteGuard<'a, S> {
    fn new(
        data: RwLockWriteGuard<'a, OrderMap<ResourceId, S>>,
        watcher: RwLockReadGuard<'a, Option<Arc<ResourceWatcher>>>,
    ) -> Self {
        Self(ResourceSourceDynamicWriteGuardInnerBuilder {
            data,
            watcher,
            update_lock_builder: |watcher| {
                watcher.as_ref().map(|w| w.lock_updates())
            },
        }.build())
    }

    /// Inserts a source at position `idx`, shifting all sources after it to the right.
    ///
    /// If a source already exists with the given ID, it will be replaced with the new source, and
    /// moved to the given `idx`.
    ///
    /// See also: [`OrderMap::insert_before()`].
    ///
    /// # Panics
    ///
    /// Panics if `idx` > `len`.
    pub fn insert(
        &mut self,
        idx: usize,
        src_id: impl Into<ResourceId>,
        source: S,
    ) -> Option<S> {
        let src_id = src_id.into();
        self.0.with_mut(|fields| {
            let (idx, old_value) = fields.data.insert_before(idx, src_id, source);
            fields.data[idx].set_watcher((**fields.watcher).clone());
            if let Some(old_value) = &old_value {
                old_value.set_watcher(None);
            }
            old_value
        })
    }

    /// Appends a source to the back of the collection.
    ///
    /// If a source already exists with the given ID, it will be removed first.
    ///
    /// See also: [`OrderMap::insert_before()`].
    #[inline]
    pub fn push(
        &mut self,
        src_id: impl Into<ResourceId>,
        source: S,
    ) -> Option<S> {
        let src_id = src_id.into();
        self.0.with_mut(|fields| {
            let len = fields.data.len();
            let (idx, old_value) = fields.data.insert_before(len, src_id, source);
            fields.data[idx].set_watcher((**fields.watcher).clone());
            if let Some(old_value) = &old_value {
                old_value.set_watcher(None);
            }
            old_value
        })
    }

    /// Removes the source at position `idx`, shifting all sources after it to the left.
    ///
    /// Returns both the source and it's ID.
    ///
    /// See also: [`OrderMap::remove_index()`].
    ///
    /// # Panics
    ///
    /// Panics if `idx` is out of bounds.
    pub fn remove(&mut self, idx: usize) -> (ResourceId, S) {
        self.0.with_mut(|fields| {
            let (src_id, source) = fields.data.remove_index(idx)
                .expect("index out of bounds");
            source.set_watcher(None);
            (src_id, source)
        })
    }

    /// Removes the source specified by `src_id` (if it exists), shifting all sources after it to
    /// the left.
    ///
    /// Returns both the source and it's ID.
    ///
    /// See also: [`OrderMap::remove()`].
    pub fn remove_by_id(&mut self, src_id: impl Into<ResourceId>) -> Option<(ResourceId, S)> {
        let src_id = src_id.into();
        self.0.with_mut(|fields| {
            let source = fields.data.remove(&src_id)?;
            source.set_watcher(None);
            Some((src_id, source))
        })
    }
}

impl<'a> ResourceSourceDynamicWriteGuard<'a, Box<dyn ResourceSource>> {
    /// Inserts a source dynamically.
    ///
    /// See [`Self::insert()`] for more.
    #[inline]
    pub fn insert_dyn(
        &mut self,
        idx: usize,
        src_id: impl Into<ResourceId>,
        source: impl ResourceSource,
    ) -> Option<Box<dyn ResourceSource>> {
        self.insert(idx, src_id, Box::new(source))
    }

    /// Appends a source dynamically.
    ///
    /// See [`Self::push()`] for more.
    #[inline]
    pub fn push_dyn(
        &mut self,
        src_id: impl Into<ResourceId>,
        source: impl ResourceSource,
    ) -> Option<Box<dyn ResourceSource>> {
        self.push(src_id, Box::new(source))
    }
}

/// Handle to a [ResourceSourceDynamic] that allows modification of the children resource sources.
///
/// Use the
/// [`read()`](ResourceSourceDynamicHandle::read)/[`write()`](ResourceSourceDynamicHandle::write)
/// methods to get actual access to the resource sources.
///
/// This handle is cheaply cloneable (it just clones the `Arc<>` it wraps).
#[derive(Educe)]
#[educe(Clone)]
pub struct ResourceSourceDynamicHandle<S: ResourceSource>(Arc<ResourceSourceDynamicState<S>>);

impl<S: ResourceSource> ResourceSourceDynamicHandle<S> {
    /// Get read access to the children resource sources.
    #[inline]
    pub fn read(&self) -> ResourceSourceDynamicReadGuard<'_, S> {
        ResourceSourceDynamicReadGuard(self.0.data.read())
    }

    /// Get write access to the children resource sources.
    ///
    /// See [ResourceSourceDynamicWriteGuard] for specialized insert/push/remove methods.
    #[inline]
    pub fn write(&self) -> ResourceSourceDynamicWriteGuard<'_, S> {
        ResourceSourceDynamicWriteGuard::new(
            self.0.data.write(),
            self.0.watcher.read(),
        )
    }
}

/// [ResourceSource] that contains a dynamic sub-set of resource sources.
///
/// See [module-level](super::dynamic) documentation for more.
///
/// ```
/// use gtether::resource::source::dynamic::ResourceSourceDynamic;
///
/// let sources: ResourceSourceDynamic = Default::default();
/// ```
pub struct ResourceSourceDynamic<S: ResourceSource = Box<dyn ResourceSource>> {
    state: Arc<ResourceSourceDynamicState<S>>,
}

impl<S: ResourceSource> Default for ResourceSourceDynamic<S> {
    #[inline]
    fn default() -> Self {
        Self {
            state: Arc::new(ResourceSourceDynamicState {
                data: RwLock::new(OrderMap::default()),
                watcher: RwLock::new(None),
            })
        }
    }
}

impl<S: ResourceSource> ResourceSourceDynamic<S> {
    /// Get a [handle](ResourceSourceDynamicHandle) that allows modifying the children resource
    /// sources.
    #[inline]
    pub fn handle(&self) -> ResourceSourceDynamicHandle<S> {
        ResourceSourceDynamicHandle(self.state.clone())
    }
}

#[async_trait]
impl<S: ResourceSource> ResourceSource for ResourceSourceDynamic<S> {
    async fn find_data(
        &self,
        id: ResourceId,
        src_type: ResourceLoaderSourceType,
        select: ResourceIdSelectSlice<'_>,
    ) -> ResourceMetadataResult {
        let mut output = vec![];
        // TODO: is an async rwlock needed?
        let data = self.state.data.read();
        for (sub_select, _, src_id, source) in data.iter_id_select(select)? {
            match source.find_data(id, src_type, sub_select).await {
                Ok(metadata) => {
                    let metadata = metadata.into_iter()
                        .map(|m| m.wrap(src_id));
                    match ResourceMetadata::aggregate(output, metadata, src_type) {
                        ResourceMetadataAggregate::Yield(result) => return result,
                        ResourceMetadataAggregate::Continue(aggregate) => {
                            output = aggregate;
                        },
                    }
                },
                Err(ResourceLoadError::NotFound(_)) => {},
                Err(e) => return Err(e),
            }
        }
        if output.is_empty() {
            Err(ResourceLoadError::NotFound(id))
        } else {
            Ok(output)
        }
    }

    fn set_watcher(&self, new_watcher: Option<Arc<ResourceWatcher>>) {
        let data = self.state.data.read();
        let mut watcher = self.state.watcher.write();
        {
            let _update_lock = new_watcher.as_ref().map(|w| w.lock_updates());
            for source in data.values() {
                source.set_watcher(new_watcher.clone());
            }
        }
        *watcher = new_watcher;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use macro_rules_attribute::apply;
    use rstest::{fixture, rstest};
    use smol_macros::test as smol_test;
    use std::time::Duration;
    use test_log::test as test_log;

    use crate::resource::manager::tests::{ExpectedDataEntry, ExpectedLoadResult, TestDataEntry, TestResLoader, TestResourceSource, timeout};
    use crate::resource::manager::{ResourceManager, ResourceManagerWorkerPriorityConfig};
    use crate::resource::res_key;
    use crate::worker::WorkerPool;

    struct TestResourceDynamicContext<S: ResourceSource> {
        manager: Arc<ResourceManager>,
        handle: ResourceSourceDynamicHandle<S>,
        #[allow(unused)]
        worker_pool: WorkerPool<isize>,
    }

    #[fixture]
    fn test_resource_dynamic_ctx<S: ResourceSource>() -> TestResourceDynamicContext<S> {
        let source = ResourceSourceDynamic::default();
        let handle = source.handle();

        let worker_pool = WorkerPool::<isize>::builder()
            .worker_count(1.try_into().unwrap())
            .start();

        let manager = ResourceManager::builder()
            .source("dynamic-source", source)
            .worker_config(
                ResourceManagerWorkerPriorityConfig {
                    immediate: 2,
                    delayed: 1,
                    update: 0,
                },
                &worker_pool,
            )
            .build()
            .expect("ResourceManager should build");

        TestResourceDynamicContext {
            manager,
            handle,
            worker_pool,
        }
    }

    async fn assert_manager_load(
        manager: &Arc<ResourceManager>,
        id: &str,
        expected_load_result: ExpectedLoadResult<String>,
        load_count: usize,
    ) {
        let key = res_key(id, &TestResLoader::new(id));
        let fut = {
            let _lock = manager.test_ctx().sync_load.block().await;
            let fut = manager.get_with_loader(id, TestResLoader::new(id));
            fut.check().expect_err("Resource should not be loaded yet")
        };

        let result = fut.await;
        // Hold a reference to keep possibly loaded values from expiring
        let _maybe_value = expected_load_result.assert_matches(result);
        manager.test_ctx().sync_load.assert_count(&key, load_count);

        let result = manager.get_with_loader(id, TestResLoader::new(id))
            .check()
            .expect("Result should be cached and pollable");
        expected_load_result.assert_matches(result);
        // No extra loads should have been made
        manager.test_ctx().sync_load.assert_count(&key, load_count);
    }

    #[rstest]
    #[case::not_found("key", ExpectedLoadResult::NotFound(ResourceId::from("key")))]
    #[test_attr(test_log(apply(smol_test)))]
    async fn test_dynamic_load_no_sources(
        test_resource_dynamic_ctx: TestResourceDynamicContext<Box<dyn ResourceSource>>,
        #[case] key: &str,
        #[case] expected_load_result: ExpectedLoadResult<String>,
    ) {
        assert_manager_load(&test_resource_dynamic_ctx.manager, key, expected_load_result, 1).await;
    }

    #[rstest]
    #[case::not_found("key", None, ExpectedLoadResult::NotFound(ResourceId::from("key")))]
    #[case::ok("key", Some(TestDataEntry::new("key", b"value", "h_value")), ExpectedLoadResult::Ok("value".to_string()))]
    #[test_attr(test_log(apply(smol_test)))]
    async fn test_dynamic_load_insert_source_then_data(
        test_resource_dynamic_ctx: TestResourceDynamicContext<Box<dyn ResourceSource>>,
        #[case] key: &str,
        #[case] start_data: Option<TestDataEntry>,
        #[case] expected_load_result: ExpectedLoadResult<String>,
    ) {
        let (source, data_map) = TestResourceSource::new();
        test_resource_dynamic_ctx.handle.write().push_dyn("source", source);

        if let Some(start_data) = start_data {
            data_map.lock().insert(start_data.id, start_data.data, start_data.hash);
        }

        assert_manager_load(&test_resource_dynamic_ctx.manager, key, expected_load_result, 1).await;
    }

    #[rstest]
    #[case::not_found("key", None, ExpectedLoadResult::NotFound(ResourceId::from("key")))]
    #[case::ok("key", Some(TestDataEntry::new("key", b"value", "h_value")), ExpectedLoadResult::Ok("value".to_string()))]
    #[test_attr(test_log(apply(smol_test)))]
    async fn test_dynamic_load_insert_data_then_source(
        test_resource_dynamic_ctx: TestResourceDynamicContext<Box<dyn ResourceSource>>,
        #[case] key: &str,
        #[case] start_data: Option<TestDataEntry>,
        #[case] expected_load_result: ExpectedLoadResult<String>,
    ) {
        let (source, data_map) = TestResourceSource::new();

        if let Some(start_data) = start_data {
            data_map.lock().insert(start_data.id, start_data.data, start_data.hash);
        }

        test_resource_dynamic_ctx.handle.write().push_dyn("source", source);

        assert_manager_load(&test_resource_dynamic_ctx.manager, key, expected_load_result, 1).await;
    }

    #[rstest]
    #[case::lower_priority_value_to_value(
        ExpectedDataEntry::ok("key"),
        Some(TestDataEntry::new_value("key")),
        ExpectedLoadResult::Ok(String::from("value")),
        false,
    )]
    #[case::lower_priority_value_to_error(
        ExpectedDataEntry::ok("key"),
        Some(TestDataEntry::new_invalid("key")),
        ExpectedLoadResult::Ok(String::from("value")),
        false,
    )]
    #[case::lower_priority_value_to_none(
        ExpectedDataEntry::ok("key"),
        None,
        ExpectedLoadResult::Ok(String::from("value")),
        false,
    )]
    #[case::lower_priority_error_to_value(
        ExpectedDataEntry::read_error("key"),
        Some(TestDataEntry::new_value("key")),
        ExpectedLoadResult::ReadErr,
        false,
    )]
    #[case::lower_priority_error_to_error(
        ExpectedDataEntry::read_error("key"),
        Some(TestDataEntry::new_invalid("key")),
        ExpectedLoadResult::ReadErr,
        false,
    )]
    #[case::lower_priority_error_to_none(
        ExpectedDataEntry::read_error("key"),
        None,
        ExpectedLoadResult::ReadErr,
        false,
    )]
    #[case::higher_priority_value_to_value(
        ExpectedDataEntry::ok("key"),
        Some(TestDataEntry::new_value("key")),
        ExpectedLoadResult::Ok(String::from("new_value")),
        true,
    )]
    #[case::higher_priority_value_to_error(
        ExpectedDataEntry::ok("key"),
        Some(TestDataEntry::new_invalid("key")),
        ExpectedLoadResult::Ok(String::from("value")),
        true,
    )]
    #[case::higher_priority_value_to_none(
        ExpectedDataEntry::ok("key"),
        None,
        ExpectedLoadResult::Ok(String::from("value")),
        true,
    )]
    #[case::higher_priority_error_to_value(
        ExpectedDataEntry::read_error("key"),
        Some(TestDataEntry::new_value("key")),
        ExpectedLoadResult::Ok(String::from("new_value")),
        true,
    )]
    #[case::higher_priority_error_to_error(
        ExpectedDataEntry::read_error("key"),
        Some(TestDataEntry::new_invalid("key")),
        ExpectedLoadResult::ReadErr,
        true,
    )]
    #[case::higher_priority_error_to_none(
        ExpectedDataEntry::read_error("key"),
        None,
        ExpectedLoadResult::ReadErr,
        true,
    )]
    #[test_attr(test_log(apply(smol_test)))]
    async fn test_dynamic_update_insert(
        test_resource_dynamic_ctx: TestResourceDynamicContext<Box<dyn ResourceSource>>,
        #[case] start: ExpectedDataEntry<String>,
        #[case] new_entry: Option<TestDataEntry>,
        #[case] expected: ExpectedLoadResult<String>,
        #[case] insert_before: bool,
    ) {
        let (main_source, main_data_map) = TestResourceSource::new();
        let start_hash = start.entry.hash.clone();
        let start_valid = match &start.expected {
            ExpectedLoadResult::Ok(_) => true,
            _ => false,
        };
        main_data_map.lock().insert(start.entry.id.clone(), start.entry.data, start.entry.hash);
        test_resource_dynamic_ctx.handle.write().push_dyn("main-source", main_source);

        let (new_source, new_data_map) = TestResourceSource::new();
        let (wait_count, update_count) = match new_entry {
            Some(new_entry) => {
                let (wait_count, update_count) = if start.entry.id == new_entry.id {
                    let update_count = if start_valid && start_hash != new_entry.hash { 1 } else { 0 };
                    (1, update_count)
                } else {
                    (0, 0)
                };
                new_data_map.lock().insert(new_entry.id, new_entry.data, new_entry.hash);
                (wait_count, update_count)
            },
            None => (0, 0),
        };

        main_data_map.assert_watch(start.entry.id.clone(), false);
        let key = res_key(start.entry.id, &TestResLoader::new(start.entry.id));
        let result = test_resource_dynamic_ctx.manager.get_with_loader(
            start.entry.id,
            TestResLoader::new(start.entry.id),
        ).await;
        let value = start.expected.assert_matches(result);
        main_data_map.assert_watch(start.entry.id, true);
        test_resource_dynamic_ctx.manager.test_ctx().sync_update_block.assert_count(&(), 0);

        {
            let _lock = test_resource_dynamic_ctx.manager.test_ctx().sync_update_block.block().await;
            if insert_before {
                test_resource_dynamic_ctx.handle.write().insert_dyn(0, "new-source", new_source);
            } else {
                test_resource_dynamic_ctx.handle.write().push_dyn("new-source", new_source);
            }
            if let ExpectedLoadResult::Ok(expected_value) = &start.expected {
                let value = value.as_ref().unwrap();
                assert_eq!(&*value.read(), expected_value);
            }
        }

        timeout(|ctx| async {
            let ctx = ctx;
            ctx.set_current("sync-update-block");
            test_resource_dynamic_ctx.manager.test_ctx().sync_update_block.wait_count(&(), wait_count).await;
            ctx.set_current(format!("sync-update-{key:?}"));
            test_resource_dynamic_ctx.manager.test_ctx().sync_update.wait_attempts(&key, wait_count).await;
        }, Duration::from_millis(500)).await;
        test_resource_dynamic_ctx.manager.test_ctx().sync_update.assert_count(&key, update_count);

        match value {
            Some(value) => {
                match expected {
                    ExpectedLoadResult::Ok(expected_value) => {
                        assert_eq!(*value.read(), expected_value);
                    },
                    _ => panic!("Non-Ok expected results not supported here"),
                }
            },
            None => {
                let result = test_resource_dynamic_ctx.manager.get_with_loader(
                    start.entry.id,
                    TestResLoader::new(start.entry.id),
                ).await;
                expected.assert_matches(result);
            },
        };

        main_data_map.assert_watch(start.entry.id, true);
        new_data_map.assert_watch(start.entry.id, true);
    }

    #[rstest]
    #[case::source_0(0, "value_1", 0, 0)]
    #[case::source_1(1, "value_2", 1, 1)]
    #[case::source_2(2, "value_1", 1, 0)]
    #[case::source_3(3, "value_1", 0, 0)]
    #[test_attr(test_log(apply(smol_test)))]
    async fn test_dynamic_update_remove(
        test_resource_dynamic_ctx: TestResourceDynamicContext<Box<dyn ResourceSource>>,
        #[case] remove_idx: usize,
        #[case] expected_value: &str,
        #[case] wait_update_block_count: usize,
        #[case] wait_update_count: usize,
    ) {
        let data_maps = core::array::from_fn::<_, 4, _>(|idx| {
            let (source, data_map) = TestResourceSource::new();
            test_resource_dynamic_ctx.handle.write().push_dyn(format!("source-{idx}"), source);
            data_map
        });

        data_maps[1].lock().insert("key", b"value_1", "h_value_1");
        data_maps[2].lock().insert("key", b"value_2", "h_value_2");

        let key = res_key("key", &TestResLoader::new("key"));
        let value = test_resource_dynamic_ctx.manager.get_with_loader("key", TestResLoader::new("key")).await
            .expect("resource should load");
        assert_eq!(*value.read(), "value_1".to_owned());
        test_resource_dynamic_ctx.manager.test_ctx().sync_update_block.assert_count(&(), 0);

        test_resource_dynamic_ctx.handle.write().remove(remove_idx);

        timeout(|ctx| async {
            let ctx = ctx;
            ctx.set_current("sync-update-block");
            test_resource_dynamic_ctx.manager.test_ctx().sync_update_block.wait_count(&(), wait_update_block_count).await;
            ctx.set_current(format!("sync-update-{key:?}"));
            test_resource_dynamic_ctx.manager.test_ctx().sync_update.wait_count(&key, wait_update_count).await;
        }, Duration::from_millis(500)).await;

        assert_eq!(*value.read(), expected_value.to_owned());

        for (idx, data_map) in data_maps.iter().enumerate() {
            data_map.assert_watch("key", idx != remove_idx);
        }
    }
}