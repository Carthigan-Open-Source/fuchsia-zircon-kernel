// Copyright 2022 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include "phys/elf/image.h"

#include <inttypes.h>
#include <lib/arch/cache.h>
#include <lib/elfldltl/diagnostics.h>
#include <lib/elfldltl/dynamic.h>
#include <lib/elfldltl/link.h>
#include <lib/elfldltl/relocation.h>
#include <lib/fit/defer.h>
#include <lib/zbitl/error-stdio.h>
#include <stdarg.h>
#include <stdio.h>
#include <string.h>
#include <zircon/assert.h>

#include <fbl/alloc_checker.h>
#include <ktl/algorithm.h>
#include <ktl/atomic.h>
#include <ktl/bit.h>
#include <ktl/span.h>
#include <ktl/variant.h>
#include <phys/allocation/allocation.h>

#include <ktl/enforce.h>

namespace {

constexpr ktl::string_view kDiagnosticsPrefix = "Cannot load ELF image: ";

auto PanicDiagnostics(ktl::string_view name) {
  return elfldltl::Diagnostics{
      elfldltl::PrintfDiagnosticsReport(__zx_panic, kDiagnosticsPrefix, name, ": "),
      elfldltl::DiagnosticsPanicFlags()};
}

void PruneSegment(ElfImage::LoadInfo::ZeroFillSegment& segment, ElfImage::size_type memsz) {
  segment = ElfImage::LoadInfo::ZeroFillSegment{segment.vaddr(), memsz};
}

void PruneSegment(ElfImage::LoadInfo::DataWithZeroFillSegment& segment, ElfImage::size_type memsz) {
  ZX_DEBUG_ASSERT(memsz >= segment.filesz());
  segment = ElfImage::LoadInfo::DataWithZeroFillSegment{
      segment.offset(),
      segment.vaddr(),
      memsz,
      segment.filesz(),
  };
}

void PruneSegment(auto& segment, ElfImage::size_type memsz) {
  // The final segment being pruned should only ever be either
  // DataWithZeroFillSegment or pure ZeroFillSegment.
  ZX_PANIC("impossible segment type for ElfImage::Prune!");
}

}  // namespace

fit::result<ElfImage::Error> ElfImage::Init(ElfImage::BootfsDir dir, ktl::string_view name,
                                            bool relocated, size_t page_size) {
  if (auto found = dir.find(name); found != dir.end()) {
    // Singleton ELF file, no patches.
    dir.ignore_error();
    auto result = InitFromFile(found, relocated, page_size);
    package_ = dir.directory();
    name_ = name;
    return result;
  }

  auto subdir = dir.subdir(name);
  if (subdir.is_error()) {
    return subdir.take_error();
  }
  return InitFromDir(*subdir, name, relocated, page_size);
}

fit::result<ElfImage::Error> ElfImage::InitFromDir(ElfImage::BootfsDir subdir,
                                                   ktl::string_view name, bool relocated,
                                                   size_t page_size) {
  // Find the ELF file in the directory.
  auto it = subdir.find(kImageName);
  if (it == subdir.end()) {
    if (auto result = subdir.take_error(); result.is_error()) {
      return result.take_error();
    }
    return fit::error{Error{
        .reason = "ELF file not found in image directory"sv,
        .filename = kImageName,
    }};
  }
  subdir.ignore_error();

  // Now find the code patches.
  if (auto result = patcher_.Init(subdir); result.is_error()) {
    return result.take_error();
  }

  auto result = InitFromFile(it, relocated, page_size);
  name_ = name;
  return result;
}

