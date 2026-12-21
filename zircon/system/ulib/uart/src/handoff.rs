// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::config::Config;

/// Pointer-free, copyable post-initialization UART snapshot transferred when handing off
/// an already-initialized UART from one program or address space to another.
///
/// All variants are always present regardless of `target_arch`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Handoff {
    #[default]
    None,
}

impl Handoff {
    /// Extracts the underlying boot [`Config`] from this handoff state.
    pub const fn config(&self) -> Config {
        match *self {
            Self::None => Config::None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_config_extraction() {
        assert_eq!(Handoff::None.config(), Config::None);
    }
}
