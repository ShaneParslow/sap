//! Messages: what a system call carries to an endpoint or a kernel object.
//! A message is a `MessageInfo` word, up to `MAX_MESSAGE_LENGTH` message
//! words (the first `MESSAGE_REGISTERS` in registers, the rest in the
//! sending thread's `IpcBuffer`), and up to `MAX_EXTRA_CAPS` capabilities
//! named in the IPC buffer.

/// Message words carried in registers; the rest are in the IPC buffer.
pub const MESSAGE_REGISTERS: usize = 4;
/// The longest message, in words.
pub const MAX_MESSAGE_LENGTH: usize = 120;
/// The most capabilities one message carries. The receiver can't be flooded
/// (capabilities land only in the window it set); the bound keeps the
/// kernel's work per message, which can't be preempted, small.
pub const MAX_EXTRA_CAPS: usize = 16;

/// The message info word: label (bits 12..), number of extra capabilities
/// (bits 7..12) and length in words (bits 0..7).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MessageInfo(pub usize);

const LABEL_SHIFT: usize = 12;
const EXTRA_CAPS_SHIFT: usize = 7;
const EXTRA_CAPS_MASK: usize = 0x1f;
const LENGTH_MASK: usize = 0x7f;

// The fields must hold the largest values they carry.
const _: () = assert!(MAX_MESSAGE_LENGTH <= LENGTH_MASK);
const _: () = assert!(MAX_EXTRA_CAPS <= EXTRA_CAPS_MASK);

impl MessageInfo {
    pub const fn new(label: usize, extra_caps: usize, length: usize) -> Self {
        let caps = (extra_caps & EXTRA_CAPS_MASK) << EXTRA_CAPS_SHIFT;
        Self(label << LABEL_SHIFT | caps | (length & LENGTH_MASK))
    }

    pub const fn label(self) -> usize {
        self.0 >> LABEL_SHIFT
    }

    pub const fn extra_caps(self) -> usize {
        (self.0 >> EXTRA_CAPS_SHIFT) & EXTRA_CAPS_MASK
    }

    pub const fn length(self) -> usize {
        self.0 & LENGTH_MASK
    }
}

/// The size of an IPC buffer, which is also its alignment.
pub const IPC_BUFFER_SIZE: usize = 2048;

/// The per-thread IPC buffer: a block of `IPC_BUFFER_SIZE` bytes, aligned
/// to its size, in the thread's address space. Message words beyond the
/// registers go in `msg` at the same index (`msg[4]` is message word 4).
#[repr(C)]
pub struct IpcBuffer {
    pub tag: usize,
    pub msg: [usize; MAX_MESSAGE_LENGTH],
    pub user_data: usize,
    /// Addresses of the capabilities sent with a message (or, for a kernel
    /// invocation, its extra capability arguments).
    pub caps: [usize; MAX_EXTRA_CAPS],
    /// Bit `i` set: capability `i` is moved (the sender's slot ends empty);
    /// clear: a copy is derived.
    pub caps_move: usize,
    /// Where received capabilities go: `receive_count` slots of one CNode, from
    /// the one that `receive_index` and `receive_depth` name in the space of the
    /// CNode capability at `receive_root`. Transfer stops at the first full
    /// slot.
    pub receive_root: usize,
    pub receive_index: usize,
    pub receive_depth: usize,
    pub receive_count: usize,
    pub _reserved: [usize; RESERVED_WORDS],
}

/// The single-word fields of `IpcBuffer`: `tag`, `user_data`, `caps_move`
/// and the four `receive_` fields.
const SINGLE_WORDS: usize = 7;
/// Words left over to fill the buffer to its size.
const RESERVED_WORDS: usize = IPC_BUFFER_SIZE / core::mem::size_of::<usize>()
    - SINGLE_WORDS
    - MAX_MESSAGE_LENGTH
    - MAX_EXTRA_CAPS;

const _: () = assert!(core::mem::size_of::<IpcBuffer>() == IPC_BUFFER_SIZE);
// `caps_move` has a bit per capability.
const _: () = assert!(MAX_EXTRA_CAPS <= usize::BITS as usize);