fit::result<ElfImage::Error> ElfImage::InitFromFile(ElfImage::BootfsDir::iterator file,
                                                    bool relocated, size_t page_size) {
  ZX_ASSERT(ktl::has_single_bit(page_size));
  ZX_ASSERT(page_size >= ZBI_BOOTFS_PAGE_SIZE);
  page_size_ = page_size;
  package_ = file.view().directory();
  name_ = file->name;
  image_.set_image(file->data);

  auto diagnostics = PanicDiagnostics(name_);
  auto phdr_allocator = elfldltl::NoArrayFromFile<Elf::Phdr>();
  auto headers = elfldltl::LoadHeadersFromFile<Elf>(
      // Don't check e_machine here, just stash it in machine_.
      diagnostics, image_, phdr_allocator, ktl::nullopt);
  auto [ehdr, phdrs] = *headers;
  entry_ = ehdr.entry;
  machine_ = ehdr.machine;

  ktl::optional<Elf::Phdr> relro, dynamic, interp;
  elfldltl::DecodePhdrs(  //
      diagnostics, phdrs, load_info_.GetPhdrObserver(page_size_),
      elfldltl::PhdrFileNoteObserver(  //
          Elf(), image_, elfldltl::NoArrayFromFile<ktl::byte>(),
          elfldltl::ObserveBuildIdNote(build_id_)),
      elfldltl::PhdrRelroObserver<Elf>(relro), elfldltl::PhdrDynamicObserver<Elf>(dynamic),
      elfldltl::PhdrStackObserver<Elf>(stack_size_), elfldltl::PhdrInterpObserver<Elf>(interp));

  image_.set_base(load_info_.vaddr_start());

  if (relocated) {
    // In the phys context, all the relocations are done in place before the
    // image is considered "loaded".  Update the load segments to indicate
    // RELRO protections have already been applied.
    load_info_.ApplyRelro(diagnostics, relro, page_size_, true);
  }

  if (dynamic) {
    dynamic_ = *image_.ReadArray<Elf::Dyn>(dynamic->offset, dynamic->filesz / sizeof(Elf::Dyn));
  }

  if (interp) {
    auto chars = image_.ReadArrayFromFile<char>(interp->offset, elfldltl::NoArrayFromFile<char>(),
                                                interp->filesz);
    ZX_ASSERT_MSG(chars, "PT_INTERP has invalid offset range [%#" PRIxPTR ", %#" PRIxPTR ")",
                  static_cast<uintptr_t>(interp->offset),
                  static_cast<uintptr_t>(interp->offset + interp->filesz));
    ZX_ASSERT_MSG(!chars->empty(), "PT_INTERP has zero filesz");
    ZX_ASSERT_MSG(chars->back() == '\0', "PT_INTERP missing NUL terminator");
    interp_.emplace(chars->data(), chars->size() - 1);
  }

  return fit::ok();
}

ktl::span<ktl::byte> ElfImage::GetBytesToPatch(const code_patching::Directive& patch) {
  ktl::span<ktl::byte> file = image_.image();
  ZX_ASSERT_MSG(patch.range_start >= image_.base() && file.size() >= patch.range_size &&
                    file.size() - patch.range_size >= patch.range_start - image_.base(),
                "Patch ID %#" PRIx32 " range [%#" PRIx32 ", %#" PRIx32
                ") is outside file bounds [%#" PRIxPTR ", %#" PRIxPTR ")",
                patch.id, patch.range_start, patch.range_start + patch.range_size, image_.base(),
                image_.base() + file.size());
  return file.subspan(static_cast<size_t>(patch.range_start - image_.base()), patch.range_size);
}

Allocation ElfImage::Load(memalloc::Type type, EmitMarkupFunction emit_markup,
                          ktl::optional<uint64_t> relocation_address, bool in_place_ok) {
  auto endof = [](const auto& last) { return last.offset() + last.filesz(); };
  const uint64_t load_size = ktl::visit(endof, load_info_.segments().back());

  auto update_load_address_and_emit_markup = fit::defer([&]() {
    // Update the load address before emitting otherwise-misleading markup.
    set_load_address(relocation_address.value_or(physical_load_address()));
    emit_markup(*this);
  });

  if (in_place_ok && CanLoadInPlace()) {
    // TODO(https://fxbug.dev/42065186): Could have a memalloc::Pool feature to
    // reclassify the memory range to the new type.

    // The full vaddr_size() fits in the pages the BOOTFS file occupies.  If
    // there is any bss (memsz > filesz), it may overlap with some nonzero file
    // contents and not just the BOOTFS page-alignment padding.  Zero it all.
    ZX_DEBUG_ASSERT(ZBI_BOOTFS_PAGE_ALIGN(image_.image().size_bytes()) >= load_info_.vaddr_size());
    memset(image_.image().data() + load_size, 0,
           static_cast<size_t>(load_info_.vaddr_size() - load_size));
    return {};
  }

  fbl::AllocChecker ac;
  Allocation image = Allocation::New(ac, type, load_info_.vaddr_size(), page_size_);
  if (!ac.check()) {
    ZX_PANIC("cannot allocate phys ELF load image of %#zx bytes",
             static_cast<size_t>(load_info_.vaddr_size()));
  }

  ZX_ASSERT_MSG(load_size <= image.size_bytes(), "load_size %#" PRIx64 " > allocation size %#zx",
                load_size, image.size_bytes());

  // Copy the full load image into the new allocation.  The load_size is
  // page-rounded and thus can go past the formal end of the file, indicating
  // how mapping from a file would work.  To get the equivalent effect, just
  // fill the remainder of the allocated page with zero while zeroing any
  // following bss (memsz > filesz).
  const size_t copy = ktl::min(static_cast<size_t>(load_size), image_.image().size_bytes());
  memcpy(image.get(), image_.image().data(), copy);
  memset(image.get() + copy, 0, load_info_.vaddr_size() - copy);

  // Hereafter image_ refers to the now-loaded image, not the original file.
  // Adjust pointers into the old image to point into the new image.
  auto adjust = [old_data = image_.image().data(), new_data = image.get()]<class T>(T& spanlike) {
    if (!spanlike.empty()) {
      size_t offset = reinterpret_cast<const ktl::byte*>(spanlike.data()) - old_data;
      spanlike = T{
          reinterpret_cast<T::value_type*>(new_data + offset),
          spanlike.size(),
      };
    }
  };
  image_.set_image(image.data());
  adjust(dynamic_);
  if (build_id_) {
    adjust(build_id_->name);
    adjust(build_id_->desc);
  }
  if (interp_) {
    adjust(*interp_);
  }
  if (ktl::span array = init_info_.array(); !array.empty()) {
    adjust(array);
    init_info_.set_array(array);
  }

  // Ensure that by the time we return, it's safe to jump into this code.
  // Later relocation won't touch executable segments, so additional
  // synchronization should not be required unless the image is copied
  // elsewhere in physical memory.
  ktl::atomic_signal_fence(ktl::memory_order_seq_cst);
  arch::GlobalCacheConsistencyContext cache;
  cache.SyncRange(physical_load_address(), load_info_.vaddr_size());

  return image;
}

