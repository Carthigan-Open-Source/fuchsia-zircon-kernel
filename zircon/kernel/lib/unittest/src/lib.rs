// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#![cfg_attr(not(test), no_std)]

// Allows for the suite macro to work within this crate's test module.
#[cfg(test)]
extern crate self as unittest;

use core::ffi::{CStr, c_char};
use core::slice;

#[doc(hidden)]
pub use zx_status::Status as __Status;
#[doc(hidden)]
pub use zx_status::sys as __sys;

/// Attribute macro defining suite of unit tests defined as module. The
/// attribute may only be used in a cfg(ktest) context.
///
/// Tests are idiomatically modeled as functions, and so modules of such
/// functions make for a natural representation as a test suite.
///
/// Tests defined through this attribute are available to be run via `k ut`.
///
/// A test suite module must meet the following criteria:
/// * It must have a one-line docstring. This line becomes the description of
///   the suite on the kernel command-line.
/// * It must contain at least one test function; it may contain any other items.
///
/// A test function must meet the following criteria:
/// * It must be annotated with #[test].
/// * It too must have a one-line docstring. This line becomes the description
///   of the test on the kernel command-line.
/// * It must have a () -> () signature.
///
/// A test function should make assertions only using the declarative
/// assert_*/expect_* macros defined in the unittest module.
///
/// Disabling a test can be done with a further annotation of #[ignore]. Such a
/// test will still be compiled; it just will not contribute test metadata.
///
/// Any other attributes on a test function (e.g., #[sanitize]) are applied to
/// the generated test function, other than #[cfg], which is not supported.
///
/// # Example
/// ```rust,ignore
/// /// Brief test suite description.
/// #[cfg(ktest)]
/// #[unittest::suite(name = "optional_name")]
/// mod my_suite {
///     /* non-test items... */
///
///     /// Brief test case description.
///     #[test]
///     fn my_case() {
///         assert_false!(false);
///         expect_true!(1 == 1, "expectation with a message");
///     }
///
///     /// This test case is currently disabled.
///     #[test]
///     #[ignore]
///     fn my_disabled_case() {...}
/// }
/// ```
///
pub use unittest_macro::suite;

/// Turns a function into a test helper that tracks its own assertion status.
///
/// The function must be declared `-> bool`; the macro supplies the returned value: `true` if all
/// assertions in it passed, `false` otherwise. Within it, `expect_*!` record failures to the
/// helper's own status rather than the calling test's, and `assert_*!` and `unwrap_*!` return
/// `false` early from the helper without returning from the caller. The caller decides what to do
/// with the result, typically `assert_true!(helper(..))` or `expect_true!(helper(..))`. The
/// function is `#[must_use]`, so ignoring the result is a warning; do not add `#[must_use]`
/// yourself, which is an error.
///
/// The body must evaluate to `()` and must not contain an explicit `return true`: the signature
/// returns a boolean, so an early `return true` compiles but silently drops the failures that
/// earlier `expect_*!` calls recorded.
///
/// This is the function form of [`subtest!`]; prefer it for helpers that do not capture locals.
///
/// # Example
/// ```rust,ignore
/// #[test_helper]
/// fn check_value(value: u32) -> bool {
///     expect_eq!(value, 42);
/// }
///
/// #[test]
/// fn my_case() {
///     expect_true!(check_value(42));
/// }
/// ```
pub use unittest_macro::test_helper;

use kprint::kprintln;

#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct ComparisonFailure<'a> {
    pub file: &'a str,
    pub line: u32,
    pub expected: &'a str,
    pub expected_val: isize,
    pub op: &'a str,
    pub actual: &'a str,
    pub actual_val: isize,
    pub msg: &'a str,
}

#[doc(hidden)]
#[cold]
#[inline(never)]
pub fn print_comparison_failure(failure: &ComparisonFailure<'_>) {
    kprintln!(
        "\n    [FAILED]\n    {:s}:{}:\n    expected {:s} ({}) {:s} {:s} ({})\n    {:s}",
        failure.file,
        failure.line,
        failure.expected,
        failure.expected_val,
        failure.op,
        failure.actual,
        failure.actual_val,
        failure.msg,
    );
}

#[doc(hidden)]
#[cold]
#[inline(never)]
pub fn print_condition_failure(file: &str, line: u32, desc: &str, actual: &str, msg: &str) {
    kprintln!(
        "\n    [FAILED]\n    {:s}:{}:\n    {:s} {:s}\n    {:s}",
        file,
        line,
        actual,
        desc,
        msg,
    );
}

#[macro_export]
#[doc(hidden)]
macro_rules! check_comparison {
    (
        $cond:expr,
        $early_return:expr,
        $op:literal,
        $expected:expr,
        $expected_val:expr,
        $actual:expr,
        $actual_val:expr,
        $msg:expr $(,)?
    ) => {
        if !$cond {
            record_failure!();
            $crate::print_comparison_failure(&$crate::ComparisonFailure {
                file: ::core::file!(),
                line: ::core::line!(),
                expected: ::core::stringify!($expected),
                expected_val: $expected_val as ::core::primitive::isize,
                op: $op,
                actual: ::core::stringify!($actual),
                actual_val: $actual_val as ::core::primitive::isize,
                msg: $msg,
            });
            if $early_return {
                return false;
            }
        }
    };
}

#[macro_export]
#[doc(hidden)]
macro_rules! check_condition {
    ($cond:expr, $early_return:expr, $desc:literal, $actual:expr, $msg:expr $(,)?) => {
        if !$cond {
            record_failure!();
            $crate::print_condition_failure(
                ::core::file!(),
                ::core::line!(),
                $desc,
                ::core::stringify!($actual),
                $msg,
            );
            if $early_return {
                return false;
            }
        }
    };
}

/// The data structure that statically defines a test suite, intended to be
/// defined via the #[suite] macro to encoded into a special section in
/// the kernel.
#[doc(hidden)]
#[repr(C)]
#[derive(Clone, Copy)]
pub struct TestSuiteRegistration {
    pub name: *const c_char,
    pub desc: *const c_char,
    pub tests: *const TestCaseRegistration,
    pub test_cnt: usize,
}

unsafe impl Sync for TestSuiteRegistration {}

impl TestSuiteRegistration {
    /// The name of the suite.
    ///
    /// Registrations are emitted by the #[suite] macro as compile-time
    /// constants, so a missing or non-UTF-8 name is a programming error.
    pub fn name(&self) -> &'_ str {
        assert!(!self.name.is_null(), "test suite registration has no name");
        // Safety: the name is a static, NUL-terminated string.
        unsafe { CStr::from_ptr(self.name) }.to_str().expect("test suite name is not valid UTF-8")
    }

    /// The description of the suite, if it has one.
    pub fn desc(&self) -> Option<&'_ str> {
        if self.desc.is_null() {
            return None;
        }
        // Safety: the description is a static, NUL-terminated string.
        let desc = unsafe { CStr::from_ptr(self.desc) };
        Some(desc.to_str().expect("test suite description is not valid UTF-8"))
    }

    /// The test cases of the suite.
    pub fn cases(&self) -> &'_ [TestCaseRegistration] {
        if self.test_cnt == 0 {
            return &[];
        }
        assert!(!self.tests.is_null(), "test suite registration has tests but no test array");
        // Safety: the registration records `test_cnt` contiguous test cases.
        unsafe { slice::from_raw_parts(self.tests, self.test_cnt) }
    }
}

