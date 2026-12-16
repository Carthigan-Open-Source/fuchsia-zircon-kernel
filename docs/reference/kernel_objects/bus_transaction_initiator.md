# Bus Transaction Initiator

## NAME

bus_transaction_initiator - DMA configuration capability

## SYNOPSIS

Bus Transaction Initiators (BTIs) represent the bus mastering/DMA capability
of a device, and can be used for granting a device access to memory.

## DESCRIPTION

Device drivers are provided one BTI for each bus transaction ID each of its
devices can use.  A bus transaction ID in this context is a hardware transaction
identifier that may be used by an IOMMU (e.g. PCI addresses on Intel's IOMMU
and StreamIDs on ARM's SMMU).

A BTI can be used to pin memory used in a Virtual Memory Object (VMO).
If a caller pins memory from a VMO, they are given device-physical addresses
that can be used to issue memory transactions to the VMO (provided the
transaction has the correct bus transaction ID).  If transactions affecting
these addresses are issued with a different transaction ID, the transaction
may fail and the issuing device may need a reset in order to continue functioning.

A BTI tracks quarantined Pinned Memory Tokens (PMTs) and enters a fault state
whenever a PMT created with [`zx_bti_pin()`] has its last handle closed without
[`zx_pmt_unpin()`] being called first. On a hardware IOMMU enforcing translation
(such as ARM SMMUv2/SMMUv3 in enforced mode), a BTI also enters a fault state
when the IOMMU observes a DMA translation or permission fault on the BTI's
streams. On ARM SMMUv3, unexpected protocol or configuration stream faults
(such as unexpected ATS or SubstreamID transactions, or configuration/fetch
aborts) also enter the fault state and abort all DMA on the BTI's streams until
[`zx_bti_release_quarantine()`]:

- **Stub IOMMU:** closing the last handle of a PMT which was not unpinned
  retains its underlying physical pages pinned until
  [`zx_bti_release_quarantine()`] so rogue DMA cannot reach memory that has been
  reallocated.
- **Hardware IOMMU in passthru mode (such as ARM SMMUv2/SMMUv3):** closing the
  last handle of a PMT which was not unpinned switches the BTI's streams to
  fault mode and returns the underlying physical pages to the system
  immediately; the BTI's quarantine count still increases and new pins are
  refused until [`zx_bti_release_quarantine()`].
- **Hardware IOMMU enforcing per-page translation (such as ARM SMMUv2/SMMUv3 in
  enforced mode):** closing the last handle of a PMT which was not unpinned
  immediately unmaps its IOVA range, invalidates the IOMMU TLB, and returns its
  physical pages to the system; the BTI's other pins continue working, while the
  BTI's quarantine count increases and new pins are refused until
  [`zx_bti_release_quarantine()`].

While a BTI is in this fault/quarantine state, subsequent [`zx_bti_pin()`] calls
fail with `ZX_ERR_BAD_STATE` until the driver quiesces DMA on its hardware and
calls [`zx_bti_release_quarantine()`] to clear the quarantine and fault state.

TODO(teisenbe): Add details about failed transaction notification.

## SEE ALSO

 - [pmt](pinned_memory_token.md) - Pinned Memory Tokens
 - [vm_object](vm_object.md) - Virtual Memory Objects

## SYSCALLS

 - [`zx_bti_create()`] - create a new bus transaction initiator
 - [`zx_bti_pin()`] - pin memory and grant access to it to the BTI
 - [`zx_bti_release_quarantine()`] - release quarantined PMTs
 - [`zx_pmt_unpin()`] - revoke access and unpin memory

[`zx_bti_create()`]: /reference/syscalls/bti_create.md
[`zx_bti_pin()`]: /reference/syscalls/bti_pin.md
[`zx_bti_release_quarantine()`]: /reference/syscalls/bti_release_quarantine.md
[`zx_pmt_unpin()`]: /reference/syscalls/pmt_unpin.md
