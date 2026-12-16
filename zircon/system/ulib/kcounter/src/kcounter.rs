// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Publishes a summary of the kernel counters in `/boot/kernel` as an Inspect
//! hierarchy.

use crate::status_string;
use counters_abi::{Descriptor, Type};
use fuchsia_inspect::{Inspector, IntProperty, Node, Property};
use kcounter_lib::vmo::{
    ARENA_VMO_FILE, Arena, ArenaError, DESCRIPTOR_VMO_FILE, Descriptors, DescriptorsError,
};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// The directory in which the kernel publishes the counter VMOs as files.
const VMO_FILE_DIR: &str = "/boot/kernel";

/// Returns the `strerror()` text for an I/O error, without the
/// " (os error N)" suffix that `io::Error`'s `Display` adds.
fn strerror(error: &io::Error) -> String {
    let text = error.to_string();
    match error.raw_os_error() {
        Some(code) => match text.strip_suffix(&format!(" (os error {code})")) {
            Some(text) => text.to_owned(),
            None => text,
        },
        None => text,
    }
}

/// Opens `/boot/kernel/<name>` and returns its VMO and size, printing a message
/// and returning `None` on failure.
fn open_kernel_vmo(name: &str) -> Option<(zx::Vmo, u64)> {
    let file = match File::open(Path::new(VMO_FILE_DIR).join(name)) {
        Ok(file) => file,
        Err(error) => {
            eprintln!("{VMO_FILE_DIR}/{name}: {}", strerror(&error));
            return None;
        }
    };
    let vmo = match fdio::get_vmo_exact_from_file(&file) {
        Ok(vmo) => vmo,
        Err(status) => {
            eprintln!("fdio_get_vmo_exact: {name}: {}", status_string(status));
            return None;
        }
    };
    let size = match vmo.get_size() {
        Ok(size) => size,
        Err(status) => {
            eprintln!("cannot get {name} VMO size: {}", status_string(status));
            return None;
        }
    };
    Some((vmo, size))
}

/// Reads the descriptor VMO and maps the arena VMO, printing a message and
/// returning `None` on failure.
fn map_counters() -> Option<(Descriptors, Arena)> {
    // The directory is opened only to check that it exists as a directory; the
    // VMO files are opened by path.
    let Ok(dir) = OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY).open(VMO_FILE_DIR)
    else {
        return None;
    };

    let desc = {
        let (vmo, size) = open_kernel_vmo(DESCRIPTOR_VMO_FILE)?;
        match Descriptors::from_vmo(&vmo, size) {
            Ok(desc) => desc,
            Err(DescriptorsError::Read(status)) => {
                eprintln!("cannot read {DESCRIPTOR_VMO_FILE} VMO: {}", status_string(status));
                return None;
            }
            Err(DescriptorsError::BadMagic { magic }) => {
                eprintln!(
                    "{DESCRIPTOR_VMO_FILE}: magic number {magic} != expected {}",
                    counters_abi::DescriptorVmo::MAGIC
                );
                return None;
            }
            Err(DescriptorsError::TooSmall { size, descriptor_table_size }) => {
                eprintln!(
                    "{DESCRIPTOR_VMO_FILE} size {size:#x} too small for \
                     {descriptor_table_size} bytes of descriptor table"
                );
                return None;
            }
        }
    };

    let arena = {
        let (vmo, size) = open_kernel_vmo(ARENA_VMO_FILE)?;
        // SAFETY: `/boot/kernel/counters/arena` is the Zircon kernel counter
        // arena VMO, whose 8-byte-aligned slots are updated concurrently by the
        // kernel exclusively via 64-bit atomic operations. Nothing in this
        // crate unmaps, overwrites or reprotects the mapping that `Arena::map`
        // creates; only `Arena::drop` removes it, when the owning
        // `MappedCounters` is dropped.
        match unsafe { Arena::map(&vmo, size, &desc) } {
            Ok(arena) => arena,
            Err(ArenaError::TooSmall) => {
                eprintln!(
                    "{ARENA_VMO_FILE} size {size:#x} too small for {} CPUS * {} counters",
                    desc.header().max_cpus,
                    desc.num_counters()
                );
                return None;
            }
            Err(ArenaError::Map(status)) => {
                eprintln!("cannot map {ARENA_VMO_FILE} VMO: {}", status_string(status));
                return None;
            }
        }
    };

    drop(dir);
    Some((desc, arena))
}

