// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Servers that expose the kernel counter data from [`VmoToInspectMapper`].
//!
//! [`Counter`] exposes kernel counter data in two ways:
//!
//! - `fuchsia.kernel.Counter`: This protocol allows direct access to the
//!   Inspect VMO managed in the kernel.
//! - `fuchsia.inspect.Tree`: This protocol is the standard Inspect tree server.
//!   It is how the kernel counter data is exposed to tools such as
//!   `ffx inspect`.

use crate::kcounter::VmoToInspectMapper;
use fidl::endpoints::ServerEnd;
use fidl_fuchsia_inspect::{
    InspectSinkMarker, InspectSinkPublishRequest, TreeContent, TreeMarker, TreeNameIteratorMarker,
    TreeNameIteratorRequest, TreeRequest, TreeRequestStream,
};
use fidl_fuchsia_kernel::{CounterRequest, CounterRequestStream};
use fidl_fuchsia_mem::Buffer;
use fuchsia_async as fasync;
use futures::TryStreamExt;
use std::cell::RefCell;
use std::rc::Rc;

/// Shares one `VmoToInspectMapper` between the `fuchsia.kernel.Counter`
/// connections and the `fuchsia.inspect.Tree` server.
pub struct Counter {
    mapper: RefCell<VmoToInspectMapper>,
}

impl Counter {
    /// Maps the kernel counter VMOs, builds the Inspect hierarchy from them
    /// and publishes it with `fuchsia.inspect.InspectSink`, serving the
    /// `fuchsia.inspect.Tree` on `scope`.
    ///
    /// Failures to map the counter VMOs are reported on stderr and make
    /// `UpdateInspectVmo` reply `ZX_ERR_IO`, and make `GetInspectVmo` and
    /// `fuchsia.inspect.Tree/GetContent` close the connection.
    ///
    /// # Panics
    ///
    /// Panics if the tree cannot be published.
    pub fn init(scope: &fasync::ScopeHandle) -> Rc<Self> {
        let counter = Rc::new(Self::new(VmoToInspectMapper::new()));
        counter.publish_inspect(scope);
        counter
    }

    /// Returns a `Counter` that serves the hierarchy built by `mapper`.
    fn new(mapper: VmoToInspectMapper) -> Self {
        Self { mapper: RefCell::new(mapper) }
    }

    /// Returns the Inspect VMO and its size.
    fn get_inspect_vmo(&self) -> Result<Buffer, zx::Status> {
        let vmo = self.mapper.borrow_mut().get_inspect_vmo()?;
        let size = vmo.get_size()?;
        Ok(Buffer { vmo, size })
    }

    /// Serves one `fuchsia.kernel.Counter` connection.
    pub async fn serve_counter(&self, mut stream: CounterRequestStream) -> Result<(), fidl::Error> {
        while let Some(request) = stream.try_next().await? {
            match request {
                CounterRequest::GetInspectVmo { responder } => match self.get_inspect_vmo() {
                    Ok(buffer) => responder.send(zx::Status::result_into_raw(Ok(())), buffer)?,
                    // A reply needs a VMO in `buffer`, so close the connection
                    // instead.
                    Err(_) => return Ok(()),
                },
                CounterRequest::UpdateInspectVmo { responder } => {
                    let status = self.mapper.borrow_mut().update_inspect_vmo();
                    responder.send(zx::Status::result_into_raw(status))?;
                }
            }
        }
        Ok(())
    }

