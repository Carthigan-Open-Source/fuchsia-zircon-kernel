// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! ARM SMMUv3 kernel debug console commands (`smmuv3 help`, `smmuv3 list`, `smmuv3 show`,
//! `smmuv3 dumpregs`, `smmuv3 ste`, `smmuv3 cd`, `smmuv3 suspend`, and `smmuv3 resume`).
//!
//! Like the SMMUv2 console commands, output is printed with `dprintf!(ALWAYS, ...)` so that it
//! is never compiled out by a reduced `kernel_debug_print_level`.

use core::num::IntErrorKind;
use core::sync::atomic::Ordering;

use debug::dprintf;
use fbl::RefPtr;
use zx_status::Status;

use crate::arm_smmu::common::mmio::{dump_bitfields, dump_reg};
use crate::arm_smmu::common::utils::{arm_smmu_mode_to_string, bti_mode_to_string};
use crate::arm_smmu::common::{ArmSmmuMode, SmmuEnv};
use crate::arm_smmu::v3::context_table::MAX_CONTEXTS;
use crate::arm_smmu::v3::registers::page1::{EventqCons, EventqProd};
use crate::arm_smmu::v3::registers::{
    Aidr, CmdqBase, CmdqCons, CmdqProd, Cr0, Cr0Ack, Cr1, Cr2, EventqBase, EventqIrqCfg0,
    EventqIrqCfg1, EventqIrqCfg2, Gbpa, Gerror, GerrorIrqCfg0, GerrorIrqCfg1, GerrorIrqCfg2,
    GerrorN, Idr0, Idr1, Idr3, Idr5, IrqCtrl, StrtabBase, StrtabBaseCfg,
};
use crate::arm_smmu::v3::smmu::{INSTANCES, PowerState, SmmuV3, SmmuV3InstanceLock};
use crate::arm_smmu::v3::smmu_bti::SmmuV3Bti;
use crate::arm_smmu::v3::structures::{CdDw0, CdDw1, CdDw3, SteDw0, SteDw1};

#[cfg(all(is_kernel, console_enabled))]
crate::console::static_command!(
    CMD_SMMUV3,
    c"smmuv3".as_ptr(),
    c"SMMUv3 commands".as_ptr(),
    cmd_smmuv3,
    crate::console::CMD_AVAIL_NORMAL
);

/// Kernel console callback for the `smmuv3` command.
///
/// # Safety
///
/// If `argc > 0` and `!argv.is_null()`, `argv` must be properly aligned for
/// [`crate::console::CmdArgs`] and point to at least `argc` initialized
/// [`crate::console::CmdArgs`] elements within a single allocation that remain valid for reads and
/// unmutated for the duration of this call, and each element's `arg_str` must be either null or a
/// valid pointer to a NUL-terminated C string within a single allocated object of size at most
/// `isize::MAX` that likewise remains valid for reads and unmutated for the duration of this call.
#[cfg(all(is_kernel, console_enabled))]
unsafe extern "C" fn cmd_smmuv3(
    argc: core::ffi::c_int,
    argv: *const crate::console::CmdArgs,
    _flags: u32,
) -> core::ffi::c_int {
    let mut parsed_args = [ConsoleArg { str_val: "", u: 0 }; crate::console::MAX_NUM_ARGS];
    let count =
        if argc <= 0 || argv.is_null() { 0usize } else { (argc as usize).min(parsed_args.len()) };
    if count > 0 {
        // SAFETY: `count > 0` implies `argc > 0`, `!argv.is_null()`, and
        // `count <= (argc as usize)` as well as `count <= MAX_NUM_ARGS`, so
        // `count * size_of::<CmdArgs>() <= isize::MAX`. By `# Safety`, `argv` is properly aligned
        // and points to at least `argc` initialized, unmutated `CmdArgs` elements within a single
        // allocation for the duration of this call.
        let raw_args = unsafe { zr::slice_from_raw_parts(argv, count) };
        for (dst, src) in parsed_args[..count].iter_mut().zip(raw_args.iter()) {
            *dst = ConsoleArg { str_val: src.as_str(), u: src.arg_uint };
        }
    }
    SmmuV3::console_cmd(&parsed_args[..count])
}

/// Parsed console argument passed to [`SmmuV3::console_cmd`].
#[derive(Clone, Copy, Debug)]
pub struct ConsoleArg<'a> {
    /// String token.
    pub str_val: &'a str,
    /// Unsigned integer value.
    pub u: u64,
}

