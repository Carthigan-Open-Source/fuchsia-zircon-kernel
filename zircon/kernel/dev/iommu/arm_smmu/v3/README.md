# ARM SMMUv3 driver

Kernel driver for the Arm System MMU architecture version 3 (Arm IHI 0070H.a), written to sit next
to the SMMUv2 driver in `../v2/` and to share the stage 1 translation table code in `../common/`.

Section numbers below (§n) refer to IHI 0070H.a.

## Shape

The object model is the SMMUv2 driver's:

```text
SmmuV3  ──owns──>  stream table (L1 table + leaf pages)
  │              context table (pool of 128 context descriptors)
  │              command queue, event queue
  └─ SmmuV3Bti ──owns──> DeviceAspace (stage 1 translation tables)
        │      borrows  StreamGroup        (the BTI's stream table entries)
        │      borrows  ContextDescriptor  (one slot of the context table)
        └─ SmmuV3Pmt
```

| SMMUv2 | SMMUv3 | File |
| :--- | :--- | :--- |
| `StreamMatchRegGroup` | `StreamGroup` | `stream_group.rs` |
| `ContextBank` | `ContextDescriptor` | `context_descriptor.rs` |
| `SMRn`/`S2CRn` registers | `StreamTable` | `stream_table.rs` |
| context bank register pages | `ContextTable` | `context_table.rs` |
| `TLBI*`/`TLBSYNC` registers | `CommandQueue` | `command_queue.rs` |
| per-context fault interrupts | `EventQueue` | `event_queue.rs` |

The difference that shapes everything else: an SMMUv2 BTI's hardware state is a set of registers it
owns outright. An SMMUv3 BTI's hardware state lives in memory owned by the `SmmuV3`, is cached by
the hardware at times of its choosing, and takes effect only through a command queue shared by every
BTI.

## Design decisions

The driver's types are named `SmmuV3`, `SmmuV3Bti` and `SmmuV3Pmt`, as the SMMUv2 driver's are
named `SmmuV2`, `SmmuV2Bti` and `SmmuV2Pmt`, rather than sharing names across the two modules:
`ksync` names each lock class `Type::field`, and two types called `Smmu` would give two different
locks the same name in lock diagnostics.

### D1. `SmmuV3Bti` and `SmmuV3Pmt` are adapted copies of the SMMUv2 ones

They are not generic over the hardware version. Most of both files is version-neutral (pinning,
quarantine, orphaning), and the methods they share with `../v2/` keep the same order, and the same
names except where a name says which hardware it is for (`cb_ndx` here is `ctx_ndx`), so that
they can be compared, and merged later. Making them generic would have meant stacking generics on
the `ksync::guarded`, `fbl::ref_counted`, and `pin_data` macros in a driver that had only just been
ported.

What a leaked pin and an orphaned BTI mean in each mode is the same here, and is described in
`../README.md`, "A BTI whose last handle is closed". In particular a passthru BTI which is orphaned
with a quarantine keeps its streams faulting until the system is restarted, by design, and whoever
hands out BTIs for devices behind an SMMU must keep a handle to each.

### D2. BTI ID encoding

`bti_id = (mask << 32) | stream_id`, the 32-bit analog of SMMUv2's `(mask << 16) | id`. A BTI owns
every StreamID that matches `stream_id` in the bits where `mask` is zero. A BTI may own at most 64
StreamIDs (`mask` has at most 6 bits set). See `StreamIdSet` in `utils.rs`.

### D3. Context descriptors come from a fixed pool

The `SmmuV3` allocates 128 context descriptor slots (two pages) at initialization and never frees
them. The slot index plays the part of SMMUv2's context bank index: it is the unit of allocation
and it determines the ASID. It does not route faults, as the context bank index does: an event
names a StreamID, and the BTI which owns it is found in the `SmmuV3`'s list.

Every translating stream table entry points directly at one context descriptor (`S1Fmt == 0`,
`S1CDMax == 0`). The pool is a driver data structure, not an architectural context descriptor
table; SubstreamIDs are not used.

### D4. Stream table leaf pages are never reclaimed

The stream table is two-level with 4 KiB leaves (`SPLIT == 6`), or a single-page linear table when
the hardware has at most 6 StreamID bits. A leaf is allocated the first time a BTI needs a
StreamID in its span and stays for the life of the `SmmuV3`. The cost is bounded by the size of the
StreamID space and only the holder of the IOMMU handle can cause it.

Together with D3 this means no hardware-visible memory is ever returned to the PMM while the
`SmmuV3` exists, so a stale pointer in a stream table entry can at worst reach a context descriptor
that is invalid or belongs to another BTI, never recycled memory.

### D5. A BTI on a passthru SMMU has no context descriptor

Bypass is `STE.Config == 0b100` and fault is `STE.Config == 0b000`. Only BTIs on an enforced SMMU
take a slot from the pool.

### D6. A command queue error is fatal

`CERROR_ILL` means the driver built a bad command and `CERROR_ABT` means the hardware cannot read
the queue. Both panic. The hardware stops consuming commands on an error, so the code which polls
for completion checks for it itself rather than rely on the global error interrupt. Commands not
being consumed for 10 s without any error is fatal in the same way (see Locking).

### D7. At most 16 StreamID bits

`MAX_STREAM_ID_BITS == 16`. StreamIDs above that are rejected when a BTI is created and aborted by
the hardware. Raising the limit costs a larger physically contiguous level 1 table.

