//! `print!` and `println!` that survive a reader closing the pipe (`| head`, `| grep -m1`).
//!
//! The std macros panic on any write error. These shadow them for the library and the
//! binary alike, so a command does not have to know who reads its output. Unit tests keep
//! the std macros: the test harness captures only what those print.

use std::{fmt, io, io::Write};

/// A closed pipe is not a failure of the command: nobody wants the rest of its text, but its
/// report files and its exit code still count, so it runs on instead of exiting here.
pub(crate) fn print(args: fmt::Arguments<'_>) {
    if let Err(error) = io::stdout().write_fmt(args) {
        if error.kind() != io::ErrorKind::BrokenPipe {
            panic!("failed printing to stdout: {error}");
        }
    }
}

#[allow(unused_macros, reason = "the library prints only whole lines")]
macro_rules! print {
    ($($arg:tt)*) => {
        $crate::stdout::print(format_args!($($arg)*))
    };
}

macro_rules! println {
    () => {
        $crate::stdout::print(format_args!("\n"))
    };
    ($($arg:tt)*) => {
        $crate::stdout::print(format_args!("{}\n", format_args!($($arg)*)))
    };
}