    /// Serves `fuchsia.inspect.Tree` on `stream`, running any
    /// `fuchsia.inspect.TreeNameIterator` servers it starts on `scope`.
    async fn serve_tree(
        &self,
        mut stream: TreeRequestStream,
        scope: &fasync::ScopeHandle,
    ) -> Result<(), fidl::Error> {
        while let Some(request) = stream.try_next().await? {
            match request {
                // Get the VMO handle for the Inspector handled by this server.
                // `get_inspect_vmo` updates the values first. Send the live VMO, as the only
                // writes to this Inspector happen in `update_inspect_vmo`.
                TreeRequest::GetContent { responder } => {
                    let Ok(buffer) = self.get_inspect_vmo() else {
                        // A reply needs a VMO in `buffer`, so close the
                        // connection instead.
                        return Ok(());
                    };
                    responder.send(TreeContent { buffer: Some(buffer), ..Default::default() })?;
                }
                // Not implemented. Will never be executed.
                TreeRequest::OpenChild { .. } => {
                    // This is intentionally left blank as `ListChildNames` returns a server
                    // handle with an empty name list. That precludes this function ever being
                    // executed.
                    //
                    // If lazy nodes are ever added to the wrapped Inspector, this and
                    // `ListChildNames` will either need a full implementation, or the method for
                    // exposing the Inspector will need to change.
                }
                // Returns a handle to a server that will always return 0 names.
                TreeRequest::ListChildNames { tree_iterator, .. } => {
                    // Always return 0 names
                    scope.spawn_local(serve_empty_tree_name_iterator(tree_iterator));
                }
                TreeRequest::ListBlobChildNames { tree_iterator, .. } => {
                    // Always return 0 names
                    scope.spawn_local(serve_empty_tree_name_iterator(tree_iterator));
                }
                TreeRequest::OpenBlobChild { responder, .. } => {
                    responder.send(Err(zx::Status::NOT_FOUND.into_raw()))?;
                }
                TreeRequest::_UnknownMethod { .. } => {}
            }
        }
        Ok(())
    }

    /// Starts a `fuchsia.inspect.Tree` server for the counter hierarchy on
    /// `scope` and publishes it with `fuchsia.inspect.InspectSink`.
    ///
    /// # Panics
    ///
    /// Panics if the tree cannot be published.
    fn publish_inspect(self: &Rc<Self>, scope: &fasync::ScopeHandle) {
        let (client, server) = fidl::endpoints::create_endpoints::<TreeMarker>();
        let counter = self.clone();
        let tree_scope = scope.clone();
        scope.spawn_local(async move {
            let _ = counter.serve_tree(server.into_stream(), &tree_scope).await;
        });

        let inspect_sink = fuchsia_component::client::connect_to_protocol::<InspectSinkMarker>()
            .expect("failed to connect to fuchsia.inspect.InspectSink");
        inspect_sink
            .publish(InspectSinkPublishRequest { tree: Some(client), ..Default::default() })
            .expect("failed to publish the fuchsia.inspect.Tree");
    }
}