### D8. Boot configuration

A dedicated ZBI kernel driver item describes an SMMUv3 instance, produced by the devicetree boot
shim from an `arm,smmu-v3` node. User mode reaches the instance with the same
`ZX_IOMMU_TYPE_ARM_SMMU` descriptor as for SMMUv2.

The item can also say that an instance is off at boot, what its hardware will turn out to be
(see Power), and whether its `eventq_irq` and `gerror_irq` are delivered via SMMUv3 MSIs
(`ZBI_ARM_SMMU_V3_FLAGS_MSI_IRQ`). When `MSI_IRQ` is set, the driver requires `RISING_EDGE`
interrupt flags, an interrupt controller exposing a 32-bit SPI set-pending MSI doorbell
(`GICD_SETSPI_NSR`), `SMMU_IDR0.MSI != 0`, and a doorbell address within `SMMU_IDR5.OAS`, and
programs `SMMU_EVENTQ_IRQ_CFG0..2` and `SMMU_GERROR_IRQ_CFG0..2` with `Device-nGnRnE` writes of
each configured SPI INTID before enabling `SMMU_IRQ_CTRL` (on boot and after every power-on). The
generic devicetree shim never sets the `OFF_AT_BOOT`, `EXPECTED_*`, or `MSI_IRQ` flags (upstream
devicetree bindings say that a power domain exists, not whether it is on); board-specific boot
shims patch them onto the ZBI items directly when needed. A node whose `status` is not okay is not
described to the kernel at all.

## Rules for hardware-visible memory

These are the invariants the host hardware model checks. `structures.rs` has the one function
(`store_dw`) through which every store to a structure is made; only the zeroing of a whole page
which the hardware cannot reach bypasses it.

1. A structure the hardware cannot reach may be written freely, then cleaned. This covers a new
   stream table leaf before its level 1 descriptor is stored, and a context descriptor before any
   stream table entry points at it (§3.21.3.1).
2. A structure the hardware can reach is changed by exactly one 64-bit store, then cleaned, then
   invalidated with a completed `CMD_SYNC` (§3.21.3). Everything that depends on the BTI's mode is
   in doubleword 0 of the stream table entry and of the context descriptor; the other doublewords
   are written once, under rule 1.
3. CPU stores to SMMU-read structures are always cleaned to the point of coherency, whatever
   `IDR0.COHACC` says.
4. Configuration is invalidated with `CMD_CFGI_STE(StreamID, Leaf = 1)` for each StreamID of the
   BTI. That command also drops every context descriptor cached through the StreamID (§4.3.1), so
   one command serves for changes to either structure. (A new stream table leaf is the one other
   case: after its level 1 descriptor is stored, `CMD_CFGI_STE(StreamID, Leaf = 0)` and a
   `CMD_SYNC` make the hardware forget the invalid descriptor which stood in its place.)
5. Nothing goes back to an allocator (a context descriptor slot, an ASID, a translation table
   page) until the `CMD_SYNC` covering the removal of every pointer to it has completed.
6. A context's ASID is invalidated only after the `CMD_SYNC` which completed the invalidation of
   the stream table entries pointing at its context descriptor. Until that completes, the old
   entries may still be used and may still add TLB entries under the ASID, so a `CMD_TLBI_NH_ASID`
   in the same batch would be too early. Shutting a BTI down therefore takes two `CMD_SYNC`s.
7. A register write which lets the hardware read memory (`SMMU_CMDQ_PROD`, an enable in
   `SMMU_CR0`) is preceded by an explicit `dsb sy`, after the last store or clean. On arm64 each
   clean already ends with one, so this is redundant today; it is kept, and the model requires
   it, so that the order does not rest on how the clean is implemented. Where one *store* makes
   memory reachable (a stream table entry pointing at a new context descriptor, say) there is no
   register write to put a barrier before, and the driver relies on the clean's own. Those call
   sites say so.

For memory written by the SMMU and read by the CPU (the event queue):

1. After observing an updated `SMMU_EVENTQ_PROD`, an explicit barrier orders that register read
   before any cache maintenance or event record loads.
2. When `IDR0.COHACC == 0`, the CPU data cache over the newly produced records is invalidated
   (`SmmuEnv::invalidate_dcache_range`) after observing `SMMU_EVENTQ_PROD` and before reading the
   records.
3. Event record doublewords are read with `AtomicU64::load(Ordering::Relaxed)` through
   `page_dwords`.
4. Before writing `SMMU_EVENTQ_CONS` to release the slots back to the hardware, a barrier orders
   the event record loads before the register write.

Every stream table entry in a reachable leaf that no BTI owns is `V == 1, Config == 0b000`:
incoming traffic is terminated without recording an event (§5.2, §7.3.7), except `F_UUT` where an
implementation records unsupported transaction types before consulting the stream table. By
contrast, a translating BTI in fault mode (`CD.R == 0` with `STE.Config == 0b101`) silences
ordinary stage-1 translation faults while still recording configuration/protocol events on that
stream (`C_BAD_SUBSTREAMID`, `F_BAD_ATS_TREQ`, `F_TRANSL_FORBIDDEN`), which the BTI then handles by
aborting its streams (`Config == 0b000`). Any event arriving for a stream no BTI owns (for
instance, one recorded just before its BTI was shut down, or `F_UUT`) is rate-limited in the log
and otherwise ignored.