void ElfImage::Relocate() {
  ZX_DEBUG_ASSERT(load_bias_);  // The load address has already been chosen.
  if (!dynamic_.empty()) {
    auto diagnostics = PanicDiagnostics(name_);
    elfldltl::RelocationInfo<Elf> reloc_info;
    elfldltl::DecodeDynamic(diagnostics, image_, dynamic_,
                            elfldltl::DynamicInitObserver(init_info_),
                            elfldltl::DynamicRelocationInfoObserver(reloc_info));

    ZX_ASSERT(reloc_info.rel_symbolic().empty());
    ZX_ASSERT(reloc_info.rela_symbolic().empty());
    bool relocated = elfldltl::RelocateRelative(diagnostics, image_, reloc_info, *load_bias_);
    ZX_ASSERT(relocated);

    // Make sure everything is written before the image is used as code.
    ktl::atomic_signal_fence(ktl::memory_order_seq_cst);
  }
}

void ElfImage::AssertInterpMatchesBuildId(ktl::string_view prefix,
                                          const elfldltl::ElfNote& build_id_note) {
  ZX_DEBUG_ASSERT(build_id_note.IsBuildId());
  ZX_ASSERT_MSG(build_id_note.desc.size() <= kMaxBuildIdLen,
                "%.*s: reference build ID of %zu bytes > max supported %zu",
                static_cast<int>(prefix.size()), prefix.data(),  //
                build_id_note.desc.size(), kMaxBuildIdLen);
  char build_id_hex_buffer[kMaxBuildIdLen * 2];
  ktl::string_view build_id_hex = build_id_note.HexString(build_id_hex_buffer);
  ZX_ASSERT_MSG(interp_, "%.*s: ELF image has no PT_INTERP (expected %.*s)",
                static_cast<int>(prefix.size()), prefix.data(),
                static_cast<int>(build_id_hex.size()), build_id_hex.data());
  ZX_ASSERT_MSG(*interp_ == build_id_hex,
                "%.*s: ELF image PT_INTERP (size %zu) %.*s != expected (size %zu) %.*s",
                static_cast<int>(prefix.size()), prefix.data(),      //
                interp_->size(),                                     //
                static_cast<int>(interp_->size()), interp_->data(),  //
                build_id_hex.size(),                                 //
                static_cast<int>(build_id_hex.size()), build_id_hex.data());
}

