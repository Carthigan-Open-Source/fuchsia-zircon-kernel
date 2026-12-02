// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! AMD SVM hardware virtualization backend.

pub(in super::super) mod cpu_state;
mod state;
mod vmcb;
