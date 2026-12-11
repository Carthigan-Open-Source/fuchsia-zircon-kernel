// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// DO NOT EDIT. Generated from FIDL library zx by zither, a Fuchsia platform
// tool.

ZX_CHECK_INT_TYPE(/*type=*/zx_time_t, /*size=*/8, /*is_signed=*/false)
ZX_CHECK_INT_TYPE(/*type=*/zx_status_t, /*size=*/4, /*is_signed=*/true)
ZX_CHECK_SIGNED_CONST(/*name=*/ZX_STATUS_OK, /*value=*/0LL)
ZX_CHECK_SIGNED_CONST(/*name=*/ZX_STATUS_BAD, /*value=*/1LL)
ZX_CHECK_INT_TYPE(/*type=*/zx_subtype_t, /*size=*/4, /*is_signed=*/false)
ZX_CHECK_UNSIGNED_CONST(/*name=*/ZX_SUBTYPE_CHANNEL, /*value=*/1ULL)
ZX_CHECK_UNSIGNED_CONST(/*name=*/ZX_SUBTYPE_RESOURCE, /*value=*/2ULL)
ZX_CHECK_INT_TYPE(/*type=*/zx_handle_t, /*size=*/4, /*is_signed=*/false)
ZX_CHECK_UNSIGNED_CONST(/*name=*/ZX_CHANNEL_MAX_MSG_BYTES, /*value=*/65536ULL)
ZX_CHECK_INT_TYPE(/*type=*/zx_rights_t, /*size=*/4, /*is_signed=*/false)
ZX_CHECK_UNSIGNED_CONST(/*name=*/ZX_RIGHT_DUPLICATE, /*value=*/1ULL)
ZX_CHECK_UNSIGNED_CONST(/*name=*/ZX_RIGHT_TRANSFER, /*value=*/2ULL)
ZX_CHECK_UNSIGNED_CONST(/*name=*/ZX_RIGHTS_BASIC, /*value=*/3ULL)
ZX_CHECK_STRUCT(/*type=*/zx_handle_info_t, /*size=*/16, /*align=*/4)
ZX_CHECK_STRUCT_FIELD(/*type=*/zx_handle_info_t, /*field=*/handle, /*offset=*/0, /*size=*/4)
ZX_CHECK_STRUCT_FIELD(/*type=*/zx_handle_info_t, /*field=*/type, /*offset=*/4, /*size=*/4)
ZX_CHECK_STRUCT_FIELD(/*type=*/zx_handle_info_t, /*field=*/rights, /*offset=*/8, /*size=*/4)
ZX_CHECK_STRUCT_FIELD(/*type=*/zx_handle_info_t, /*field=*/unused, /*offset=*/12, /*size=*/4)
ZX_CHECK_STRUCT(/*type=*/zx_iovec_t, /*size=*/16, /*align=*/8)
ZX_CHECK_STRUCT_FIELD(/*type=*/zx_iovec_t, /*field=*/buffer, /*offset=*/0, /*size=*/8)
ZX_CHECK_STRUCT_FIELD(/*type=*/zx_iovec_t, /*field=*/capacity, /*offset=*/8, /*size=*/8)
// Skipped zx_channel_call_args_t (zx/ChannelCallArgs): empty placeholder struct.
// Skipped zx_port_packet_t (zx/PortPacket): layout does not match a plain C struct.
