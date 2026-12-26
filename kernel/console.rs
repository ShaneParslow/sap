//! Kernel console: `print!` and `println!` over the architecture's early console.
//!
//! This is a debugging aid, not the system's console. Terminals, graphics
//! and input are userspace components (see design/userspace.md in
//! sap-docs).
//!
//! TODO: once a userspace log service exists (I6), make kernel printing
//! debug-build only, as seL4 does, and send release-build kernel messages
//! to that service.

use core::fmt::{self, Write};

use crate::lock::{Lock, rank};

/// Has one CPU print at a time, a whole message at once.
static PRINTING: Lock<{ rank::CONSOLE }> = Lock::new();

struct Console;

impl Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        crate::arch::console_write(s.as_bytes());
        Ok(())
    }
}

pub fn _print(args: fmt::Arguments) {
    let _held = PRINTING.hold();
    let _ = Console.write_fmt(args);
}

/// Print one byte, as a program's debug output (`DEBUG_PUTCHAR`).
pub fn print_byte(byte: u8) {
    let _held = PRINTING.hold();
    crate::arch::console_write(&[byte]);
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => { $crate::console::_print(format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! println {
    () => { $crate::print!("\n") };
    ($($arg:tt)*) => { $crate::console::_print(format_args!("{}\n", format_args!($($arg)*))) };
}