Two things keep streams apart which are easy to get wrong and which QEMU does not check:

- Every leaf translation table descriptor is not global (`nG == 1`). BTIs are distinguished by
  ASID, and a global TLB entry matches every ASID (§3.17.1) and is not removed by
  `CMD_TLBI_NH_ASID` (§4.4.2). The shared translation table code sets it in every leaf it
  writes (`make_page_entry`), for both drivers.
- `SMMU_CR0.ATSCHK` is set where `SMMU_IDR0.ATS` is. No stream table entry enables ATS, and
  without the check an ATS Translated transaction skips the stream table altogether (§6.3.9).

## Locking

```text
SmmuV3InstanceLock
  -> SmmuV3::power_lock              mutex     power state; serializes the power transitions
    -> SmmuV3::event_lock            mutex     serializes `process_events` / `drain_events_bounded`
                                               across the event worker, `release_quarantine`,
                                               `shutdown_bti`, and `prepare_power_off`;
                                               `unowned_event_log`
      -> SmmuV3::lock                mutex     stream table, context table, slot bitmap, BTI list
        -> SmmuV3Bti::pmt_lock       mutex     PMT lists, DeviceAspace
          -> SmmuV3Bti::lock         mutex     mode, StreamGroup, ContextDescriptor
            -> SmmuV3::cmdq_lock     mutex     command queue, hw_live
              -> SmmuV3::irq_lock    spinlock  interrupt vectors, event queue, records set aside for
                                               the worker, irq_live
```

`irq_lock` is the only spinlock, and the only lock taken at interrupt level. Nothing is done
under it but moving event records, masking or unmasking an interrupt line, programming the event
queue or counting what is left in it, and the few register accesses of the interrupt handlers;
no other lock is taken with it held, and nothing waits for the hardware with it held. It is
taken with `cmdq_lock` held only where the hardware is brought up or shut down (boot, a power
transition, teardown): to write `irq_live`, and for the lines and the event queue with that.
`power_lock` is taken by nothing a BTI's holder can call
(see Power).

`cmdq_lock` is held for a whole batch of commands including the wait for its `CMD_SYNC`, so with
one producer at a time a batch has completed when the queue is empty.

**Commands are only issued from thread context.** That is what makes the locks above `cmdq_lock`
mutexes, and it is what lets a wait for the hardware behave (`utils::poll_until`): it polls in a
tight loop for 100 us, which is longer than the hardware normally takes; then sleeps with bounded
backoff between polls; and panics after 10 s, polling one last time after the whole 10 s have
elapsed so that a thread which simply was not scheduled is not mistaken for dead hardware. There is
nothing else to do with an SMMU which has stopped answering: memory whose invalidation has not
completed cannot be released.

`StreamGroup` and `ContextDescriptor` hold pointers into pages owned by the `SmmuV3` and write
through them under `SmmuV3Bti::lock`, without `SmmuV3::lock`. That is sound because the pages
outlive every BTI (D3, D4), and because each slot has exactly one writer: the `SmmuV3` rejects
overlapping StreamID sets and hands out each context descriptor slot once.

## Events

The event queue interrupt handler cannot act on an event: acting means changing a BTI's mode,
which means commands. It moves up to 32 records out of the hardware's queue to where the event
worker will find them, and schedules the `SmmuV3`'s event worker (`SmmuWorker`, running in thread
context on Zircon's `QueueType::General` DPC queue). If 32 are waiting it also masks the
interrupt, so that a device cannot hold a CPU at interrupt level by producing events as fast as
they are taken. Event draining holds `SmmuV3::event_lock` across the drain-and-dispatch loop,
serializing `event_worker`, `SmmuV3Bti::release_quarantine`, and `SmmuV3::prepare_power_off` so
batches are dispatched in order and neither quarantine release nor power-off can overtake a batch
popped after `irq_lock` was dropped. Each DPC turn dispatches at most four 32-record batches (one
full 128-record `EVENTQ`) before yielding back to the DPC queue if more remain. For each record,
`dispatch_event` (called from `process_events_bounded`) finds the BTI which owns its stream in the
`SmmuV3`'s list and hands it the record; the BTI acts on it under `bti.lock` and then logs it after
dropping `bti.lock` (while still holding `event_lock`). (A record for a BTI which has been shut down
since, whose handoff events are muted, whose streams are aborted already, or which is a subsequent
translation fault after one has already been logged in the current quarantine epoch is dropped
without a log line; records for a stream no BTI owns are logged at a limited rate.)
When it has nothing left it takes whatever is still in the hardware's queue, and when that is
empty it unmasks the interrupt.

What a BTI does about an event depends on the event (`SmmuV3Bti::handle_event_locked`):

- **A translation fault** (an address with no mapping, or the wrong kind of access) puts the BTI
  in fault mode. On an enforced SMMU that stops further faults being recorded (`CD.R == 0`) and
  leaves the BTI's mappings working. Only the first translation fault per quarantine epoch is
  logged (even if the BTI was already in `BtiMode::Fault`, e.g. from a leaked-PMT quarantine,
  when a queued translation fault arrives); additional translation faults already queued before
  `CD.R == 0` took effect are dropped silently until `zx_bti_release_quarantine`.
- **Anything else aborts every stream of the BTI**, on the first occurrence, until
  `zx_bti_release_quarantine`. These are events fault mode does not silence, and none of them can
  come from a device which is behaving: an ATS transaction when no stream has ATS enabled, a
  SubstreamID when no stream has substreams, or a sign that the configuration itself is broken.
  On an enforced SMMU this takes away mappings which were working, on purpose: the penalty for
  doing what must never be done has to be large enough to be noticed.