fn usage(ret: i32) -> i32 {
    dprintf!(ALWAYS, "Usage: smmuv3 <cmd> [--id <N>]\n");
    dprintf!(ALWAYS, "Valid commands are:\n");
    dprintf!(ALWAYS, "  help       : show this message\n");
    dprintf!(ALWAYS, "  list       : list all discovered SMMUv3 instances.\n");
    dprintf!(ALWAYS, "  show       : print the status of the selected SMMU and its BTIs.\n");
    dprintf!(ALWAYS, "  dumpregs   : print raw register information for the selected SMMU.\n");
    dprintf!(ALWAYS, "  ste <sid>  : print the stream table entry of stream ID <sid>.\n");
    dprintf!(ALWAYS, "  cd <ndx>   : print context descriptor slot <ndx>.\n");
    dprintf!(ALWAYS, "  suspend    : prepare the selected SMMU for power-off.\n");
    dprintf!(ALWAYS, "  resume     : re-initialize the selected SMMU after power-on.\n");
    dprintf!(ALWAYS, "\n");
    dprintf!(ALWAYS, "Params:\n");
    dprintf!(
        ALWAYS,
        "  --id <N>   : the index (from \"list\") of the SMMU to operate on; default 0.\n"
    );
    ret
}

/// Returns the `ndx`th SMMUv3 instance, in creation order.
fn nth_instance(ndx: usize) -> Option<RefPtr<SmmuV3>> {
    ksync::lock!(let mut instance_guard = SmmuV3InstanceLock::lock());
    INSTANCES.get_mut(instance_guard.as_mut().token_mut()).iter().nth(ndx).map(RefPtr::from_ref)
}

/// Parses `arg.str_val` directly as an unsigned `u32` (decimal or `0x`/`0X`-prefixed hex).
///
/// The kernel console's pre-parsed `arg.u` collapses malformed tokens and `u64` overflows to zero,
/// so commands that take a numeric argument parse the raw token directly.
fn required_u32(arg: &ConsoleArg<'_>, what: &str) -> Result<u32, Status> {
    let s = arg.str_val;
    if s.starts_with('+') {
        dprintf!(ALWAYS, "Expected a number for {}, found \"{}\"\n", what, s);
        return Err(Status::INVALID_ARGS);
    }
    let (digits, radix) = if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        if hex.starts_with('+') {
            dprintf!(ALWAYS, "Expected a number for {}, found \"{}\"\n", what, s);
            return Err(Status::INVALID_ARGS);
        }
        (hex, 16)
    } else {
        (s, 10)
    };
    u32::from_str_radix(digits, radix).map_err(|err| match err.kind() {
        IntErrorKind::PosOverflow => {
            dprintf!(ALWAYS, "Value out of range for {} ({})!\n", what, s);
            Status::OUT_OF_RANGE
        }
        _ => {
            dprintf!(ALWAYS, "Expected a number for {}, found \"{}\"\n", what, s);
            Status::INVALID_ARGS
        }
    })
}