/// Returns true if the counter described by `entry` is published to Inspect.
fn should_include(entry: &Descriptor) -> bool {
    if entry.type_ != Type::Sum as u64 {
        // Only 'sum' counters are supported for export to inspect currently.
        return false;
    }

    // This list is hand-selected for utility of reporting but can be freely
    // updated as desired.

    // These counters are always included. The strings are the full name of the
    // counter.
    const BY_NAME: &[&[u8]] = &[
        b"channel.full",
        b"channel.messages",
        b"handles.alloc.failed",
        b"handles.duped",
        b"handles.live",
        b"handles.made",
        b"init.target.time.msec",
        b"init.userboot.time.msec",
        b"port.cancel",
        b"port.cancel_key",
        b"profile.create",
        b"profile.set",
    ];

    let name = entry.name_bytes();
    if BY_NAME.contains(&name) {
        return true;
    }

    // Any counters starting with these prefixes are included.
    // TODO(scottmg): It would be nice to filter these to only-if-non-zero.
    const BY_PREFIX: &[&[u8]] = &[
        b"exceptions.",
        b"policy.deny.",
        b"policy.kill.",
        b"port.full.count",
        b"boot.",
        b"lockup_detector.",
        b"thread.suspend",
        b"vm.pmm.",
        b"vm.reclamation.",
        b"memory_watchdog.",
    ];
    BY_PREFIX.iter().any(|prefix| name.starts_with(prefix))
}

/// The mapped counter VMOs and the Inspect hierarchy built from them.
struct MappedCounters {
    desc: Descriptors,
    arena: Arena,
    last_update: zx::MonotonicInstant,
    inspector: Inspector,
    intermediate_nodes: BTreeMap<String, Node>,
    metric_by_index: Vec<IntProperty>,
}

impl MappedCounters {
    /// Builds the Inspect hierarchy for the counters in `desc`, whose values
    /// are in `arena`.
    fn new(desc: Descriptors, arena: Arena) -> Self {
        let mut counters = Self {
            desc,
            arena,
            last_update: zx::MonotonicInstant::INFINITE_PAST,
            inspector: Inspector::default(),
            intermediate_nodes: BTreeMap::new(),
            metric_by_index: Vec::new(),
        };
        counters.build_counter_to_metric_vmo_mapping();
        counters
    }

    /// Creates a node for each dotted prefix of each included counter's name
    /// and an int property, named with the full counter name, under the node
    /// for the longest prefix.
    fn build_counter_to_metric_vmo_mapping(&mut self) {
        let root = self.inspector.root();
        self.metric_by_index.resize_with(self.desc.num_counters(), IntProperty::default);

        for (i, entry) in self.desc.table().iter().enumerate() {
            if !should_include(entry) {
                continue;
            }

            let name = String::from_utf8_lossy(entry.name_bytes());
            let parts: Vec<&str> = name.split('.').collect();
            assert!(parts.len() > 1);
            let mut parent_name: Option<String> = None;
            let mut current_name = String::new();
            for part in &parts[..parts.len() - 1] {
                current_name.push_str(part);
                if !self.intermediate_nodes.contains_key(&current_name) {
                    let parent_object = match &parent_name {
                        Some(parent_name) => &self.intermediate_nodes[parent_name],
                        None => root,
                    };
                    let child = parent_object.create_child(*part);
                    self.intermediate_nodes.insert(current_name.clone(), child);
                }
                parent_name = Some(current_name.clone());
                current_name.push('.');
            }

            let parent_object = match &parent_name {
                Some(parent_name) => &self.intermediate_nodes[parent_name],
                None => root,
            };
            self.metric_by_index[i] = parent_object.create_int(&*name, 0);
        }
    }

    /// Updates the published values from the arena, unless they were last
    /// updated within a second of `current_time`.
    fn update(&mut self, current_time: zx::MonotonicInstant) {
        // Don't hit kernel-exposed VMO more than 1/s, regardless of how often a
        // request is made.
        if self.last_update + zx::MonotonicDuration::from_seconds(1) < current_time {
            self.last_update = current_time;

            // The current data that's passed back only:
            // - reports from our "interesting" allowlist
            // - reports only the summarized values (not per-cpu values)
            //
            // Regardless of the number of times this function is called, the data will
            // not be updated more frequently than once per second.

            for (i, entry) in self.desc.table().iter().enumerate() {
                if !should_include(entry) {
                    continue;
                }

                let mut value: i64 = 0;
                for cpu in 0..self.desc.header().max_cpus {
                    let cpu_value = self.arena.get(cpu, i);
                    // An overflowing total wraps around rather than panicking.
                    value = value.wrapping_add(cpu_value);
                }

                self.metric_by_index[i].set(value);
            }
        }
    }
}