- **A handoff stream is never aborted.** Its first event is logged, with a note that it is the
  last which will be, and the rest are dropped. The system may be using that device to report
  its state before a reboot, and aborting it would make bringing up new hardware harder.

So a fault takes effect a little after the event rather than inside the interrupt handler, and a
few more events may be recorded in between. When shutting a BTI down, `shutdown_bti` keeps the
shut-down BTI in `bti_list` while draining pending events under `event_lock` so stale events are
not attributed to a new BTI reusing its StreamIDs; any fault delivered to a BTI which has been
shut down is ignored under the BTI's own lock.

## Bootloader handoff

Stream IDs which a bootloader left performing DMA are named in the ZBI item (typically populated
by a board-specific boot shim, as the upstream devicetree binding has no equivalent property). The
driver gives those stream IDs bypass entries before it enables the SMMU and never changes them; a
BTI cannot be created for one.

## Power

Some SMMUv3 instances are in a power domain which can be switched off, and some are off when the
kernel is entered. Power is managed in user mode. The driver has one function for each thing it
has to be told, exposed to user-mode power controllers via `zx_iommu_suspend` and `zx_iommu_resume`
(which take a `zx::iommu` handle with `ZX_RIGHT_WRITE`, separate from `ZX_RIGHT_OP_CHILDREN`
required by `zx_bti_create`):

- `SmmuV3::prepare_power_off()` (`zx_iommu_suspend`): the instance is about to lose power.
- `SmmuV3::reinit_after_power_on()` (`zx_iommu_resume`): the instance has power (again, or for
  the first time).

**For power control to work as intended, every cooperating driver must really have stopped its
device's DMA** before `prepare_power_off` is called, and must not start it again until
`reinit_after_power_on` has returned. That includes devices on handoff streams: from the one
call until the other has finished, every transaction is aborted, handoff streams included. A
device which is still doing DMA then, in whatever power domain it is, has its transactions fail.
That is a failure of whoever was to stop it, not of this driver.

**This does not relax what the driver defends against.** A hostile or buggy driver may make its
device issue transactions at any moment, and none of it may reach memory it should not. But
such a driver is not owed working DMA during the interval: the guarantee to it is only that
nothing it does gets through.

### Requirement on whoever sequences power

**The kernel cannot protect memory from a device behind an SMMU which has no power, or which
has been powered and not yet re-initialized.** A transaction arriving at an unpowered SMMU is
UNPREDICTABLE (§3.19). And an SMMU comes out of reset disabled, with `SMMU_GBPA.ABORT` at an
IMPLEMENTATION DEFINED value (§3.11): where that value is 0, every transaction bypasses
translation from the moment the SMMU is powered until `reinit_after_power_on` has made its first
register write. There is no register to write before that.

So one of these must hold for every device behind an SMMU which can lose power:

- the device is in the same power domain as the SMMU, or one which is only on when the SMMU's is; or
- the device is held in reset, or otherwise kept from issuing transactions, from before the SMMU
  loses power until after `reinit_after_power_on` has returned; or
- the SMMU resets with `SMMU_GBPA.ABORT == 1`, and aborts or cannot be reached while unpowered.

`reinit_after_power_on` logs once per instance if it finds `SMMU_GBPA.ABORT == 0` when it starts.
That shows that the window was open on this hardware; it does not show that anything used it.

### Memory is the truth

Everything per stream is in memory which outlives the power: the stream table, the context
descriptors, the translation tables. Every register is derived from what the driver holds: a
constant, or computed from the stream table and the queues (`SmmuV3::bring_up`). **No register is
ever read to find out what to restore, or whether the hardware kept its state.** There is no "skip
the re-initialization if `SMMUEN` is still set": the hardware is safed, programmed from scratch
and has its caches emptied every time, which is also what makes a `prepare_power_off` after which
the power was not removed harmless.

Registers are read only where reading is the architected protocol (`SMMU_CR0ACK`,
`SMMU_IRQ_CTRLACK`, `SMMU_GBPA.Update`, and `SMMU_GERROR` with `SMMU_GERRORN`, which are made
equal to acknowledge an error), for status the hardware owns (`SMMU_CMDQ_CONS`,
`SMMU_EVENTQ_PROD`), for the read-only ID registers, and for two log lines (`SMMU_CR0.SMMUEN` at
boot, `SMMU_GBPA.ABORT` at re-initialization). The one configuration value read and preserved from
hardware is the bootloader's `SMMU_GBPA` bypass attribute fields, at boot only when
`SMMU_CR0.SMMUEN == 0`: they are kept in `SMMU_GBPA` while a handoff device is running before
`SMMUEN` is set, and copied into `SteDw1` when `SMMU_IDR1.ATTR_TYPES_OVR != 0` and
`SMMU_GBPA.ABORT == 0` (copying `MTCFG`, `MemAttr`, `ALLOCCFG`, and `SHCFG` when `MTCFG != 0`, or
explicit `ALLOCCFG` with bit 3 set and `SHCFG != 0b00` when `MTCFG == 0`) so bypassing streams
retain the bootloader's coherent attributes once
`SMMUEN` is enabled. (`k smmuv3 dumpregs` reads what it prints.)