impl SmmuV3 {
    /// Entry point of the `smmuv3` kernel console command.
    pub fn console_cmd(args: &[ConsoleArg<'_>]) -> i32 {
        let mut id: Option<usize> = None;
        let mut cmd: Option<&str> = None;
        let mut operand: Option<u32> = None;
        let mut i = 1;
        while i < args.len() {
            let arg = args[i];
            if arg.str_val == "--id" {
                if id.is_some() {
                    dprintf!(ALWAYS, "Duplicate --id argument\n");
                    return usage(Status::ALREADY_EXISTS.into_raw());
                }
                let Some(val) = args.get(i + 1) else {
                    dprintf!(ALWAYS, "Missing value for --id\n");
                    return usage(Status::INVALID_ARGS.into_raw());
                };
                match required_u32(val, "--id") {
                    Ok(val) => id = Some(val as usize),
                    Err(status) => return usage(status.into_raw()),
                }
                i += 2;
                continue;
            }
            if cmd.is_none() {
                cmd = Some(arg.str_val);
            } else if operand.is_none() {
                match required_u32(&arg, cmd.unwrap_or("")) {
                    Ok(val) => operand = Some(val),
                    Err(status) => return usage(status.into_raw()),
                }
            } else {
                dprintf!(ALWAYS, "Unexpected argument \"{}\"\n", arg.str_val);
                return usage(Status::INVALID_ARGS.into_raw());
            }
            i += 1;
        }
        let Some(cmd) = cmd else {
            dprintf!(ALWAYS, "Missing command!\n");
            return usage(Status::INVALID_ARGS.into_raw());
        };

        match (cmd, operand) {
            ("help", None) => return usage(0),
            ("list", None) => {
                ksync::lock!(let mut instance_guard = SmmuV3InstanceLock::lock());
                let mut count = 0usize;
                for (ndx, smmu) in
                    INSTANCES.get_mut(instance_guard.as_mut().token_mut()).iter().enumerate()
                {
                    dprintf!(
                        ALWAYS,
                        "[{}] {} : {}\n",
                        ndx,
                        smmu.name(),
                        arm_smmu_mode_to_string(smmu.op_mode())
                    );
                    count += 1;
                }
                if count == 0 {
                    dprintf!(ALWAYS, "No SMMUv3 instances.\n");
                }
                return 0;
            }
            ("help" | "list", Some(_)) => {
                dprintf!(ALWAYS, "\"{}\" does not take an argument.\n", cmd);
                return usage(Status::INVALID_ARGS.into_raw());
            }
            _ => {}
        }

        let id = id.unwrap_or(0);
        let Some(smmu) = nth_instance(id) else {
            dprintf!(ALWAYS, "No SMMUv3 instance with index {}.\n", id);
            return Status::NOT_FOUND.into_raw();
        };
        match (cmd, operand) {
            ("show", None) => smmu.cmd_show(),
            ("dumpregs", None) => smmu.cmd_dump_regs(),
            ("show" | "dumpregs", Some(_)) => {
                dprintf!(ALWAYS, "\"{}\" does not take an argument.\n", cmd);
                return usage(Status::INVALID_ARGS.into_raw());
            }
            ("ste", Some(sid)) => smmu.cmd_dump_ste(sid),
            ("cd", Some(ndx)) => smmu.cmd_dump_cd(ndx),
            ("ste" | "cd", None) => {
                dprintf!(ALWAYS, "\"{}\" needs an argument.\n", cmd);
                return usage(Status::INVALID_ARGS.into_raw());
            }
            ("suspend", None) => {
                if let Err(status) = smmu.prepare_power_off() {
                    dprintf!(
                        ALWAYS,
                        "{} : prepare_power_off failed ({})\n",
                        smmu.name(),
                        status.into_raw()
                    );
                    return status.into_raw();
                }
            }
            ("resume", None) => {
                if let Err(status) = smmu.reinit_after_power_on() {
                    dprintf!(
                        ALWAYS,
                        "{} : reinit_after_power_on failed ({})\n",
                        smmu.name(),
                        status.into_raw()
                    );
                    return status.into_raw();
                }
            }
            _ => {
                dprintf!(ALWAYS, "Invalid command \"{}\"\n", cmd);
                return usage(Status::INVALID_ARGS.into_raw());
            }
        }
        0
    }

    /// Prints the status of this SMMU and of each of its BTIs (`smmuv3 show`).
    pub(super) fn cmd_show(&self) {
        ksync::lock!(let power_guard = self.lock_power_lock());
        let power_state = *power_guard.power_state();
        ksync::lock!(let guard = self.lock_lock());
        dprintf!(
            ALWAYS,
            "{} : {} mode, {}\n",
            self.name(),
            arm_smmu_mode_to_string(self.op_mode()),
            match power_state {
                PowerState::On => "on",
                PowerState::Off => "off",
                PowerState::NotProbed => "off since boot (capabilities are provisional)",
            }
        );
        if self.op_mode() == ArmSmmuMode::Disabled {
            dprintf!(ALWAYS, "  The hardware has not been touched.\n");
            return;
        }
        dprintf!(
            ALWAYS,
            "  {} stream ID bits, {}-level stream table\n",
            self.sid_bits(),
            if guard.stream_table().is_two_level() { 2 } else { 1 }
        );
        dprintf!(
            ALWAYS,
            "  {} of {} context descriptors in use\n",
            MAX_CONTEXTS - guard.available_ctxs().num_set_bits(),
            MAX_CONTEXTS
        );
        dprintf!(
            ALWAYS,
            "  {} to user mode\n",
            if *guard.user_mode_bound() { "bound" } else { "not bound" }
        );
        dprintf!(ALWAYS, "  {} BTI(s)\n", guard.bti_list().len());
        for bti in guard.bti_list().iter() {
            bti.cmd_show(2);
        }
    }

    /// Dumps raw register information for this SMMU (`smmuv3 dumpregs`).
    pub(super) fn cmd_dump_regs(&self) {
        let page0 = self.page0();
        let page1 = self.page1();
        if page0.is_null() {
            dprintf!(ALWAYS, "{} : registers are not mapped\n", self.name());
            return;
        }
        // Held while the registers are read, so that the instance cannot be prepared for
        // power-off meanwhile.
        ksync::lock!(let power_guard = self.lock_power_lock());
        if *power_guard.power_state() != PowerState::On {
            dprintf!(
                ALWAYS,
                "{} : is powered off, or has not been re-initialized since; its registers cannot \
                 be read\n",
                self.name()
            );
            return;
        }
        macro_rules! dump {
            ($ty:ident, $name:literal, $width:literal, $base:expr) => {
                dump_reg(
                    $name,
                    $ty::read_from(&$base).reg_value() as u64,
                    $width,
                    $ty::OFFSET,
                    $ty::FIELDS,
                    &$base,
                    1,
                );
            };
        }
        dprintf!(ALWAYS, "{} registers\n", self.name());
        let idr0 = Idr0::read_from(&page0);
        dump_reg("IDR0", idr0.reg_value() as u64, 4, Idr0::OFFSET, Idr0::FIELDS, &page0, 1);
        dump!(Idr1, "IDR1", 4, page0);
        dump!(Idr3, "IDR3", 4, page0);
        dump!(Idr5, "IDR5", 4, page0);
        dump!(Aidr, "AIDR", 4, page0);
        dump!(Cr0, "CR0", 4, page0);
        dump!(Cr0Ack, "CR0ACK", 4, page0);
        dump!(Cr1, "CR1", 4, page0);
        dump!(Cr2, "CR2", 4, page0);
        dump!(Gbpa, "GBPA", 4, page0);
        dump!(IrqCtrl, "IRQ_CTRL", 4, page0);
        dump!(Gerror, "GERROR", 4, page0);
        dump!(GerrorN, "GERRORN", 4, page0);
        let has_msi = idr0.msi() != 0;
        if has_msi {
            dump!(GerrorIrqCfg0, "GERROR_IRQ_CFG0", 8, page0);
            dump!(GerrorIrqCfg1, "GERROR_IRQ_CFG1", 4, page0);
            dump!(GerrorIrqCfg2, "GERROR_IRQ_CFG2", 4, page0);
        }
        dump!(StrtabBase, "STRTAB_BASE", 8, page0);
        dump!(StrtabBaseCfg, "STRTAB_BASE_CFG", 4, page0);
        dump!(CmdqBase, "CMDQ_BASE", 8, page0);
        dump!(CmdqProd, "CMDQ_PROD", 4, page0);
        dump!(CmdqCons, "CMDQ_CONS", 4, page0);
        dump!(EventqBase, "EVENTQ_BASE", 8, page0);
        if has_msi {
            dump!(EventqIrqCfg0, "EVENTQ_IRQ_CFG0", 8, page0);
            dump!(EventqIrqCfg1, "EVENTQ_IRQ_CFG1", 4, page0);
            dump!(EventqIrqCfg2, "EVENTQ_IRQ_CFG2", 4, page0);
        }
        if !page1.is_null() {
            dump!(EventqProd, "EVENTQ_PROD", 4, page1);
            dump!(EventqCons, "EVENTQ_CONS", 4, page1);
        } else {
            dprintf!(ALWAYS, "  (register page 1 is not mapped in the peripheral map)\n");
        }
    }

    /// Prints the stream table entry of `stream_id` as it stands in memory (`smmuv3 ste`).
    fn cmd_dump_ste(&self, stream_id: u32) {
        if self.op_mode() == ArmSmmuMode::Disabled {
            dprintf!(ALWAYS, "{} : disabled (the hardware has not been touched)\n", self.name());
            return;
        }
        ksync::lock!(let guard = self.lock_lock());
        let Some(ste) = guard.stream_table().ste(stream_id) else {
            dprintf!(
                ALWAYS,
                "{} : stream ID {:#x} has no stream table entry (transactions are aborted)\n",
                self.name(),
                stream_id
            );
            return;
        };
        let paddr = SmmuEnv::physmap_to_paddr(ste.addr().get());
        // SAFETY: `ste` points to a 64-byte-aligned, zero-initialized `CfgStruct` (`[AtomicU64; 8]`)
        // in a leaf of `self`'s stream table that remains allocated for the lifetime of `self`.
        // Entries are mutated exclusively via shared atomic stores (never `&mut CfgStruct`), so
        // creating `&CfgStruct` cannot alias any mutable reference.
        let ste = unsafe { ste.as_ref() };
        dprintf!(ALWAYS, "{} : stream table entry of stream ID {:#x}\n", self.name(), stream_id);
        // Relaxed loads suffice for a point-in-time diagnostic snapshot.
        dump_bitfields("STE[63:0]", paddr, ste[0].load(Ordering::Relaxed), 8, SteDw0::FIELDS, 1);
        dump_bitfields(
            "STE[127:64]",
            paddr + 8,
            ste[1].load(Ordering::Relaxed),
            8,
            SteDw1::FIELDS,
            1,
        );
    }

    /// Prints context descriptor slot `ctx_ndx` as it stands in memory (`smmuv3 cd`).
    fn cmd_dump_cd(&self, ctx_ndx: u32) {
        if self.op_mode() == ArmSmmuMode::Disabled {
            dprintf!(ALWAYS, "{} : disabled (the hardware has not been touched)\n", self.name());
            return;
        }
        ksync::lock!(let guard = self.lock_lock());
        let Some((cd, paddr)) = guard.context_table().slot(ctx_ndx) else {
            dprintf!(ALWAYS, "{} : no context descriptor slot {}\n", self.name(), ctx_ndx);
            return;
        };
        // SAFETY: `cd` points to a 64-byte-aligned, zero-initialized `CfgStruct` (`[AtomicU64; 8]`)
        // in `self`'s context table that remains allocated for the lifetime of `self`. Slots are
        // mutated exclusively via shared atomic stores (never `&mut CfgStruct`), so creating
        // `&CfgStruct` cannot alias any mutable reference.
        let cd = unsafe { cd.as_ref() };
        dprintf!(
            ALWAYS,
            "{} : context descriptor slot {} ({})\n",
            self.name(),
            ctx_ndx,
            if guard.available_ctxs().test_bit(ctx_ndx) { "free" } else { "in use" }
        );
        // Relaxed loads suffice for a point-in-time diagnostic snapshot.
        dump_bitfields("CD[63:0]", paddr, cd[0].load(Ordering::Relaxed), 8, CdDw0::FIELDS, 1);
        dump_bitfields("CD[127:64]", paddr + 8, cd[1].load(Ordering::Relaxed), 8, CdDw1::FIELDS, 1);
        dump_bitfields(
            "CD[255:192]",
            paddr + 24,
            cd[3].load(Ordering::Relaxed),
            8,
            CdDw3::FIELDS,
            1,
        );
    }
}

impl SmmuV3Bti {
    /// Prints a one-BTI summary at indentation level `ilvl` (`smmuv3 show`).
    fn cmd_show(&self, ilvl: usize) {
        let indent = ilvl * 2;
        let mut sid_buf = [0u8; 128];
        let sids = self.render_sid_list(&mut sid_buf);
        ksync::lock!(let pmt_guard = self.lock_pmt_lock());
        ksync::lock!(let guard = self.lock_lock());
        let quarantine_count = *pmt_guard.quarantined_pmt_count();
        let pmo_count = (pmt_guard.active_pmt_list().len() as u64) + quarantine_count;
        dprintf!(
            ALWAYS,
            "{:indent$}BTI {:#x} \"{}\" : {}\n",
            "",
            self.bti_id(),
            Self::name_display(guard.name()),
            bti_mode_to_string(*guard.mode()),
            indent = indent
        );
        dprintf!(ALWAYS, "{:indent$}  stream IDs : [{}]\n", "", sids, indent = indent);
        match guard.context().as_ref() {
            Some(ctx) => dprintf!(
                ALWAYS,
                "{:indent$}  context descriptor {} at {:#x}, ASID {:#x}\n",
                "",
                ctx.ctx_ndx(),
                ctx.cd_paddr(),
                ctx.asid(),
                indent = indent
            ),
            None => dprintf!(ALWAYS, "{:indent$}  no context descriptor\n", "", indent = indent),
        }
        dprintf!(
            ALWAYS,
            "{:indent$}  {} pinned object(s), {} quarantined\n",
            "",
            pmo_count,
            quarantine_count,
            indent = indent
        );
    }
}
