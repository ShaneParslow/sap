//! Text output and the halt call. `print!` and `println!` write to the log
//! (`interfaces/system/log.capnp`) once the program has one (`set_log`),
//! and to the kernel's debug console before that or if the log fails.
//!
//! TODO: programs without a log (the root task, the memory manager, the
//! supervisor and the resolver, which start before it, and processes started
//! by hand) still use the debug syscalls, and the log itself writes with
//! them; make those debug-build only once every program gets a log and the
//! log owns the UART by capability (I6).

use core::fmt::{self, Write};
use core::sync::atomic::{AtomicUsize, Ordering};

use sap_interfaces::rpc::log;
use sap_rpc::{CALL_WORDS, Object};
use sap_sys::abi::syscall::{DEBUG_HALT, DEBUG_PUTCHAR};
use sap_sys::sys::syscall1;

/// The capability to the log; 0 (the null slot) for none.
static LOG: AtomicUsize = AtomicUsize::new(0);

/// Send output to the log at capability `log` from now on.
pub fn set_log(log: usize) {
    LOG.store(log, Ordering::Relaxed);
}

/// The kernel's debug console.
pub struct Console;

impl Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            syscall1(DEBUG_PUTCHAR, b as usize);
        }
        Ok(())
    }
}

/// The most text one call to the log carries; longer output takes several.
/// Small, since threads with small stacks print too.
const CHUNK: usize = 128;

/// Output gathered into chunks, each written to the log in one call.
struct Log {
    log: usize,
    chunk: [u8; CHUNK],
    len: usize,
}

/// Memory for one call: around the text, its pointer and the zero that ends it.
const WORDS: usize = CALL_WORDS + 1 + (CHUNK + 1).div_ceil(8);

impl Log {
    fn flush(&mut self) {
        // The chunk holds whole characters only (`write_str`).
        let text = core::str::from_utf8(&self.chunk[..self.len]).unwrap_or("?");
        self.len = 0;

        // On the stack: nothing in printing allocates.
        let mut words = [0; WORDS];
        let mut log = log::Client(Object::new(self.log));
        let written = log.write(&mut words, |mut params, _| params.set_text(text));
        if written.is_err() {
            let _ = Console.write_str(text);
        }
    }
}

impl Write for Log {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for c in s.chars() {
            if self.len + c.len_utf8() > CHUNK {
                self.flush();
            }
            self.len += c.encode_utf8(&mut self.chunk[self.len..]).len();
        }
        Ok(())
    }
}

/// End what the machine does, in one of the ways that `sap_abi::syscall::halt` has.
pub fn halt(how: usize) -> ! {
    syscall1(DEBUG_HALT, how);
    loop {}
}

#[doc(hidden)]
pub fn _print(args: fmt::Arguments) {
    let log = LOG.load(Ordering::Relaxed);
    if log == 0 {
        let _ = Console.write_fmt(args);
        return;
    }
    let mut out = Log {
        log,
        chunk: [0; CHUNK],
        len: 0,
    };
    let _ = out.write_fmt(args);
    if out.len > 0 {
        out.flush();
    }
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => { $crate::print::_print(format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! println {
    () => { $crate::print!("\n") };
    ($($arg:tt)*) => { $crate::print::_print(format_args!("{}\n", format_args!($($arg)*))) };
}
