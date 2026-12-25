//! Receives a kernel over the DongshanPi One's serial port into RAM, and starts it. The
//! board's U-Boot can't load anything over that port, so run.py has it write this program
//! into RAM, word by word, and jump here. Nothing here or there writes the board's flash.
//!
//! It says `ready` and then talks at `FAST_DIVISOR`'s speed. It is sent requests, of
//! little-endian 32-bit numbers after a letter, and answers `K`, or `N` if something was
//! lost, for the request to be sent again:
//!
//! - `W`, address, length, checksum, and as many bytes: put them there;
//! - `G`, where to jump to, the device tree's address, how long until the board is reset, in
//!   the watchdog's ticks, checksum of these three: start the kernel, with the port at the
//!   speed it had before.
//!
//! U-Boot leaves the CPU in secure supervisor mode with the MMU and the data cache off, so
//! what is written here is in RAM.

#![no_std]
#![no_main]

use core::arch::{asm, global_asm};

// U-Boot's stack is as good as any, until the kernel sets its own.
global_asm!(
    r#"
    .section .text.start, "ax"
    .arm
    .globl _start
_start:
    cpsid   aif
    b       main

    @ start_kernel(entry, device tree): as Linux wants to be started.
    .arch_extension sec
    .arch_extension virt
    .globl start_kernel
start_kernel:
    mov     r6, r0
    mov     r7, r1

    @ The frequency of the counter (CNTFRQ), which the boot loader leaves 0, and the virtual
    @ one's distance from the physical one (CNTVOFF), which it leaves random. That is only
    @ for monitor mode with the non-secure state chosen (SCR.NS), and hypervisor mode.
    ldr     r0, =6000000
    mcr     p15, 0, r0, c14, c0, 0
    mov     r3, #0
    mrc     p15, 0, r4, c1, c1, 0
    orr     r5, r4, #1
    cps     #0x16
    mcr     p15, 0, r5, c1, c1, 0
    isb
    mcrr    p15, 4, r3, r3, c14
    isb
    mcr     p15, 0, r4, c1, c1, 0
    isb
    cps     #0x13

    @ Nothing of what was in RAM before may be executed (ICIALLU, BPIALL).
    mcr     p15, 0, r3, c7, c5, 0
    mcr     p15, 0, r3, c7, c5, 6
    dsb     sy
    isb

    mov     r0, #0
    mvn     r1, #0                  @ no machine number: there is a device tree
    mov     r2, r7
    bx      r6
"#
);

unsafe extern "C" {
    fn start_kernel(entry: u32, device_tree: u32) -> !;
}

/// The serial port, like the PC's (a 16550) with a register every 8 bytes: data, and the
/// divisor of its clock while `DIVISOR_ACCESS` is set.
const PORT: usize = 0x1f22_1000;
const DATA: usize = 0;
const DIVISOR_LOW: usize = 0;
const DIVISOR_HIGH: usize = 1;
const LINE_CONTROL: usize = 3;
const DIVISOR_ACCESS: u8 = 1 << 7;
const LINE_STATUS: usize = 5;
const RECEIVED: u8 = 1 << 0;
const ROOM: u8 = 1 << 5;
const ALL_SENT: u8 = 1 << 6;

/// 1,194,444 bits a second, from a clock of 172 MHz and 16 ticks to a bit: of the fast ones,
/// the closest to a speed that the board's USB adapter has, 1,200,000.
const FAST_DIVISOR: [u8; 2] = [9, 0];

/// The watchdog: resets the board when it has counted up to its period, unless that is 0.
/// 16-bit registers: start again from 0, and the period's halves.
const WATCHDOG: usize = 0x1f00_6000;
const RESTART: usize = 0x00;
const PERIOD_LOW: usize = 0x10;
const PERIOD_HIGH: usize = 0x14;

/// How long a request may pause before the rest of it counts as lost: 20 ms, in ticks of
/// the counter.
const PAUSE: u32 = 120_000;

/// How long run.py gets to change its port's speed: 100 ms, in the same ticks.
const CHANGE_OF_SPEED: u32 = 600_000;

/// What can go wrong with a request: something was lost.
struct Lost;

fn port(register: usize) -> *mut u8 {
    (PORT + register * 8) as *mut u8
}

fn read(register: usize) -> u8 {
    // SAFETY: a register of the port.
    unsafe { port(register).read_volatile() }
}