/// Maps the kernel counter VMOs to an Inspect hierarchy of the summed values
/// of selected counters.
pub struct VmoToInspectMapper {
    /// The mapped counters, or `zx::Status::IO` if they could not be mapped.
    counters: Result<MappedCounters, zx::Status>,
}

impl VmoToInspectMapper {
    /// Maps the counter VMOs from `/boot/kernel` and builds the hierarchy.
    ///
    /// Failures are reported on stderr and make every later call return
    /// `zx::Status::IO`.
    pub fn new() -> Self {
        Self {
            counters: map_counters()
                .map(|(desc, arena)| MappedCounters::new(desc, arena))
                .ok_or(zx::Status::IO),
        }
    }

    /// Updates the published values from the kernel, at most once a second.
    pub fn update_inspect_vmo(&mut self) -> Result<(), zx::Status> {
        let counters = self.counters.as_mut().map_err(|status| *status)?;
        counters.update(zx::MonotonicInstant::get());
        Ok(())
    }

    /// Updates the published values as [`Self::update_inspect_vmo()`] does and
    /// returns a read-only duplicate of the live Inspect VMO.
    pub fn get_inspect_vmo(&mut self) -> Result<zx::Vmo, zx::Status> {
        self.update_inspect_vmo()?;
        let counters = self.counters.as_ref().map_err(|status| *status)?;
        counters.inspector.duplicate_vmo().ok_or(zx::Status::INTERNAL)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use counters_abi::DescriptorVmo;
    use diagnostics_assertions::assert_data_tree;
    use fuchsia_inspect::reader::{DiagnosticsHierarchy, PartialNodeHierarchy};
    use std::mem::size_of;
    use zerocopy::IntoBytes;

    /// Synthetic counter VMOs with the given counters and `max_cpus` arena
    /// slots for each.
    struct FakeCounters {
        desc: Descriptors,
        arena: Arena,
        arena_vmo: zx::Vmo,
    }

    impl FakeCounters {
        fn new(max_cpus: u64, counters: &[(&str, Type)]) -> Self {
            let table: Vec<Descriptor> = counters
                .iter()
                .map(|(name, type_)| {
                    let mut raw = [0u8; 56];
                    raw[..name.len()].copy_from_slice(name.as_bytes());
                    Descriptor::new(raw, *type_ as u64)
                })
                .collect();
            let header = DescriptorVmo {
                magic: DescriptorVmo::MAGIC,
                max_cpus,
                descriptor_table_size: table.as_bytes().len() as u64,
            };
            let desc_size = (size_of::<DescriptorVmo>() + table.as_bytes().len()) as u64;
            let desc_vmo = zx::Vmo::create(desc_size).unwrap();
            desc_vmo.write(header.as_bytes(), 0).unwrap();
            desc_vmo.write(table.as_bytes(), size_of::<DescriptorVmo>() as u64).unwrap();
            let desc = Descriptors::from_vmo(&desc_vmo, desc_size).unwrap();
            let arena_size = desc.arena_size().unwrap();
            let arena_vmo = zx::Vmo::create(arena_size).unwrap();
            // SAFETY: The tests write `arena_vmo` only through `ArenaWriter::set`,
            // on the same thread as and never concurrently with `Arena::get`.
            // Nothing in the tests unmaps, overwrites or reprotects the mapping
            // that `Arena::map` creates; only `Arena::drop` removes it.
            let arena = unsafe { Arena::map(&arena_vmo, arena_size, &desc) }.unwrap();
            Self { desc, arena, arena_vmo }
        }

        /// Returns a writable handle to the arena and the hierarchy built from
        /// these counters.
        fn build(self) -> (ArenaWriter, MappedCounters) {
            let writer =
                ArenaWriter { vmo: self.arena_vmo, num_counters: self.desc.num_counters() };
            (writer, MappedCounters::new(self.desc, self.arena))
        }
    }

    /// Writes per-CPU counter values into a fake arena.
    pub(crate) struct ArenaWriter {
        vmo: zx::Vmo,
        num_counters: usize,
    }

    impl ArenaWriter {
        pub(crate) fn set(&self, cpu: u64, idx: usize, value: i64) {
            let offset = (cpu as usize * self.num_counters + idx) * size_of::<i64>();
            self.vmo.write(value.as_bytes(), offset as u64).unwrap();
        }
    }

    /// Returns a mapper over synthetic counter VMOs with one CPU and the given
    /// counters, and a writer for their values.
    pub(crate) fn fake_mapper(counters: &[(&str, Type)]) -> (ArenaWriter, VmoToInspectMapper) {
        let (writer, counters) = FakeCounters::new(1, counters).build();
        (writer, VmoToInspectMapper { counters: Ok(counters) })
    }

    /// Returns a mapper whose counter VMOs failed to map.
    pub(crate) fn failed_mapper() -> VmoToInspectMapper {
        VmoToInspectMapper { counters: Err(zx::Status::IO) }
    }

    pub(crate) fn hierarchy(vmo: &zx::Vmo) -> DiagnosticsHierarchy {
        PartialNodeHierarchy::try_from(vmo).unwrap().into()
    }

    fn published(counters: &MappedCounters) -> DiagnosticsHierarchy {
        hierarchy(&counters.inspector.duplicate_vmo().unwrap())
    }

    #[fuchsia::test]
    async fn dotted_names_become_nodes_and_unlisted_counters_are_skipped() {
        let (_, counters) = FakeCounters::new(
            1,
            &[
                ("boot.timeline.zbi", Type::Sum),
                ("channel.full", Type::Sum),
                ("channel.messages", Type::Sum),
                ("channel.unlisted", Type::Sum),
                ("exceptions.user", Type::Min),
                ("handles.alloc.failed", Type::Sum),
                ("handles.live", Type::Sum),
                ("thread.suspend", Type::Sum),
                ("vm.pmm.alloc", Type::Sum),
                ("vm.pmm.max", Type::Max),
                ("vm.unlisted", Type::Sum),
            ],
        )
        .build();

        assert_data_tree!(published(&counters), root: {
            boot: {
                timeline: {
                    "boot.timeline.zbi": 0i64,
                },
            },
            channel: {
                "channel.full": 0i64,
                "channel.messages": 0i64,
            },
            handles: {
                "handles.live": 0i64,
                alloc: {
                    "handles.alloc.failed": 0i64,
                },
            },
            thread: {
                "thread.suspend": 0i64,
            },
            vm: {
                pmm: {
                    "vm.pmm.alloc": 0i64,
                },
            },
        });
    }

    #[fuchsia::test]
    async fn update_publishes_sum_over_cpus() {
        let (arena, mut counters) = FakeCounters::new(
            3,
            &[
                ("channel.messages", Type::Sum),
                ("channel.unlisted", Type::Sum),
                ("handles.live", Type::Sum),
            ],
        )
        .build();
        for (cpu, value) in [(0, 1), (1, 20), (2, 300)] {
            arena.set(cpu, 0, value);
            arena.set(cpu, 1, 1000);
            arena.set(cpu, 2, -value);
        }

        counters.update(zx::MonotonicInstant::from_nanos(0));

        assert_data_tree!(published(&counters), root: {
            channel: {
                "channel.messages": 321i64,
            },
            handles: {
                "handles.live": -321i64,
            },
        });
    }

    #[fuchsia::test]
    async fn update_runs_at_most_once_a_second() {
        let (arena, mut counters) = FakeCounters::new(1, &[("handles.live", Type::Sum)]).build();
        let start = zx::MonotonicInstant::from_nanos(0);

        arena.set(0, 0, 1);
        counters.update(start);
        assert_data_tree!(published(&counters), root: { handles: { "handles.live": 1i64 } });

        arena.set(0, 0, 2);
        counters.update(start + zx::MonotonicDuration::from_seconds(1));
        assert_data_tree!(published(&counters), root: { handles: { "handles.live": 1i64 } });

        counters.update(start + zx::MonotonicDuration::from_nanos(1_000_000_001));
        assert_data_tree!(published(&counters), root: { handles: { "handles.live": 2i64 } });
    }

    #[fuchsia::test]
    async fn get_inspect_vmo_returns_read_only_live_vmo() {
        let (arena, counters) = FakeCounters::new(1, &[("handles.live", Type::Sum)]).build();
        let mut mapper = VmoToInspectMapper { counters: Ok(counters) };
        arena.set(0, 0, 7);

        let vmo = mapper.get_inspect_vmo().unwrap();

        assert_eq!(
            vmo.basic_info().unwrap().rights,
            zx::Rights::BASIC | zx::Rights::READ | zx::Rights::MAP | zx::Rights::GET_PROPERTY
        );
        assert_data_tree!(hierarchy(&vmo), root: { handles: { "handles.live": 7i64 } });
    }

    #[fuchsia::test]
    fn missing_counter_vmos_report_io() {
        // Test components have no /boot/kernel.
        let mut mapper = VmoToInspectMapper::new();

        assert_eq!(mapper.update_inspect_vmo(), Err(zx::Status::IO));
        assert_eq!(mapper.get_inspect_vmo().map(|_| ()), Err(zx::Status::IO));
    }
}