### While the hardware is not in use

`SmmuV3::power_state` is `On`, `Off`, or `NotProbed` (off since boot). While it is not `On`,
nothing touches a register:

- `issue_cmds` drops its commands. It is the only way BTI code reaches the hardware, so pins,
  unpins, BTI creation and shutdown, fault mode and quarantine all carry on, in memory.
- The interrupt handlers and the event worker return at once; the lines are masked as well.
- `k smmuv3 dumpregs` says so instead of reading.

Dropping an invalidation is sound because the hardware cannot use what it would have invalidated.
It is without power, or disabled with `SMMU_GBPA.ABORT` set, in which state it reads no structure
for a new transaction and adds nothing to a cache (§6.3.9.6). And **before the first command is
dropped, every cache was emptied and a `CMD_SYNC` completed**, with translation already off: a
transaction which was under way when `SMMUEN` was cleared could otherwise go on using a cached
translation for a page which a BTI then unmaps and frees. (Every cache is emptied again before
translation is enabled, since the hardware may have lost power in between, or not.) Two flags
carry the state to where it is read: `hw_live` under `cmdq_lock`, `irq_live` under `irq_lock`.

### `prepare_power_off`

1. `SMMU_GBPA` to abort (it has said so since boot; written again so that the next step does not
   depend on it), then `SMMUEN` cleared by itself, both queues left up. From the acknowledgment
   on, every new transaction is aborted.
2. `CMD_CFGI_ALL`, `CMD_TLBI_NSNH_ALL`, `CMD_SYNC`. A `CMD_SYNC` after an invalidation completes
   only when the transactions which used what was invalidated have completed and their event
   records are visible (§4.7.3), so this is what ends the transactions which were under way. It
   also completes everything issued before it (§3.19). Then, **under the same hold of
   `cmdq_lock`**, `hw_live` is cleared: no command is dropped before this point.
3. `EVENTQEN` cleared. From the acknowledgment on the hardware writes no more records (§6.3.9.4):
   what the event queue holds is fixed, and at most its size, however hard a device is trying.
4. The records in the queue are handled, on the calling thread: what they lead to (a BTI aborted
   for what its device did) is state in memory, and must not be lost. This ends, because nothing
   is being added. A BTI which reacts changes memory only; its commands are dropped, which
   step 2 made right.
5. Interrupt sources off, lines masked, `irq_live` cleared, the command queue off.

Nothing in this waits for a device to stop. One which floods the SMMU with requests it refuses
(ATS requests are refused and recorded whether or not the SMMU is enabled) fills the event queue
between steps 1 and 3, and no more.

Tearing down an instance which is enabled (only tests do) stops translation the same way (`SMMUEN`
cleared by itself, then step 2; `SMMU_GBPA` has said abort since the instance was enabled and is not
written again) before anything else is switched off: clearing `SMMUEN` and `ATSCHK` in one write
would let the hardware apply them in either order.

A second call does nothing, and touches no register: the power may be gone.

### `reinit_after_power_on`

1. **Safe the hardware**: `SMMU_GBPA` to abort, then `SMMU_CR0 = 0`, then `SMMU_IRQ_CTRL = 0`.
   The GBPA write is the first write made, and nothing but GBPA is read before it. GBPA comes
   before `SMMU_CR0` so that, had the hardware in fact still been enabled, clearing `SMMUEN` could
   not open a bypass.
2. Read the ID registers and compare them with the copies kept from the first time. For an
   instance which was off at boot and is seen for the first time, see below.
3. Bring it up as at boot: every register programmed, both queues' indices zeroed, `CMD_CFGI_ALL`
   and `CMD_TLBI_NSNH_ALL`, then the enables: the event queue, the interrupt sources, our
   interrupt lines, and `SMMUEN` last.
4. The event worker is woken once. A record written between the event queue being enabled and
   its interrupt being enabled raised no interrupt, and while it sat in the queue no later
   record would have either.

If step 3 fails (an interrupt line cannot be unmasked), everything it enabled is switched off
again and `SMMU_GBPA` written to abort, at boot as well, where an instance with a handoff stream
was bypassing while it was set up. The instance is off, and the call can be made again.

`cmdq_lock` is held from the start of step 3 until the hardware is live, so a command issued by
another thread meanwhile either was dropped before step 3 began, in which case the stores it
follows precede the invalidation of every cache, or waits and is issued to live hardware.

`init` is the same pieces in another order: probe, quiesce (with bypass instead of abort if a
handoff device is running), bring up.

**ID registers which differ from the copies kept are a kernel panic.** They describe fixed
silicon, with one exception: `SMMU_IDR0.STALL_MODEL` reads differently while Secure state has
`SMMU_S_CR0.NSSTALLD` set (§3.12), and Secure state's registers are lost with the power like
everything else. A difference means that Secure firmware had not restored its side, or that the
instance was re-initialized before its power, clock or reset had settled, or that it is not the
instance which was powered, or that the hardware returns bad data; none is a state to continue
from, since the tables, the queues and every stream table entry were made for the capabilities
cached. The hardware is aborting every transaction when the panic is raised. The message says
so when `STALL_MODEL` is all that differs.

So, where the SMMU has a Secure side: **Secure firmware must have restored it, `NSSTALLD` in
particular, before `reinit_after_power_on` is called.**

Returns `BAD_STATE` if the instance is not off as far as the driver knows, with a warning the
first time: a caller which gets this wrong gets it wrong every time.

