# The Zircon ARM SMMU driver.

## Overview

This document is intended to give a high level overview of:
1) ARM SMMU hardware and generally how it functions.
2) The overall structure of the Zircon driver and how it uses SMMU hardware to
   satisfy the Zircon IOMMU syscall API.
3) Assumptions and limitations of the current driver implementation.
4) Possible future directions to add more functionality as the needs arise.

## Where the code is

The driver is written in Rust. Type and method names in this document are the
Rust ones.

| What | Where |
| :--- | :--- |
| `SmmuV2`, `SmmuV2Bti`, `SmmuV2Pmt` | `v2/smmu.rs`, `v2/smmu_bti.rs`, `v2/smmu_pmt.rs` |
| `StreamMatchRegGroup`, `ContextBank` | `v2/stream_match_reg.rs`, `v2/context_bank.rs` |
| Register definitions | `v2/registers.rs` |
| Debug console (`k smmuv2`) | `v2/console.rs` |
| Stage 1 translation tables, the device address space, the page cache | `common/` |
| The seam between the driver and the kernel (or, in host tests, a stand-in for it) | `common/env.rs`, `common/host_env.rs` |
| The `Iommu`, `Bti` and `Pmt` types which dispatch to this driver or the stub IOMMU | `../mod.rs`, `../stub.rs` |
| Host tests (`fx test arm_smmu_tests`) | `tests/host_tests.rs`, with the hardware model in `v2/test_model.rs` and `common/test_model/` |
| Host tests of what happens when two things happen at once | `v2/test_interleavings.rs`, `v3/test_interleavings.rs`; the mechanism is in `common/host_env.rs`, "Test hooks" |
| Host tests which run the driver on several threads | `common/test_model/concurrent.rs`; the mechanism is in `common/host_env.rs`, "Threads" |
| In-kernel tests (`k ut arm_smmu`, `k ut arm_smmu_v2`) | `unit_tests.rs`, `v2/unit_tests.rs` |
| The SMMUv3 driver, which this document does not describe | `v3/`, and [`v3/README.md`](v3/README.md) |

## References

This driver was written using
[`ARM IHI 0062D.c`](https://developer.arm.com/documentation/ihi0062/latest),
aka the "ARM System Memory Management Unit Architecture Specification ®SMMU
architecture version 2.0", as its primary reference.  All references to section
and figure numbers in code comments have been taken from this document, and it
is recommended that engineers working on the code familiarize themselves with
it.

Additionally,
[`ARM DDI 0487K.a`](https://developer.arm.com/documentation/ddi0487/latest/),
aka the "Arm Architecture Reference Manual for A-profile architecture".
Specifically section `D8.3.1` "VMSAv8-64 descriptor formats".

Hardware discovery currently depends on hardware descriptions being present in
the device tree passed to physboot/Zircon by lower levels during boot.
Documentation on how SMMU is described by the device tree can be found
[here](https://www.kernel.org/doc/Documentation/devicetree/bindings/iommu/arm%2Csmmu.txt)

### Terms and Abbreviations

1) SMMU: System Memory Management Unit.  The on-chip hardware used to virtualise
   address spaces for different bus initiators.
2) BTI: Bus Transaction Initiator.  A non-AP device capable of placing
   load/store transactions on the main system bus.  For example, the DMA
   controller of an XHCI unit.  BTIs are a Zircon term, and part of the Zircon
   IOMMU APIs.  It is *not* a term used in ARM documentation.
3) Stream ID or SID:  A unique identifier present in every bus transaction
   initiated by a BTI.  Used by SMMU hardware to identify how transactions
   should be treated, whether it be to allow them with or without address
   translation, or block them as well as what to do when blocking a transaction.
   SIDs are frequently hardwired by a designer into the fixed hardware blocks
   for their SoCs, but can also be somewhat dynamic as when PCIe BDFs are used
   as SIDs for modular hardware.
4) SMRG: Stream Match Register Group.  A set of SMMU registers which implements
   one of the (several) ways to recognize the Stream ID present in a
   transaction, and route it to the appropriate set of user-defined transaction
   handling policies.
5) SMR: Stream Match Register.  One of the two registers which together
   compromise an SMRG.  The SMR holds the filter used to match a set of Stream
   IDs.
6) CB: Context Bank.  A block of SMMU hardware used to implement transaction
   policy for one or more Stream IDs, particularly address translation.  A
   context bank can be thought of as the hardware used to provide a virtual
   address space for a set of Stream IDs linked to this context bank via SMRG
   configuration

## Hardware Overview

A SMMU is logically responsible for either allowing or blocking load/store
transactions initiated by non-AP devices on a per-Stream ID basis, in addition
to determining the final physical address used for the operation, as well as
determining what the initiator hardware sees in the case that a transaction is
blocked.  The three options for a blocked transaction from the initiator's point
of view are:

+ RAZ/WI    : Read as zero, Write ignored.  The initiator will see only zeros
              for reads, and writes will be silently ignored.
+ Bus ABORT : The transaction will not take place, and an ABORT signal will be
              sent to the initiator hardware via the system bus to handle as it
              sees fit.
+ Stall     : The transaction will be stalled and an interrupt raised, allowing
              the OS to "handle" the fault as it sees fit before resuming the
              transaction.

See [Context bank faults](#context-bank-faults) for more details.

Systems are *not* limited to having a single SMMU.  Multiple SMMUs can exist in
system designs, and different initiators in that design may be connected to
different SMMUs, or even no SMMU at all.  The specific topology is entirely
determined by the system designer, and is described in the device tree for the
system.

### Secure and non-secure transactions

When a bus transaction is initiated, there are many properties of the
transaction presented to the hardware in addition to the Stream ID.  One of
these properties is a bit indicating whether or not the transaction is
considered to be "secure".  For example, the transactions used by the output of
a media decryption unit involved in DRM operations may all be flagged as
"secure" so as to allow them to target secure memory set aside by a system's
secure monitor.  The ability of a device to place a secure transaction on the
bus is determined by the SOC implementer and is usually associated with specific
Stream IDs in a hardwired fashion.

SMMU hardware may, but is not required to, support a partitioning in hardware
for handing secure and non-secure transactions.  When supported, many of the
SMMU registers become "banked", which is to say that there are two different
views of the registers seen by APs accessing them depending on whether or not an
AP is currently executing in secure mode or not.  The hardware is arranged such
that secure mode (presumably during early boot) may "claim" groups of hardware
(SMRGs and CBs) needed to implement policy in a way which hides the claimed
hardware from the non-secure mode.

By the time Zircon starts to initialize SMMU hardware, all of the secure
hardware (if any) will have been claimed by the secure monitor and will be
invisible to Zircon.  In general, handling of secure transactions is the domain
of the secure monitor and completely opaque to Zircon.  Secure transaction
processing is outside of the scope of the Zircon driver.

### The life of a transaction

#### Stream Identification

When handling a transaction, the first thing which must happen is stream
identification, starting with secure vs. non-secure identification.
Transactions identified as secure are sent to the secure view of the SMMU
hardware, which is controlled by the secure monitor and outside of the scope of
the Zircon driver.  Non-secure transactions are processed by the hardware which
is under Zircon control.

Following this, the transaction's Stream ID needs to be matched to a policy
configured by the Zircon driver.  There are multiple ways to do this.  Which of
these methods are available will be determined by the version and configuration
of the SMMU hardware.  The purpose of this process is to find an SMRG which
contains the configuration for how to handle the transaction.  If no SMRG can be
found, the global policy will be applied instead, which would typically be
configured to block the transaction.

##### Indexed Mode

The oldest way of doing this is called "Indexed Mode".  When operating in
indexed mode, the Stream ID is used as an index into the array of SMRGs present
in the hardware.  So, if an SMMU has 64 SMRG instances, a Stream ID of 7 would
map directly to SMRG[7] in the hardware.  The only valid stream IDs in the
system would be IDs [0, 63].  It is the responsibility of the system implementer
to ensure that their implemented stream IDs all exist within the valid indexing
range.  If they do not, indexed mode cannot be used.

The Zircon driver does not currently support indexed mode as it is expected to
only ever be used with early versions of the hardware.  If support for hardware
which only implements indexed mode is ever needed, the driver will need to be
extended.

##### Stream Matching

This is the more common mode for Stream ID matching, and the one used by the
Zircon driver.  By default, there are a maximum of 128 SMRGs in an SMMU
instance, each of which contains two registers.  They are:

+ SMR: The "Stream Match Register".  Used to match a group of Stream IDs to this
  SMRG.
+ S2CR: The "Stream to Context Register".  Used to specify either a default
  transaction handling policy, or to forward the handling to a configured
  Context Bank.

As its name implies, the SMR is responsible for the matching process.  It
consists of two 15-bit fields, the mask and the ID, in addition to a single
"valid" bit.  The ID field specifies the Stream ID to match, while the mask
field specifies the "don't care" bits during the matching.  So, a stream ID `X`
matches an SMR if `X & ~SMR.mask == SMR.ID & ~SMR.mask`.  This provision allows
multiple Stream IDs to match a single SMRG as it is not uncommon for devices to
be assigned multiple Stream IDs to use in transactions by the system designer.

During matching, HW logically attempts to match X against all SMRGs for which
`SMR.valid` is set, ignoring invalidated SMRGs.  It is a configuration error to
ever allow a single stream ID to match multiple SMRs.  While it is possible for
some SMMU implementations to detect this condition and raise an exception, the
capability to do so is optional, and the behavior in a situation like this is
considered to be undefined by the base specification.

Basic stream matching supports a maximum of 128 SMRGs and stream IDs of up to 15
bits.  This is currently the only mode supported by the Zircon driver.

##### Extended Stream ID Matching

SMMU hardware may optionally support "extended stream ID matching".  Extended
matching expands the ID and mask fields of the SMR to be 16 bits each, allowing
for 16 bit stream IDs.  A side effect of this is that there is no longer room
for a "valid" bit in the 32-bit SMR, and so the bit needs to be moved to a spare
bit in the S2CR.  The layout of these registers is determined by whether or not
extended matching is enabled via the CR0.EXIDENABLE bit.

The Zircon driver does not currently support extended stream matching.  If the
feature is present and a bootloader left it enabled (`CR0.EXIDENABLE` set), the
driver refuses the instance with `ZX_ERR_NOT_SUPPORTED` outside `disabled` mode;
otherwise it keeps the feature disabled.  (An extended set of SMRG registers
which was left enabled is refused the same way.)  It is likely that support will
need to be added the first time a device with an SMMU which has PCI/PCIe needs
to be supported.  Stream IDs used by PCI devices tend to be the BDF
(bus-device-function) address of the PCI device, and these addresses are 16
bits.

##### Extended SMRG registers

In addition to providing more bits to use when matching, SMMUs may optionally
extend the number of SMRGs beyond the default maximum of 128, up to a new
maximum of 1024.  When supported, additional SMRGs will be present in a register
page separate from the global registers where the default SMRGs live, and will
be used when `CR2.EXSMRGENABLE` is set.

The Zircon driver does not currently support extended sets of SMRG registers.

##### Compressed index matching

In addition to the default index matching, SMMUs may optionally support
"compressed index matching".  Compressed index matching takes a stream ID and
maps it to a 32-bit LUT, whose index is determining by dividing the Stream ID by
four.  Within the 32-bit value, four 4-bit indexes are present with the index
selected being the Stream ID modulo four.  The final 4-bit index is used to
select an SMRG, and importantly a specific S2CR instance.

Compressed index matching allows a system with many Stream IDs to efficiently
map those IDs to a small number of context banks - 16 at most.

Compressed index matching is not currently supported or used by the Zircon
driver.

#### Default Policy implementation

At this point in the transaction, a policy _may_ be implemented.  If the Stream
ID is not matched, the global policy is used.  Otherwise, an SMRG may be
configured to accept the transaction without performing any address translation,
or to block the transaction without translation and produce a fault instead. The
final option is for the SMRG to be configured for "translation" in which case
the transaction proceeds to the context bank configured by the S2CR member of
the SMRG.

Except for "adopted configurations" (see below), the Zircon driver will never
implement policy at the SMRG level.  Instead, all SMRGs will be configured to
use a specific CB, where the transaction's address may or may not be translated
depending on the configure mode of the driver.

#### Context bank processing

After determining the SMRG to use for a transaction, the ID of the associated
context bank is determined and will be used to finish processing of the
transaction.

##### Registers

SMMUs support up to a maximum of 128 context banks.  Each context bank has three
registers in the global address space, as well as a significantly larger
dedicated page of registers located in the second half of the total SMMU address
space.  The global registers are:

+ CBAR: The "context bank attribute register"
+ CBA2R: The second CBAR, now with an awkward 2 in the middle of it.
+ CBFRSYNRA: The "context bank fault restricted syndrome register A", a register
  used in fault handling.

##### Stage 1 vs. Stage 2 translation

In order to support direct hardware access from inside of a virtual guest, SMMUs
may optionally support a second stage of translation in addition to the first.
This said, it is important to note that SMMUs are not required to support _any_
stages of address translation.

When stage two translation is supported and desired, each stage of translation
requires its own context bank.  The first context bank used is determined using
the matched SMRG, while the second (when used) is determined by a stage 1 CBAR
field.  Stage one is responsible for producing an IPA (or intermediate physical
address), while stage two will translate the IPA into a final physical address.
The design intention here is to allow a hypervisor to virtualise memory provided
to a guest operating system, while still allowing hardware under a guest's
direct control to access the host's physical memory subject to hypervisor
translation.  Context banks may be configured via the CBAR for one of four modes
of operation:

+ Stage 2 Translation Only - Used by hypervisors to perform the second stage of
  translation.
+ Stage 1 Translation with Stage 2 bypass - S1 translation is performed, but S2
  translation is skipped entirely.  Presuming stage 1 does not fault, the
  transaction will be accepted.
+ Stage 1 Translation with Stage 2 fault - S1 translation is performed, and S2
  translation is skipped, but will always result in a fault.
+ Stage 1 Translation with Stage 2 translation - S1 translation is performed,
  and then passed along to a stage two translation context.

The Zircon SMMU driver does not currently support stage 2 translation, and will
always configure its context banks to use stage 1 translation with stage 2
bypass.

Note that it is possible for a platform to force Stage 2 translation regardless
of what mode we configure the CBAR for by virtualising the register using
EL2/sEL3, and either explicitly changing the write from Stage 2 Bypass to Stage
2 Translate, or by programming the register that way, but hiding the fact that
it do so from EL1 by reporting Stage 2 Bypass when it is actually configured for
Translate.

##### Stage 1 processing

Stage 1 Context Bank processing of a transaction *always* begins with address
translation, however there is a rather large `*` attached to this statement.
Translation can mean what is traditionally thought of as address translation.
In other words, consulting a HW TLB cache followed by falling back on in-memory
PTEs in the case of a TLB miss.  However, this translation step _can_ be skipped
entirely if the context bank is configured to skip the MMU translation via the
context bank's `SCTLR.M` bit.  Additionally, the MMU may be enabled while also
disabling both of the translation table base registers (TTBRs) ensuring that
every transaction will always fail translation.

Using this feature, the Zircon driver is able to always map recognized stream
IDs to specific context banks, and then implement one of three possible
behaviors.

1) Always allow the transaction.  Stage 1 Translation with Stage 2 Bypass, and
   with the MMU disabled for stage 1.