void ElfImage::InitSelf(ktl::string_view name, elfldltl::DirectMemory& memory, uintptr_t load_bias,
                        const Elf::Phdr& load_segment, ktl::span<const ktl::byte> build_id_note,
                        size_t page_size) {
  ZX_ASSERT(ktl::has_single_bit(page_size));
  page_size_ = page_size;
  image_.set_image(memory.image());
  image_.set_base(memory.base());
  load_bias_ = load_bias;

  auto diag = PanicDiagnostics(name);
  ZX_ASSERT(load_info_.AddSegment(diag, page_size_, load_segment));

  elfldltl::ElfNoteSegment<> notes(build_id_note);
  ZX_DEBUG_ASSERT(notes.begin() != notes.end());
  ZX_DEBUG_ASSERT(++notes.begin() == notes.end());
  build_id_ = *notes.begin();

  name_ = name;
}

void ElfImage::Prune(uint64_t start, uint64_t end) {
  // Modify the ZeroFillSegment or DataWithZeroFillSegment to prune the range.
  auto adjust_memsz = [start, end, this](auto& segment) {
    [[maybe_unused]] auto abs = segment.vaddr() + load_bias();
    ZX_DEBUG_ASSERT(start >= abs);
    ZX_DEBUG_ASSERT(end >= start);
    ZX_DEBUG_ASSERT(end - abs <= segment.memsz());
    auto rel_end = static_cast<size_type>(start - load_bias());
    size_type new_memsz = rel_end - segment.vaddr();
    ZX_DEBUG_ASSERT(new_memsz >= segment.filesz());
    PruneSegment(segment, new_memsz);
  };

  // Adjusting the last segment in LoadInfo is actually done by removing the
  // existing segment and then adding back its replacement.
  auto segment = load_info_.RemoveLastSegment();
  ktl::visit(adjust_memsz, segment);
  auto diag = PanicDiagnostics(name_);
  load_info_.AddSegment(diag, segment);
}

void ElfImage::PrintPatch(const code_patching::Directive& patch,
                          ktl::initializer_list<ktl::string_view> strings) const {
  printf("%.*s: code-patching on %.*s: ", static_cast<int>(name_.size()), name_.data(),
         static_cast<int>(name_.size()), name_.data());
  for (ktl::string_view str : strings) {
    stdout->Write(str);
  }
  printf(": [%#" PRIx32 ", %#" PRIx32 ")\n", patch.range_start,
         patch.range_start + patch.range_size);
}

fit::result<ElfImage::Error> ElfImage::SeparateZeroFill() {
  for (auto it = load_info_.segments().begin(); it != load_info_.segments().end(); ++it) {
    auto* segment = ktl::get_if<LoadInfo::DataWithZeroFillSegment>(&*it);
    if (!segment) {  // Not a DataWithZeroFillSegment.
      continue;
    }

    size_t partial_page = segment->filesz() % page_size_;
    if (partial_page > 0) {
      // Zero the partial page that is part of the zero-fill area but will
      // remain in the original segment transformed into plain DataSegment.
      partial_page = page_size_ - partial_page;
      size_t fill_start = segment->offset() + segment->filesz();
      ktl::span fill_bytes = image_.image().subspan(fill_start, partial_page);
      memset(fill_bytes.data(), 0, fill_bytes.size_bytes());
    }

    size_t new_filesz = segment->filesz() + partial_page;
    size_t zero_fill_vaddr = segment->vaddr() + new_filesz;
    size_t zero_fill_size = segment->memsz() - new_filesz;

    // Recharacterize the original segment as a shorter plain DataSegment.
    *it = LoadInfo::DataSegment{
        segment->offset(),
        segment->vaddr(),
        new_filesz,
        new_filesz,
    };

    if (zero_fill_size > 0) {
      // Insert a second segment for the whole pages of zero-fill.
      auto diagnostics = PanicDiagnostics(name_);
      auto inserted = load_info_.segments().insert(
          diagnostics, "ELF segments for zero-fill normalization", ++it,
          LoadInfo::ZeroFillSegment{zero_fill_vaddr, zero_fill_size});
      if (!inserted) {
        return fit::error{ElfImage::Error{"allocation failure"}};
      }
      it = *inserted;
    }
  }
  return fit::ok();
}

void ElfImage::Printf() const {
  printf("%.*s: In ELF file \"%.*s/%.*s\" from STORAGE_KERNEL item BOOTFS: ",
         static_cast<int>(name_.size()), name_.data(), static_cast<int>(package_.size()),
         package_.data(), static_cast<int>(name_.size()), name_.data());
}

void ElfImage::Printf(const char* fmt, ...) const {
  Printf();
  va_list args;
  va_start(args, fmt);
  vprintf(fmt, args);
  va_end(args);
}

void ElfImage::Printf(Error error) const {
  Printf();
  zbitl::PrintBootfsError(error);
}