An instance in `disabled` mode is never programmed, and none of the steps above apply to it:
`prepare_power_off` only records that it is off, and `reinit_after_power_on` only records that it
is on without reading or writing MMIO (matching `init`). Likewise, if `init` rejects an unsupported
or misconfigured powered instance before touching hardware registers, the hardware is left as the
bootloader configured it (matching SMMUv2).

### Warm reboot (`quiesce_for_reboot`)

On firmware whose PSCI `SYSTEM_RESET` resets only the application-processor domain and does not
reset the SMMU, an SMMUv3 left enabled by this driver would remain enabled across a warm reboot,
still pointing at Zircon's stream table with `SMMU_GBPA.ABORT == 1`, causing the next boot stage's
DMA to abort.

`prepare_power_off` is not suitable for the reboot path: it acquires mutexes and spinlocks, runs in
thread context, may sleep in `poll_until`, and intentionally leaves `SMMU_GBPA.ABORT == 1`.
Instead, `platform_specific_halt` calls `arm_smmu::quiesce_for_reboot()` (which calls
`SmmuV3::quiesce_for_reboot()`) immediately before each `power_reboot()` call (including panic
reboot):

- **Lock-free registry and power-state safety**: Active non-`Disabled` instances register their
  immutable Page 0 MMIO base and a packed atomic state word (`claimed`, `mmio_live`, and reboot
  `SMMU_GBPA`) in an unbounded lock-free prepend-only singly-linked list (`REBOOT_HEAD`) of
  immortal heap-allocated `RebootNode`s (marked unclaimed on `teardown()` for same-base reuse
  without freeing memory or tearing fields across instances). `mmio_live` is set `true` (followed
  by a full-system `device_memory_barrier`) inside `cmdq_lock` right before `quiesce()` in `init()`
  and `reinit_after_power_on()` (so even a panic during `assert_ids_unchanged()` or `bring_up()`
  still cleans up `SMMU_GBPA.ABORT == 1`), and cleared to `false` before `prepare_power_off()`
  returns, on `Err` return from `reinit_after_power_on()`, and on `teardown()`. An owner-aware
  atomic `REBOOT_STATE` gate prevents `init()`, `prepare_power_off()`, and
  `reinit_after_power_on()` from racing reboot quiesce and stops a second CPU from entering
  `power_reboot()` early. Instances that are `Disabled`, `OFF_AT_BOOT` and not yet powered, or
  already prepared for power-off are skipped without touching MMIO.
- **Bounded pure-spin, non-panicking**: Before calling `quiesce_for_reboot()`,
  `platform_specific_halt` disables interrupts and halts any remaining online peer CPUs. For each
  live instance, `quiesce_for_reboot()` atomically consumes `mmio_live` (preventing synchronous
  abort fault loops), waits for any in-flight `SMMU_GBPA`/`SMMU_CR0`/`SMMU_IRQ_CTRL` updates to
  settle, writes `SMMU_GBPA`, `SMMU_CR0 = 0` (clearing `SMMUEN` before `ATSCHK` when restoring
  `ABORT == 1` with `ATSCHK` set), and `SMMU_IRQ_CTRL = 0` using boot-clock bounded pure-spin
  waits, and finishes with a trailing `device_memory_barrier` before `power_reboot()`. It never
  acquires locks, never sleeps, and never panics on timeout.
- **`SMMU_GBPA` policy**: When `SMMU_CR0.SMMUEN == 0` at boot, `SmmuV3::init()` captures the
  boot-time `SMMU_GBPA` starting from bypass-with-incoming (`ABORT = 0`, `SHCFG = 0b01`, reserved
  bits zeroed): if `ABORT != 0` it preserves `ABORT = 1` with incoming attributes; otherwise it
  copies type/shareability/allocation fields when `SMMU_IDR1.ATTR_TYPES_OVR != 0` and permission
  fields (`INSTCFG`, `PRIVCFG`) when `SMMU_IDR1.ATTR_PERMS_OVR != 0`. When an instance was
  `OFF_AT_BOOT` or already had `SMMUEN == 1` at boot, it falls back to bypass with incoming
  transaction attributes (`ABORT = 0`, `SHCFG = 0b01`).

### An instance which is off at boot

The ZBI item says so (`ZBI_ARM_SMMU_V3_FLAGS_OFF_AT_BOOT`); nothing can be read to find out. Such
an instance is created without a register access, and **BTIs can be created and used on it at
once**, so that whatever sets up BTIs at boot need not power anything on. What a BTI builds
depends on the hardware in five ways. Each gets a provisional value, chosen so that being wrong
is safe, until the first `reinit_after_power_on` reads the ID registers and puts everything right
with the hardware still aborting (`SmmuV3::probe_first`):

| Depends on | Provisional | When first powered |
| :--- | :--- | :--- |
| StreamID bits (`IDR1.SIDSIZE`) | The driver's limit, 16 | A BTI for a StreamID the hardware lacks stays, inert, with a warning. No command names such a StreamID (out of range is CONSTRAINED UNPREDICTABLE, §4.1.7) |
| Stream table format | Always a level 1 table (`StreamTable::init_provisional`) | Hardware needing the linear format is given leaf 0; the level 1 table stays as the driver's own index |
| Second word of each stream table entry (`IDR0.STALL_MODEL`, `IDR1.ATTR_PERMS_OVR`, `IDR1.ATTR_TYPES_OVR`) | As for hardware with none | Rewritten in every entry |
| ASID width, output size (`IDR0.ASID16`, `IDR5.OAS`) | 8 bits, 48 bits | Each BTI's context descriptor rewritten |
| Whether a pin with neither read nor write access (execute only) can be enforced (`IDR1.ATTR_PERMS_OVR`) | It cannot: refused | As the hardware allows |

