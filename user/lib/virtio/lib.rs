//! What every driver of a virtio device does the same way: finding out what a
//! device is, starting it, and handing it requests through a queue. Virtio is a
//! standard for devices that emulators and hypervisors provide (version 1.2 of
//! the specification, "the specification" below).
//!
//! A device has *registers* (`registers`), here in memory of its own
//! ("virtio over MMIO"), and *queues* (`queue`) in RAM, which it reads and
//! writes by itself. The driver puts descriptions of its buffers into a queue
//! and notifies the device, which marks them used once it is done, and
//! interrupts (`interrupts`).
//!
//! The device manager (`user/programs/devices`) uses the registers to find the
//! devices and to reset them; the drivers, both.

#![no_std]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

mod interrupts;
mod queue;
mod registers;

pub use interrupts::Interrupts;
pub use queue::{Buffer, Offers, Queue};
pub use registers::{Error, Registers, device, feature};

/// How long the addresses are that a device takes, of queues and of buffers.
pub const ADDRESS_BITS: u8 = 64;