/// The data structure defining a test case within a suite, also intended be
/// defined via the #[suite] macro to encoded into a special section in
/// the kernel
#[doc(hidden)]
#[repr(C)]
#[derive(Clone, Copy)]
pub struct TestCaseRegistration {
    pub name: *const c_char,
    pub fn_: extern "C" fn() -> bool,
}

unsafe impl Sync for TestCaseRegistration {}

impl TestCaseRegistration {
    /// The name of the test case.
    ///
    /// Registrations are emitted by the #[suite] macro as compile-time
    /// constants, so a missing or non-UTF-8 name is a programming error.
    pub fn name(&self) -> &'_ str {
        assert!(!self.name.is_null(), "test case registration has no name");
        // Safety: the name is a static, NUL-terminated string.
        unsafe { CStr::from_ptr(self.name) }.to_str().expect("test case name is not valid UTF-8")
    }
}

/// Asserts that two expressions are equal, but does not short-circuit on failure.
#[macro_export]
macro_rules! expect_eq {
    ($expected:expr, $actual:expr $(,)?) => {
        $crate::expect_eq!($expected, $actual, "")
    };
    ($expected:expr, $actual:expr, $msg:expr $(,)?) => {{
        let e = $expected;
        let a = $actual;
        $crate::check_comparison!(e == a, false, "==", $expected, e, $actual, a, $msg);
    }};
}

/// Asserts that two expressions are equal and short-circuits on failure.
#[macro_export]
macro_rules! assert_eq {
    ($expected:expr, $actual:expr $(,)?) => {
        $crate::assert_eq!($expected, $actual, "")
    };
    ($expected:expr, $actual:expr, $msg:expr $(,)?) => {{
        let e = $expected;
        let a = $actual;
        $crate::check_comparison!(e == a, true, "==", $expected, e, $actual, a, $msg);
    }};
}

/// Asserts that two expressions are not equal, but does not short-circuit on failure.
#[macro_export]
macro_rules! expect_ne {
    ($expected:expr, $actual:expr $(,)?) => {
        $crate::expect_ne!($expected, $actual, "")
    };
    ($expected:expr, $actual:expr, $msg:expr $(,)?) => {{
        let e = $expected;
        let a = $actual;
        $crate::check_comparison!(e != a, false, "!=", $expected, e, $actual, a, $msg);
    }};
}

/// Asserts that two expressions are not equal and short-circuits on failure.
#[macro_export]
macro_rules! assert_ne {
    ($expected:expr, $actual:expr $(,)?) => {
        $crate::assert_ne!($expected, $actual, "")
    };
    ($expected:expr, $actual:expr, $msg:expr $(,)?) => {{
        let e = $expected;
        let a = $actual;
        $crate::check_comparison!(e != a, true, "!=", $expected, e, $actual, a, $msg);
    }};
}

/// Asserts that the first expression is less than the second, but does not short-circuit on failure.
#[macro_export]
macro_rules! expect_lt {
    ($expected:expr, $actual:expr $(,)?) => {
        $crate::expect_lt!($expected, $actual, "")
    };
    ($expected:expr, $actual:expr, $msg:expr $(,)?) => {{
        let e = $expected;
        let a = $actual;
        $crate::check_comparison!(e < a, false, "<", $expected, e, $actual, a, $msg);
    }};
}

/// Asserts that the first expression is less than the second and short-circuits on failure.
#[macro_export]
macro_rules! assert_lt {
    ($expected:expr, $actual:expr $(,)?) => {
        $crate::assert_lt!($expected, $actual, "")
    };
    ($expected:expr, $actual:expr, $msg:expr $(,)?) => {{
        let e = $expected;
        let a = $actual;
        $crate::check_comparison!(e < a, true, "<", $expected, e, $actual, a, $msg);
    }};
}

/// Asserts that the first expression is less than or equal to the second, but does not short-circuit on failure.
#[macro_export]
macro_rules! expect_le {
    ($expected:expr, $actual:expr $(,)?) => {
        $crate::expect_le!($expected, $actual, "")
    };
    ($expected:expr, $actual:expr, $msg:expr $(,)?) => {{
        let e = $expected;
        let a = $actual;
        $crate::check_comparison!(e <= a, false, "<=", $expected, e, $actual, a, $msg);
    }};
}

/// Asserts that the first expression is less than or equal to the second and short-circuits on failure.
#[macro_export]
macro_rules! assert_le {
    ($expected:expr, $actual:expr $(,)?) => {
        $crate::assert_le!($expected, $actual, "")
    };
    ($expected:expr, $actual:expr, $msg:expr $(,)?) => {{
        let e = $expected;
        let a = $actual;
        $crate::check_comparison!(e <= a, true, "<=", $expected, e, $actual, a, $msg);
    }};
}

/// Asserts that the first expression is greater than the second, but does not short-circuit on failure.
#[macro_export]
macro_rules! expect_gt {
    ($expected:expr, $actual:expr $(,)?) => {
        $crate::expect_gt!($expected, $actual, "")
    };
    ($expected:expr, $actual:expr, $msg:expr $(,)?) => {{
        let e = $expected;
        let a = $actual;
        $crate::check_comparison!(e > a, false, ">", $expected, e, $actual, a, $msg);
    }};
}

/// Asserts that the first expression is greater than the second and short-circuits on failure.
#[macro_export]
macro_rules! assert_gt {
    ($expected:expr, $actual:expr $(,)?) => {
        $crate::assert_gt!($expected, $actual, "")
    };
    ($expected:expr, $actual:expr, $msg:expr $(,)?) => {{
        let e = $expected;
        let a = $actual;
        $crate::check_comparison!(e > a, true, ">", $expected, e, $actual, a, $msg);
    }};
}

/// Asserts that the first expression is greater than or equal to the second, but does not short-circuit on failure.
#[macro_export]
macro_rules! expect_ge {
    ($expected:expr, $actual:expr $(,)?) => {
        $crate::expect_ge!($expected, $actual, "")
    };
    ($expected:expr, $actual:expr, $msg:expr $(,)?) => {{
        let e = $expected;
        let a = $actual;
        $crate::check_comparison!(e >= a, false, ">=", $expected, e, $actual, a, $msg);
    }};
}

/// Asserts that the first expression is greater than or equal to the second and short-circuits on failure.
#[macro_export]
macro_rules! assert_ge {
    ($expected:expr, $actual:expr $(,)?) => {
        $crate::assert_ge!($expected, $actual, "")
    };
    ($expected:expr, $actual:expr, $msg:expr $(,)?) => {{
        let e = $expected;
        let a = $actual;
        $crate::check_comparison!(e >= a, true, ">=", $expected, e, $actual, a, $msg);
    }};
}