fn write(register: usize, value: u8) {
    // SAFETY: as in `read`.
    unsafe { port(register).write_volatile(value) }
}

/// Set the port's speed once all is sent. Returns what it was.
fn set_divisor([low, high]: [u8; 2]) -> [u8; 2] {
    while read(LINE_STATUS) & ALL_SENT == 0 {}
    let control = read(LINE_CONTROL);
    write(LINE_CONTROL, control | DIVISOR_ACCESS);
    let before = [read(DIVISOR_LOW), read(DIVISOR_HIGH)];
    write(DIVISOR_LOW, low);
    write(DIVISOR_HIGH, high);
    write(LINE_CONTROL, control);
    before
}

fn send(bytes: &[u8]) {
    for &byte in bytes {
        while read(LINE_STATUS) & ROOM == 0 {}
        write(DATA, byte);
    }
}

/// The low half of the physical counter.
fn now() -> u32 {
    let low: u32;
    // SAFETY: only reads the counter.
    unsafe { asm!("mrrc p15, 0, {}, {}, c14", out(reg) low, out(reg) _, options(nomem, nostack)) };
    low
}

/// The next byte of a request.
fn receive() -> Result<u8, Lost> {
    let start = now();
    while read(LINE_STATUS) & RECEIVED == 0 {
        if now().wrapping_sub(start) > PAUSE {
            return Err(Lost);
        }
    }
    Ok(read(DATA))
}

fn receive_number() -> Result<u32, Lost> {
    let mut bytes = [0; 4];
    for byte in &mut bytes {
        *byte = receive()?;
    }
    Ok(u32::from_le_bytes(bytes))
}

/// The checksum CRC-32 `sum` with another byte.
fn add(sum: u32, byte: u8) -> u32 {
    (0..8).fold(sum ^ u32::from(byte), |sum, _| {
        (sum >> 1) ^ (0xedb8_8320 & (sum & 1).wrapping_neg())
    })
}

/// Take a `W` request.
fn put() -> Result<(), Lost> {
    let address = receive_number()? as usize;
    let length = receive_number()? as usize;
    let expected = receive_number()?;

    let mut sum = !0;
    for at in address..address.saturating_add(length) {
        let byte = receive()?;
        // SAFETY: run.py only names RAM that nothing is in: not this program, nor its stack.
        unsafe { (at as *mut u8).write_volatile(byte) };
        sum = add(sum, byte);
    }
    if !sum == expected { Ok(()) } else { Err(Lost) }
}

/// Take a `G` request: its three numbers.
fn start() -> Result<[u32; 3], Lost> {
    let numbers = [receive_number()?, receive_number()?, receive_number()?];
    let bytes = numbers.iter().flat_map(|number| number.to_le_bytes());
    let sum = !bytes.fold(!0, add);
    if sum == receive_number()? {
        Ok(numbers)
    } else {
        Err(Lost)
    }
}

/// Have the board reset after `period` ticks.
fn set_watchdog(period: u32) {
    let write = |register: usize, value: u16| {
        // SAFETY: a register of the watchdog.
        unsafe { ((WATCHDOG + register) as *mut u16).write_volatile(value) }
    };
    write(RESTART, 1);
    write(PERIOD_LOW, period as u16);
    write(PERIOD_HIGH, (period >> 16) as u16);
    write(RESTART, 1);
}

#[unsafe(no_mangle)]
extern "C" fn main() -> ! {
    send(b"ready\n");
    let slow = set_divisor(FAST_DIVISOR);

    loop {
        // Between requests, wait for as long as it takes; what isn't one is left over from
        // one that was lost.
        let answer = match receive() {
            Ok(b'W') => put(),
            Ok(b'G') => match start() {
                Ok([entry, device_tree, period]) => {
                    send(b"K");
                    set_divisor(slow);
                    // Until run.py has changed its speed too, or it misses the first lines.
                    let changed = now();
                    while now().wrapping_sub(changed) < CHANGE_OF_SPEED {}
                    set_watchdog(period);
                    // SAFETY: run.py put a kernel there.
                    unsafe { start_kernel(entry, device_tree) }
                }
                Err(lost) => Err(lost),
            },
            _ => continue,
        };
        if answer.is_err() {
            // Let the rest of it pass.
            while receive().is_ok() {}
        }
        send(if answer.is_ok() { b"K" } else { b"N" });
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    // The watchdog, or a hand at the board, ends it.
    loop {}
}
