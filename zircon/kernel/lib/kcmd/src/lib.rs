// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

//! Argument tokenization and parsing primitives for Zircon `k` commands.
//!
//! Provides the [`Args`] tokenizing iterator over a single command and the [`ArgParse`] trait for
//! parsing typed arguments without heap allocation.

#![no_std]

use core::fmt;
use core::iter::Iterator;
use core::str::CharIndices;

/// Characters that are banned outside of quoted strings.
const BANNED_CHARS: &[char] = &[';'];

/// Error returned when tokenizing or parsing `k` command arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseError<'a>(pub &'a str);

impl fmt::Display for ParseError<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl core::error::Error for ParseError<'_> {}

/// Tokenized arguments for a single `k` command.
///
/// Tokens are delimited by whitespace. Tokens enclosed in double quotes may contain whitespace and
/// `;` characters. The opening quote must be preceded by a whitespace (or beginning of input) and
/// the closing quote must be followed by a whitespace (or end of input).
///
/// # Errors
///
/// Returns an error when one of the following cases occurs:
///
/// - A quoted token has no closing `"`
/// - A closing `"` is immediately followed by non-whitespace
/// - An unquoted token contains a banned character
#[derive(Debug, Clone)]
pub struct Args<'a> {
    s: &'a str,
    chars: CharIndices<'a>,
}

impl<'a> Args<'a> {
    fn parse<T: ArgParse<'a>>(&mut self) -> Result<T, ParseError<'a>> {
        <T as ArgParse>::parse(self)
    }
}

impl<'a> From<&'a str> for Args<'a> {
    fn from(s: &'a str) -> Self {
        Self { s, chars: s.char_indices() }
    }
}

impl<'a> Iterator for Args<'a> {
    type Item = Result<&'a str, ParseError<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        let (start, ch) = self.chars.find(|(_, ch)| !ch.is_whitespace())?;

        match ch {
            // Handle an opening quote by searching for the next quote, and then ensuring that it is
            // followed by a whitespace (or end of input). Quotes will be trimmed from the returned
            // string slice.
            #[rustfmt::skip] // formatter makes the nested match statements less readable
            '"' => {
                match self.chars.find(|(_, ch)| *ch == '"') {
                    Some((end, _)) => {
                        match self.chars.next() {
                            Some((_, next)) if !next.is_whitespace() => {
                                let _ = self.chars.find(|(_, ch)| ch.is_whitespace());
                                Some(Err(ParseError("expected whitespace after closing quote")))
                            }
                            _ => Some(Ok(&self.s[start + 1..end])),
                        }
                    }
                    None => Some(Err(ParseError("unterminated quote"))),
                }
            },
            // Any other character will be treated as the start of a regular token (whitespace has
            // already been checked). The token will be sanitized for internal banned characters or
            // quotes.
            _ => {
                let end = self
                    .chars
                    .find_map(|(end, ch)| ch.is_whitespace().then_some(end))
                    .unwrap_or(self.s.len());
                let slice = &self.s[start..end];

                if slice.contains(BANNED_CHARS) || slice.contains('"') {
                    Some(Err(ParseError("banned character")))
                } else {
                    Some(Ok(slice))
                }
            }
        }
    }
}

/// Provides the API for parsing `k` command arguments.
///
/// Implement this trait in order to support compatibility for your custom types. Implementations
/// have been provided for primitive types including:
/// - [`bool`]
/// - [`str`]
pub trait ArgParse<'a>: Sized {
    /// Attempt to parse the next argument(s) from `args` as `Self`.
    ///
    /// # Errors
    ///
    /// Returns [`ParseError`] if `args` yields a tokenization error or cannot be parsed as `Self`.
    fn parse(args: &mut Args<'a>) -> Result<Self, ParseError<'a>>;
}

/// Parses a single token as a [`str`].
///
/// Every valid token can be parsed as a [`str`].
///
/// # Errors
///
/// Returns [`ParseError`] if no argument remains or if tokenization fails.
impl<'a> ArgParse<'a> for &'a str {
    fn parse(args: &mut Args<'a>) -> Result<Self, ParseError<'a>> {
        args.next().ok_or(ParseError("missing required argument"))?
    }
}