/// Asserts that the expression evaluates to true, but does not short-circuit on failure.
#[macro_export]
macro_rules! expect_true {
    ($actual:expr $(,)?) => {
        $crate::expect_true!($actual, "")
    };
    ($actual:expr, $msg:expr $(,)?) => {{
        let a = $actual;
        $crate::check_condition!(a, false, "is false", $actual, $msg);
    }};
}

/// Asserts that the expression evaluates to true and short-circuits on failure.
#[macro_export]
macro_rules! assert_true {
    ($actual:expr $(,)?) => {
        $crate::assert_true!($actual, "")
    };
    ($actual:expr, $msg:expr $(,)?) => {{
        let a = $actual;
        $crate::check_condition!(a, true, "is false", $actual, $msg);
    }};
}

/// Asserts that the expression evaluates to false, but does not short-circuit on failure.
#[macro_export]
macro_rules! expect_false {
    ($actual:expr $(,)?) => {
        $crate::expect_false!($actual, "")
    };
    ($actual:expr, $msg:expr $(,)?) => {{
        let a = $actual;
        $crate::check_condition!(!a, false, "is true", $actual, $msg);
    }};
}

/// Asserts that the expression evaluates to false and short-circuits on failure.
#[macro_export]
macro_rules! assert_false {
    ($actual:expr $(,)?) => {
        $crate::assert_false!($actual, "")
    };
    ($actual:expr, $msg:expr $(,)?) => {{
        let a = $actual;
        $crate::check_condition!(!a, true, "is true", $actual, $msg);
    }};
}

/// Asserts that the pointer is null, but does not short-circuit on failure.
#[macro_export]
macro_rules! expect_null {
    ($actual:expr $(,)?) => {
        $crate::expect_null!($actual, "")
    };
    ($actual:expr, $msg:expr $(,)?) => {{
        let a = $actual;
        $crate::check_condition!(a.is_null(), false, "is non-null!", $actual, $msg);
    }};
}

/// Asserts that the pointer is null and short-circuits on failure.
#[macro_export]
macro_rules! assert_null {
    ($actual:expr $(,)?) => {
        $crate::assert_null!($actual, "")
    };
    ($actual:expr, $msg:expr $(,)?) => {{
        let a = $actual;
        $crate::check_condition!(a.is_null(), true, "is non-null!", $actual, $msg);
    }};
}

/// Asserts that the pointer is non-null, but does not short-circuit on failure.
#[macro_export]
macro_rules! expect_nonnull {
    ($actual:expr $(,)?) => {
        $crate::expect_nonnull!($actual, "")
    };
    ($actual:expr, $msg:expr $(,)?) => {{
        let a = $actual;
        $crate::check_condition!(!a.is_null(), false, "is null!", $actual, $msg);
    }};
}

/// Asserts that the pointer is non-null and short-circuits on failure.
#[macro_export]
macro_rules! assert_nonnull {
    ($actual:expr $(,)?) => {
        $crate::assert_nonnull!($actual, "")
    };
    ($actual:expr, $msg:expr $(,)?) => {{
        let a = $actual;
        $crate::check_condition!(!a.is_null(), true, "is null!", $actual, $msg);
    }};
}

#[doc(hidden)]
#[inline]
pub fn status_name_and_raw(res: Result<(), __Status>) -> (&'static str, core::ffi::c_int) {
    match res {
        Ok(()) => ("OK", __sys::ZX_OK),
        Err(err) => (err.as_str(), err.into_raw()),
    }
}

#[doc(hidden)]
#[cold]
#[inline(never)]
pub fn print_status_comparison_failure(
    file: &str,
    line: u32,
    expected: &str,
    expected_status: Result<(), __Status>,
    actual: &str,
    actual_status: Result<(), __Status>,
    msg: &str,
) {
    let (expected_name, expected_raw) = status_name_and_raw(expected_status);
    let (actual_name, actual_raw) = status_name_and_raw(actual_status);
    kprintln!(
        "\n    [FAILED]\n    {:s}:{}:\n    expected {:s} ({:s}, {}) == {:s} ({:s}, {})\n    {:s}",
        file,
        line,
        expected,
        expected_name,
        expected_raw,
        actual,
        actual_name,
        actual_raw,
        msg,
    );
}

#[macro_export]
#[doc(hidden)]
macro_rules! check_status_comparison {
    (
        $cond:expr,
        $early_return:expr,
        $expected_expr:expr,
        $expected_status:expr,
        $actual_expr:expr,
        $actual_status:expr,
        $msg:expr $(,)?
    ) => {
        if !$cond {
            record_failure!();
            $crate::print_status_comparison_failure(
                ::core::file!(),
                ::core::line!(),
                ::core::stringify!($expected_expr),
                $expected_status,
                ::core::stringify!($actual_expr),
                $actual_status,
                $msg,
            );
            if $early_return {
                return false;
            }
        }
    };
}

/// Asserts that the expression evaluates to OK, but does not short-circuit on failure.
#[macro_export]
macro_rules! expect_ok {
    ($actual:expr $(,)?) => {
        $crate::expect_ok!($actual, "")
    };
    ($actual:expr, $msg:expr $(,)?) => {{
        let a: ::core::result::Result<(), $crate::__Status> = ::core::convert::Into::into($actual);
        $crate::check_status_comparison!(
            a.is_ok(),
            false,
            "Ok(())",
            ::core::result::Result::Ok(()),
            $actual,
            a,
            $msg,
        );
    }};
}

/// Asserts that the expression evaluates to OK and short-circuits on failure.
#[macro_export]
macro_rules! assert_ok {
    ($actual:expr $(,)?) => {
        $crate::assert_ok!($actual, "")
    };
    ($actual:expr, $msg:expr $(,)?) => {{
        let a: ::core::result::Result<(), $crate::__Status> = ::core::convert::Into::into($actual);
        $crate::check_status_comparison!(
            a.is_ok(),
            true,
            "Ok(())",
            ::core::result::Result::Ok(()),
            $actual,
            a,
            $msg,
        );
    }};
}

/// Asserts that the expression evaluates to the specified error status, but does not short-circuit
/// on failure.
#[macro_export]
macro_rules! expect_err {
    ($actual:expr, $expected_err:expr $(,)?) => {
        $crate::expect_err!($actual, $expected_err, "")
    };
    ($actual:expr, $expected_err:expr, $msg:expr $(,)?) => {{
        let a: ::core::result::Result<_, $crate::__Status> = ::core::convert::Into::into($actual);
        let a: ::core::result::Result<(), $crate::__Status> = a.map(::core::mem::drop);
        let e: $crate::__Status = ::core::convert::Into::into($expected_err);
        $crate::check_status_comparison!(
            a == ::core::result::Result::Err(e),
            false,
            $expected_err,
            ::core::result::Result::Err(e),
            $actual,
            a,
            $msg,
        );
    }};
}

