// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "subprocess.h"

#include <mini-process/mini-process.h>

#include "src/lib/debug/backtrace-request.h"

// This file is compiled into an hermetic code blob using minipr_thread_loop as
// the entry-point symbol. It can have whatever other code it needs, and can
// have .rodata, but cannot have writable data. The build provides it with
// string functions (such as memset and memcpy, which the compiler is always
// free to emit calls to implicitly), but otherwise it must be self-contained.
//
// This function is explicitly placed into the `.text.entry` section so that
// its entry point will be at the start of the code segment in the hermetic
// code blob (see hermetic-code-blob.ld). With no section attribute, the kernel
// will place the entry point in some `.text*` section but may also place
// things like a `.text.unlikely` section before the entry point. With the
// section attribute, the compiler places all the parts of the function in the
// same section. It's still not actually obliged to make the entry point the
// first thing in that section, but in practices it always does.

[[gnu::section(".text.entry")]] void minipr_thread_loop(zx_handle_t channel, uintptr_t fnptr) {
  if (fnptr == 0) {
    // In this mode we don't have a VDSO so we don't care what the handle is
    // and therefore we busy-loop. Unless external steps are taken this will
    // saturate one core.
    volatile uint32_t val = 1;
    while (val) {
      val += 2u;
    }
  } else {
    // In this mode we do have a VDSO but we are not a real ELF program so
    // we need to receive from the parent the address of the syscalls we can
    // use. So we can bootstrap, kernel has already transferred the address of
    // zx_channel_read() and the handle to one end of the channel which already
    // contains a message with the rest of the syscall addresses.
    __typeof(zx_channel_read)* read_fn = (__typeof(zx_channel_read)*)fnptr;

    uint32_t actual = 0u;
    uint32_t actual_handles = 0u;
    zx_handle_t original_handle = ZX_HANDLE_INVALID;
    minip_ctx_t ctx = {};

    zx_status_t status =
        (*read_fn)(channel, 0u, &ctx, &original_handle, sizeof(ctx), 1, &actual, &actual_handles);
    if ((status != ZX_OK) || (actual != sizeof(ctx)))
      __builtin_trap();

    // The received handle in the |ctx| message is used by some commands and is
    // kept alive until the process ends. We basically leak it.

    // Acknowledge the initial message.
    uint32_t ack[2] = {actual, actual_handles};
    status = ctx.channel_write(channel, 0u, ack, sizeof(uint32_t) * 2, NULL, 0u);
    if (status != ZX_OK)
      __builtin_trap();

    do {
      // wait for the next message.
      status = ctx.object_wait_one(channel, ZX_CHANNEL_READABLE, ZX_TIME_INFINITE, &actual);
      if (status != ZX_OK)
        break;

      minip_cmd_t cmd = {};
      zx_handle_t received_handle = ZX_HANDLE_INVALID;
      status = ctx.channel_read(channel, 0u, &cmd, &received_handle, sizeof(cmd), 1u, &actual,
                                &actual_handles);

      if (status != ZX_OK)
        break;

      // Execute one or more commands. After each we send a reply with the
      // result. If the command does not cause to crash or exit.
      uint32_t what = cmd.what;

      do {
        // This loop is convoluted. A simpler switch() statement
        // has the risk of being generated as a table lookup which
        // makes it likely it will reference the data section which
        // is outside the memory copied to the child.

        zx_handle_t handle[2] = {ZX_HANDLE_INVALID, ZX_HANDLE_INVALID};

        if (what & MINIP_CMD_ECHO_MSG) {
          what &= ~MINIP_CMD_ECHO_MSG;
          cmd.status = ZX_OK;
          goto reply;
        }
        if (what & MINIP_CMD_CREATE_EVENT) {
          what &= ~MINIP_CMD_CREATE_EVENT;
          cmd.status = ctx.event_create(0u, &handle[0]);
          goto reply;
        }
        if (what & MINIP_CMD_CREATE_PROFILE) {
          what &= ~MINIP_CMD_CREATE_PROFILE;

          // zx_profile_create() needs a handle to the root job, but we don't have one so
          // we're passing ZX_HANDLE_INVALID. It is expected that this call will fail.
          //
          // Note, we're passing NULL instead of a pointer to a properly initialized
          // zx_profile_info_t. That's to prevent the compiler from getting smart and
          // using a pre-computed structure in the data segment. This function is
          // "injected" into the mini-process so there can be no external dependencies.
          cmd.status = ctx.profile_create(ZX_HANDLE_INVALID, 0u, NULL, &handle[0]);
          goto reply;
        }
        if (what & MINIP_CMD_CREATE_CHANNEL) {
          what &= ~MINIP_CMD_CREATE_CHANNEL;
          cmd.status = ctx.channel_create(0u, &handle[0], &handle[1]);
          goto reply;
        }
        if (what & MINIP_CMD_USE_BAD_HANDLE_CLOSED) {
          what &= ~MINIP_CMD_USE_BAD_HANDLE_CLOSED;

          // Test one case of using an invalid handle.  This
          // tests a double-close of an event handle.
          zx_handle_t handle = ZX_HANDLE_INVALID;
          if (ctx.event_create(0u, &handle) != ZX_OK || ctx.handle_close(handle) != ZX_OK)
            __builtin_trap();
          cmd.status = ctx.handle_close(handle);
          goto reply;
        }
        if (what & MINIP_CMD_USE_BAD_HANDLE_TRANSFERRED) {
          what &= ~MINIP_CMD_USE_BAD_HANDLE_TRANSFERRED;

          // Test another case of using an invalid handle.  This
          // tests closing a handle after it has been transferred
          // out of the process (by writing it to a channel).  In
          // this case, the Handle object still exists inside the
          // kernel.
          zx_handle_t handle = ZX_HANDLE_INVALID;
          zx_handle_t channel1 = ZX_HANDLE_INVALID;
          zx_handle_t channel2 = ZX_HANDLE_INVALID;
          if (ctx.event_create(0u, &handle) != ZX_OK ||
              ctx.channel_create(0u, &channel1, &channel2) != ZX_OK ||
              ctx.channel_write(channel1, 0, NULL, 0, &handle, 1) != ZX_OK)
            __builtin_trap();
          // This should produce an error and/or exception.
          cmd.status = ctx.handle_close(handle);
          // Clean up.
          if (ctx.handle_close(channel1) != ZX_OK || ctx.handle_close(channel2) != ZX_OK)
            __builtin_trap();
          goto reply;
        }
        if (what & MINIP_CMD_VALIDATE_CLOSED_HANDLE) {
          what &= ~MINIP_CMD_VALIDATE_CLOSED_HANDLE;

          zx_handle_t event = ZX_HANDLE_INVALID;
          if (ctx.event_create(0u, &event) != ZX_OK)
            __builtin_trap();
          ctx.handle_close(event);
          cmd.status = ctx.object_get_info(event, ZX_INFO_HANDLE_VALID, NULL, 0, NULL, NULL);
          goto reply;
        }
        if (what & MINIP_CMD_CREATE_PAGER_VMO) {
          what &= ~MINIP_CMD_CREATE_PAGER_VMO;

          zx_handle_t pager = ZX_HANDLE_INVALID;
          if (ctx.pager_create(0u, &pager) != ZX_OK)
            __builtin_trap();
          zx_handle_t port = ZX_HANDLE_INVALID;
          if (ctx.port_create(0u, &port) != ZX_OK)
            __builtin_trap();
          cmd.status = ctx.pager_create_vmo(pager, 0u, port, 0u, 0u, &handle[0]);
          goto reply;
        }
        if (what & MINIP_CMD_CREATE_VMO_CONTIGUOUS) {
          what &= ~MINIP_CMD_CREATE_VMO_CONTIGUOUS;

          // This call will fail because we don't have a bti handle, but that's OK because
          // we only care about *how* it fails.
          cmd.status = ctx.vmo_contiguous_create(ZX_HANDLE_INVALID, ctx.system_get_page_size(), 0u,
                                                 &handle[0]);
          goto reply;
        }
        if (what & MINIP_CMD_CREATE_VMO_PHYSICAL) {
          what &= ~MINIP_CMD_CREATE_VMO_PHYSICAL;

          // This call will fail because we don't have a mmio resource, but that's OK
          // because we only care about *how* it fails.
          cmd.status = ctx.vmo_physical_create(ZX_HANDLE_INVALID, 0u, ctx.system_get_page_size(),
                                               &handle[0]);
          goto reply;
        }
        if (what & MINIP_CMD_CREATE_PAGER) {
          what &= ~MINIP_CMD_CREATE_PAGER;
          cmd.status = ctx.pager_create(0u, &handle[0]);
          goto reply;
        }
        if (what & MINIP_CMD_CHANNEL_WRITE) {
          what &= ~MINIP_CMD_CHANNEL_WRITE;

          uint8_t val = 0;
          cmd.status = ctx.channel_write(original_handle, 0, &val, 1, NULL, 0u);
          goto reply;
        }
        if (what & MINIP_CMD_BACKTRACE_REQUEST) {
          what &= ~MINIP_CMD_BACKTRACE_REQUEST;

          backtrace_request_all_threads();
          cmd.status = ZX_OK;
          goto reply;
        }
        if (what & MINIP_CMD_ATTEMPT_AMBIENT_EXECUTABLE) {
          what &= ~MINIP_CMD_ATTEMPT_AMBIENT_EXECUTABLE;
          zx_handle_t vmo = ZX_HANDLE_INVALID;
          zx_handle_t pager = ZX_HANDLE_INVALID;
          zx_handle_t port = ZX_HANDLE_INVALID;

          // We use builtin_trap to kill off the process in a way
          // that distinguishes a failure in these calls from an
          // intended failure.
          if (ctx.pager_create(0u, &pager) != ZX_OK)
            __builtin_trap();
          if (ctx.port_create(0u, &port) != ZX_OK)
            __builtin_trap();
          if (ctx.pager_create_vmo(pager, 0u, port, 0u, 0u, &vmo) != ZX_OK)
            __builtin_trap();

          cmd.status = ctx.vmo_replace_as_executable(vmo, ZX_HANDLE_INVALID, &vmo);
          goto reply;
        }
        if (what & MINIP_CMD_CHECK_THREAD_POINTER) {
          what &= ~MINIP_CMD_CHECK_THREAD_POINTER;
          uintptr_t value;
#ifdef __x86_64__
          __asm__ volatile("mov %%fs:0, %0" : "=r"(value));
#else
          value = *(uintptr_t*)__builtin_thread_pointer();
#endif
          if (value == MINIP_THREAD_POINTER_CHECK_VALUE) {
            cmd.status = ZX_OK;
          } else {
            cmd.status = ZX_ERR_BAD_STATE;
          }
          goto reply;
        }
        if (what & MINIP_CMD_WAIT_ASYNC) {
          zx_handle_t port = ZX_HANDLE_INVALID;
          if (ctx.port_create(0u, &port) != ZX_OK) {
            __builtin_trap();
          }
          while (1) {
            if (ctx.object_wait_async(original_handle, port, 42, ZX_USER_SIGNAL_0, 0) != ZX_OK) {
              __builtin_trap();
            }
          }
          cmd.status = ZX_OK;
          goto reply;
        }
        if (what & MINIP_CMD_WAIT_ASYNC_CANCEL) {
          zx_handle_t port = ZX_HANDLE_INVALID;
          if (ctx.port_create(0u, &port) != ZX_OK) {
            __builtin_trap();
          }
          while (1) {
            if (ctx.object_wait_async(original_handle, port, 42, ZX_USER_SIGNAL_0, 0) != ZX_OK) {
              __builtin_trap();
            }
            if (ctx.port_cancel_key(port, 0u, 42) != ZX_OK) {
              __builtin_trap();
            }
          }
          cmd.status = ZX_OK;
          goto reply;
        }
        if (what & MINIP_CMD_READ_FROM_USER_ADDR) {
          what &= ~MINIP_CMD_READ_FROM_USER_ADDR;

          zx_vaddr_t user_addr = reinterpret_cast<zx_vaddr_t>(cmd.data);
          cmd.status = *reinterpret_cast<zx_status_t*>(user_addr);
          goto reply;
        }
        if (what & MINIP_CMD_VMO_READ) {
          what &= ~MINIP_CMD_VMO_READ;

          zx_vaddr_t user_addr = reinterpret_cast<zx_vaddr_t>(cmd.data);
          uint64_t data;
          uint64_t* buf = (user_addr != 0) ? reinterpret_cast<uint64_t*>(user_addr) : &data;
          cmd.status = ctx.vmo_read(received_handle, reinterpret_cast<void*>(buf), 0, sizeof(*buf));
          goto reply;
        }
        if (what & MINIP_CMD_VMO_WRITE) {
          what &= ~MINIP_CMD_VMO_WRITE;

          zx_vaddr_t user_addr = reinterpret_cast<zx_vaddr_t>(cmd.data);
          uint64_t data;
          uint64_t* buf = (user_addr != 0) ? reinterpret_cast<uint64_t*>(user_addr) : &data;
          cmd.status =
              ctx.vmo_write(received_handle, reinterpret_cast<void*>(buf), 0, sizeof(*buf));
          goto reply;
        }
        if (what & MINIP_CMD_VMO_GET_INFO) {
          what &= ~MINIP_CMD_VMO_GET_INFO;

          zx_vaddr_t user_addr = reinterpret_cast<zx_vaddr_t>(cmd.data);
          zx_info_vmo_t info;
          zx_info_vmo_t* buf =
              (user_addr != 0) ? reinterpret_cast<zx_info_vmo_t*>(user_addr) : &info;
          cmd.status =
              ctx.object_get_info(received_handle, ZX_INFO_VMO, reinterpret_cast<void*>(buf),
                                  sizeof(*buf), nullptr, nullptr);
          goto reply;
        }
        if (what & MINIP_CMD_DEBUG_READ) {
          what &= ~MINIP_CMD_DEBUG_READ;

          char ch = 0;
          size_t actual = 0;
          do {
            cmd.status = ctx.debug_read(received_handle, &ch, 1, &actual);
          } while (cmd.status == ZX_OK);
          ctx.handle_close(received_handle);
          goto reply;
        }
        if (what & MINIP_CMD_DEBUG_WRITE) {
          what &= ~MINIP_CMD_DEBUG_WRITE;

          // Note that this code is copied into the mini-process without any
          // read-only data, so the message must live on the stack.
          char newline = '\n';
          cmd.status = ctx.debug_write(&newline, 1);
          goto reply;
        }
        if (what & MINIP_CMD_VMAR_MAP_WX) {
          what &= ~MINIP_CMD_VMAR_MAP_WX;

          const uint32_t page_size = ctx.system_get_page_size();
          zx_handle_t vmo = ZX_HANDLE_INVALID;
          if (ctx.vmo_create(page_size, 0u, &vmo) != ZX_OK)
            __builtin_trap();
          if (ctx.vmo_replace_as_executable(vmo, ZX_HANDLE_INVALID, &vmo) != ZX_OK)
            __builtin_trap();
          zx_vm_option_t options = static_cast<zx_vm_option_t>(cmd.data);
          if (options == 0)
            options = ZX_VM_PERM_READ | ZX_VM_PERM_WRITE | ZX_VM_PERM_EXECUTE;
          zx_info_handle_basic_t info;
          if (ctx.object_get_info(vmo, ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr,
                                  nullptr) != ZX_OK)
            __builtin_trap();
          zx_handle_t vmo_dup = ZX_HANDLE_INVALID;
          if (ctx.handle_duplicate(vmo, info.rights & ~static_cast<zx_rights_t>(cmd.data >> 32u),
                                   &vmo_dup) != ZX_OK)
            __builtin_trap();
          zx_vaddr_t addr = 0;
          cmd.status = ctx.vmar_map(original_handle, options, 0u, vmo_dup, 0u, page_size, &addr);
          ctx.handle_close(vmo_dup);
          ctx.handle_close(vmo);
          goto reply;
        }
        if (what & MINIP_CMD_VMAR_PROTECT_WX) {
          what &= ~MINIP_CMD_VMAR_PROTECT_WX;

          const uint32_t page_size = ctx.system_get_page_size();
          zx_handle_t vmo = ZX_HANDLE_INVALID;
          if (ctx.vmo_create(page_size, 0u, &vmo) != ZX_OK)
            __builtin_trap();
          if (ctx.vmo_replace_as_executable(vmo, ZX_HANDLE_INVALID, &vmo) != ZX_OK)
            __builtin_trap();
          zx_vaddr_t addr = 0;
          if (ctx.vmar_map(original_handle, ZX_VM_PERM_READ | ZX_VM_PERM_WRITE, 0u, vmo, 0u,
                           page_size, &addr) != ZX_OK)
            __builtin_trap();
          zx_vm_option_t options = static_cast<zx_vm_option_t>(cmd.data);
          if (options == 0)
            options = ZX_VM_PERM_READ | ZX_VM_PERM_WRITE | ZX_VM_PERM_EXECUTE;
          zx_info_handle_basic_t info;
          if (ctx.object_get_info(original_handle, ZX_INFO_HANDLE_BASIC, &info, sizeof(info),
                                  nullptr, nullptr) != ZX_OK)
            __builtin_trap();
          zx_handle_t vmar = ZX_HANDLE_INVALID;
          if (ctx.handle_duplicate(original_handle,
                                   info.rights & ~static_cast<zx_rights_t>(cmd.data >> 32u),
                                   &vmar) != ZX_OK)
            __builtin_trap();
          cmd.status = ctx.vmar_protect(vmar, options, addr, page_size);
          ctx.handle_close(vmar);
          ctx.handle_close(vmo);
          goto reply;
        }
        if (what & MINIP_CMD_VMAR_MAP_IOB_WX) {
          what &= ~MINIP_CMD_VMAR_MAP_IOB_WX;

          const uint32_t page_size = ctx.system_get_page_size();
          zx_iob_region_t region = {};
          region.access = ZX_IOB_ACCESS_EP0_CAN_MAP_READ | ZX_IOB_ACCESS_EP0_CAN_MAP_WRITE;
          region.size = page_size;
          zx_handle_t ep0 = ZX_HANDLE_INVALID;
          zx_handle_t ep1 = ZX_HANDLE_INVALID;
          if (ctx.iob_create(0u, &region, 1u, &ep0, &ep1) != ZX_OK)
            __builtin_trap();
          zx_vaddr_t addr = 0;
          cmd.status = ctx.vmar_map_iob(original_handle,
                                        ZX_VM_PERM_READ | ZX_VM_PERM_WRITE | ZX_VM_PERM_EXECUTE, 0u,
                                        ep0, 0u, 0u, page_size, &addr);
          ctx.handle_close(ep0);
          ctx.handle_close(ep1);
          goto reply;
        }

        // The following don't send a message so the client will get ZX_CHANNEL_PEER_CLOSED.

        if (what & MINIP_CMD_BUILTIN_TRAP)
          __builtin_trap();

        if (what & MINIP_CMD_EXIT_NORMAL)
          ctx.process_exit(0);

        if (what & MINIP_CMD_THREAD_EXIT)
          ctx.thread_exit();

        // Did not match any known message.
        cmd.status = ZX_ERR_WRONG_TYPE;
      reply:
        actual_handles = (handle[0] == ZX_HANDLE_INVALID) ? 0u : 1u;
        status = ctx.channel_write(channel, 0u, &cmd, sizeof(cmd), handle, actual_handles);

        // Loop if there are more commands packed in |what|.
      } while (what);

    } while (status == ZX_OK);
  }

  __builtin_trap();
}
