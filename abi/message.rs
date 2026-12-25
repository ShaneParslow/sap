//! Messages: what a system call carries to an endpoint or a kernel object.
//! A message is a `MessageInfo` word, up to `MAX_MESSAGE_LENGTH` message
//! words (the first `MESSAGE_REGISTERS` in registers, the rest in the
//! sending thread's `IpcBuffer`), and up to `MAX_EXTRA_CAPS` capabilities
//! named in the IPC buffer.
//!
//! All of this is the same on every machine, whatever the size of its registers
//! and addresses: message words and badges have 64 bits, as the words of a Cap'n
//! Proto message do, and so has every field of the IPC buffer. What is an address or
//! a slot's number to a machine with fewer bits is refused if it doesn't fit, never
//! cut short.

/// Message words carried in registers; the rest are in the IPC buffer.
pub const MESSAGE_REGISTERS: usize = 4;
/// The longest message, in words.
pub const MAX_MESSAGE_LENGTH: usize = 120;
/// The most capabilities one message carries. The receiver can't be flooded
/// (capabilities land only in the window it set); the bound keeps the
/// kernel's work per message, which can't be preempted, small.
pub const MAX_EXTRA_CAPS: usize = 16;

/// The message info word: label (bits 12..), number of extra capabilities
/// (bits 7..12) and length in words (bits 0..7). It fits one register of any
/// machine.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MessageInfo(pub u32);

const LABEL_SHIFT: usize = 12;
const EXTRA_CAPS_SHIFT: usize = 7;
const EXTRA_CAPS_MASK: usize = 0x1f;
const LENGTH_MASK: usize = 0x7f;

/// The largest label.
pub const MAX_LABEL: usize = (1 << (u32::BITS as usize - LABEL_SHIFT)) - 1;

// The fields must hold the largest values they carry.
const _: () = assert!(MAX_MESSAGE_LENGTH <= LENGTH_MASK);
const _: () = assert!(MAX_EXTRA_CAPS <= EXTRA_CAPS_MASK);

impl MessageInfo {
    /// `label` is at most `MAX_LABEL`; what is beyond it is lost.
    pub const fn new(label: usize, extra_caps: usize, length: usize) -> Self {
        let caps = (extra_caps & EXTRA_CAPS_MASK) << EXTRA_CAPS_SHIFT;
        Self((label << LABEL_SHIFT | caps | (length & LENGTH_MASK)) as u32)
    }

    /// The one in a register: its low 32 bits.
    pub const fn from_register(register: usize) -> Self {
        Self(register as u32)
    }

    /// As it goes in a register.
    pub const fn to_register(self) -> usize {
        self.0 as usize
    }

    pub const fn label(self) -> usize {
        self.0 as usize >> LABEL_SHIFT
    }

    pub const fn extra_caps(self) -> usize {
        (self.0 as usize >> EXTRA_CAPS_SHIFT) & EXTRA_CAPS_MASK
    }

    pub const fn length(self) -> usize {
        self.0 as usize & LENGTH_MASK
    }
}

/// The size of an IPC buffer, which is also its alignment.
pub const IPC_BUFFER_SIZE: usize = 2048;

/// The per-thread IPC buffer: a block of `IPC_BUFFER_SIZE` bytes, aligned
/// to its size, in the thread's address space. Message words beyond the
/// registers go in `msg` at the same index (`msg[4]` is message word 4).
#[repr(C)]
pub struct IpcBuffer {
    pub tag: u64,
    pub msg: [u64; MAX_MESSAGE_LENGTH],
    pub user_data: u64,
    /// Addresses of the capabilities sent with a message (or, for a kernel
    /// invocation, its extra capability arguments).
    pub caps: [u64; MAX_EXTRA_CAPS],
    /// Bit `i` set: capability `i` is moved (the sender's slot ends empty);
    /// clear: a copy is derived.
    pub caps_move: u64,
    /// Where received capabilities go: `receive_count` slots of one CNode, from
    /// the one that `receive_index` and `receive_depth` name in the space of the
    /// CNode capability at `receive_root`. Transfer stops at the first full
    /// slot.
    pub receive_root: u64,
    pub receive_index: u64,
    pub receive_depth: u64,
    pub receive_count: u64,
    pub _reserved: [u64; RESERVED_WORDS],
}

/// The single-word fields of `IpcBuffer`: `tag`, `user_data`, `caps_move`
/// and the four `receive_` fields.
const SINGLE_WORDS: usize = 7;
/// Words left over to fill the buffer to its size.
const RESERVED_WORDS: usize = IPC_BUFFER_SIZE / core::mem::size_of::<u64>()
    - SINGLE_WORDS
    - MAX_MESSAGE_LENGTH
    - MAX_EXTRA_CAPS;

const _: () = assert!(core::mem::size_of::<IpcBuffer>() == IPC_BUFFER_SIZE);
// `caps_move` has a bit per capability.
const _: () = assert!(MAX_EXTRA_CAPS <= u64::BITS as usize);