/// Asserts that the expression evaluates to the specified error status and short-circuits on
/// failure.
#[macro_export]
macro_rules! assert_err {
    ($actual:expr, $expected_err:expr $(,)?) => {
        $crate::assert_err!($actual, $expected_err, "")
    };
    ($actual:expr, $expected_err:expr, $msg:expr $(,)?) => {{
        let a: ::core::result::Result<_, $crate::__Status> = ::core::convert::Into::into($actual);
        let a: ::core::result::Result<(), $crate::__Status> = a.map(::core::mem::drop);
        let e: $crate::__Status = ::core::convert::Into::into($expected_err);
        $crate::check_status_comparison!(
            a == ::core::result::Result::Err(e),
            true,
            $expected_err,
            ::core::result::Result::Err(e),
            $actual,
            a,
            $msg,
        );
    }};
}

/// Asserts that the expression evaluates to Result::Ok and returns the resulting value, otherwise
/// short-circuits.
#[macro_export]
macro_rules! unwrap_ok {
    ($actual:expr $(,)?) => {
        $crate::unwrap_ok!($actual, "")
    };
    ($actual:expr, $msg:expr $(,)?) => {
        match ($actual) {
            ::core::result::Result::Ok(r) => r,
            ::core::result::Result::Err(err) => {
                let err: $crate::__Status = ::core::convert::Into::into(err);
                $crate::check_status_comparison!(
                    false,
                    true,
                    "Ok(())",
                    ::core::result::Result::Ok(()),
                    $actual,
                    ::core::result::Result::Err(err),
                    $msg,
                );
                return false;
            }
        }
    };
}

/// Asserts that the expression evaluates to Option::Some and returns the resulting value, otherwise
/// short-circuits.
#[macro_export]
macro_rules! unwrap_some {
    ($actual:expr $(,)?) => {
        $crate::unwrap_some!($actual, "")
    };
    ($actual:expr, $msg:expr $(,)?) => {
        match ($actual) {
            ::core::option::Option::Some(val) => val,
            ::core::option::Option::None => {
                $crate::check_condition!(false, true, "is None!", $actual, $msg);
                return false;
            }
        }
    };
}

/// Creates an isolated subtest closure with its own failure tracking.
///
/// Within a subtest, assertions (`expect_*!`, `assert_*!`, `unwrap_*!`) record failures to the
/// subtest's local status flag rather than the enclosing test's flag. Hard assertions (`assert_*!`,
/// `unwrap_*!`) return `false` early from the subtest without returning from the enclosing test.
///
/// Returns `bool`: `true` if all assertions in the subtest passed, `false` otherwise.
///
/// For a named helper that captures no locals, use [`test_helper`] instead.
#[macro_export]
macro_rules! subtest {
    (|| $body:block $(,)?) => {
        $crate::subtest!(| | $body)
    };
    (|$($param:ident : $ty:ty),* $(,)?| $body:block $(,)?) => {
        |$($param : $ty),*| -> ::core::primitive::bool {
            // Unused when the subtest body contains no soft assertions.
            #[allow(unused_mut)]
            let mut all_ok = true;
            // Unused when the subtest body contains no assertions.
            #[allow(unused_macros)]
            macro_rules! record_failure {
                () => {
                    // Unused when an early-return assertion mutates all_ok before returning.
                    #[allow(unused_assignments)]
                    {
                        all_ok = false;
                    }
                };
            }
            $body
            all_ok
        }
    };
}

// When building this crate with unit tests we also pass `--cfg ktest` to
// enable the unconditional use of #[suite] below.
#[cfg(test)]
mod tests {
    use core::ffi::CStr;
    use core::{ptr, slice};
    use std::cell::{Cell, RefCell};
    use std::vec::Vec;

    use super::{TestSuiteRegistration, suite, test_helper};

    unsafe extern "C" {
        static __start_unittest_testcases: TestSuiteRegistration;
        static __stop_unittest_testcases: TestSuiteRegistration;
    }

    // Thread-local since #[test] instances are run in parallel.
    thread_local! {
        static END_REACHED: Cell<bool> = Cell::new(false);
    }

    fn mark_end_as_reached() {
        END_REACHED.with(|cell| cell.set(true));
    }

    fn mark_end_as_not_reached() {
        END_REACHED.with(|cell| cell.set(false));
    }

    fn expect_end_reached() {
        std::assert_eq!(END_REACHED.with(|cell| cell.get()), true);
    }

    fn expect_end_not_reached() {
        std::assert_eq!(END_REACHED.with(|cell| cell.get()), false);
    }

    fn get_suites() -> Vec<TestSuiteRegistration> {
        let start = unsafe { &__start_unittest_testcases as *const TestSuiteRegistration };
        let stop = unsafe { &__stop_unittest_testcases as *const TestSuiteRegistration };

        let count = unsafe { stop.offset_from(start) } as usize;

        let suites_rodata = unsafe { slice::from_raw_parts(start, count) };

        let mut suites = Vec::from(suites_rodata);

        suites.sort_by(|a, b| {
            let a_name = unsafe { CStr::from_ptr(a.name) };
            let b_name = unsafe { CStr::from_ptr(b.name) };
            a_name.cmp(b_name)
        });
        suites
    }

    /// Suite with one function description.
    #[suite(name = "one_function")]
    mod suite_with_one_function {
        /// Empty function description.
        #[test]
        fn empty() {}
    }

    /// Suite with non-test items.
    #[suite]
    mod suite_with_other_items {
        use std::vec;

        trait Countable {
            fn count(&self) -> usize;
        }

        impl<T> Countable for Vec<T> {
            fn count(&self) -> usize {
                self.len()
            }
        }

        fn get_count<T: Countable>(countable: T) -> usize {
            countable.count()
        }

        /// Check use statement.
        #[test]
        fn check_other_items() {
            let v = vec![1, 2, 3];
            expect_eq!(get_count(v), 3);
        }
    }

    /// Suite with ignored test.
    #[suite(name = "with_ignored")]
    mod suite_with_ignored {
        /// Ignored test.
        #[ignore]
        #[test]
        fn ignored_test() {
            assert_true!(false);
        }

        /// Normal test.
        #[test]
        fn normal_test() {}
    }

    /// Suite with a test that has other attributes.
    #[suite(name = "with_other_attributes")]
    mod suite_with_other_attributes {
        /// Test with an attribute that must be forwarded.
        #[test]
        #[expect(unused_variables)]
        fn attributed_test() {
            let unused = 0;
        }
    }

    /// Assertion tests description.
    #[suite]
    mod assertions {
        /// Success cases.
        #[test]
        fn test_success() {
            assert_eq!(1, 1);
            assert_ne!(1, 2);
            assert_lt!(1, 2);
            assert_le!(1, 1);
            assert_gt!(2, 1);
            assert_ge!(2, 2);

            assert_true!(true);
            assert_false!(false);

            let null_ptr: *const i32 = ptr::null();
            let nonnull_ptr: *const i32 = &42 as *const i32;
            assert_null!(null_ptr);
            assert_nonnull!(nonnull_ptr);

            assert_ok!(Ok::<(), zx_status::Status>(()));
            assert_err!(
                Err::<(), _>(zx_status::Status::INVALID_ARGS),
                zx_status::Status::INVALID_ARGS
            );
            assert_err!(
                Err::<Vec<i32>, _>(zx_status::Status::INVALID_ARGS),
                zx_status::Status::INVALID_ARGS
            );
            assert_err!(zx_status::Status::INVALID_ARGS, zx_status::Status::INVALID_ARGS);

            let _ = unwrap_ok!(Ok::<(), zx_status::Status>(()));
            let _ = unwrap_some!(Some(42));

            mark_end_as_reached();
        }

