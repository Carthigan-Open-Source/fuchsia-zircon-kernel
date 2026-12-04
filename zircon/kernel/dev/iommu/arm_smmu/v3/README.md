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

The item can also say that an instance is off at boot, and what its hardware will turn out to be
(see Power). The generic devicetree shim never sets these flags (upstream devicetree bindings say
that a power domain exists, not whether it is on); board-specific boot shims patch them onto the
ZBI items directly when needed. A node whose `status` is not okay is not described to the kernel
at all.

## Rules for hardware-visible memory

`structures.rs` has the one function (`store_dw`) through which every store to a structure is made;
only the zeroing of a whole page which the hardware cannot reach bypasses it.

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
   clean already ends with one, so this is redundant today; it is kept so that the order does not
   rest on how the clean is implemented. Where one *store* makes memory reachable (a stream table
   entry pointing at a new context descriptor, say) there is no register write to put a barrier
   before, and the driver relies on the clean's own. Those call sites say so.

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
  -> SmmuV3::event_lock        mutex     serializes `process_events` / `drain_events_bounded`
                                         across the event worker, `release_quarantine`, and
                                         `shutdown_bti`; `unowned_event_log`
    -> SmmuV3::lock            mutex     stream table, context table, slot bitmap, BTI list
      -> SmmuV3Bti::pmt_lock   mutex     PMT lists, DeviceAspace
        -> SmmuV3Bti::lock     mutex     mode, StreamGroup, ContextDescriptor
          -> SmmuV3::cmdq_lock mutex     command queue
SmmuV3::irq_lock               spinlock  interrupt vectors, event queue, records set aside for the worker
```

`irq_lock` is the only spinlock, and the only lock taken at interrupt level. Nothing is done
under it but moving event records and masking an interrupt, and no other lock is taken with it
held.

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
serializing `event_worker` and `SmmuV3Bti::release_quarantine` so batches are dispatched in order
and quarantine release cannot overtake a batch popped after `irq_lock` was dropped. Each DPC turn
dispatches at most four 32-record batches (one full 128-record `EVENTQ`) before yielding back to
the DPC queue if more remain. For each record, `dispatch_event` (called from
`process_events_bounded`) finds the BTI which owns its stream in the `SmmuV3`'s list and hands it
the record; the BTI acts on it under `bti.lock` and then logs it after dropping `bti.lock` (while
still holding `event_lock`). (A record for a BTI which has been shut down since, whose handoff
events are muted, whose streams are aborted already, or which is a subsequent translation fault
after one has already been logged in the current quarantine epoch is dropped without a log line;
records for a stream no BTI owns are logged at a limited rate.) When it has nothing left it takes
whatever is still in the hardware's queue, and when that is empty it unmasks the interrupt.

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

## Console

`k smmuv3 help` lists the debug commands: `list`, `show`, `dumpregs`, `ste <sid>` and `cd <ndx>`.
They are separate from the SMMUv2 driver's `k smmuv2` command.

## Testing

In-kernel unit tests (`k ut arm_smmu_v3` in `unit_tests.rs`) verify structure encoding,
stream/context table management, queue mechanics, power-state comparison helpers, and
(via the `hardware` test) BTI and pin lifecycles on the machine's SMMUv3 when present.
Under QEMU (`-machine virt,iommu=smmuv3`), QEMU decodes and validates every command the
driver issues; an illegal command is fatal. Because no DMA-capable endpoint is driven in
that test, end-to-end DMA translation, fault events, and true power removal are not
exercised in the kernel suite.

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

- Wired interrupts only; `CMD_SYNC` completion is polled.
- On hardware which cannot override the privilege a device presents
  (`SMMU_IDR1.ATTR_PERMS_OVR == 0`), a pin on an enforced SMMU which grants neither read nor write
  access (execute only) is refused with `ZX_ERR_NOT_SUPPORTED`. No stage 1 descriptor denies a
  privileged read, so such a mapping would be readable by a device which presents its
  transactions as privileged.
- Hardware that forces the stall fault model is not supported.
