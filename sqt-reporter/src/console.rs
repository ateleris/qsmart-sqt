// SPDX-FileCopyrightText: 2026 Ateleris GmbH
// SPDX-License-Identifier: ESA-PL-permissive-2.4

//! Terminal output that survives a closed stream (#157).
//!
//! `print!` and `println!` panic when stdout is closed (`EPIPE`, for example
//! `sqt-reporter run | head`), which turns the process exit code into 101.
//! Every message the reporter prints goes through these helpers instead: they
//! write to the locked stream and ignore write errors, so the run still exits
//! with its normal 0/1/2 code.

use std::{
    fmt,
    io::{self, Write as _},
};

/// Print `args` and a newline to stdout; a closed stdout is ignored.
pub fn line(args: fmt::Arguments<'_>) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{args}");
}

/// Print `args` to stdout without a newline; a closed stdout is ignored.
pub fn text(args: fmt::Arguments<'_>) {
    let mut out = io::stdout().lock();
    let _ = write!(out, "{args}");
}

/// Print `args` and a newline to stderr; a closed stderr is ignored.
pub fn error(args: fmt::Arguments<'_>) {
    let mut err = io::stderr().lock();
    let _ = writeln!(err, "{args}");
}
