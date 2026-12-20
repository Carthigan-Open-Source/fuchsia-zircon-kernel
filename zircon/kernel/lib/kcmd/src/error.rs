// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Contains the custom [`ParseError`] type that is returned from [`crate`] APIs.

use core::{error, fmt};

use zx_status::Status;

/// Classification of a `k` command tokenization or argument-parsing failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    /// Improperly terminated quotes.
    BadQuote,
    /// A disallowed character appeared outside of a quoted string.
    BannedCharacter,
    /// Input ended while another argument was still required.
    UnexpectedEof,
    /// A token could not be parsed into the target argument type.
    InvalidValue,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::BadQuote => f.write_str("improperly terminated quote"),
            Self::BannedCharacter => f.write_str("banned character"),
            Self::UnexpectedEof => f.write_str("unexpected end of file"),
            Self::InvalidValue => f.write_str("invalid argument value"),
        }
    }
}

impl error::Error for ParseError {}

impl From<ParseError> for Status {
    fn from(_: ParseError) -> Self {
        Status::INVALID_ARGS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    extern crate std;

    use std::string::ToString;

    #[test]
    fn test_error_kind_display() {
        const CASES: &[(ParseError, &str)] = &[
            (ParseError::BadQuote, "improperly terminated quote"),
            (ParseError::BannedCharacter, "banned character"),
            (ParseError::UnexpectedEof, "unexpected end of file"),
            (ParseError::InvalidValue, "invalid argument value"),
        ];

        for (case_err, case_msg) in CASES {
            assert_eq!(case_err.to_string(), *case_msg);
        }
    }
}