        /// Test that assert_eq fails on inequality.
        #[test]
        fn fail_assert_eq() {
            assert_eq!(1, 2);
            mark_end_as_reached();
        }

        /// Test that assert_ne fails on equality.
        #[test]
        fn fail_assert_ne() {
            assert_ne!(1, 1);
            mark_end_as_reached();
        }

        /// Test that assert_lt fails when not less-than.
        #[test]
        fn fail_assert_lt() {
            assert_lt!(2, 1);
            mark_end_as_reached();
        }

        /// Test that assert_le fails when greater.
        #[test]
        fn fail_assert_le() {
            assert_le!(2, 1);
            mark_end_as_reached();
        }

        /// Test that assert_gt fails when not greater-than.
        #[test]
        fn fail_assert_gt() {
            assert_gt!(1, 2);
            mark_end_as_reached();
        }

        /// Test that assert_ge fails when less.
        #[test]
        fn fail_assert_ge() {
            assert_ge!(1, 2);
            mark_end_as_reached();
        }

        /// Test that assert_true fails when value is false.
        #[test]
        fn fail_assert_true() {
            assert_true!(false);
            mark_end_as_reached();
        }

        /// Test that assert_false fails when value is true.
        #[test]
        fn fail_assert_false() {
            assert_false!(true);
            mark_end_as_reached();
        }

        /// Test that assert_null fails when pointer is non-null.
        #[test]
        fn fail_assert_null() {
            assert_null!(&42 as *const i32);
            mark_end_as_reached();
        }

        /// Test that assert_nonnull fails when pointer is null.
        #[test]
        fn fail_assert_nonnull() {
            assert_nonnull!(ptr::null::<i32>());
            mark_end_as_reached();
        }

        /// Test that assert_ok fails when value is non-zero.
        #[test]
        fn fail_assert_ok() {
            assert_ok!(Err::<(), _>(zx_status::Status::INTERNAL));
            mark_end_as_reached();
        }

        /// Test that assert_err fails when error does not match.
        #[test]
        fn fail_assert_err() {
            assert_err!(Ok::<Vec<i32>, _>(std::vec![1, 2, 3]), zx_status::Status::INTERNAL);
            mark_end_as_reached();
        }

        /// Test that unwrap_ok fails when value is an error.
        #[test]
        fn test_unwrap_ok() {
            let _: () = unwrap_ok!(Err(zx_status::Status::INTERNAL));
            mark_end_as_reached();
        }

        /// Test that unwrap_some fails when value is None.
        #[test]
        fn test_unwrap_some() {
            let _: () = unwrap_some!(None::<()>);
            mark_end_as_reached();
        }
    }

    /// Expectation tests description.
    #[suite]
    mod expectations {
        /// Success cases.
        #[test]
        fn test_success() {
            expect_eq!(1, 1);
            expect_eq!(1, 1, "one should be one");
            expect_ne!(1, 2);
            expect_ne!(1, 2, "one should not be two");
            expect_lt!(1, 2);
            expect_lt!(1, 2, "one should be less than two");
            expect_le!(1, 1);
            expect_le!(1, 2);
            expect_gt!(2, 1);
            expect_ge!(2, 2);

            expect_true!(true);
            expect_true!(true, "should be true");
            expect_false!(false);
            expect_false!(false, "should be false");

            let null_ptr: *const i32 = ptr::null();
            let nonnull_ptr: *const i32 = &42 as *const i32;
            expect_null!(null_ptr);
            expect_null!(null_ptr, "should be null");
            expect_nonnull!(nonnull_ptr);
            expect_nonnull!(nonnull_ptr, "should be non-null");

            expect_ok!(Ok::<(), zx_status::Status>(()));
            expect_ok!(Ok::<(), zx_status::Status>(()), "should be OK");
            expect_err!(
                Err::<(), _>(zx_status::Status::INVALID_ARGS),
                zx_status::Status::INVALID_ARGS
            );
            expect_err!(
                Err::<Vec<i32>, _>(zx_status::Status::INVALID_ARGS),
                zx_status::Status::INVALID_ARGS
            );
            expect_err!(
                zx_status::Status::INVALID_ARGS,
                zx_status::Status::INVALID_ARGS,
                "should be INVALID_ARGS"
            );

            mark_end_as_reached();
        }

        /// Test that expect_eq fails on inequality.
        #[test]
        fn fail_expect_eq() {
            expect_eq!(1, 2);
            mark_end_as_reached();
        }

        /// Test that expect_ne fails on equality.
        #[test]
        fn fail_expect_ne() {
            expect_ne!(1, 1);
            mark_end_as_reached();
        }

        /// Test that expect_lt fails when not less-than.
        #[test]
        fn fail_expect_lt() {
            expect_lt!(2, 1);
            mark_end_as_reached();
        }

        /// Test that expect_le fails when greater.
        #[test]
        fn fail_expect_le() {
            expect_le!(2, 1);
            mark_end_as_reached();
        }

        /// Test that expect_gt fails when not greater-than.
        #[test]
        fn fail_expect_gt() {
            expect_gt!(1, 2);
            mark_end_as_reached();
        }

        /// Test that expect_ge fails when less.
        #[test]
        fn fail_expect_ge() {
            expect_ge!(1, 2);
            mark_end_as_reached();
        }

        /// Test that expect_true fails when value is false.
        #[test]
        fn fail_expect_true() {
            expect_true!(false);
            mark_end_as_reached();
        }

        /// Test that expect_false fails when value is true.
        #[test]
        fn fail_expect_false() {
            expect_false!(true);
            mark_end_as_reached();
        }

        /// Test that expect_null fails when pointer is non-null.
        #[test]
        fn fail_expect_null() {
            expect_null!(&42 as *const i32);
            mark_end_as_reached();
        }

        /// Test that expect_nonnull fails when pointer is null.
        #[test]
        fn fail_expect_nonnull() {
            expect_nonnull!(ptr::null::<i32>());
            mark_end_as_reached();
        }

        /// Test that expect_ok fails when value is non-zero.
        #[test]
        fn fail_expect_ok() {
            expect_ok!(zx_status::Status::INTERNAL);
            mark_end_as_reached();
        }

        /// Test that expect_err fails when error does not match.
        #[test]
        fn fail_expect_err() {
            expect_err!(Ok::<Vec<i32>, _>(std::vec![1, 2, 3]), zx_status::Status::INTERNAL);
            mark_end_as_reached();
        }
    }