2) Always block the transaction.  Stage 1 Translation with Stage 2 Bypass with
   the MMU enabled, but both TTBRs disabled, guaranteeing a fault.
3) Perform address translation and conditionally allow or block the transaction.
   Stage 1 Translation with Stage 2 Bypass with the MMU enabled for stage 1, and
   TTBR0 enabled and configured to point to a hierarchy of PTEs used to
   determine specific policy on a page by page basis.

The primary reason for wanting to always use a context bank for determining
policy, even if that policy could be implemented at the SMRG level, is that
using a context bank allows faults to be reported as context bank specific
faults instead of global faults.  This allows a dedicated set of context bank
registers to be used for fault handing, meaning that we will have access to the
faulting address and transaction type, and that the entire context bank could be
stalled so that no fault is missed (the driver does not use stalling today, see
[Context bank faults](#context-bank-faults)).  When faults occur in the global
context, there are limited registers for reporting faults meaning that it is
possible for a second fault to be missed as the registers used for recording the
fault may already be in use because of a previous first fault.

##### Stage 1 translation

When the MMU is enabled for a context bank, address translation is performed in
a fashion more or less identical to how it is done for APs through the main
system.  There exists a single logical TLB cache for the entire SMMU, however
its size and resource partitioning is an implementation detail and not defined
by the common SMMU specification.

Assuming that a valid PTE is found for a given address, the type of access
(read, write, execute) is checked against the PTE's permissions.  If a valid
entry is discovered and the permissions allow the transaction type, the
transaction is permitted.  Otherwise it is denied.

After stage one processing is complete (and because Zircon does not support
stage 2 processing), if the transaction is permitted, it will be conducted.  If
not, it will generate a fault, record the details of the fault in the CB's fault
syndrome registers, and finally deliver an interrupt to the CB's assigned IRQ.

### Interrupts and fault handling

#### Interrupts

As of SMMUv2, an SMMU instance will always have assigned to it:

+ At least one "global" interrupt.
+ One interrupt for every context bank in the system.

While not specified by the SMMUv2 documentation, it is expected that typical
devices will use GIC SPIs to implement these interrupts.  Regardless of how the
interrupts are manifested, the interrupt configuration (which interrupts are are
SMMU global interrupts for a given SMMU, and which interrupts go with each
context bank of an SMMU) are specified out of band, typically by the device tree
configuration supplied to Zircon.

Prior to v2 hardware, there was no guarantee that there would be a dedicated
interrupt for each context bank in the SMMU, and interrupt resources needed to
be shared via explicit assignment by the driver.  The Zircon driver does not
currently support explicit assignment of interrupts in v1 hardware.

#### Global faults

Global faults and their associated interrupts are used to report two main types
of errors: Configuration errors and transaction errors where no assigned context
bank can be located.

Configuration errors are caused by things like:
+ Stream ID matching is ambiguous because there are multiple enabled SMRs which
  match a transactions SID.  The ability of SMMU HW to detect this is optional,
  not all SMMU implementation can do so.
+ An SMR was found, but it attempts to route the transaction to a type of CB
  which is not supported by the hardware, or to a CB instance which does not
  exist.  For example, the transaction could be routed to a valid context bank
  instance, but the context bank could be configured to perform stage 2
  translation, and the SMMU does not support stage 2 translation.
  Alternatively, the SMR might direct the transaction to a context bank which
  does not exist at all (index out of range).
+ An AP attempts to access an SMMU register which is not implemented.

Examples of transaction errors which lack a context bank include:
+ The transaction's SID is not matched by any SMRs.
+ An SMR is discovered, but is configured to fault the transaction before
  forwarding to a context bank.

In either case, the details of the first global fault received will be recorded
in the SMMUs global fault syndrome registers, however there is no way to prevent
faults occurring concurrently.  The first fault wins, and aside from setting a
"more faults happened" bit, the details of subsequent faults will be lost until
the fault is handled and the syndrome registers are reset.  The SMMU
specification published by ARM consider the race handling behavior to be an
implementation detail, and provides no guarantees on _which_ fault will "win the
race" aside from saying that there will be only one winner.  Further details for
concurrent global fault handling can be found in sections 3.3 and 3.8.1 of the
[ARM SMMU TRM](#references).

Global faults are generally difficult to handle, especially when they are
triggered by an unrecognized HW initiator as there are not many good ways to
prevent the HW from continuing its attempted accesses.  The Zircon driver's
current behavior is to attempt to report the first fault's details, but to then
mask the interrupt which signaled the fault and never re-enable it.

It should be noted that there exist systems which don't permit Zircon to handle
global interrupts, blocking any attempt to enable them from the hypervisor.  In
these systems, forcing a global interrupt to happen (by forcing a SID-match
failure) has been observed to cause the system to hang and then reboot after a
short amount of time.  Apparently, for these systems, the system designer
considered a global fault to be so serious as to warrant an immediate reboot,
and handles the processing with a combination of EL2/sEL3 behavior with no
opportunity for the HLOS to collect debugging information.

#### Context bank faults

Context bank faults occur in response to a transaction for which a specific
context bank was successfully identified to process the transaction.  They
typically happen because of either an inability to translate an address due to
the lack of a valid PTE, or because a permission error such as an attempt to
write to a location when only read access is permitted.

One of three behaviors for handling the transaction in hardware can be
configured when a transaction faults and a context bank fault is raised.  They
are:

+ RAZ/WI
+ Bus ABORT
+ Stall

In the case of RAZ/WI behavior, the initiator's transactions read zeros instead
of the memory it wanted to read, and its transaction writes are silently
ignored. The initiator continues to operate and may continue to generate faults
before the first fault can be handled.  In this situation, there is no place for
the SMMU to record details of subsequent faults, so a "multiple-fault" bit is
set in the CB's fault registers and additional details are lost.

In the case of a Bus ABORT, the transaction is not completed at all.  Instead,
an abort signal is raised on the SoC internal system bus (for example, an AXI
bus).  Subsequent behavior depends entirely on the initiator's implementation.
Some initiators may raise an appropriate interrupt indicating that a DMA
encountered a Bus ABORT, but this is not a guarantee.  It could also simply lock
up the hardware and not communicate anything to the driver.  It is entirely up
to the hardware.

Finally, in the case that a transaction is "stalled", the transaction pauses and
an SMMU fault interrupt is raised.  Driver code _could_ handle the fault by
supplying physical memory to back the target transaction and updating the PTE
before allowing the transaction to resume, or it could allow the fault to
propagate delivering either RAZ/WI or Bus ABORT behavior.  The ability to stall
a transaction depends on the SMMUs specific capabilities.  Even when an SMMU
supports stalling, there are a finite number of transaction which can be
concurrently stalled based on the number of stall contexts the SMMU
implementation was synthesized with.

All of this said, the Zircon driver does not currently support of use
transaction stalling features, even when an SMMU supports such a thing.

## Zircon SMMU Driver Details

### Initialization

Zircon SMMU driver instances are instantiated using details provided in the ZBI
in an array of `zbi_dcfg_arm_smmu_v2_driver_t`, one driver instance per structure
instance.  The initialization information passed via ZBI contains a number of
details, however the most critical of these are:

1) The physical base address of the SMMU registers.  This value not only allows
   the driver to discover and configure the hardware, it also serves as the
   unique identifier for the hardware instance.
2) A collections of interrupt IDs and configurations which serve as the Global
   and Context Bank IRQs.
3) An optional collection of stream IDs which are being "handed off" from the
   bootloader level to the HLOS level.  The SMMU hardware has already been
   configured to grant access to these SIDs, and care must be taken by the
   zircon drivers to preserve this access during operation.

