//! System call numbers and the registers each call reads and writes. The
//! number goes in `a7` on RISC-V; `register` names the rest.

/// Invoke a capability and wait for the reply. Arguments: the capability's
/// address (`register::ipc::CAPABILITY`), the message info (`INFO`), message
/// words 0..3 (`message_register`); the rest of the message and the
/// extra capabilities' addresses are in the IPC buffer.
///
/// On a kernel object (an invocation), the results come back in the same
/// registers: the message info, whose label is an `error` code, and result
/// words where the message's were. On an endpoint, the call is delivered to a
/// receiver and the caller waits for its reply, which arrives as a received
/// message (see `RECV`) with `register::ipc::ERROR` = an `error` code for the
/// call itself.
pub const CALL: usize = 0;

// Endpoint IPC. Sending takes the endpoint, the message info and the
// message, as CALL does. Receiving takes the endpoint and, to answer a
// CALL, a reply object (`register::ipc::REPLY`). A received message
// arrives as the sender's badge, the message info (the sender's label, the
// length delivered), the message, and what woke the receiver
// (`recv_source`). Every IPC system call returns an `error` code in
// `register::ipc::ERROR`.

/// Send, blocking until a receiver takes the message.
pub const SEND: usize = 1;
/// Send if a receiver is waiting; otherwise drop the message.
pub const NB_SEND: usize = 2;
/// Block until a message (or a signal on the bound notification).
pub const RECV: usize = 3;
/// Receive if a message is waiting; otherwise return at once.
pub const NB_RECV: usize = 4;
/// Answer the caller waiting on the reply object in `register::ipc::REPLY`
/// with the message in the sending registers; nothing happens if none is.
pub const REPLY: usize = 5;
/// Give up the rest of the time slice.
pub const YIELD: usize = 6;
/// `REPLY`, then `RECV` on the endpoint with the same reply object: a
/// server's loop in one system call.
pub const REPLY_RECV: usize = 7;

// Notifications: the notification capability's address in
// `register::notification::CAPABILITY`; results in the other
// `register::notification` registers.

/// Hand the capability's badge to a waiter, or add it to the pending bits.
/// A signal through an unbadged capability (badge 0) still counts.
pub const SIGNAL: usize = 8;
/// Block until a signal is pending, then take the pending bits.
pub const WAIT: usize = 9;
/// Take the pending bits without blocking. `register::notification::PENDING`
/// says whether a signal was pending: signals through unbadged capabilities
/// leave no bits, so the bits alone can't tell.
pub const POLL: usize = 10;

/// Wait until everything the program has written is in memory, where a device reads it. For
/// the drivers of machines on which no instruction does that; on others it does no more than
/// such an instruction.
pub const DRAIN_WRITES: usize = 11;

/// Print one byte, the first argument, on the kernel console.
///
/// TODO: debug-only calls, like seL4's; compile them out of release kernels
/// once the log service owns the console (I6).
pub const DEBUG_PUTCHAR: usize = 0x100;
/// End what the machine does, as the first argument says (`halt`).
pub const DEBUG_HALT: usize = 0x101;

/// How to end what the machine does (`DEBUG_HALT`). It is also what the supervisor exits
/// with, for the root task to do.
pub mod halt {
    /// Turn it off, as everything went well.
    pub const SUCCESS: usize = 0;
    /// Turn it off, as something failed. So does any other number.
    pub const FAILURE: usize = 1;
    /// Start it again.
    pub const RESTART: usize = 2;
}

/// Which argument register (`a0` = 0 .. `a7` = 7 on RISC-V) holds what,
/// per kind of call.
///
/// Message words, badges and a notification's bits have 64 bits. On a machine with
/// smaller registers, each takes `WORD_REGISTERS` of them, the low half first, from the
/// one named here, and what comes after them moves up.
pub mod register {
    /// How many registers a 64-bit word takes.
    pub const WORD_REGISTERS: usize = size_of::<u64>() / size_of::<usize>();

    /// YIELD, DRAIN_WRITES, the debug calls and unknown calls: at most one argument and
    /// one result.
    pub mod simple {
        pub const ARGUMENT: usize = 0;
        /// An unknown call returns `usize::MAX` here.
        pub const RESULT: usize = 0;
    }

    /// Endpoint IPC and kernel invocations (CALL, SEND, RECV and the rest).
    pub mod ipc {
        use super::WORD_REGISTERS;
        use crate::message::MESSAGE_REGISTERS;

        /// Sending or calling: the invoked capability's address.
        pub const CAPABILITY: usize = 0;
        /// The message info word, in both directions.
        pub const INFO: usize = BADGE + WORD_REGISTERS;
        /// Message word 0; the others in registers follow (`message_register`).
        const FIRST_MESSAGE: usize = INFO + 1;
        /// Receiving or replying: the reply object's address (0 for none).
        pub const REPLY: usize = message_register(MESSAGE_REGISTERS);

        /// Received: the sender's badge.
        pub const BADGE: usize = 0;
        /// Received: what woke the receiver (`super::super::recv_source`).
        pub const SOURCE: usize = REPLY;
        /// Returned by every IPC call: an `error` code. The last register of a system
        /// call, which has the call's number on the way in.
        pub const ERROR: usize = REPLY + 1;

        /// Where message word `i` is, one of the first `MESSAGE_REGISTERS`.
        pub const fn message_register(i: usize) -> usize {
            FIRST_MESSAGE + i * WORD_REGISTERS
        }
    }

    /// SIGNAL, WAIT and POLL.
    pub mod notification {
        /// The notification capability's address.
        pub const CAPABILITY: usize = 0;
        /// Returned: the pending badge bits taken (WAIT, POLL).
        pub const BITS: usize = 0;
        /// Returned: an `error` code.
        pub const ERROR: usize = BITS + super::WORD_REGISTERS;
        /// Returned by POLL: 1 if a signal was pending, 0 if not.
        pub const PENDING: usize = ERROR + 1;
    }
}

/// What woke a receiver, returned in `register::ipc::SOURCE`.
pub mod recv_source {
    /// A message from a sender.
    pub const MESSAGE: usize = 0;
    /// A signal on the receiver's bound notification; the badge register
    /// holds its bits.
    pub const NOTIFICATION: usize = 1;
    /// Nothing was waiting (NB_RECV only).
    pub const NOTHING: usize = 2;
}