    /// Macro hygiene tests.
    #[suite(name = "macro_hygiene")]
    mod macro_hygiene {
        struct BoolGuard<'a> {
            value: bool,
            dropped: &'a Cell<bool>,
        }

        impl core::ops::Not for &BoolGuard<'_> {
            type Output = bool;

            fn not(self) -> bool {
                !self.value
            }
        }

        impl Drop for BoolGuard<'_> {
            fn drop(&mut self) {
                self.dropped.set(true);
            }
        }

        /// Test optional trailing commas on all public macros.
        #[test]
        fn test_trailing_commas() {
            let null_ptr: *const i32 = ptr::null();
            let value = 42;
            let nonnull_ptr: *const i32 = &value as *const i32;

            expect_eq!(1, 1,);
            expect_eq!(1, 1, "msg",);
            assert_eq!(1, 1,);
            assert_eq!(1, 1, "msg",);
            expect_ne!(1, 2,);
            expect_ne!(1, 2, "msg",);
            assert_ne!(1, 2,);
            assert_ne!(1, 2, "msg",);
            expect_lt!(1, 2,);
            expect_lt!(1, 2, "msg",);
            assert_lt!(1, 2,);
            assert_lt!(1, 2, "msg",);
            expect_le!(1, 1,);
            expect_le!(1, 1, "msg",);
            assert_le!(1, 1,);
            assert_le!(1, 1, "msg",);
            expect_gt!(2, 1,);
            expect_gt!(2, 1, "msg",);
            assert_gt!(2, 1,);
            assert_gt!(2, 1, "msg",);
            expect_ge!(2, 2,);
            expect_ge!(2, 2, "msg",);
            assert_ge!(2, 2,);
            assert_ge!(2, 2, "msg",);

            expect_true!(true,);
            expect_true!(true, "msg",);
            assert_true!(true,);
            assert_true!(true, "msg",);
            expect_false!(false,);
            expect_false!(false, "msg",);
            assert_false!(false,);
            assert_false!(false, "msg",);

            expect_null!(null_ptr,);
            expect_null!(null_ptr, "msg",);
            assert_null!(null_ptr,);
            assert_null!(null_ptr, "msg",);
            expect_nonnull!(nonnull_ptr,);
            expect_nonnull!(nonnull_ptr, "msg",);
            assert_nonnull!(nonnull_ptr,);
            assert_nonnull!(nonnull_ptr, "msg",);

            expect_ok!(Ok::<(), zx_status::Status>(()),);
            expect_ok!(Ok::<(), zx_status::Status>(()), "msg",);
            assert_ok!(Ok::<(), zx_status::Status>(()),);
            assert_ok!(Ok::<(), zx_status::Status>(()), "msg",);
            expect_err!(
                Err::<(), _>(zx_status::Status::INVALID_ARGS),
                zx_status::Status::INVALID_ARGS,
            );
            expect_err!(
                Err::<(), _>(zx_status::Status::INVALID_ARGS),
                zx_status::Status::INVALID_ARGS,
                "msg",
            );
            assert_err!(
                Err::<(), _>(zx_status::Status::INVALID_ARGS),
                zx_status::Status::INVALID_ARGS,
            );
            assert_err!(
                Err::<(), _>(zx_status::Status::INVALID_ARGS),
                zx_status::Status::INVALID_ARGS,
                "msg",
            );

            expect_eq!(unwrap_ok!(Ok::<i32, zx_status::Status>(1),), 1);
            expect_eq!(unwrap_ok!(Ok::<i32, zx_status::Status>(1), "msg",), 1);
            expect_eq!(unwrap_some!(Some(2),), 2);
            expect_eq!(unwrap_some!(Some(2), "msg",), 2);

            let empty_sub = subtest!(|| {},);
            let param_sub = subtest!(|x: i32| {
                expect_eq!(x, 3,);
            },);
            expect_true!(empty_sub());
            expect_true!(param_sub(3));

            mark_end_as_reached();
        }

        /// Test that macro-internal bindings drop before the next statement.
        #[test]
        fn test_scoped_drop_and_borrow() {
            let value = 42;
            let nonnull_ptr: *const i32 = &value as *const i32;

            // Borrow guards bound internally must be dropped before a subsequent borrow_mut.
            let ptr_cell = RefCell::new(ptr::null::<i32>());
            expect_null!(ptr_cell.borrow());
            *ptr_cell.borrow_mut() = nonnull_ptr;
            expect_nonnull!(ptr_cell.borrow());
            *ptr_cell.borrow_mut() = ptr::null();
            assert_null!(ptr_cell.borrow());
            *ptr_cell.borrow_mut() = nonnull_ptr;
            assert_nonnull!(ptr_cell.borrow());
            *ptr_cell.borrow_mut() = ptr::null();

            // Temporary lifetime extension on `let a = &temp;` must be scoped to the macro block.
            let dropped = Cell::new(false);
            expect_true!(&BoolGuard { value: true, dropped: &dropped });
            expect_true!(dropped.get());

            dropped.set(false);
            assert_true!(&BoolGuard { value: true, dropped: &dropped });
            expect_true!(dropped.get());

            dropped.set(false);
            expect_false!(&BoolGuard { value: false, dropped: &dropped });
            expect_true!(dropped.get());

            dropped.set(false);
            assert_false!(&BoolGuard { value: false, dropped: &dropped });
            expect_true!(dropped.get());

            // Verify drops also occur immediately on failure paths inside subtests.
            let unlocked_after_failed_null = Cell::new(false);
            let dropped_after_failed_true = Cell::new(false);
            let fail_drop_sub = subtest!(|| {
                let fail_cell = RefCell::new(nonnull_ptr);
                expect_null!(fail_cell.borrow());
                unlocked_after_failed_null.set(fail_cell.try_borrow_mut().is_ok());

                let sub_dropped = Cell::new(false);
                expect_true!(&BoolGuard { value: false, dropped: &sub_dropped });
                dropped_after_failed_true.set(sub_dropped.get());
            });
            expect_false!(fail_drop_sub());
            expect_true!(unlocked_after_failed_null.get());
            expect_true!(dropped_after_failed_true.get());

            mark_end_as_reached();
        }

        /// Test that assertion macros expand to single expressions in match arms and subtests.
        #[test]
        fn test_expression_position() {
            let null_ptr: *const i32 = ptr::null();
            let value = 42;
            let nonnull_ptr: *const i32 = &value as *const i32;

            for case in 0..24 {
                match case {
                    0 => expect_eq!(1, 1),
                    1 => assert_eq!(1, 1),
                    2 => expect_ne!(1, 2),
                    3 => assert_ne!(1, 2),
                    4 => expect_lt!(1, 2),
                    5 => assert_lt!(1, 2),
                    6 => expect_le!(1, 1),
                    7 => assert_le!(1, 1),
                    8 => expect_gt!(2, 1),
                    9 => assert_gt!(2, 1),
                    10 => expect_ge!(2, 2),
                    11 => assert_ge!(2, 2),
                    12 => expect_true!(true),
                    13 => assert_true!(true),
                    14 => expect_false!(false),
                    15 => assert_false!(false),
                    16 => expect_null!(null_ptr),
                    17 => assert_null!(null_ptr),
                    18 => expect_nonnull!(nonnull_ptr),
                    19 => assert_nonnull!(nonnull_ptr),
                    20 => expect_ok!(Ok::<(), zx_status::Status>(())),
                    21 => assert_ok!(Ok::<(), zx_status::Status>(())),
                    22 => expect_err!(
                        zx_status::Status::INVALID_ARGS,
                        zx_status::Status::INVALID_ARGS,
                    ),
                    _ => assert_err!(
                        zx_status::Status::INVALID_ARGS,
                        zx_status::Status::INVALID_ARGS,
                    ),
                }
            }

            let unwrapped = match true {
                true => unwrap_ok!(Ok::<i32, zx_status::Status>(5)),
                false => unwrap_some!(Some(6)),
            };
            expect_eq!(unwrapped, 5);

            if true {
                expect_eq!(1, 1)
            } else {
                assert_eq!(2, 2)
            }

            let expect_fail_reached_end = Cell::new(false);
            let expect_fail_sub = subtest!(|| {
                match 0 {
                    0 => expect_eq!(1, 2),
                    _ => expect_eq!(1, 1),
                }
                expect_fail_reached_end.set(true);
            });
            expect_false!(expect_fail_sub());
            expect_true!(expect_fail_reached_end.get());

            let assert_fail_reached_end = Cell::new(false);
            let assert_fail_sub = subtest!(|| {
                match 0 {
                    0 => assert_eq!(1, 2),
                    _ => assert_eq!(1, 1),
                }
                assert_fail_reached_end.set(true);
            });
            expect_false!(assert_fail_sub());
            expect_false!(assert_fail_reached_end.get());

            let unwrap_ok_reached_end = Cell::new(false);
            let unwrap_ok_sub = subtest!(|| {
                let _: i32 = match 0 {
                    0 => unwrap_ok!(Err(zx_status::Status::INTERNAL)),
                    _ => 0,
                };
                unwrap_ok_reached_end.set(true);
            });
            expect_false!(unwrap_ok_sub());
            expect_false!(unwrap_ok_reached_end.get());

            let unwrap_some_reached_end = Cell::new(false);
            let unwrap_some_sub = subtest!(|| {
                let _: i32 = match 0 {
                    0 => unwrap_some!(None),
                    _ => 0,
                };
                unwrap_some_reached_end.set(true);
            });
            expect_false!(unwrap_some_sub());
            expect_false!(unwrap_some_reached_end.get());

            mark_end_as_reached();
        }

        /// Test that macros do not depend on prelude types, variants, builtins, or traits.
        #[test]
        fn test_hygienic_paths() {
            mod core {}
            struct Result;
            struct Option;
            struct Ok;
            struct Err;
            struct Some;
            struct None;
            #[expect(non_camel_case_types)]
            struct isize;
            #[expect(non_camel_case_types)]
            struct bool;
            let _ = (Result, Option, Ok, Err, Some, None, isize, bool);

            #[expect(unused_macros)]
            macro_rules! file {
                () => {
                    ::core::compile_error!("shadowed file!");
                };
            }
            #[expect(unused_macros)]
            macro_rules! line {
                () => {
                    ::core::compile_error!("shadowed line!");
                };
            }
            #[expect(unused_macros)]
            macro_rules! stringify {
                ($($t:tt)*) => {
                    ::core::compile_error!("shadowed stringify!");
                };
            }

            trait ShadowInto {
                fn into(self);
            }
            impl<T> ShadowInto for T {
                fn into(self) {}
            }
            ShadowInto::into(());

            expect_eq!(1, 1);
            expect_true!(true);
            expect_ok!(::core::result::Result::<(), zx_status::Status>::Ok(()));
            assert_ok!(::core::result::Result::<(), zx_status::Status>::Ok(()));
            expect_err!(
                ::core::result::Result::<(), _>::Err(zx_status::Status::INVALID_ARGS),
                zx_status::Status::INVALID_ARGS,
            );
            assert_err!(
                ::core::result::Result::<(), _>::Err(zx_status::Status::INVALID_ARGS),
                zx_status::Status::INVALID_ARGS,
            );
            expect_eq!(unwrap_ok!(::core::result::Result::<i32, zx_status::Status>::Ok(7)), 7);
            expect_eq!(unwrap_some!(::core::option::Option::Some(9)), 9);

            let sub = subtest!(|| {
                expect_true!(true);
            });
            expect_true!(sub());

            mark_end_as_reached();
        }

        /// Test that a failing assert macro in a match arm still short-circuits the test.
        #[test]
        fn fail_assert_in_match() {
            match 0 {
                0 => assert_eq!(1, 2),
                _ => assert_eq!(1, 1),
            }
            mark_end_as_reached();
        }

        /// Test that a failing expect macro in a match arm records failure and continues.
        #[test]
        fn fail_expect_in_match() {
            match 0 {
                0 => expect_eq!(1, 2),
                _ => expect_eq!(1, 1),
            }
            mark_end_as_reached();
        }
    }

    /// Subtests description.
    #[suite(name = "subtests")]
    mod subtests {
        /// Test that record_failure inside a subtest does not fail the outer test.
        #[test]
        fn test_shadowing() {
            let failing = subtest!(|should_fail: bool| {
                if should_fail {
                    record_failure!();
                }
            });
            expect_false!(failing(true));
            expect_true!(failing(false));
        }

        #[test_helper]
        fn helper_with_expect(should_fail: bool, reached: &Cell<bool>) -> bool {
            expect_true!(!should_fail);
            reached.set(true);
        }

        #[test_helper]
        fn helper_with_assert(should_fail: bool, reached: &Cell<bool>) -> bool {
            assert_true!(!should_fail);
            reached.set(true);
        }

        #[test_helper]
        fn helper_with_unwrap_ok(
            value: Result<u32, zx_status::Status>,
            reached: &Cell<bool>,
        ) -> bool {
            let _ = unwrap_ok!(value);
            reached.set(true);
        }

        #[test_helper]
        fn helper_with_unwrap_some(value: Option<u32>, reached: &Cell<bool>) -> bool {
            let _ = unwrap_some!(value);
            reached.set(true);
        }

        #[test_helper]
        fn helper_with_user_all_ok(all_ok: bool) -> bool {
            expect_true!(all_ok);
        }

        /// Test that #[test_helper] returns whether its assertions passed.
        #[test]
        fn test_helper_status() {
            let reached = Cell::new(false);
            expect_true!(helper_with_expect(false, &reached));
            expect_true!(reached.get());
            reached.set(false);
            expect_false!(helper_with_expect(true, &reached));
            expect_true!(reached.get());
        }

        /// Test that a parameter named like the macro's own status is not shadowed by it.
        #[test]
        fn test_helper_hygiene() {
            expect_true!(helper_with_user_all_ok(true));
            expect_false!(helper_with_user_all_ok(false));
        }

        /// Test that a failed assert in a #[test_helper] returns early, without failing the caller.
        #[test]
        fn test_helper_assert_returns_early() {
            let reached = Cell::new(false);
            expect_true!(helper_with_assert(false, &reached));
            expect_true!(reached.get());
            reached.set(false);
            expect_false!(helper_with_assert(true, &reached));
            expect_false!(reached.get());
        }

        /// Test that a failed unwrap in a #[test_helper] returns early, without failing the caller.
        #[test]
        fn test_helper_unwrap_returns_early() {
            let reached = Cell::new(false);
            expect_true!(helper_with_unwrap_ok(Ok(1), &reached));
            expect_true!(reached.get());
            reached.set(false);
            expect_false!(helper_with_unwrap_ok(Err(zx_status::Status::INTERNAL), &reached));
            expect_false!(reached.get());

            reached.set(false);
            expect_true!(helper_with_unwrap_some(Some(1), &reached));
            expect_true!(reached.get());
            reached.set(false);
            expect_false!(helper_with_unwrap_some(None, &reached));
            expect_false!(reached.get());
        }
    }

    #[test]
    fn check_suite_count() {
        let suites = get_suites();
        std::assert_eq!(suites.len(), 8);
    }

    #[test]
    fn check_suite_assertions() {
        let suites = get_suites();
        std::assert!(suites.len() > 0);
        let suite = &suites[0];

        std::assert_eq!(unsafe { CStr::from_ptr(suite.name) }.to_bytes(), b"assertions");
        std::assert_eq!(suite.test_cnt, 15);

        let cases_rodata = unsafe { slice::from_raw_parts(suite.tests, suite.test_cnt) };
        for case in cases_rodata {
            mark_end_as_not_reached();
            let name = unsafe { CStr::from_ptr(case.name) }.to_str().unwrap();
            let res = (case.fn_)();
            if name == "test_success" {
                std::assert_eq!(res, true, "assertions::test_success should pass");
                expect_end_reached();
            } else {
                std::assert_eq!(res, false, "assertions::{} should fail", name);
                expect_end_not_reached();
            }
        }
    }

    #[test]
    fn check_suite_expectations() {
        let suites = get_suites();
        std::assert!(suites.len() > 1);
        let suite = &suites[1];

        std::assert_eq!(unsafe { CStr::from_ptr(suite.name) }.to_bytes(), b"expectations");
        std::assert_eq!(suite.test_cnt, 13);

        let cases = unsafe { slice::from_raw_parts(suite.tests, suite.test_cnt) };
        for case in cases {
            mark_end_as_not_reached();
            let name = unsafe { CStr::from_ptr(case.name) }.to_str().unwrap();
            let res = (case.fn_)();
            if name == "test_success" {
                std::assert_eq!(res, true, "expectations::test_success should pass");
            } else {
                std::assert_eq!(res, false, "expectations::{} should fail", name);
            }
            expect_end_reached();
        }
    }

    #[test]
    fn check_suite_macro_hygiene() {
        let suites = get_suites();
        std::assert!(suites.len() > 2);
        let suite = &suites[2];

        std::assert_eq!(suite.name(), "macro_hygiene");
        let cases = suite.cases();
        std::assert_eq!(cases.len(), 6);

        for case in cases {
            mark_end_as_not_reached();
            let name = case.name();
            let res = (case.fn_)();
            match name {
                "fail_assert_in_match" => {
                    std::assert_eq!(res, false, "macro_hygiene::{name} should fail");
                    expect_end_not_reached();
                }
                "fail_expect_in_match" => {
                    std::assert_eq!(res, false, "macro_hygiene::{name} should fail");
                    expect_end_reached();
                }
                _ => {
                    std::assert_eq!(res, true, "macro_hygiene::{name} should pass");
                    expect_end_reached();
                }
            }
        }
    }

    #[test]
    fn check_suite_with_one_function() {
        let suites = get_suites();
        std::assert!(suites.len() > 3);
        let suite = &suites[3];

        std::assert_eq!(unsafe { CStr::from_ptr(suite.name) }.to_bytes(), b"one_function");
        std::assert_eq!(
            unsafe { CStr::from_ptr(suite.desc) }.to_str().unwrap(),
            "Suite with one function description."
        );
        std::assert_eq!(suite.test_cnt, 1);
        let case = unsafe { &*suite.tests };
        std::assert_eq!(unsafe { CStr::from_ptr(case.name) }.to_bytes(), b"empty");
        assert!((case.fn_)());
    }

    #[test]
    fn check_suite_subtests() {
        let suites = get_suites();
        std::assert!(suites.len() > 4);
        let suite = &suites[4];

        std::assert_eq!(unsafe { CStr::from_ptr(suite.name) }.to_bytes(), b"subtests");
        std::assert_eq!(
            unsafe { CStr::from_ptr(suite.desc) }.to_str().unwrap(),
            "Subtests description."
        );
        std::assert_eq!(suite.test_cnt, 5);
        let cases = suite.cases();
        std::assert!(cases.iter().map(|case| case.name()).eq([
            "test_shadowing",
            "test_helper_status",
            "test_helper_hygiene",
            "test_helper_assert_returns_early",
            "test_helper_unwrap_returns_early",
        ]));
        for case in cases {
            assert!((case.fn_)());
        }
    }

    #[test]
    fn check_suite_with_other_items() {
        let suites = get_suites();
        std::assert!(suites.len() > 5);
        let suite = &suites[5];

        std::assert_eq!(
            unsafe { CStr::from_ptr(suite.name) }.to_bytes(),
            b"suite_with_other_items"
        );
        std::assert_eq!(
            unsafe { CStr::from_ptr(suite.desc) }.to_str().unwrap(),
            "Suite with non-test items."
        );
        std::assert_eq!(suite.test_cnt, 1);
        let case = unsafe { &*suite.tests };
        std::assert_eq!(unsafe { CStr::from_ptr(case.name) }.to_bytes(), b"check_other_items");
        assert!((case.fn_)());
    }

    #[test]
    fn check_suite_with_ignored() {
        let suites = get_suites();
        std::assert!(suites.len() > 6);
        let suite = &suites[6];

        std::assert_eq!(unsafe { CStr::from_ptr(suite.name) }.to_bytes(), b"with_ignored");
        std::assert_eq!(suite.test_cnt, 1);
        let case = unsafe { &*suite.tests };
        std::assert_eq!(unsafe { CStr::from_ptr(case.name) }.to_bytes(), b"normal_test");
    }

    #[test]
    fn check_suite_with_other_attributes() {
        let suites = get_suites();
        std::assert!(suites.len() > 7);
        let suite = &suites[7];

        std::assert_eq!(unsafe { CStr::from_ptr(suite.name) }.to_bytes(), b"with_other_attributes");
        std::assert_eq!(suite.test_cnt, 1);
        let case = unsafe { &*suite.tests };
        std::assert_eq!(unsafe { CStr::from_ptr(case.name) }.to_bytes(), b"attributed_test");
        assert!((case.fn_)());
    }
}
