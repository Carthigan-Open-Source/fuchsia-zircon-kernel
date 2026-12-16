# percpu_writer

A kernel ring-buffer wrapper around `//zircon/kernel/lib/spsc_buffer` providing:

- Pinned kernel-aspace backing storage (`KernelAspaceAllocator`)
- IRQ-disabled `Reservation` helpers for in-place FXT serialization
- Dropped-record tracking (emitting an FXT `drop_stats` duration event detailing
  when records were dropped and how much data was lost)