/// Parses a single case-sensitive boolean argument (`"true"`, `"on"`, `"false"`, or `"off"`).
///
/// Numeric values such as `"0"` and `"1"` are rejected.
///
/// # Errors
///
/// Returns [`ParseError`] if no argument remains, tokenization fails, or the token is not one of
/// the four accepted literals.
impl<'a> ArgParse<'a> for bool {
    fn parse(args: &mut Args<'a>) -> Result<Self, ParseError<'a>> {
        let val: &str = args.parse()?;
        match val {
            "true" | "on" => Ok(true),
            "false" | "off" => Ok(false),
            _ => Err(ParseError("expected bool")),
        }
    }
}

#[cfg(test)]
mod tests {
    use core::convert::From;

    use super::*;

    #[test]
    fn test_parse_bool() {
        assert_eq!(bool::parse(&mut Args::from("true")), Ok(true));
        assert_eq!(bool::parse(&mut Args::from("on")), Ok(true));
        assert_eq!(bool::parse(&mut Args::from("false")), Ok(false));
        assert_eq!(bool::parse(&mut Args::from("off")), Ok(false));

        for invalid in ["bad", "0", "1", "TRUE", "OFF"] {
            assert_eq!(bool::parse(&mut Args::from(invalid)), Err(ParseError("expected bool")));
        }
        assert_eq!(
            bool::parse(&mut Args::from("   ")),
            Err(ParseError("missing required argument"))
        );
        assert_eq!(
            bool::parse(&mut Args::from("\"unterminated")),
            Err(ParseError("unterminated quote"))
        );

        let mut args = Args::from("true rest");
        assert_eq!(bool::parse(&mut args), Ok(true));
        assert_eq!(args.next(), Some(Ok("rest")));
    }

    #[test]
    fn test_args_basic_and_quoted() {
        assert_eq!(Args::from("").next(), None);
        assert_eq!(Args::from(" \t ").next(), None);

        let mut args = Args::from("foo bar baz");
        assert_eq!(args.next(), Some(Ok("foo")));
        assert_eq!(args.next(), Some(Ok("bar")));
        assert_eq!(args.next(), Some(Ok("baz")));
        assert_eq!(args.next(), None);

        let mut args = Args::from(" foo\t--bar  \"\" \"blah blah\"");
        assert_eq!(args.next(), Some(Ok("foo")));
        assert_eq!(args.next(), Some(Ok("--bar")));
        assert_eq!(args.next(), Some(Ok("")));
        assert_eq!(args.next(), Some(Ok("blah blah")));
        assert_eq!(args.next(), None);

        let mut args = Args::from("foo --bar baz \"blah;blah\"");
        assert_eq!(args.next(), Some(Ok("foo")));
        assert_eq!(args.next(), Some(Ok("--bar")));
        assert_eq!(args.next(), Some(Ok("baz")));
        assert_eq!(args.next(), Some(Ok("blah;blah")));
        assert_eq!(args.next(), None);
    }

    #[test]
    fn test_banned_characters() {
        let mut args = Args::from("foo bar; baz");
        assert_eq!(args.next(), Some(Ok("foo")));
        assert_eq!(args.next(), Some(Err(ParseError("banned character"))));

        let mut args = Args::from("foo b\"ar baz");
        assert_eq!(args.next(), Some(Ok("foo")));
        assert_eq!(args.next(), Some(Err(ParseError("banned character"))));

        let mut args = Args::from(";foo");
        assert_eq!(args.next(), Some(Err(ParseError("banned character"))));
        assert_eq!(args.next(), None);
    }

    #[test]
    fn test_unclosed_quotes() {
        let mut args = Args::from("foo bar \"baz");
        assert_eq!(args.next(), Some(Ok("foo")));
        assert_eq!(args.next(), Some(Ok("bar")));
        assert_eq!(args.next(), Some(Err(ParseError("unterminated quote"))));

        let mut args = Args::from("\"foo\"bar baz");
        assert_eq!(args.next(), Some(Err(ParseError("expected whitespace after closing quote"))));
        assert_eq!(args.next(), Some(Ok("baz")));
    }

    #[test]
    fn test_str_parsing() {
        // Every valid token should be parseable as a regular string slice.
        // The only failure path is failed tokenization, not parsing.
        for token in ["some-command", "1337", "false", "0xDEADBEEF"] {
            assert_eq!(<&str as ArgParse>::parse(&mut Args::from(token)), Ok(token));
        }
    }

    #[test]
    fn test_args_parse_delegation() {
        // Ensure that `Args` struct can generically parse tokens.
        let mut args = Args::from("echo on");
        assert_eq!(args.parse(), Ok("echo"));
        assert_eq!(args.parse(), Ok(true));
    }
}
