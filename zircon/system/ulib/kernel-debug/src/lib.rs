// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Server for `fuchsia.kernel.DebugBroker`, which passes kernel shell commands
//! and ktrace control requests through to the kernel using the debug resource.

use fidl_fuchsia_kernel::{DebugBrokerRequest, DebugBrokerRequestStream};
use futures::TryStreamExt;
use zircon_internal::ktrace::{
    KTRACE_ACTION_REWIND, KTRACE_ACTION_START, KTRACE_ACTION_STOP, KTRACE_GRP_ALL,
};

/// Sends `command` to the kernel shell (`zx_debug_send_command`).
fn debug_send_command(resource: &zx::Resource, command: &str) -> Result<(), zx::Status> {
    // SAFETY: `command` is a valid buffer of `command.len()` bytes for the
    // duration of the call, and the kernel only reads from it.
    zx::Status::ok(unsafe {
        zx::sys::zx_debug_send_command(resource.raw_handle(), command.as_ptr(), command.len())
    })
}

/// Performs a ktrace control `action` with `options` (`zx_ktrace_control`).
fn ktrace_control(resource: &zx::Resource, action: u32, options: u32) -> Result<(), zx::Status> {
    // SAFETY: `zx_ktrace_control` is a vDSO syscall that never dereferences
    // `ptr` in userspace, `sys_ktrace_control` unconditionally ignores `ptr` in
    // the kernel, and `resource.raw_handle()` is borrowed for the duration of
    // the call without being consumed.
    zx::Status::ok(unsafe {
        zx::sys::zx_ktrace_control(resource.raw_handle(), action, options, std::ptr::null_mut())
    })
}

/// Serves one `fuchsia.kernel.DebugBroker` connection using `debug_resource`.
pub async fn serve(
    debug_resource: &zx::Resource,
    mut stream: DebugBrokerRequestStream,
) -> Result<(), fidl::Error> {
    while let Some(request) = stream.try_next().await? {
        match request {
            DebugBrokerRequest::SendDebugCommand { command, responder } => {
                responder.send(zx::Status::result_into_raw(debug_send_command(
                    debug_resource,
                    &command,
                )))?;
            }
            DebugBrokerRequest::SetTracingEnabled { enabled, responder } => {
                let status = if enabled {
                    ktrace_control(debug_resource, KTRACE_ACTION_START, KTRACE_GRP_ALL)
                } else {
                    let status = ktrace_control(debug_resource, KTRACE_ACTION_STOP, 0);
                    if status.is_ok() {
                        ktrace_control(debug_resource, KTRACE_ACTION_REWIND, 0)
                    } else {
                        status
                    }
                };
                responder.send(zx::Status::result_into_raw(status))?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl_fuchsia_kernel::{DebugBrokerMarker, DebugBrokerProxy};
    use futures::future::join;

    /// Runs `client` against a server whose resource handle is an event, so
    /// that every kernel call fails with a status the server must pass back.
    /// `client` also gets the resource to make the same calls directly.
    async fn with_event_resource(client: impl AsyncFnOnce(DebugBrokerProxy, &zx::Resource)) {
        let resource = zx::Resource::from(zx::NullableHandle::from(zx::Event::create()));
        let (proxy, stream) = fidl::endpoints::create_proxy_and_stream::<DebugBrokerMarker>();
        let server = async {
            serve(&resource, stream).await.unwrap();
        };
        join(server, client(proxy, &resource)).await;
    }

    #[fuchsia::test]
    async fn set_tracing_enabled_returns_kernel_status() {
        with_event_resource(async |proxy, resource| {
            let start = ktrace_control(resource, KTRACE_ACTION_START, KTRACE_GRP_ALL);
            assert!(start.is_err());
            assert_eq!(
                proxy.set_tracing_enabled(true).await.unwrap(),
                zx::Status::result_into_raw(start)
            );

            // A STOP failure is passed back as the reply.
            let stop = ktrace_control(resource, KTRACE_ACTION_STOP, 0);
            assert!(stop.is_err());
            assert_eq!(
                proxy.set_tracing_enabled(false).await.unwrap(),
                zx::Status::result_into_raw(stop)
            );
        })
        .await;
    }

    #[fuchsia::test]
    async fn send_debug_command_returns_kernel_status() {
        with_event_resource(async |proxy, resource| {
            let expected = debug_send_command(resource, "help");
            assert!(expected.is_err());
            assert_eq!(
                proxy.send_debug_command("help").await.unwrap(),
                zx::Status::result_into_raw(expected)
            );
        })
        .await;
    }
}