When successfully initialized in passthru or enforced mode (see below), the MMIO
ranges and IRQs described by the ZBI become claimed by the driver layer.
User-mode drivers will not be allowed to create physical VMOs which intersect
the MMIO ranges, nor will they be able to create interrupt objects using the
same IRQs.  The exception is the interrupts listed for context banks beyond
those the driver uses (`IDR1.NUMCB`, further limited by
`num_context_banks_override`): the driver neither configures, masks nor
registers them.

When user-mode wishes to access an SMMU instance, it makes a syscall to
`zx_iommu_create` passing a `zx_iommu_desc_arm_smmu_t` instance which contains
the physical address of the desired SMMU instance.  If an SMMU driver instance
with this same address exists and has not already been claimed, the driver
instance becomes bound to the `IommuDispatcher` instance being created by the
user and the call succeeds.  Subsequent calls to `zx_iommu_create` will fail
until all of the handles to the originally created dispatcher have been closed
and the driver instance is returned to the global pool.

### Operational Modes

The Zircon SMMU driver subsystem can be configured to operate in one of three
modes based on the value of the `kernel.arm64.smmu-mode` boot argument.  The
argument gives a default mode, and may then override it for specific instances
by the base address of their registers (`<mode>,<base address>=<mode>,...`).
The default, when the argument is absent, is disabled.  The modes are:

#### Disabled

The drivers are _functionally_ disabled.  Driver instances will still be created
based on ZBI information, however no resources will be claimed, and the SMMU
hardware configuration will not be changed.  (Neither SMMUv2 nor SMMUv3 reads or
writes any hardware register at boot in this mode; registers are read only when
explicitly requested while powered, such as via `reinit_after_power_on` or the
debug console's `dumpregs` command.)  Any attempt by user-mode to create an
IOMMU Dispatcher backed by a disabled SMMU will succeed, however an instance of
the stub IOMMU (`../stub.rs`) will be substituted instead and stub-iommu
behavior will be in effect.  The 8-byte `zx_iommu_desc_arm_smmu_t` descriptor
size is always validated (`ZX_ERR_INVALID_ARGS`); when disabled is the default
mode, a well-sized request whose base address matches no instance gets a stub
IOMMU, while a matching instance's own mode decides (so with
`disabled,<base>=passthru`, a request for `<base>` binds the real `SmmuV2` and a
second request fails with `ZX_ERR_ALREADY_BOUND`).  When only a specific
instance has been disabled, a request must still name an instance the kernel
knows.  User-mode drivers will be allowed to access both MMIO and IRQ resources
which would otherwise be reserved for the kernel driver.  The primary purpose of
"disabled" mode is to provide a bringup path where the kernel driver can be
checked in while still delegating SMMU control to the user-mode driver
framework.  A secondary benefit is that it lets the kernel SMMU console examine
SMMU register state while the hardware is under user-mode control.

#### Passthru

The drivers are operational, but implement only limited enforcement at the
hardware level.  Users can create BTIs with specific stream IDs which will
result in SMR hardware being set up to recognize those stream IDs which will
then be sent to a context bank configured for translation, but with the MMU
disabled.  Initiators using these recognized stream IDs will effectively have
access to the entire system, their addresses will "passed thru" instead of
translated, and the transactions will always be permitted.

If user-mode fails to explicitly unpin a PMT before closing all handles to it,
the behavior of the kernel SMMU driver is similar to the behavior of a Stub
IOMMU driver, but not quite the same.  The leaking of a PMT is considered to be
an error, and will put a user's BTI into a "faulted" state where attempts to pin
new memory for the faulted BTI will be rejected, identical to the behavior of a
stub driver.  The main difference between a stub driver and an SMMU driver
operating in passthru mode has to do with what happens to the leaked pinned
memory.  A stub driver is forced to place the memory into a quarantine pool, not
returning it to the central kernel pool until the driver has completed the
quarantine recovery protocol.  A passthru-SMMU driver, however, will simply
revoke access at the hardware level from the collection of stream IDs which make
up the BTI. *All* transactions initiated by these stream IDs will now always
fault, this time at the context bank level as the context bank's MMU will be
enabled (but with no valid TTBRs) ensuring that translation table walks will now
always fail. This allows the pinned memory which was leaked to be immediately
returned to the central pool instead of needing to linger in a quarantined
state.  Driver code can recover from this always-fault state by following the
quarantine protocol, the same way as is done when using a stub driver.

On SMMUv2, switching a passthru context bank from bypass to faulting is a single
register write (`SCTLR.M`), and the architecture provides no mechanism to wait
for a bypassing transaction that was already in flight inside the SMMU when the
write occurred (IHI 0062D.c section 16.5.29 defines completion synchronization
only for clearing `SCTLR.M` from `1` to `0`); the leaked pin's pages are
released after the context bank's `TLBSYNC`, which in practice is long after.
SMMUv3 provides an architectural completion guarantee via `CMD_CFGI_STE` and
`CMD_SYNC`.

When operating in passthru mode, the kernel claims all of the hardware resources
associated with the SMMU instance (except as noted under Initialization).  User
mode will not be able to access either the MMIO registers, nor any of the
assigned SMMU IRQs.

#### Enforced

