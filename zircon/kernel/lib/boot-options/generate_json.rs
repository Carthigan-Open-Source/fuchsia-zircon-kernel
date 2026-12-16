// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Writes the JSON description of the boot options to the given file. This is
//! the input to the generation of `//docs/gen/boot-options.md`.

use std::error::Error;
use std::{env, fs};

use boot_options::BootOptions;

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args_os().skip(1);
    let (Some(output), None) = (args.next(), args.next()) else {
        return Err("usage: generate-json OUTPUT".into());
    };

    // The current values of the options are left out: they are just the
    // defaults, and which options have one depends on the architecture of the
    // build host.
    let mut options = serde_json::to_value(BootOptions::new())?;
    for option in options.as_array_mut().ok_or("the options do not serialize as a sequence")? {
        option.as_object_mut().ok_or("an option does not serialize as a map")?.remove("value");
    }
    fs::write(output, serde_json::to_string_pretty(&options)?)?;
    Ok(())
}