The first and last of these can be seen from outside the kernel. Once a board's hardware is
known, its boot data can say what they will be (`ZBI_ARM_SMMU_V3_FLAGS_EXPECTED_*`,
`expected_stream_id_bits`), and callers then get the same answers before the instance is powered
as after. The promise is checked when the instance is first powered:

- Hardware as expected: nothing to do.
- Hardware which can do more: the expected value stays the limit for the rest of the boot, so that
  nothing changes under callers. Logged.
- Hardware which can do less: **kernel panic**. BTIs or pins may have been handed out which the
  hardware cannot honor. (StreamID bits are compared with both sides limited to the 16 the driver
  uses: more was never offered, whatever was promised.) The boot data is wrong and has to be fixed;
  it describes fixed silicon, so data which has been right once is right on every boot, and this
  can only fire the first time the instance is powered while a board is being brought up.

For an instance which is powered at boot the expected values are only compared with the hardware
and a difference logged: the hardware is read before anything could act on them.

The first re-initialization can fail with `NOT_SUPPORTED` (hardware this driver cannot use) or
`NO_MEMORY` (the queues, whose sizes come from the ID registers, are allocated then, and so is
the first stream table leaf for hardware which needs the linear format). The hardware is left
aborting, and the call can be made again. Those allocations are made before anything built at
boot is changed to fit the hardware, and nothing after them can fail, so a failed attempt
leaves the stream table and what callers are told of the hardware as they were, agreeing. Once
the hardware has been looked at and everything fits it, the instance is `Off`, no longer
`NotProbed`, whatever becomes of the rest of the call.

Handoff StreamIDs given for an instance which is off at boot are ignored with a warning. Those
of an instance which is powered at boot bypass again after every re-initialization, like
everything else its tables say.

## Console

`k smmuv3 help` lists the debug commands: `list`, `show`, `dumpregs`, `ste <sid>`, `cd <ndx>`,
`suspend`, and `resume`.
They are separate from the SMMUv2 driver's `k smmuv2` command.

## Testing

Host tests (`fx test arm_smmu_tests`; the tests named `v3_*` in `../tests/host_tests.rs`) run the
driver against a model of the hardware, `SimSmmuV3` in `test_model.rs`, which is written from the
specification independently of the driver's own structure definitions and for the most part
takes the least convenient reading of what an SMMU may cache and when.

- The model-based sequences shared with SMMUv2 (`../common/test_model/sequences.rs`) run unchanged
  against this driver.
- `test_sequences.rs` adds sequences only SMMUv3 needs (hardware variants, handoff, the event
  queue, limits, power), and detector self-tests: most of them break one of the rules above on
  purpose and check that the model reports it (the same table holds a few tests of the driver's
  helpers). A rule with no detector self-test is not being checked.
- `test_interleavings.rs` has sequences in which a second thing happens in the middle of a first:
  a fault during a pin, a BTI's holder acting during a power transition. Most run on one thread,
  doing the second thing at a chosen point inside the first (`../common/host_env.rs`, "Test
  hooks"), while sequences that require lock contention or blocking waits (such as
  `interleaved_concurrent_fault_lock_and_in_flight` and
  `v3_interleaved_release_drains_pending_event`) run multiple cooperatively scheduled threads via
  `host_env::run_concurrently`. Where the driver offers nothing to act at (no register access,
  allocation or sleep between two steps) it has a named point, `SmmuEnv::test_point`, which is
  nothing in the kernel build. These test the interleavings somebody thought of.
- `../common/test_model/concurrent.rs` runs both drivers on several threads at once
  (`concurrent_mini_stress`, `v3_concurrent_mini_stress`, and `long_concurrent_stress`, which is
  run by name). A few threads each make a few requests of a few BTIs, so that most requests are
  on a BTI another thread is using; a thread beside them is the hardware (a device which faults,
  and the interrupt handlers) and another is the driver's worker. The threads are real, but one
  runs at a time, and a seed chooses which at every point where the driver touches the hardware,
  takes or releases a lock, or sleeps (`../common/host_env.rs`, "Threads"). The model watches
  throughout; when the threads are done, the results must be those of the requests made in some
  order which keeps what was seen to happen first, and the usual comparisons are made. **A seed
  gives the same run again only on the same build**: change the driver, a model or a test and it
  is a different run. These find interleavings nobody thought of, at the grain of those points and
  no finer, and with the host's locks, not the kernel's. They are not a substitute for running the
  driver on more than one CPU.

  What shows that they would notice a lock which did not do its work is trying it: each of the
  mutexes `event_lock`, `cmdq_lock`, `SmmuV3::lock`, `SmmuV3Bti::lock` and `pmt_lock` (and their
  SMMUv2 counterparts), plus the `irq_lock` spinlock (tried for both drivers together), when made
  to keep nobody out, fails `interleaved_concurrent_fault_lock_and_in_flight`,
  `v3_interleaved_release_drains_pending_event`, or `long_concurrent_stress`: most of them at
  once, SMMUv2's BTI `lock` within a minute, and `irq_lock` within a minute and a half. Locks the
  sequences do not contend for are not shown to matter by them: the instance locks, `power_lock`,
  and SMMUv2's fault report lock.

