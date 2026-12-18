// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use super::dispatcher::{
    DispatcherOps, PeerHolder, PeerHolderMuClass, PeeredState, define_peered_dispatcher,
};
use super::handle::KernelHandle;
use crate::counters::define_kcounter;
use core::convert::Infallible;
use core::pin::Pin;
use fbl::{Canary, RefPtr};
use ksync::guarded;
use pin_init::{PinInit, pin_data, pin_init, pinned_drop};
use zx_status::Status;
use zx_types::{
    ZX_DEFAULT_EVENTPAIR_RIGHTS, ZX_EVENT_SIGNALED, ZX_EVENTPAIR_PEER_CLOSED,
    ZX_OBJ_TYPE_EVENTPAIR, ZX_USER_SIGNAL_ALL, zx_rights_t,
};

const ALLOWED_SIGNALS: u32 = ZX_USER_SIGNAL_ALL | ZX_EVENT_SIGNALED;

define_kcounter!(DISPATCHER_EVENTPAIR_CREATE_COUNT, "dispatcher.eventpair.create", Sum);
define_kcounter!(DISPATCHER_EVENTPAIR_DESTROY_COUNT, "dispatcher.eventpair.destroy", Sum);

#[guarded]
#[pin_data(PinnedDrop)]
pub struct EventPairDispatcherState {
    canary: Canary<{ fbl::magic(b"EVPD") }>,

    #[pin]
    pub peered: PeeredState<EventPairDispatcher>,
}

impl EventPairDispatcherState {
    pub fn init(holder: RefPtr<PeerHolder<EventPairDispatcher>>) -> impl PinInit<Self, Infallible> {
        DISPATCHER_EVENTPAIR_CREATE_COUNT.add(1);
        pin_init!(Self {
            canary: Canary::new(),
            peered <- PeeredState::init(holder),
        })
    }
}

#[pinned_drop]
impl PinnedDrop for EventPairDispatcherState {
    fn drop(self: Pin<&mut Self>) {
        DISPATCHER_EVENTPAIR_DESTROY_COUNT.add(1);
    }
}

define_peered_dispatcher!(
    pub struct EventPairDispatcher,
    EventPairDispatcherState,
    ZX_OBJ_TYPE_EVENTPAIR,
    allowed_signals: ALLOWED_SIGNALS,
);

impl EventPairDispatcher {
    /// Creates a new `EventPairDispatcher` pair and returns their kernel handles and rights.
    pub fn create() -> Result<(KernelHandle<Self>, KernelHandle<Self>, zx_rights_t), Status> {
        let holder0 = PeerHolder::<Self>::create().map_err(|_| Status::NO_MEMORY)?;
        let holder1 = holder0.clone();

        let create_single =
            |holder: RefPtr<PeerHolder<Self>>| -> Result<KernelHandle<Self>, Status> {
                let disp =
                    Self::alloc_with_state(0, |_, _| EventPairDispatcherState::init(holder))?;
                Ok(KernelHandle::new(disp))
            };

        let handle0 = create_single(holder0)?;
        let handle1 = create_single(holder1)?;

        handle0.dispatcher().init_peer(handle1.dispatcher().clone());
        handle1.dispatcher().init_peer(handle0.dispatcher().clone());

        Ok((handle0, handle1, ZX_DEFAULT_EVENTPAIR_RIGHTS))
    }

    fn on_zero_handles_locked(&self, _token: &ksync::LockToken<'_, PeerHolderMuClass<Self>>) {
        self.state().canary.assert();
    }

    fn on_peer_zero_handles_locked(&self, token: &ksync::LockToken<'_, PeerHolderMuClass<Self>>) {
        self.state().canary.assert();
        // SAFETY: `token` was obtained by locking `self`'s shared `PeerHolder` mutex.
        unsafe {
            self.update_state_locked(token, 0, ZX_EVENTPAIR_PEER_CLOSED);
        }
    }
}
