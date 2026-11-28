use async_trait::async_trait;
use ordermap::OrderMap;
use std::sync::Arc;

use crate::resource::id::{ResourceId, ResourceIdIndexedExt, ResourceIdSelectSlice};
use crate::resource::source::{ResourceMetadata, ResourceMetadataAggregate, ResourceMetadataResult, ResourceSource};
use crate::resource::watcher::ResourceWatcher;
use crate::resource::{ResourceLoadError, ResourceLoaderSourceType};

/// [ResourceSource][rs] that wraps multiple sub-sources.
///
/// This source simply contains a collection of sub-sources, to wrap many sub-sources under a single
/// top-layer source, which can be useful for structuring many nested layers of sources and adapters.
///
/// [rs]: ResourceSource
pub struct ResourceSourceList<S: ResourceSource> {
    sources: OrderMap<ResourceId, S>,
}

impl<R, S> FromIterator<(R, S)> for ResourceSourceList<S>
where
    R: Into<ResourceId>,
    S: ResourceSource,
{
    fn from_iter<T: IntoIterator<Item=(R, S)>>(iter: T) -> Self {
        let sources = iter.into_iter()
            .map(|(id, source)| (id.into(), source))
            .collect::<OrderMap<_, _>>();

        Self {
            sources,
        }
    }
}