/// Serves a `fuchsia.inspect.TreeNameIterator` that returns no names.
async fn serve_empty_tree_name_iterator(server: ServerEnd<TreeNameIteratorMarker>) {
    let mut stream = server.into_stream();
    while let Ok(Some(request)) = stream.try_next().await {
        match request {
            TreeNameIteratorRequest::GetNext { responder } => {
                let _ = responder.send(&[]);
                return;
            }
            TreeNameIteratorRequest::_UnknownMethod { .. } => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kcounter::tests::{failed_mapper, fake_mapper, hierarchy};
    use counters_abi::Type;
    use diagnostics_assertions::assert_data_tree;
    use fidl::encoding::{DefaultFuchsiaResourceDialect, DynamicFlags, Encoder, TransactionHeader};
    use fidl::endpoints::{Proxy, create_proxy, create_proxy_and_stream};
    use fidl_fuchsia_inspect::TreeProxy;
    use fidl_fuchsia_kernel::{CounterMarker, CounterProxy};
    use std::future::Future;

    /// Runs `client` against a `fuchsia.kernel.Counter` server for `counter`.
    async fn with_counter_client<F, Fut>(counter: &Counter, client: F)
    where
        F: FnOnce(CounterProxy) -> Fut,
        Fut: Future<Output = ()>,
    {
        let (proxy, stream) = create_proxy_and_stream::<CounterMarker>();
        let (result, ()) = futures::join!(counter.serve_counter(stream), client(proxy));
        result.unwrap();
    }

    /// Runs `client` against a `fuchsia.inspect.Tree` server for `counter`.
    async fn with_tree_client<F, Fut>(counter: &Counter, client: F)
    where
        F: FnOnce(TreeProxy) -> Fut,
        Fut: Future<Output = ()>,
    {
        let scope = fasync::Scope::new();
        let (proxy, stream) = create_proxy_and_stream::<TreeMarker>();
        let (result, ()) = futures::join!(counter.serve_tree(stream, &scope), client(proxy));
        result.unwrap();
        scope.cancel().await;
    }

    #[fuchsia::test]
    async fn counter_serves_live_inspect_vmo() {
        let (arena, mapper) = fake_mapper(&[("handles.live", Type::Sum)]);
        let counter = Counter::new(mapper);
        arena.set(0, 0, 5);

        with_counter_client(&counter, async |proxy| {
            let (status, buffer) = proxy.get_inspect_vmo().await.unwrap();
            assert_eq!(status, zx::Status::result_into_raw(Ok(())));
            assert_eq!(buffer.size, buffer.vmo.get_size().unwrap());
            assert_data_tree!(hierarchy(&buffer.vmo), root: { handles: { "handles.live": 5i64 } });

            assert_eq!(
                proxy.update_inspect_vmo().await.unwrap(),
                zx::Status::result_into_raw(Ok(()))
            );
        })
        .await;
    }

    #[fuchsia::test]
    async fn counter_reports_mapping_failure() {
        let counter = Counter::new(failed_mapper());

        with_counter_client(&counter, async |proxy| {
            assert_eq!(proxy.update_inspect_vmo().await.unwrap(), zx::Status::IO.into_raw());
            // There is no VMO to reply with, so the connection is closed.
            assert!(proxy.get_inspect_vmo().await.unwrap_err().is_closed());
        })
        .await;
    }

    #[fuchsia::test]
    async fn tree_serves_content_and_no_children() {
        let (arena, mapper) = fake_mapper(&[("handles.live", Type::Sum)]);
        let counter = Counter::new(mapper);
        arena.set(0, 0, 9);

        with_tree_client(&counter, async |proxy| {
            let content = proxy.get_content().await.unwrap();
            let buffer = content.buffer.unwrap();
            assert_data_tree!(hierarchy(&buffer.vmo), root: { handles: { "handles.live": 9i64 } });

            let (iterator, server) = create_proxy::<TreeNameIteratorMarker>();
            proxy.list_child_names(server).unwrap();
            assert_eq!(iterator.get_next().await.unwrap(), Vec::<String>::new());
            assert!(iterator.get_next().await.unwrap_err().is_closed());

            let (iterator, server) = create_proxy::<TreeNameIteratorMarker>();
            proxy.list_blob_child_names(server).unwrap();
            assert_eq!(iterator.get_next().await.unwrap(), Vec::<String>::new());
            assert!(iterator.get_next().await.unwrap_err().is_closed());

            assert_eq!(
                proxy.open_blob_child("child").await.unwrap().unwrap_err(),
                zx::Status::NOT_FOUND.into_raw()
            );
        })
        .await;
    }

    #[fuchsia::test]
    async fn tree_ignores_unknown_flexible_method() {
        const UNKNOWN_ORDINAL: u64 = 0xdead_beef;
        let (_, mapper) = fake_mapper(&[("handles.live", Type::Sum)]);
        let counter = Counter::new(mapper);

        with_tree_client(&counter, async |proxy| {
            let header = TransactionHeader::new(0, UNKNOWN_ORDINAL, DynamicFlags::FLEXIBLE);
            let mut bytes = Vec::new();
            let mut handles = Vec::new();
            Encoder::<DefaultFuchsiaResourceDialect>::encode::<TransactionHeader>(
                &mut bytes,
                &mut handles,
                &header,
            )
            .unwrap();
            proxy.as_channel().write(&bytes, &mut []).unwrap();

            assert!(proxy.get_content().await.unwrap().buffer.is_some());
        })
        .await;
    }

    #[fuchsia::test]
    async fn tree_closes_on_mapping_failure() {
        let counter = Counter::new(failed_mapper());

        with_tree_client(&counter, async |proxy| {
            assert!(proxy.get_content().await.unwrap_err().is_closed());
        })
        .await;
    }
}