The drivers are operational and implement full enforcement at the hardware level
on a per-page level, and with access type enforcement.  When operating in
enforced mode, the act of calling `zx_bti_pin` on a VMO not only pins the pages
(preventing the VMM from swapping them out for different physical pages), but
also creates a mapping in the device's address space with the proper permissions
allowing the device to access the underlying physical pages. Attempts by
recognized stream IDs to access memory which has not been explicitly pinned for
their BTI (meaning that there is no valid mapping in the device's address space)
will result in a [context bank fault](#context-bank-faults) and the BTI entering
a faulted state. Similarly, attempts to access memory with at an address with a
valid PTE, but with the wrong permissions (attempting to write read-only memory,
attempting to fetch for execute memory with no execute permissions) will also
result in a fault.  None of the existing PTEs will be invalidated as a result of
this; the hardware will continue to be allowed to access its pinned memory
provided that its addresses and access flags are valid as defined by the context
bank's current PTEs.  Attempts to pin new memory, however, will be denied. As
with the other modes, once a BTI is in a faulted state, drivers may recover from
the faulted state by following the standard quarantine protocol.

A side effect of operating in enforced mode is that hardware views of pinned
memory will now always be contiguous, thanks to the active re-mapping being done
by the MMU.

When operating in enforced mode, the kernel claims all of the hardware resources
associated with the SMMU instance (except as noted under Initialization).  User
mode will not be able to access either the MMIO registers, nor any of the
assigned SMMU IRQs.

NOTE: Both enforced and passthru modes configure stage 1 context banks.  Outside
`disabled` mode, an SMMUv2 which does not implement stage 1 (`IDR0.S1TS == 0`)
is refused with `ZX_ERR_NOT_SUPPORTED`.

### Kernel Driver Internals

#### The Dispatcher Facing Objects

Kernel IOMMU drivers must provide implementations of three different interfaces
to the dispatcher level of the kernel so that it can implement the syscall
interface.  For the SMMU driver, these implementations are:

##### `SmmuV2`

This is what an `Iommu` (`../mod.rs`) holds for an SMMU.

The primary purpose of this interface is to create BTI interfaces with specific
stream IDs in response to user-mode requests.  In addition to the interface
contract, the `SmmuV2` implementation is generally responsible for managing much
of the hardware bookkeeping and resource allocation.

It:
+ Determines the capabilities of the underlying hardware during initialization
  based on the resources passed to it via the ZBI.
+ Implements the top level "operational mode" rules.
+ Manages the allocation of SMRG and Context Bank hardware.
+ Manages IRQ allocation and bookkeeping as well as implementing top-level IRQ
  handling policy.
+ Manages "adoption" of HW configuration which was "handed off" to Zircon by the
  bootloader chain (see [Initial Lock-down and Adopted
  Hardware](#initial-lock-down-and-adopted-hardware)).
+ Collects resources and constructs BTIs based on higher level requests.

##### `SmmuV2Bti`

This is what a `Bti` (`../mod.rs`) holds for an SMMU.

A BTI (or "Bus Transaction Initiator", a Zircon term) is a kernel object
representing "Some non-AP hardware which is able to post read/write transactions
to the main system bus".  Basically, any HW block which does DMA is a BTI, as
are any non-AP co-processors who are not subject to the main AP MMU when doing
things like fetching instructions and fetching/storing data.

A good mental model for a BTI is that it is the object which manages the
bookkeeping which defines the virtual address space seen by a "device", and a
"device" is something which initiates read/write transactions against that
address space from any one of a collection of Stream IDs which are configured by
user-mode BTI creation requests.

SMMU BTIs are constructed during a call to `create_bti` on the `SmmuV2`.  A
single `bus_txn_id` argument is provided by user-mode and specifies the Stream
ID(s) to be assigned to this BTI instance.  Currently, the parameter carries the
mask and value fields used to program an SMR, with the value packed into bits
0-15 and the mask packed into bits 16-31.  Each field may only use as many bits
as the hardware has stream ID bits (`IDR0.NUMSIDB`, at most 15); a `bus_txn_id`
with any other bit set is rejected with `ZX_ERR_INVALID_ARGS`.  (BTIs are also
constructed during initialization, for streams handed off by the bootloader;
see [Initial Lock-down and Adopted
Hardware](#initial-lock-down-and-adopted-hardware).)

Any attempt to create a new BTI which shares any Stream IDs with a currently
active BTI will fail.  Each SID must always map to exactly one policy, or none
at all.

Each `SmmuV2Bti` instance logically owns at least one `StreamMatchRegGroup`, and
exactly one `ContextBank` object (an adopted BTI whose streams the bootloader
did not route to a context bank has none).  Currently, the only way for a BTI
instance to have _more_ than one SMRG object in its collection would be for it
to adopt that configuration from one handed off from the bootloaders, however in
the future it may be necessary to extend the user-facing APIs with SMMU
extensions which allow driver framework code to add additional SMRG definitions
to BTIs after creation as it is perfectly legal for a system designer to group
together multiple stream IDs into one logical device which cannot be represented
using a single SMR value/mask pair.

The primary user-facing purpose of a BTI object is to manage the "mapping"
portion of a `zx_bti_pin` operation.  Higher level code is responsible for
"pinning" a VMO using a `PinnedVmObject`, which prevents the VMM from swapping
out or relocating any of the physical pages which back the pinned range of the
VMO.  Ownership of the pinned VMO object is then given to the `SmmuV2Bti`
implementation via the `map` call.  If the `SmmuV2Bti` instance is not in a
faulted state, it is responsible for setting up any required PTEs and performing
any TLB maintenance needed to locate the `PinnedVmObject` in the device's
virtual address space (with the proper permissions) before transferring
ownership of the `PinnedVmObject` to newly constructed `SmmuV2Pmt`
instance.

##### `SmmuV2Pmt`

This is what a `Pmt` (`../mod.rs`) holds for an SMMU.

The primary job of a "Pinned Memory Token" is to manage the lifecycle of regions
of memory pinned using a `zx_bti_pin` syscall.  Three methods in particular need
to be implemented to allow the dispatcher level to operate properly.

###### `query_address`

Given an offset into the pinned memory, returns the address of the memory in the
_devices virtual address_ space.  When the `SmmuV2Bti` is operating in passthru
mode, this will simply be the physical address of the memory.  When operating in
enforced/translation mode, it will be an actual device vaddr which will be
translated by the MMU hardware to the true physical address during transactions.

The dispatcher and syscall levels of code use `query_address` to build the
scatter-gather map for user-mode during a `zx_bti_pin` operation.  User-mode
does not have any direct access to this method.

###### `release_pinned_memory`

Called in response to a user's call to `zx_pmt_unpin`.  This is the formal
signal to a BTI that a driver is finished accessing the memory which had been
pinned for it.  PMT instances work with their owner BTIs to remove any PTEs
which define the translation from the device virtual address space to the
underlying pinned physical pages, flushing the TLBs in the process to revoke
access.  Then the owned `PinnedVmObject` can be destroyed, unpinning the memory
and allowing it to be actively managed by the VMM once again.

###### `on_dispatcher_zero_handles`

Called by the dispatcher level when the final handle to the dispatcher has been
closed and the dispatcher is about to destroy itself.  Assuming that the
PMT has been formally unpinned already, no special actions are taken.
Otherwise, this PMT has been leaked, likely because a driver has crashed with
memory still in a pinned state and with their hardware potentially still
initiating transactions to access that pinned memory.

In this situation, PMTs work with their owner BTIs to cause the BTI to enter its
fault state, denying requests to pin new memory until the driver has signaled
that it has regained control of its hardware by calling `release_quarantine` on
its BTI instance (typically after a driver restart).  In passthru mode this
removes *all* access that the BTI's Stream IDs have been granted.  In enforced
mode only the leaked PMT's mappings are removed; the BTI's other pinned memory
stays mapped and usable.

Note: Strictly speaking, a BTI does not *have* to enter a fault state when a PMT
is leaked if it is operating in fully enforced mode.  Unlike when operating in
passthru mode, where enforcement is an all-addresses-or-no-addresses thing,
access to the _specific_ pages which were leaked can be (and is) revoked without
affecting other grants.  This said, a conscious design decision was made to put
the BTI into a faulted state, in which it refuses new pins, anyway.  Drivers
need to be portable and ready to run on any Iommu, whether it is the stub
implementation, an "SMMU" implementation running in an arbitrary mode, or
something totally different.  It is important that the driver consistently
follow the explicit pinning and unpinning rules at all times, and consistently
enforce these rules (even if they don't need to be enforced to ensure security)
is seen as an important part of helping them to do so.

### A BTI whose last handle is closed

When the last handle to a BTI is closed, the BTI ends at once if it has no
active PMTs, unless it is a passthru BTI with a quarantine (below).  Otherwise
it becomes **orphaned**: it stays as it is, in the SMMU's list and holding its
stream match register groups and context bank, until its last active PMT has
gone, and then ends (again except for a quarantined passthru BTI).

A **leaked** pin (a PMT whose last handle is closed without `zx_pmt_unpin`) puts
its BTI into the fault state, and what happens to the memory depends on the mode:

- **Enforced**: the pin's mappings are removed, and its pages given back.  The
  BTI's other pins stay mapped and usable (with `SCTLR.HUPCF = 1` set so a
  subsequent fault on the unmapped region does not block valid DMA on hardware
  implementing hit-under-fault; note that IHI 0062D.c section 3.7.1 permits an
  implementation to ignore `HUPCF` and treat it as `0`, in which case a second
  fault while `FSR` is nonzero can still terminate other transactions until
  `zx_bti_release_quarantine` clears `FSR`); it refuses new pins until its
  holder calls `zx_bti_release_quarantine`.  If instead the BTI's last handle
  is closed, nothing is lost: the BTI ends when its remaining PMTs have gone, and
  a new BTI for the same streams starts with nothing mapped.
- **Passthru**: there is nothing to remove; access is all of memory or none.  The
  BTI's context bank is made to fault everything, and the pin's pages are given
  back to the system straight away, since the device can no longer reach them.
  `zx_bti_release_quarantine` is the holder saying that its device has stopped,
  and returns the BTI to bypass.

**A passthru BTI which is orphaned with a quarantine is never ended.**  Its
streams go on faulting, and `zx_bti_create` for any of them fails with
`ZX_ERR_ALREADY_EXISTS`, until the system is restarted.  With the last handle
gone, nobody is left who can say that the device has stopped, and a new BTI in
passthru mode would mean bypass, immediately, for a device which may still be
writing to pages that have been freed and reused.  No memory is lost; the device
is, along with one context bank and its stream match register groups.

That is acceptable because of who holds BTIs above the kernel.  A BTI is created
and kept by the bus driver, not by the driver of the device: the platform bus
creates each BTI once, caches it, and hands out duplicates.  A device driver
which crashes closes only its duplicate.  Its pins are leaked and the BTI faults,
but the BTI is not orphaned; if the driver is configured with
`host_restart_on_crash`, the restarted driver is handed the same BTI, stops its
device, and calls `zx_bti_release_quarantine` before pinning anything (the
existing convention for a driver at start-up, under any IOMMU).  For any
non-colocated driver host whose root driver does not set `host_restart_on_crash`
(including the platform bus, which inherits that default), driver manager reboots
the system on a host crash.  The last handle only goes if the platform bus's
process exits or is deliberately stopped.

**Anything else which hands out BTIs for devices behind an SMMU must keep a
handle in the same way.**  A provider which creates a BTI on request and gives
it away turns every crash of a device's driver, in passthru mode, into the loss
of that device until restart.  (It would also find that a second request for the
same device fails with `ZX_ERR_ALREADY_EXISTS` while the first BTI exists: an
SMMU refuses a second BTI on a stream.)

### Locking

The kernel SMMU driver needs to execute operations starting from two primary
locations.

+ In response to calls made from syscall and Dispatcher implementations.  These
  calls are made from thread context and can safely perform operations which
  involve allocating heap memory, fetching and returning pages from/to the PMM,
  looking up pinned physical addresses, and unpinning previously pinned memory.
+ In response to exceptions taken in response to fault IRQs.  No actions taken
  in this context are allowed to perform the memory-related operations described
  above.  Blocking is not allowed, and mutexes cannot be obtained.

Very little is done in IRQ context.  A context bank's fault interrupt handler
masks its interrupt line, notes under `irq_lock` that the bank has a fault to
deal with, and schedules the SMMU's fault worker (`SmmuWorker`, backed by
Zircon's `QueueType::General` DPC queue).  The worker runs in thread context
under `fault_lock`, puts the faulting BTI into `Fault` mode (which may rewrite
the context bank's registers and wait for a TLB invalidation to complete), and
logs the fault report after releasing the BTI's lock.  Hardware waits spin for
as long as the hardware normally takes (100 microseconds), then sleep with
bounded exponential backoff (50 microseconds up to 1 millisecond) between polls,
and panic if the hardware has still not answered after 10 seconds.

`irq_lock` is the only spinlock in the SMMUv2 driver (`FaultBufferLock`, held
across formatting and emitting a context fault report, is a mutex).  (The global
fault interrupt handler runs in IRQ context: it masks its line, reads and
acknowledges the global fault status, and waits for nothing.)

#### Smmu Locks

The top level `SmmuV2` object contains four locks, and there are two more which
belong to no instance.  In the order in which they are taken (note that the
BTI's `pmt_lock` and `lock` sit between `fault_lock` and the leaf locks below,
and `irq_lock` and `FaultBufferLock` are unordered siblings that are never held
together), they are:

+ The `SmmuV2InstanceLock`.  A singleton mutex used to protect the global
  collection of Smmus instances as they are created, and as users attempt to
  create Iommu dispatchers representing specific Smmu instances.  When needed,
  this lock must be held before any other locks.
+ The `power_lock`.  A mutex which serializes `prepare_power_off`,
  `reinit_after_power_on`, `init`, and the console's `dumpregs` (see
  [Power](#power)).  It is taken before the per-instance locks below
  (`power_lock -> lock -> fault_lock`), and by nothing a BTI's holder can call.
+ The main lock, or just `lock`.  Also a mutex, the main Smmu lock needs to be
  held for the duration of most user-facing operations. Binding a specific SMMU
  to a dispatcher instance, creating or destroying BTIs, and allocating
  SMRG/Context-Bank objects to use with BTIs are all operations which require
  holding the main SMMU lock.
+ The `fault_lock`.  A mutex that serializes context-bank fault processing
  (`process_context_faults_bounded` / `drain_context_faults`) across
  `fault_worker` turns and `prepare_power_off`, and preserves a round-robin scan
  cursor across bounded DPC slices.
+ The `irq_lock`.  A spinlock which is used to protect IRQ vector state during
  IRQ dispatch, association/disassociation, and fault-worker handoff.  See
  [below](#the-irq-lock-and-context-bank-interrupts) for more details.
+ The `FaultBufferLock`.  A singleton mutex around the buffer in which the fault
  worker or power-off path composes its report of a context fault.  Nothing else
  is taken with it held.


##### The IRQ Lock and Context Bank Interrupts

The interrupts owned by the SMMU come in two flavors, global interrupts and
context bank interrupts.  During initialization in passthru or enforced mode,
the SMMU will register its global interrupts, and the interrupt of each context
bank it manages (every bank it may hand out), with the Zircon interrupt driver
(using `register_int_handler`), specifying the dispatch target and masking the
interrupts in the process.  This
registration lasts for the life of the system, and prevents user-mode from
claiming the interrupts.  (An SMMU in disabled mode registers none, and the
interrupts of context banks beyond the number the driver was given are left
untouched.)  The Zircon interrupt drivers serialize calls to
`register_int_handler`, `unregister_int_handler`, and the dispatching of
interrupts using an internal spinlock.  Other interrupt operations (such as
masking and unmasking) are _not protected by this internal spinlock_.

Global interrupts are unmasked at the end of `SmmuV2::init` (for an instance
which is off at boot, by its first `reinit_after_power_on`), and again by each
`reinit_after_power_on` for any line not marked `masked_by_fault`.  They are
handled per line by the top level `SmmuV2` object.  The handler masks its line:
if `irq_live` is false it leaves `masked_by_fault` clear so the next
`reinit_after_power_on` unmasks it; otherwise it sets `masked_by_fault` (even
when `GFSR` reads 0) and nothing unmasks that line again.

No interrupt line is unmasked while the hardware is not in use (see
[Power](#power)).  Where this section says a line is unmasked, it is then only
recorded as wanted, and unmasked by `reinit_after_power_on`.

When a BTI is created, it needs to associate its instance with the specific
interrupt, and unmask the interrupt so that it can fire.  When it is time for
the BTI to shutdown and become destroyed, it needs to remove its association,
mask the interrupt, and synchronize with any interrupt dispatch which may be in
flight.

The `irq_lock` is used to synchronize these association/disassociation events
against in-flight IRQ dispatch.  The main `SmmuV2` instance maintains a set of
`ContextIrqVector` instances protected by the `irq_lock`.  In this structure,
there is a `RefPtr` to the BTI instance which the interrupt targets, as well as
flags: `enabled` (the line is unmasked for the associated BTI), `pending` (the
handler has seen an interrupt which the fault worker has not picked up yet),
`in_flight` (an interrupt has been taken for a BTI and has not been fully dealt
with), and `in_flight_waiter` (a BTI shutdown under `SmmuV2::lock` is waiting on
`in_flight_event` for `in_flight` to clear).

If a BTI's lock needs to be held concurrently with `irq_lock`, the BTI lock must
be held first.

During association, `irq_lock` is held while clearing any stale `pending` bit
from a prior unassociated bank, recording a reference to the BTI in the
`ContextIrqVector`, marking it `enabled`, and unmasking the interrupt.

During dispatch, `SmmuV2::handle_context_irq` holds `irq_lock` as it masks the
interrupt and marks its `ContextIrqVector` as `pending` and, if there is an
associated BTI, as `in_flight` (with `enabled = false`).  It then drops the lock
and schedules `fault_worker`.  It takes no reference to the BTI and no BTI lock.

The fault worker (`SmmuV2::process_context_faults_bounded`) runs under
`fault_lock` and processes at most `MAX_FAULTS_PER_DPC_TURN` (8) banks per DPC
turn, starting from `fault_scan_cursor` so high-index banks cannot be starved.
On each iteration a single `irq_lock` hold finalizes the previously delivered
bank (`in_flight = false` when `!pending`, clearing `in_flight_waiter` so
`in_flight_event` can be signaled once `irq_lock` drops) and pops the next
pending bank along with a local reference to its BTI.  Outside `irq_lock`, the
worker acquires the BTI's `lock`, verifies the BTI still owns that context bank,
takes the fault registers, transitions the BTI into `Fault` mode, releases the
BTI's `lock`, emits the fault report under `FaultBufferLock`, and drops its
local BTI reference before the next `irq_lock` turn clears `in_flight`.  If the
per-turn cap was reached or an earlier bank became `pending` again during the
pass, `fault_worker_thunk` reschedules `fault_worker`.  The worker never takes
the SMMU's main `lock`.

Finally, as a BTI shuts down, it removes its association and guarantees that
there are no interrupts in flight anymore.  This is done under the SMMU's main
`lock` (ensuring at most one waiter on `in_flight_event` at a time), without
holding the BTI's `lock`.  After resetting `in_flight_event`, it holds
`irq_lock` while clearing the BTI reference and `enabled`, masking the
interrupt, and setting `in_flight_waiter = true` if `in_flight` is set.  Once
`irq_lock` is dropped, if `in_flight` was set, the thread waits directly on
`in_flight_event` until the fault worker signals completion.

#### BTI Locks

The `SmmuV2Bti` object contains two locks, `lock` and `pmt_lock`, both mutexes.
When both locks must be held, `pmt_lock` must be acquired first.

##### The main BTI `lock`

The main `lock` must be held for the majority of operations which affect the
underlying hardware state of the BTI.  These include:

+ Assigning a new SMRG.
+ Changing modes, including either entering the "faulted" or "shutdown" states.
+ Exiting a faulted state.
+ Generally, manipulating any of the registers owned by the BTI via its SMRG and
  Context Bank objects.

As noted earlier, if a BTI's lock must be held while also holding the owning
SMMU's `irq_lock`, the BTI's lock must be acquired first.  Currently, this only
needs to happen while:

1) Associating a new BTI with its context bank interrupt, and enabling it.
2) Re-enabling the interrupt: when a BTI is released from its fault state (a
   release of one which is not in it leaves the interrupt, and any fault the
   bank has recorded, alone: the fault worker is yet to hear of that fault, and
   acts on it), after an interrupt for which the context bank had recorded no
   fault (including under the SMMU's main `lock` when reached from
   `prepare_power_off`'s `drain_context_faults`), and from the console's `lock`
   command (for passthru BTIs, also under the SMMU's main `lock`).
3) Updating `consecutive_no_fault` in `deliver_context_fault` or
   `power_take_context_fault` when a real fault is observed on the context bank.

(Removing the association during shutdown is done under the SMMU's main lock and
the `irq_lock`, without the BTI's lock.)

Special care is taken during the shutdown sequence to ensure that there is no
fault in flight after the BTI reference held by the IRQ registration has been
cleared: the interrupt handler marks the bank's fault as in flight, the fault
worker clears the mark when it has finished with the BTI, and a shutdown waits
for that.

##### The main BTI `pmt_lock`

A BTI's `pmt_lock` is used:

+ When creating a new PMT and adding it to the active collection.
+ When removing a PMT from the active collection, whether it was leaked or not.
+ When manipulating page table entries when the BTI is operating in translation
  mode, either to create or remove entries in response to the creation,
  destructing, or quarantining of PMTs.
+ To protect the state of PMTs themselves (see below).

#### PMT Locks

The `SmmuV2Pmt` object currently does not have any lock of its own.  (Its
`pmt_lock` member takes no space and locks nothing: it gives the type the lock
class of its owner's `pmt_lock`.)  Instead, all `SmmuV2Pmt` hold a reference to
their owning `SmmuV2Bti` object which is valid for the entire life of the
`SmmuV2Pmt` object, released only when the `SmmuV2Pmt` is finally destroyed.
`SmmuV2Pmt` state is protected using their owning `SmmuV2Bti`'s `pmt_lock`: a
method which touches that state takes the `LockToken` of the owner's `pmt_lock`
as an argument, so it cannot be called without the lock held.

### Resource ownership

The SMMU hardware resources consist mostly of registers which represent a pool
of SMRGs, and a pool of Context Banks.  `StreamMatchRegGroup` and
`ContextBank` objects are created to own the specific registers which
are associated with the logical hardware instances, however the registers
themselves are not protected with individual locks at this level as doing so can
easily lead to a very complex locking structure with a great deal of potential
for lock ordering issues leading to deadlock.

Instead, post-initialization, resource ownership is managed using an ownership
pattern.  When SMRG/CB registers are not in active use, they are logically owned
by the SMMU instance and are protected by the SMMU's main lock; there is then no
`StreamMatchRegGroup` or `ContextBank` object for them, only a bit in the SMMU's
masks of what is available.

During successful BTI initialization, available SMRG and CB instances are
identified, a BTI object is constructed, and ownership of the SMRG/CB registers
is transferred to the newly created BTI object.  While the BTI exists, the
SMRG/CB registers are owned by the BTI and protected by the BTI's main lock,
which must be held any time that registers are to be accessed, including by the
fault worker.  (The objects are held in members of the BTI which are guarded by
that lock, so this much is checked when the driver is compiled.)  There are
three exceptions, all under `power_lock` and the SMMU's main lock:
`prepare_power_off`'s `RegShadow::fill_all` reads slots that have never been
written yet (recording into the shadow only when the slot is still unfilled, so
a concurrent BTI write always wins); `reinit_after_power_on` invalidates stream
match registers and disables context banks which BTIs hold, at a time when the
BTIs' own accesses reach only the register shadow; and the console's register
dump reads the raw hardware registers directly.  At the end of the BTI's life,
register ownership is logically transferred back to the SMMU instance making the
hardware available for reuse by a new BTI instance in the future.

Global fault syndrome registers are *always* owned by an SMMU instance, and are
protected by the SMMU's `irq_lock`.  (`init` and `reinit_after_power_on` clear
them under the `power_lock` and the main lock instead, while no interrupt
handler touches a register.)

### Initial Lock-down and Adopted Hardware

When the Zircon SMMU driver is operating in either Passthru or Enforced mode,
during initialization it attempts to "lock down" all of the discovered hardware.
It will attempt to set the default global policy to fault transactions, disable
all SMRGs, and configure all context banks to always produce faults.  As the
system boots, user-mode code will create BTIs configured with the proper stream
IDs and delegate these to driver who will use them to pin memory, giving their
hardware access to the physical memory it needs.

That said, sometimes there is hardware which is configured in the early stages
of boot, and which the system designer means to leave in its early statically
configured state.  In other words, some of the SMMU configuration present when
the HLOS takes over is supposed to be simply kept as is.  This is signaled to
the HLOS via device-tree entries which provide a set of SIDs using SMR
value/mask notation.  The device-tree property used to signal this is
`qcom,handoff-smrs`.  The kernel driver does not read the device tree: the boot
shim passes up to 16 of these value/mask entries in the SMMU's ZBI item
(`handoff_smrs`, `handoff_smr_cnt`).

Before locking everything down, the zircon driver goes looking for these
"handoff" SID values in the current hardware configuration.  It will proceed to
synthesize BTIs from the hardware state by:

1) Finding all valid SMRGs which intersect any of the handed-off SIDs.
2) Grouping all of the SMRGs together which share a target context bank into a
   single BTI which owns the set of SMRGs as well as the context bank.
3) Creating an independent BTI with no context bank for any SMRG which is not
   configured to use a context bank at all (bypass, or fault).

An SMRG which cannot be adopted (its S2CR type is reserved, its stream IDs
overlap a group already adopted, or the context bank it names is out of range or
cannot be adopted) is not adopted.  It is disabled, and locked down with the
rest.

The BTIs created this way are considered to be in the "Adopted" state.  Adopted
BTIs are the only BTIs in the driver who can exist without a context bank, and
only if that was the way they were configured during boot.  Any attempt to
create or configure a BTI with a SID which is currently part of an Adopted BTI
will be rejected.  Adopted BTIs cannot be managed by user-mode code, they simply
maintain the configuration they were given by the early stages of system boot.

In so many words: a handoff stream keeps the routing the bootloader gave it for
as long as the system runs.  That holds whatever mode the SMMU is operating in.
An SMMU in enforced mode enforces nothing on a handoff stream; a device on one
which was left in bypass can reach all of memory.  Listing a stream as handed
off is vouching for its device for good.

There are limits to this:

+ A handoff stream which the bootloader left translating through stage 1 tables
  of its own is not supported.  A stage 1 context bank can be adopted with its
  MMU off (bypass), or with its MMU on and both TTBRs disabled (fault).  If the
  driver finds a translation table enabled in a stage 1 context bank it is
  adopting, it panics during initialization.  A stage 2 context bank is adopted
  as it is, translating, with only a warning.
+ Around a power cycle a handoff stream faults like every other, from
  `prepare_power_off` until `reinit_after_power_on` has put its registers back
  (see [Power](#power)).
+ An SMMU which is off at boot has no handoff streams: any listed for it are
  ignored with a warning.
+ A handoff entry keeps the *stream match register groups the bootloader
  programmed*.  A stream which got through only because the whole SMMU was
  bypassing (or which matches no valid stream match register group) is not
  kept; nothing is adopted from an SMMU found with `SMMU_sCR0.CLIENTPD == 1`.

### The register shadow

An SMMUv2's configuration is its registers, and the driver does not choose all of it. What it
inherits from whatever a bootloader or firmware left:

- **Global registers, decided one by one.** Today: the memory attribute overrides in
  `SMMU_sCR0` and the rest of `SMMU_sCR2`, which it changes by read-modify-write, and the
  IMPLEMENTATION DEFINED `SMMU_sACR`, which it leaves untouched on non-MMU-500 instances and
  updates by read-modify-write on Arm CoreLink MMU-500-family instances (`MMU_500` in `params`,
  `IDR7.MAJOR >= 2`) to clear only `CACHE_LOCK` (bit 26) while preserving firmware bypass-TLB
  policy bits (bits `[10:8]`, `0x700`: `S2CRB_TLBEN | MMUDISB_TLBEN | SMTNMB_TLBEN`).
- **Of a context bank it sets up itself: `ACTLR` (with `CPRE` cleared on MMU-500), and nothing
  else.** Every other register of such a bank is written whole, from values the driver chose,
  without being read first (`ContextBank::disable_regs`, which lists each field and why it has the
  value it has). That includes the address space size, `TCR2.PASize` (the stage 1 output address
  size, from `IDR2.OAS`, at most 48 bits), `TCR2.SEP = 0b111`, `TCR2.HA` and `HD` clear (the SMMU
  never writes to the translation tables), how the tables are read, and the memory attributes. With
  `TCR2.SEP = 0b111`, the sign bit is taken from where the upstream bus has it — bit 48 on a 49-bit
  bus, zero-extended on narrower buses, and unchanged on a 64-bit bus — so every
  `[0, 2^(64 - T0SZ))` address stays in `TTBR0`. `ACTLR` is the exception because it is IMPLEMENTATION DEFINED:
  the driver has no whole-register value of its own for it, and its reset value carries settings
  which matter on real hardware (such as `CMTLB`). On MMU-500-family instances, `SmmuV2::lockdown`
  (or the first `reinit_after_power_on` when `off_at_boot`) clears `ACTLR.CPRE` (bit 1, prefetch
  buffer context caching, addressing Arm MMU-500 errata `#841119`, `#826419`, `#562869`, and
  `#1047329` under Linux's `ARM_SMMU_MMU_500_CPRE_ERRATA`) by read-modify-write while preserving
  all other `ACTLR` bits; adopted handoff banks keep their bootloader `ACTLR` verbatim.
  A device's own transaction attributes (memory type, shareability, allocation hints) are meant
  to go downstream as the device presented them, since none of them can let it reach memory it
  should not. `CBAR` is therefore written so that its stage 2 attribute step changes nothing
  (`MemAttr = 0b1111`, `BPSHCFG = 0b11`; left at zero it would turn every transaction into
  Device memory). A passthru BTI's transactions then leave the SMMU exactly as they arrived. A
  translating BTI's cannot: by the architecture a stage 1 translation takes its memory type,
  shareability, and allocation hints from the translation table descriptor and `MAIR0` (the
  driver programs normal write-back with read/write-allocate in `MAIR0` attribute 0 and leaf
  `SH = 0b11`, Inner Shareable). The one attribute the driver overrides on purpose is the
  privilege, which decides which permissions apply.
- **Of a context bank adopted from a bootloader (a handoff stream): everything.** The opposite
  rule applies: it is running a device the bootloader set up, and nothing of its stream or
  translation registers is changed (any stale fault status/syndrome is cleared before setting
  `SCTLR.CFIE` at adoption to observe faults, and if a fault occurs `SCTLR.CFIE` and the bank's
  fault status/syndrome registers are cleared while its translation and stream configuration stay
  as adopted). An adopted BTI can never change mode, so an adopted bank never becomes one the
  driver sets up, and the two rules never apply to the same bank.

`v2/reg_shadow.rs` keeps a copy in memory of every register which holds state (`SMR`, `S2CR`;
`CBAR`, `CBA2R` and nine registers of each context bank; `SMMU_sCR0`, `sCR2`, `sACR`), and the
copy, not the hardware, is what the driver reads:

- A write goes to the shadow and to the hardware.
- A read is answered from the shadow. The exception is the first read of a register which was
  never written, which goes to the hardware and is kept: that is where the inherited fields come
  from. So booting makes the reads it always made, less the repeats. Registers the driver never
  touches at all are read once, when they are about to be lost (`prepare_power_off`), and not at
  boot.

**The shadow covers what the boot data gave the driver, and nothing else.** Stream match
register groups and context banks beyond `num_smr_override` and `num_context_banks_override`
belong to whoever limited them: a hypervisor, or Secure firmware. The driver never reads or
writes their registers (the console's register dump apart, which prints every stream match
register the hardware has), does not keep them, and does not put them back after a power cycle.
Nor does it configure, mask, or put a handler on their context interrupt lines.

The register code does not know this. It uses `SmmuMmio` handles as before; an `SmmuV2`'s
handles carry a hook through which the shadow sees every access. So a read-modify-write in the
driver is a change to the shadow followed by a write of the whole register, and **the driver no
longer depends on any register reading back as it was written.** Registers which hold no state
(fault status and syndromes, TLB maintenance, the ID registers) are not shadowed.

Read-backs are made on purpose in three places, all from the hardware itself and only while it
is in use:

- When a context bank is programmed for translation, `TCR` is read and its granule and address
  space size compared with what was written (`ContextBank::check_address_space_honored`). A
  BTI's address space size is reported from what the driver wrote, and its device addresses
  assume it. A bank which was programmed while the hardware was not in use is checked when
  `reinit_after_power_on` writes it.
- When a context bank is made to fault everything, `TCR`, `SCTLR` and `CBAR` are read and
  checked to say so (`ContextBank::check_faulting_honored`). A bank which was put into fault
  mode while the hardware was not in use is checked when `reinit_after_power_on` writes it.
- When a stream match register group is enabled (or replayed on power-on), `SMR` is read and
  checked to honor `VALID`, `MASK`, and every unmasked `ID` bit
  (`StreamMatchRegGroup::check_smr_honored`), clearing hardware `SMR` before panicking on any
  unimplemented RAZ/WI bit mismatch.

Hardware, or a hypervisor in front of it, which did not take the write is a panic in all three.
(A fourth read-back, of `ACTLR` at boot on MMU-500 or after a power cycle, is only logged; see
Power.)

The host tests check, wherever a model-based sequence checks its invariants (after an operation
or a group of them) and the hardware is in use, that each register the shadow has a value for
holds that value in the hardware.

An instance in `disabled` mode has no shadow: the driver only ever looks at its hardware.

### Power

Some SMMUs are in a power domain which can be switched off. Power is managed in user mode. The
driver has one function for each thing it has to be told, exposed to user-mode power controllers
via `zx_iommu_suspend` and `zx_iommu_resume` (which take a `zx::iommu` handle with
`ZX_RIGHT_WRITE`, separate from `ZX_RIGHT_OP_CHILDREN` required by `zx_bti_create`):

- `SmmuV2::prepare_power_off()` (`zx_iommu_suspend`): the instance is about to lose power.
- `SmmuV2::reinit_after_power_on()` (`zx_iommu_resume`): the instance has power (again, or for
  the first time).

**For power control to work as intended, every cooperating driver must really have stopped its
device's DMA** before `prepare_power_off` is called, and must not start it again until
`reinit_after_power_on` has returned. That includes devices on handoff streams: from the one
call until the other has finished, the driver faults every transaction of every stream it
controls, handoff streams included. A device which is still doing DMA then, in whatever power
domain it is, has its transactions fail. That is a failure of whoever was to stop it, not of
this driver.

**This does not relax what the driver defends against.** A hostile or buggy driver may make its
device issue transactions at any moment, and none of it may reach memory it should not. But
such a driver is not owed working DMA during the interval: the guarantee to it is only that
nothing it does gets through.

**Neither function has run on hardware or under an emulator.** There is no emulator of an
SMMUv2 to run them under. They are covered by in-kernel unit tests over fake registers (and
host model tests), and say so where they are defined. What has not been checked against any
hardware is listed there too: whether a reset needs more than the architecture's TLB
invalidation, and whether IMPLEMENTATION DEFINED registers other than `SMMU_sACR` and `ACTLR`
need restoring.

#### What the platform and the hardware design must guarantee

**An SMMUv2 comes out of reset letting every transaction through, untranslated.**
`SMMU_sCR0.CLIENTPD` resets to 1 (table 9-2 of the specification). That is not an option of the
implementation, as the equivalent is for SMMUv3, and nothing in the kernel can change it before
`reinit_after_power_on` runs. Nor can that function close it in its first write: the stream match
registers and context banks reset to UNKNOWN values and the TLB to an UNPREDICTABLE state, and
all of them have to be made harmless before `CLIENTPD` is cleared (section 2.5.2). That takes a
write for every stream match register and a TLB invalidation.

So, for every device behind an SMMUv2 which can lose power:

- From before the SMMU loses power until `reinit_after_power_on` has returned, the device must
  be unable to issue transactions: without power itself (in the SMMU's power domain, or one
  which is only on while the SMMU's is), or held in reset.
- Its driver must not be given control of it before then.
- What a transaction does when it arrives at an SMMU without power is UNPREDICTABLE, and must be
  made impossible by the same means.

With those in place, the length and order of the re-initialization sequence do not weigh on
protection against a hostile or buggy driver: there is nothing for it to drive.

**Whoever owns the stream match registers and context banks the driver was not given must
have put them in the state it wants** before `reinit_after_power_on` is called. They have been
through the same reset, hold UNKNOWN values, and may match streams; the driver does not touch
them, and clears `CLIENTPD` assuming they are safe.

Where the SMMU has a Secure side, **Secure firmware must have restored it** before
`reinit_after_power_on` is called. How many stream match registers and context banks Non-secure
software is given is Secure configuration, lost with everything else. The driver's only check is
that the ID registers read as they did at boot; if not, it panics.

#### How it works

The register shadow (above) is what makes it possible: it holds every register which carries
state, including what the driver inherited and never chose.

While the hardware is not in use, **nothing reaches a register**, and no path of the driver has
to remember that. Each stream match register group, each context bank and the global registers
have a "live" flag in the shadow. While one is clear, a write through a hooked handle changes
the shadow only, a write to a register which is not shadowed (a TLB invalidation, say) is
dropped, and a read of one returns zero, which reads as "idle" or "nothing to report" wherever
the driver asks. So a BTI's holder can pin, unpin, create and close BTIs and release quarantines
throughout; the result is in the shadow, and is put into the hardware by the re-initialization.
Dropping a TLB invalidation is sound because the hardware translates nothing meanwhile, and its
TLB is invalidated whole before it does again.

A flag is read, and changed, under the lock of whoever owns the registers it speaks for:

- A stream match register group or a context bank which a BTI holds: that BTI's lock.
- One which no BTI holds: `SmmuV2::lock`. (The fault worker does not touch a bank which no BTI
  holds. The flags of unheld banks are nevertheless changed with `irq_lock` held as well, along
  with `irq_live`.)
- The global registers: `SmmuV2::lock`, or `irq_lock` for the interrupt paths. Their flag
  changes together with `irq_live`, under `irq_lock`.

`irq_live` is what the interrupt handlers go by. Each checks it under `irq_lock` and makes its
register accesses, if any, before releasing the lock; with it clear a handler masks its line and
returns, so that no handler ever returns leaving a line unmasked which could still be asserted.
While `irq_live` is clear every line is masked, and what the driver would otherwise unmask (a new
BTI's fault line, a released quarantine's) is only recorded as wanted.

`SmmuV2::power_lock` serializes the two functions; it is taken before every other per-instance
lock (`power_lock -> lock -> fault_lock`) and by nothing a BTI's holder can call.

**A context bank is enabled in the hardware only while its BTI's register code is live.** While
the hardware is not in use a BTI goes on changing its translation tables and freeing their
pages, and its TLB invalidations go nowhere. No stream can reach the bank, but an enabled bank
is one whose tables the hardware may walk when it likes. So table walks and fault interrupts are
first stopped in the hardware (`TCR.EPD0 = 1, EPD1 = 1` and `SCTLR.CFIE = 0`, keeping `SCTLR.M = 1`
on a translating stage-1 bank so any in-flight transaction that matched just before stream
invalidation faults rather than bypassing stage 1; the shadow keeps the real values), the TLB is
emptied of the bank's entries and that invalidation completed (waiting out any in-flight
transactions on the bank), and `SCTLR = 0` is written before the BTI's register code stops
reaching the hardware (before the BTI can unpin memory without invalidating anything). The bank
is enabled again only once the BTI's register code reaches the hardware again.

`prepare_power_off`:

1. Unshadowed global registers are filled into the shadow under `SmmuV2::lock`. Each BTI's stream
   match registers are filled into the shadow and then made invalid **in the hardware only**, under
   the BTI's lock; the shadow keeps them. With `SMMU_sCR0.USFCFG` set, as it has been since boot, a
   transaction which matches nothing faults. An SMMUv2 has no single register which does this.
   From here on a BTI's stream match register code changes the shadow only, so nothing it does
   can make a stream match again. (A stream which firmware routes through a stream match
   register of its own, beyond those the driver was given, is not the driver's to stop.) Unowned
   stream match register groups are filled and their flags cleared here too, followed by a device
   memory barrier.
2. Under `irq_lock`: all registered global and context interrupt lines are masked,
   `CR0_FAULT_INTERRUPT_ENABLES` are cleared in `SMMU_sCR0` (with a device memory barrier), and
   `irq_live` is cleared so no new interrupt can mark a bank pending while faults are drained.
3. Context faults already handed to the fault worker are drained in a single deterministic pass
   without unmasking lines: what they lead to (a BTI in fault mode) is state which must not be
   lost.
4. Each BTI's context bank, under the BTI's lock, which waits out whatever the BTI has in
   progress, a TLB invalidation and its sync included: any unshadowed bank registers are filled; a
   fault the bank has recorded and whose interrupt has not been taken is captured and acknowledged
   (with logging deferred until after `bti.lock` drops); table walks and fault interrupts are
   stopped in the hardware (`TCR.EPD0 = 1, EPD1 = 1`, `SCTLR.CFIE = 0`); the TLB entries of its
   ASID are invalidated and the invalidation completed; the bank is disabled (`SCTLR = 0`); its
   flag is cleared. (All under one hold of the lock. A thread which is waiting for the lock to
   unpin memory gets it with the flag clear, and releases the memory with no invalidation of
   its own. The tests which run several threads found that with the invalidation left to step 5,
   which is after the lock is released. Adopted banks wait for step 5's global invalidation before
   clearing `SCTLR = 0`.) Unowned context banks are filled under `SmmuV2::lock`.
5. Every TLB entry is invalidated and the invalidation completed (section 9.3), and adopted banks
   are disabled (`SCTLR = 0`), followed by a device memory barrier. Nothing can start another
   invalidation after it.
6. Under `irq_lock`: the remaining flags (the global registers', and those of the context banks no
   BTI holds) are cleared.

`reinit_after_power_on`:

1. The ID registers are read and compared with those cached at boot. A difference is a panic:
   they describe fixed silicon and what Secure firmware has handed over, so it means the
   instance was re-initialized before it was ready, or is not the one which was powered. Nothing
   has been written at that point.
2. Every stream match register the driver was given is written invalid.
3. `SMMU_sACR` from the shadow, before any context bank (see `ACTLR` below).
4. Every context bank which no BTI holds is written from the shadow: `CBA2R` and `CBAR` first,
   its enables last, its stale fault status cleared. Every bank which a BTI holds is disabled,
   and nothing else.
5. `SMMU_sCR2` from the shadow; the global fault status and syndrome cleared; every TLB entry
   invalidated.
6. `SMMU_sCR0` from the shadow, fault interrupt enables held off. **The bypass closes here**:
   `CLIENTPD == 0` hands every transaction to stream match registers none of which is valid.
7. Each BTI, under its lock: its bank from the shadow, enables last; its bank's flag set; then
   its stream match registers, and their flags. The bank has been disabled since before the TLB
   was emptied, so the TLB holds nothing of it. Handoff BTIs the same way: the bootloader's
   configuration comes back register for register. Then the stream match register groups which
   no BTI holds are written from the shadow (invalid, as `init` left them) and their flags set.
8. Under `irq_lock`: the remaining flags (the global registers', and those of the context banks no
   BTI holds) and `irq_live` set; each interrupt line unmasked if it is wanted (a global fault line
   the handler had masked stays masked; a context fault line is wanted if a BTI holds its bank and
   the interrupt handler has not masked it for a fault which is still to be released); then the
   global fault interrupt enables. The lines were masked throughout, so a fault which a stream
   raised between steps 7 and 8 is a pending interrupt, and is taken now.

**`ACTLR`.** A context bank's `ACTLR` is IMPLEMENTATION DEFINED, and what it takes to write it
can be too. On an Arm MMU-500 (`MMU_500` in `params`) it can be written only while
`SMMU_sACR.CACHE_LOCK` (bit 26, `r2p0+`) is clear; that is why step 3 comes before step 4. On
`MMU_500` instances `init` (or the first `reinit_after_power_on` when `off_at_boot`) clears bit 26
of `SMMU_sACR` (`IDR7.MAJOR >= 2`) and bit 1 (`CPRE`) of `ACTLR` on driver-managed context banks by
read-modify-write, preserving firmware bypass-TLB bits in `SMMU_sACR` and other bits in `ACTLR`
while leaving adopted handoff banks' `ACTLR` untouched. Whether Secure `SMMU_SACR.CACHE_LOCK`
permits Non-secure software to clear `SMMU_sACR.CACHE_LOCK` is not something the driver controls:
Linux's MMU-500 code clears it explicitly and remarks that this "may not be enough", and that
firmware may have to. **On such hardware, Secure firmware must leave Non-secure `ACTLR` writable
before `init` and `reinit_after_power_on` are called.** After writing banks on initialization or
re-initialization, the driver reads back each written bank's `ACTLR` and logs a single summary line
per pass if any differ, without failing initialization: the register need not read as written.

A BTI working on another thread during step 7 either finished before its turn, having changed
only the shadow, or waits on its lock and then writes live hardware.

The hardware is not assumed to have lost its state, nor to have kept it, and no register is read
to find out which. So this also undoes a `prepare_power_off` after which the power was not removed.

Two things a translating handoff bank depends on, neither of them new: the bootloader's page
tables must still be intact, and whatever the bootloader configured outside the shadowed
registers is not restored.

#### An instance which is off at boot

Nothing of an SMMUv2 can be addressed before its ID registers say how large its register pages
are, and a BTI needs a stream match register and a context bank out of numbers only they know.
So for an instance which has no power when the kernel is entered, the boot data has to say what
it is: the `params` struct (`DcfgArmSmmuV2Params`) of the ZBI item has an "off at boot" flag
(`ArmSmmuV2Flags::OFF_AT_BOOT`), and gives `IDR0.S1TS` (`S1_TS`), `IDR0.NUMSIDB` (`numsidb`),
`IDR1.PAGESIZE` (`PAGESIZE`), `IDR1.NUMPAGENDXB` (`numpagendxb`), and `IDR2.OAS` (`oas`); and
the item's two "override" counts, which are then required, give the numbers of stream match
register groups and context banks. (`params.flags` also carries general boot-to-driver flags
such as `MMU_500`. Defined in `//sdk/fidl/zbi/driver-config.fidl`; `DO_NOT_USE`, unknown flag
bits, `reserved` bytes, and off-at-boot fields when `OFF_AT_BOOT` is clear must be zero, and the
instance is refused if any is set or out of range.) Without the counts, or with either above
128, the instance is refused.

An instance in `disabled` mode is the exception to all of this but "do not touch it until it has
power" (and the refusal of a `params` with an undefined bit set). The driver builds nothing
from what the boot data says of it, so the counts are not needed, and nothing is checked when it
is powered: `reinit_after_power_on` reads its ID
registers, keeps them for the console, and returns.

`init` then runs as for any instance, from ID register values made up of what was promised,
with the shadow told that the hardware is not in use. Nothing touches a register; what `init`
"writes" is collected in the shadow. BTIs can be created and used at once.

The first `reinit_after_power_on` reads the real ID registers and compares:

- The register page size and count must be exactly as promised: every register address the
  driver computed depends on them.
- It must have stage-1 translation (`IDR0.S1TS != 0`), no stage-2-only context banks
  (`IDR0.S2TS == 0 || IDR1.NUMS2CB == 0`), stream matching, an interrupt per context bank, the
  AArch64 translation table format with 4KB pages, and known `IDR2.OAS` and `IDR2.UBS` encodings, as `init`
  requires of any active instance (an active off-at-boot instance with `S1_TS == 0` is refused at
  boot).
- Of stream match register groups, context banks, stream ID bits, and output address size it may
  have more than was promised. What was promised stays the driver's limit.
- `IDR2.UBS` is not carried in `params`, so before the first `reinit_after_power_on` every
  pre-created translation-mode BTI uses a provisional 4-level (`L0`) address space capped at the
  architectural 32-bit minimum (`4 GiB`, `TCR.T0SZ = 32`, reserving `[4 GiB, 256 TiB)` inside its
  `RegionAllocator`). Because `T0SZ = 32` with an `L0` root would mis-walk on live hardware
  (`T0SZ` in `25..=33` starts at `L1`), this provisional `TCR`/`TTBR0` pair exists only in
  `RegShadow` while the instance is unpowered; the first `reinit_after_power_on` calls
  `DeviceAspace::finalize_provisional_bits` and `ContextBank::update_iova_bits` to release the
  reservation, trim the unused tail above `2^min(UBS, 48)`, update `TCR.T0SZ` (so `aspace_size`
  stays `4 GiB` or grows to `2^min(UBS, 48)`), and promote `L0[0]` to the `L1` root when
  `min(UBS, 48) <= 39`, all before `hw_replay_bank` writes the shadow to hardware.
- Anything else is a **kernel panic**: BTIs have been built from the promise, the boot data is
  wrong, and it has to be fixed. It describes fixed silicon, so this can only fire the first time
  the instance is powered while a board is being brought up.

Then it proceeds as any re-initialization, writing the shadow to the hardware.

**What such an instance does not get** is the fields a powered instance inherits. There was no
bootloader configuration to read at boot, so in the registers the driver writes, the fields it
does not choose are written as zero (for `SMMU_sCR0`'s attribute overrides that means "use the
incoming attribute"), and registers it does not write whole (`ACTLR`, `SMMU_sACR`) start from
what the hardware comes up with on first power-on (left untouched on non-MMU-500 instances, or
seeded on `MMU_500` instances by clearing `sACR.CACHE_LOCK` on `r2p0+` and `ACTLR.CPRE` on
driver-managed banks while preserving whatever reset/firmware bits were present at power-on).
What translation itself depends on is not among them: every register of a context bank
but `ACTLR` is written whole by the driver, for every instance (`ContextBank::disable_regs`).
The output address size is one more thing the boot data has to give (`params.oas`).

Handoff stream IDs given for such an instance (or for one which entered the kernel disabled with
`SMMU_sCR0.CLIENTPD == 1`) are ignored with a warning: no device can have been left running
through an SMMU which had no power or whose client port was disabled.

None of this has run on hardware or under an emulator either.

### The kernel debug console

A small debug console is implemented by the driver in kernels which are built
with the kernel console enabled (`LK_DEBUGLEVEL > 0`).  It can be accessed using
the `k smmuv2` command.  It allows developers to enumerate the discovered SMMUs
and the BTIs which currently exist along with their state.  Additionally, it can
be used to dump the low level register state of the SMMUs and provides physical
register addresses so that developers can more easily directly manipulate the
register state using `k pm` commands.  It also provides `suspend` and `resume`
subcommands (`prepare_power_off` and `reinit_after_power_on`) for exercising
SMMUv2 power transitions.  Finally, it can be used to force lockdown of
non-adopted BTI hardware, either at the context bank level (`lock`) or the SMRG
level (`isids`).  For a BTI of an SMMU in enforced mode, `lock` does not change
the context bank: it removes the mappings of all of the BTI's pinned memory
instead.  Revoking access at the context bank level while hardware is still
attempting to perform accesses results in CB faults, while force-disabling the
SMRs will result in a global fault due to a sudden inability to match a
transaction's Stream ID.

Extreme care should be taken when using the console to perform any modification
to SMMU state using the console.  Do not be surprised if attempts to modify a
register's state do not "stick", either because the SMMU hardware itself refused
to take on the desired state, or because either the hypervisor or secure monitor
intervened.  Additionally, revoking access from adopted hardware, or forcing
global faults via SID invalidation, have been known to trigger faults handled at
levels above non-secure EL1 and sometimes manifest as spontaneous reboots of the
system.

## Future API Enhancements

As of today, the user-mode facing API provided by Zircon is both rather simple,
and very generic.  Its concepts should map well to IOMMU hardware with varying
capabilities, as well as operating transparently in systems with no IOMMU
hardware.  Generally speaking, a driver written to follow the straightforward
pinning and unpinning rules, along with the quarantine protocol, should be
portable across various hardware systems provided that the BTIs they are given
have been constructed properly based on the specific system configuration.

This said, there are a few places where there seem to be functionality gaps
which will probably need to be addressed eventually.  This section is meant to
enumerate them so future developers can be thinking about how to surface the
functionality to user mode eventually.

### BTI Dispatchers should have a "faulted" signal

When the Stub IOMMU was the only IOMMU implementation in the system, the only
way to cause a BTI to enter a faulted state was to leak a PMT (eg, close the
last handle without an explicit unpin).  The quarantine protocol exists in these
systems to help to prevent a driver which crashes with hardware still running
from accidentally corrupting system state, however the situation is usually
considered to be Very Serious and likely to result in a total system reboot in
short order.

SMMU hardware support introduces new ways for BTIs to become faulted.  Now, a
transaction which attempt to read memory not currently mapped for a device, or
one which attempts to access memory which has been mapped but with the wrong
semantics (eg, attempting to write to read-only memory) can also cause a BTI to
enter a faulted state.

The former situation is a synchronous error which software could, in theory, be
aware of, but probably isn't.  The latter is an asynchronous error which
software is likely to be completely unaware of.  This lack of awareness makes
attempts to recover from the error state without rebooting the system very
difficult.

A good solution to this would be to add a generic `FAULTED` signal to BTI
Dispatcher objects which could be waited on by driver framework code.
Additionally, a "last fault" topic could be added to `zx_object_get_info` for
BTI objects which could allow user-mode to fetch details of the fault (the fault
address, the requested access type, etc) when available for logging and
diagnostic purposes.

With these tools in hand, one could imagine the driver framework waiting on its
set of BTIs that it delegated to drivers for a `FAULTED` signal, and taking
appropriate action when one is observed.  This would probably be something like
logging the error and attempting to restart the driver, forcibly if the driver
is not responding.  As time goes on and DF sophistication grows, this might even
result in rolling back to an earlier version of a driver which seems unstable,
or reverting to a generic driver instead of a manufacturer specific driver if
the specific driver seems unstable.

This would be a generic extension of SMMU APIs, applicable to all systems.

### Drivers should have some ability to configure fault behavior for SMMU BTIs.

As noted earlier in this document, when a transaction faults in an SMMU, there
are three main behaviors which can be implemented.

+ The transaction can be stalled, allowing it to be handled (or not) by the SMMU
  driver.  New transactions cannot be processed from this SID until the fault is
  handled.
+ The transaction can be be terminated with RAZ/WI behavior.  No abort will be
  delivered to the initiator, however all reads will read zero and all writes
  will be ignored.
+ The transaction can be terminated, delivering an ABORT to the initiator
  hardware.  Once again, the transaction will experience RAZ/WI behavior, but
  additionally, the initiator will be delivered an explicit abort signal.  What
  happens from here will depend on the initiator and how it responds to an
  ABORT.

Currently, the default behavior of the SMMUv2 driver for a fault in a context
bank which the driver set up (a handoff stream's bank keeps whatever the
bootloader configured) is to implement no-ABORT RAZ/WI behavior
(`SCTLR.CFRE = 0`), while transactions from streams which no BTI owns raise
global faults terminated with an ABORT (`sCR0.USFCFG = 1, GFRE = 1,
GCFGFRE = 1`) and the SMMUv3 driver sets `CD.A = 1` (Bus ABORT, which SMMUv3
hardware with `IDR0.TERM_MODEL == 1` requires because `CD.A == 0` is rejected
with `C_BAD_CD`).

Keeping `SCTLR.CFRE = 0` on SMMUv2 is motivated by SoCs where EL3 firmware or
interconnect error-handling treats a Context Bank AXI `SLVERR` response
(`SCTLR.CFRE = 1`) on an application TBU as a fatal interconnect error and
triggers an immediate hardware cold reset before any non-secure SMMU or client
DMA interrupt can run, whereas `SCTLR.CFRE = 0` lets the context fault interrupt
fire cleanly and lets Zircon quarantine only the faulting BTI (see
https://fxbug.dev/590124345).  Note the contrast with global faults: the driver
still sets `sCR0.GFRE = 1` (ABORT) for global faults (unowned streams,
power-cycling windows, and console `isids`), so global faults do still terminate
with a bus abort.  On hardware and systems whose interconnect delivers `SLVERR`
non-fatally to the DMA initiator, RAZ/WI may not always be the preferred policy.

Consider a block device driver which is attempting to load code via DMA into
system memory.  If the target buffer has not been properly pinned, a fault might
occur and the RAZ/WI configuration will (deliberately) leave the target memory
unchanged.  The hardware does not know that this has happened, no fault has
been delivered and we may not have processed a "faulted" signal from a BTI
yet (assuming that they have been implemented).

So, the read appears to have succeeded when it actually didn't, and without
another system to validate the contents of the read, whatever had been sitting
in RAM might end up getting incorrectly used, leading to undefined behavior at
best.

Perhaps a better thing to have done would be to have delivered an ABORT to the
hardware.  If the hardware is sophisticated enough, it might fail the read
command and report this failure to the driver.  Then again, it might ignore the
ABORT completely.

How about a stall?  A stall can guarantee that the transaction does not
complete, independent of hardware behavior, but comes with other complications.
First, SMMUs are not guaranteed to always be capable of stalling transactions,
so the tool might not be available at all.  Second, even if an SMMU can stall a
transaction, there is a finite limit to the number of stalled transactions which
can exist at any point in time.  As a capability limited by resources, it may
not be appropriate to always stall all transactions for all hardware.  Finally,
as with `ABORT`ing a transaction, it is not specified what a block of hardware
will do if its transactions are stalled.  Perhaps it is fine, but perhaps it
locks up the MMIO interface which (in turn) locks up an AP attempting to access
the hardware's registers.

So generally speaking, there are a few different policies which could be
implemented, and no single fixed policy fits every SoC and DMA initiator:

+ **Per-controller configuration:** For SoCs whose interconnect and firmware
  handle context-fault bus aborts non-fatally and prefer parity with SMMUv3's
  `CD.A = 1`, `SCTLR.CFRE` could be selected per SMMUv2 controller by a new bit
  in the `params` field of `zbi_dcfg_arm_smmu_v2_driver_t` (kernels which do not
  know a set bit refuse the instance) or by a kernel boot option, defaulting to
  `CFRE = 0` on controllers whose firmware cold-resets on TBU `SLVERR` (see
  https://fxbug.dev/590124345).
+ **Per-BTI configuration:** Control of this policy could also be given to
  user-mode drivers, likely via a set/get property topic which is specific to
  SMMU BTIs and would return `NOT_SUPPORTED` for anything else.  This would
  give the platform bus level of the driver stack the ability to configure the
  proper behavior for each device on a per-BTI basis before handing the BTIs
  out to client drivers.

### Drivers should be able to add additional SMRGs to a BTI.

As noted earlier, BTIs in the SMMU drivers are logically an address space which
is used by a collection of Stream IDs.  A BTI with multiple SIDs can be
constructed by user-mode as of today, but only if the value/mask encoding used
by SMRs can represent all of the SIDs needed.

There is no requirement, however, that a system ensures that all of its logical
BTIs can be represented by a single SMR.  Device-tree `iommu` properties for
SMMUs certainly allow multiple SMRs value/mask pairs to be specified.

If, one day, a system with a requirement like this needs to be supported, the
existing API will need to be extended to allow this more complex configuration.
An easy way to do this would once again be to add a simple set property topic
which allows someone to add another SMRG value/mask pair to an existing BTI.

This would be an SMMU specific extension to BTIs.

### Drivers should be able to set transaction property overrides to on a BTI.

When a transaction is placed on the system bus, it can carry other properties
(either implicit or explicit) in addition to things like the address, data,
security state, and stream ID.  These are things like the memory attributes and
cache properties of the transaction.  The SMMU can override these properties
when desired, or it can simply leave them as-is.

Right now, the default behavior is to leave the properties as-is, with two
exceptions for the streams of BTIs the driver sets up (handoff streams keep the
bootloader's settings): every transaction is treated as unprivileged, and a
transaction which is translated (enforced mode) takes its memory type,
shareability (Inner Shareable), and allocation hints from the translation table
(see [The register shadow](#the-register-shadow)).  Someday,
however, it may be important for a system to be able to override these
properties, for any of a number of reasons.  Adding another property to BTIs is
likely to be the proper way to do this, however the precise shape of this API
will be difficult to get right until a practical requirement shows up.

This would be an SMMU specific extension to BTIs.

### Drivers should be able request a specific location in a BTI's address space to map a pinned VMO.

Currently, when user-mode pins a VMO using a BTI, the SMMU driver is responsible
for determining the address(es) at which the pinned memory is located in the
device's address space.  When translation is not being performed, the SMMU
driver has no control either and simply gives back the physical addresses of the
VMO.  When translation is being performed, it is up to the SMMU driver to pick a
location in the device address space at which the pinned memory will be mapped.

When possible, SMMU drivers should be able to request a specific address for
pinned memory, allowing them to control their own address space if desired,
instead of leaving it up to the kernel SMMU driver.

To accomplish this, information about the device's address space (where it
starts, where it stops, whether the SMMU driver can control the mapping
addresses) will need to be made available to user-mode, potentially through some
sort of get-info topic for a BTI.  Additionally, the syscall used to pin memory
will need to be able to specify a target location when needed, perhaps by
defining `zx_bti_pin_v2` or something similar.

This would be a generic extension of the existing BTI APIs, not something that
is specific only to SMMUs.