Power: the model can lose power (any register access is then reported) and comes back in reset
state, with every register whose reset value is UNKNOWN holding something unhelpful, its caches
unknown, and `SMMU_GBPA.ABORT` at a configurable reset value. Besides the designed sequences, the
sequences shared with SMMUv2 are run with the SMMU prepared for power-off (and, every other time,
without power) around every operation, or every third, and re-initialized straight after; and
again starting from an SMMU which is off at boot, which is first powered after a few operations,
or sooner if the sequence looks at what the hardware does.

What the model does to make the power paths' mistakes show: it does not take the caches to be
out of use the moment `SMMUEN` is cleared (a pinned page released before they have been emptied
and synchronized is reported); it can hold an event record back until a `CMD_SYNC` completes or
the event queue is disabled, write one the moment the queue is enabled, and put a device behind
the SMMU which never stops causing events; `SMMU_GBPA`'s attribute fields can read as nothing
which was written to them; and the host environment can make unmasking an interrupt fail. The
interleavings of a BTI's holder with a power transition are tested in two ways: the chosen ones
in `test_interleavings.rs`, and in the tests which run several threads, where in one round in
eight a thread prepares the SMMU for power-off and re-initializes it, with or without the power
going in between, while the others make their requests. (That found a page which the SMMUv2
driver could release too early, and a check of this model's which was right only with one thread:
it reported any pinned page released between `SMMUEN` being cleared and the caches being emptied,
where it is only wrong to release one the caches still translate to.) The two panics (changed ID
registers, hardware worse than the boot data promised) are not run, like the driver's other panics; the comparisons
which decide them are functions of their own and are tested. **Re-initialization of hardware which
really lost its state is tested on the host only**: the in-kernel `hardware` test prepares and
re-initializes the machine's SMMUv3, but nothing there can remove its power, so what it shows is
that the hardware accepts being programmed again from the state the driver left it in. (It leaves
that part out on an instance which has handoff streams: preparing it would abort a device the
bootloader left running.)

**Nothing in the kernel delivers an event.** The event queue interrupt handler, the event
worker, fault mode and the abort of a BTI's streams are tested on the host only. The in-kernel
`hardware` test has no device which does DMA, so no event is ever recorded there; what it shows
is that the worker starts and that the locks hold up in a real kernel. Closing this needs
hardware with a separate device or core behind an SMMUv3 which can be made to do DMA.

There is no second SMMUv3 driver to compare against, as there was a C++ driver for SMMUv2 while
it was being ported, so the model is the only oracle on the host. What the model does not check is listed at the top of
`test_model.rs`. The in-kernel `arm_smmu_v3` test suite adds a second one: its
`hardware` test drives BTI and pin lifecycles on the machine's own SMMUv3 if it has one. Under
QEMU (`-machine virt,iommu=smmuv3`) that has QEMU decode and validate every command the driver
issues; an illegal command is fatal. It does not show that translation works, because no device
performs DMA in that test.

## Differences from SMMUv2 behavior

- Bootloader handoff is weaker. The stream table base register can only be written while the SMMU
  is disabled (§6.3.24), so the driver cannot keep a bootloader's stream table. Handoff streams
  are given bypass entries in the driver's own table; a stream the bootloader had translating does
  not survive initialization.
- A faulting BTI on an enforced SMMU is silenced by clearing `CD.R`, not by masking an interrupt
  line. Translation is unchanged by the fault, as in SMMUv2. A BTI put in the fault state by a
  leaked pin has `CD.R` cleared the same way.

## Limits of the first version

- Nothing in user mode yet creates BTIs for PCI devices behind an SMMUv3: the platform bus does not
  act on the `iommu-map` property through which a devicetree associates PCI devices with one. (A
  board driver can register an SMMU with the platform bus by its base address, and a platform
  device BTI created from devicetree `iommus` with `#iommu-cells = <1>` (`<id>`) or `<2>`
  (`<id mask>`) reaches this driver.) Once
  this driver enables an SMMU, the DMA of every device behind it is aborted until a BTI is created
  for its stream ID, so an SMMUv3 should stay in `disabled` mode (`kernel.arm64.smmu-mode`) on a
  system whose devices need DMA until that support exists.

- Wired interrupts and `GICD_SETSPI_NSR` MSIs (`ZBI_ARM_SMMU_V3_FLAGS_MSI_IRQ`) are supported;
  ITS/LPI MSIs are not used, and `CMD_SYNC` completion is polled.
- On hardware which cannot override the privilege a device presents
  (`SMMU_IDR1.ATTR_PERMS_OVR == 0`), a pin on an enforced SMMU which grants neither read nor write
  access (execute only) is refused with `ZX_ERR_NOT_SUPPORTED`. No stage 1 descriptor denies a
  privileged read, so such a mapping would be readable by a device which presents its
  transactions as privileged.
- Hardware that forces the stall fault model is not supported.
- Host tests cover at most 15 StreamID bits: the hardware model follows one page of level 1
  stream table descriptors.
- The host tests catch a page being allocated or freed, or a mutex taken, with a spinlock
  held, but not the heap being used with one held. The kernel asserts on all of these;
  booting the kernel with an SMMUv3 present (QEMU's `virt` machine has one) is what covers
  the last.
