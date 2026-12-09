// Copyright 2020 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#include <lib/boot-options/boot-options.h>
#include <stdio.h>
#include <zircon/assert.h>

#include <string>

extern "C" int LLVMFuzzerTestOneInput(const uint8_t* data, size_t size) {
  BootOptions options;

  char* buff = nullptr;
  size_t buff_size = 0;
  FILE* f = open_memstream(&buff, &buff_size);
  ZX_ASSERT(f);

  std::string data_to_set(reinterpret_cast<const char*>(data), size);
  options.SetMany(data_to_set, f);

  fclose(f);
  free(buff);
  return 0;
}