#[async_trait]
impl<S: ResourceSource> ResourceSource for ResourceSourceList<S> {
    async fn find_data(
        &self,
        id: ResourceId,
        src_type: ResourceLoaderSourceType,
        select: ResourceIdSelectSlice<'_>
    ) -> ResourceMetadataResult {
        let mut output = vec![];
        for (sub_select, _, src_id, source) in self.sources.iter_id_select(select)? {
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

    fn set_watcher(&self, watcher: Option<Arc<ResourceWatcher>>) {
        let _update_lock = watcher.as_ref().map(|w| w.lock_updates());
        for source in self.sources.values() {
            source.set_watcher(watcher.clone());
        }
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

    use crate::resource::manager::tests::*;
    use crate::resource::manager::{ResourceManager, ResourceManagerWorkerPriorityConfig};
    use crate::resource::res_key;
    use crate::worker::WorkerPool;

    #[fixture]
    fn test_resource_list_ctx<const N: usize>() -> TestResourceContext<N> {
        let worker_pool = WorkerPool::<isize>::builder()
            .worker_count(1.try_into().unwrap())
            .start();

        let tuples = core::array::from_fn::<_, N, _>(|_| TestResourceSource::new());
        let data_maps = core::array::from_fn::<_, N, _>(|idx| tuples[idx].1.clone());

        let source = ResourceSourceList::from_iter(
            tuples.into_iter()
                .enumerate()
                .map(|(idx, t)| {
                    (format!("list-source-{idx}"), t.0)
                })
        );

        let manager = ResourceManager::builder()
            .source("list-source", source)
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

        TestResourceContext {
            manager,
            data_maps,
            worker_pool,
        }
    }

    #[rstest]
    #[case::not_found("key", None, ExpectedLoadResult::NotFound(ResourceId::from("key")))]
    #[case::ok("key", Some(TestDataEntry::new("key", b"value", "h_value")), ExpectedLoadResult::Ok("value".to_string()))]
    #[test_attr(test_log(apply(smol_test)))]
    async fn test_list_load(
        test_resource_list_ctx: TestResourceContext<1>,
        #[case] id: &str,
        #[case] start_data: Option<TestDataEntry>,
        #[case] expected_load_result: ExpectedLoadResult<String>,
    ) {
        if let Some(start_data) = start_data {
            test_resource_list_ctx.data_maps[0].lock().insert(start_data.id, start_data.data, start_data.hash);
        }

        let key = res_key(id, &TestResLoader::new(id));
        let fut = {
            let _lock = test_resource_list_ctx.manager.test_ctx().sync_load.block().await;
            let fut = test_resource_list_ctx.manager.get_with_loader(id, TestResLoader::new(id));
            fut.check().expect_err("Resource should not be loaded yet")
        };

        let result = fut.await;
        // Hold a reference to keep possibly loaded values from expiring
        let _maybe_value = expected_load_result.assert_matches(result);
        test_resource_list_ctx.manager.test_ctx().sync_load.assert_count(&key, 1);

        let result = test_resource_list_ctx.manager.get_with_loader(id, TestResLoader::new(id))
            .check()
            .expect("Result should be cached and pollable");
        expected_load_result.assert_matches(result);
        // No extra loads should have been made
        test_resource_list_ctx.manager.test_ctx().sync_load.assert_count(&key, 1);
    }

    #[rstest]
    #[case::value_to_value(ExpectedDataEntry::ok("key"), ExpectedDataEntry::ok_new("key"))]
    #[case::value_to_error(ExpectedDataEntry::ok("key"), ExpectedDataEntry::read_error_new("key"))]
    #[case::error_to_value(ExpectedDataEntry::read_error("key"), ExpectedDataEntry::ok_new("key"))]
    #[case::error_to_error(ExpectedDataEntry::read_error("key"), ExpectedDataEntry::read_error_new("key"))]
    #[test_attr(test_log(apply(smol_test)))]
    async fn test_list_resource_manager_update(
        test_resource_list_ctx: TestResourceContext<1>,
        #[case] start: ExpectedDataEntry<String>,
        #[case] end: ExpectedDataEntry<String>,
    ) {
        let key = res_key("key", &TestResLoader::new("key"));
        test_resource_list_ctx.data_maps[0].lock().insert(start.entry.id.clone(), start.entry.data, start.entry.hash);

        test_resource_list_ctx.data_maps[0].assert_watch(start.entry.id.clone(), false);
        let result = test_resource_list_ctx.manager.get_with_loader(
            start.entry.id.clone(),
            TestResLoader::new(start.entry.id.clone()),
        ).await;
        let value = start.expected.assert_matches(result);
        test_resource_list_ctx.data_maps[0].assert_watch(start.entry.id.clone(), true);
        test_resource_list_ctx.manager.test_ctx().sync_update_block.assert_count(&(), 0);

        {
            let _lock = test_resource_list_ctx.manager.test_ctx().sync_update_block.block().await;
            test_resource_list_ctx.data_maps[0].lock().insert(end.entry.id.clone(), end.entry.data, end.entry.hash);
            if let ExpectedLoadResult::Ok(expected_value) = &start.expected {
                let value = value.as_ref().unwrap();
                assert_eq!(&*value.read(), expected_value);
            }
        }

        timeout(|ctx| async {
            let ctx = ctx;
            ctx.set_current("sync-update-block");
            test_resource_list_ctx.manager.test_ctx().sync_update_block.wait_count(&(), 1).await;
            ctx.set_current(format!("sync-update-{key:?}"));
            test_resource_list_ctx.manager.test_ctx().sync_update.wait_attempts(&key, 1).await;
        }, Duration::from_millis(500)).await;
        match end.expected {
            ExpectedLoadResult::Ok(expected_value) => {
                match value {
                    Some(value) => {
                        test_resource_list_ctx.manager.test_ctx().sync_update.assert_count(&key, 1);
                        assert_eq!(*value.read(), expected_value.to_owned());
                    },
                    None => {
                        test_resource_list_ctx.manager.test_ctx().sync_update.assert_count(&key, 0);
                        let value = test_resource_list_ctx.manager.get_with_loader(
                            end.entry.id.clone(),
                            TestResLoader::new(end.entry.id.clone()),
                        ).await.expect(&format!("Resource should load for '{:#?}'", &end.entry.id));
                        assert_eq!(*value.read(), expected_value.to_owned());
                    },
                }
            },
            ExpectedLoadResult::NotFound(_) => unimplemented!(),
            ExpectedLoadResult::ReadErr => {
                match start.expected {
                    ExpectedLoadResult::Ok(expected_value) => {
                        test_resource_list_ctx.manager.test_ctx().sync_update.assert_count(&key, 1);
                        let value = value.as_ref().unwrap();
                        assert_eq!(*value.read(), expected_value);
                    },
                    ExpectedLoadResult::NotFound(_) => unimplemented!(),
                    ExpectedLoadResult::ReadErr => {
                        test_resource_list_ctx.manager.test_ctx().sync_update.assert_count(&key, 0);
                        test_resource_list_ctx.manager.get_with_loader(
                            end.entry.id.clone(),
                            TestResLoader::new(end.entry.id.clone()),
                        ).await.expect_err(&format!("Resource should fail to load for '{:#?}'", &end.entry.id));
                    },
                }
            },
        }
        test_resource_list_ctx.data_maps[0].assert_watch(end.entry.id.clone(), true);
    }

    #[rstest]
    #[case::insert_lower_priority(
        BulkUpdate::new(2, [Update::Insert(TestDataEntry::new("key", b"new_value_2", "h_new_value_2"))]),
        "value_1", 1,
    )]
    #[case::insert_same_priority(
        BulkUpdate::new(1, [Update::Insert(TestDataEntry::new("key", b"new_value_1", "h_new_value_1"))]),
        "new_value_1", 1,
    )]
    #[case::insert_higher_priority(
        BulkUpdate::new(0, [Update::Insert(TestDataEntry::new("key", b"new_value_0", "h_new_value_0"))]),
        "new_value_0", 1,
    )]
    #[case::remove_lower_priority(
        BulkUpdate::new(2, [Update::Remove(ResourceId::from("key"))]),
        "value_1", 0,
    )]
    #[case::remove_same_priority(
        BulkUpdate::new(1, [Update::Remove(ResourceId::from("key"))]),
        "value_2", 1,
    )]
    #[test_attr(test_log(apply(smol_test)))]
    async fn test_source_order(
        test_resource_list_ctx: TestResourceContext<3>,
        #[case] update: BulkUpdate,
        #[case] expected_value: &str,
        #[case] expected_update_count: usize,
    ) {
        let key = res_key("key", &TestResLoader::new("key"));
        test_resource_list_ctx.data_maps[1].lock().insert("key", b"value_1", "h_value_1");
        test_resource_list_ctx.data_maps[2].lock().insert("key", b"value_2", "h_value_2");
        for data_map in &test_resource_list_ctx.data_maps {
            data_map.assert_watch("key", false);
        }

        // Load should retrieve "value_1", as it's earlier in the priority chain
        let value = test_resource_list_ctx.manager.get_with_loader(
            "key",
            TestResLoader::new("key"),
        ).await.expect("Resource should load for 'key'");
        assert_eq!(*value.read(), "value_1".to_owned());
        test_resource_list_ctx.manager.test_ctx().sync_update_block.assert_count(&(), 0);
        test_resource_list_ctx.manager.test_ctx().sync_update.assert_count(&key, 0);

        update.apply(&test_resource_list_ctx.data_maps);
        timeout(|ctx| async {
            let ctx = ctx;
            ctx.set_current("sync-update-block");
            test_resource_list_ctx.manager.test_ctx().sync_update_block.wait_count(&(), 1).await;
            ctx.set_current(format!("sync-update-{key:?}"));
            test_resource_list_ctx.manager.test_ctx().sync_update.wait_attempts(&key, 1).await;
        }, Duration::from_millis(500)).await;

        test_resource_list_ctx.manager.test_ctx().sync_update.assert_count(&key, expected_update_count);
        assert_eq!(*value.read(), expected_value.to_owned());

        for data_map in &test_resource_list_ctx.data_maps {
            data_map.assert_watch("key", true);
        }
    }

}