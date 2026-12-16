// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Compile- and trait-check test for the `zxgen_curry` Rust goldens.

fn assert_stable_abi<T: curry_abi::StableAbi>() {}

#[test]
fn goldens_compile_and_impl_stable_abi() {
    assert_stable_abi::<vx_sys::ZxHandleInfo>();
    assert_stable_abi::<vx_sys::ZxIovec>();

    let info = vx_sys::ZxHandleInfo {
        handle: 1,
        ty: vx_sys::ZX_SUBTYPE_CHANNEL,
        rights: vx_sys::ZX_RIGHTS_BASIC,
        unused: 0,
    };
    assert_eq!(info.rights, vx_sys::ZX_RIGHT_DUPLICATE | vx_sys::ZX_RIGHT_TRANSFER);
}
