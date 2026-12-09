// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef _POSIX_C_SOURCE
#define _POSIX_C_SOURCE 200809L
#endif

#include <stdint.h>
#include <stdio.h>
#include <sys/stat.h>
#include <unistd.h>

int efi_testing_stdio_file_stat(void* file, uint64_t* file_size, uint64_t* physical_size);
int efi_testing_stdio_file_truncate(void* file, uint64_t file_size);

int efi_testing_stdio_file_stat(void* file, uint64_t* file_size, uint64_t* physical_size) {
  if (!file || !file_size || !physical_size) {
    return -1;
  }
  int fd = fileno((FILE*)file);
  if (fd < 0) {
    return -1;
  }
  struct stat st;
  if (fstat(fd, &st) != 0 || st.st_size < 0 || st.st_blocks < 0) {
    return -1;
  }
  *file_size = (uint64_t)st.st_size;
  *physical_size = (uint64_t)st.st_blocks * 512;
  return 0;
}

int efi_testing_stdio_file_truncate(void* file, uint64_t file_size) {
  if (!file || file_size > (uint64_t)INT64_MAX) {
    return -1;
  }
  off_t off = (off_t)file_size;
  if (off < 0 || (uint64_t)off != file_size) {
    return -1;
  }
  int fd = fileno((FILE*)file);
  if (fd < 0) {
    return -1;
  }
  return ftruncate(fd, off);
}
