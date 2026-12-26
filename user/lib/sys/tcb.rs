//! Thread (TCB) invocations.

use sap_abi::args::{tcb_configure, tcb_read_registers, tcb_write_registers};
use sap_abi::{label, reg};

use crate::sys::{Error, invoke};

/// Give the thread at `tcb` a capability space, an address space and
/// optionally an IPC buffer: `buffer` is the frame and the address it is
/// mapped at in that address space.
pub fn configure(
    tcb: usize,
    cspace: usize,
    vspace: usize,
    buffer: Option<(usize, usize)>,
) -> Result<(), Error> {
    use tcb_configure::{CSPACE_CAP, IPC_BUFFER, IPC_BUFFER_CAP, LENGTH, VSPACE_CAP};

    let mut words = [0; LENGTH];
    let mut caps = [0; IPC_BUFFER_CAP + 1];
    caps[CSPACE_CAP] = cspace;
    caps[VSPACE_CAP] = vspace;

    // The buffer's capability is the last one, and optional.
    let count = match buffer {
        Some((frame, va)) => {
            words[IPC_BUFFER] = va as u64;
            caps[IPC_BUFFER_CAP] = frame;
            IPC_BUFFER_CAP + 1
        }
        None => IPC_BUFFER_CAP,
    };
    invoke(tcb, label::TCB_CONFIGURE, &words, &caps[..count]).map(drop)
}

/// Registers in `sap_abi::reg` order.
pub type Registers = [usize; reg::COUNT];

/// Set the thread's registers, and start it if `resume`.
pub fn write_registers(tcb: usize, resume: bool, regs: &Registers) -> Result<(), Error> {
    use tcb_write_registers::{COUNT, FIRST_REGISTER, FLAGS, RESUME};

    let mut words = [0; FIRST_REGISTER + reg::COUNT];
    words[FLAGS] = if resume { RESUME as u64 } else { 0 };
    words[COUNT] = reg::COUNT as u64;
    for (word, &value) in words[FIRST_REGISTER..].iter_mut().zip(regs) {
        *word = value as u64;
    }
    invoke(tcb, label::TCB_WRITE_REGISTERS, &words, &[]).map(drop)
}

/// The thread's registers. The first few come back in registers, the rest
/// in the IPC buffer.
pub fn read_registers(tcb: usize) -> Result<Registers, Error> {
    let mut words = [0; tcb_read_registers::LENGTH];
    words[tcb_read_registers::COUNT] = reg::COUNT as u64;
    let first = invoke(tcb, label::TCB_READ_REGISTERS, &words, &[])?;

    let rest = &crate::sys::ipc_buffer().msg[first.len()..];
    let mut words = first.iter().chain(rest);
    Ok(core::array::from_fn(|_| {
        words.next().map_or(0, |&word| word as usize)
    }))
}

pub fn resume(tcb: usize) -> Result<(), Error> {
    invoke(tcb, label::TCB_RESUME, &[], &[]).map(drop)
}

pub fn suspend(tcb: usize) -> Result<(), Error> {
    invoke(tcb, label::TCB_SUSPEND, &[], &[]).map(drop)
}

/// Set the thread's priority, with `authority`'s maximum controlled
/// priority as the limit (`sap_abi::args::tcb_set_priority`: one word, one
/// capability).
pub fn set_priority(tcb: usize, authority: usize, priority: usize) -> Result<(), Error> {
    invoke(
        tcb,
        label::TCB_SET_PRIORITY,
        &[priority as u64],
        &[authority],
    )
    .map(drop)
}

/// Set the thread's maximum controlled priority, the same way.
pub fn set_mc_priority(tcb: usize, authority: usize, mcp: usize) -> Result<(), Error> {
    invoke(tcb, label::TCB_SET_MC_PRIORITY, &[mcp as u64], &[authority]).map(drop)
}

/// Have the thread, not this one, run on the CPU with the number `cpu`
/// (`sap_abi::args::tcb_set_cpu`).
pub fn set_cpu(tcb: usize, cpu: usize) -> Result<(), Error> {
    invoke(tcb, label::TCB_SET_CPU, &[cpu as u64], &[]).map(drop)
}

/// Bind the notification at `ntfn` to the thread: its signals also wake the
/// thread from RECV.
pub fn bind_notification(tcb: usize, ntfn: usize) -> Result<(), Error> {
    invoke(tcb, label::TCB_BIND_NOTIFICATION, &[], &[ntfn]).map(drop)
}

pub fn unbind_notification(tcb: usize) -> Result<(), Error> {
    invoke(tcb, label::TCB_UNBIND_NOTIFICATION, &[], &[]).map(drop)
}

/// Deliver the thread's faults to the endpoint at `handler` (None clears).
pub fn set_fault_handler(tcb: usize, handler: Option<usize>) -> Result<(), Error> {
    match handler {
        Some(ep) => invoke(tcb, label::TCB_SET_FAULT_HANDLER, &[], &[ep]),
        None => invoke(tcb, label::TCB_SET_FAULT_HANDLER, &[], &[]),
    }
    .map(drop)
}
