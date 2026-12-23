//! A short list in place, for what a message carries: up to `N` values, whose
//! memory isn't touched until they are there. Nearly every message carries none,
//! and a call is short enough to notice the difference.

use core::mem::MaybeUninit;

pub(crate) struct Few<T, const N: usize> {
    /// The first `len` are initialised.
    values: [MaybeUninit<T>; N],
    len: usize,
}

impl<T: Copy, const N: usize> Few<T, N> {
    pub const fn new() -> Self {
        Few {
            values: [const { MaybeUninit::uninit() }; N],
            len: 0,
        }
    }

    pub fn clear(&mut self) {
        self.len = 0;
    }

    /// Add `value` at the end. Panics if there are `N`.
    pub fn push(&mut self, value: T) {
        self.values[self.len].write(value);
        self.len += 1;
    }

    pub fn as_slice(&self) -> &[T] {
        // SAFETY: `push` initialised the first `len`, and `T: Copy` has nothing
        // to drop that `clear` could leave behind.
        unsafe { self.values[..self.len].assume_init_ref() }
    }

    pub fn as_mut_slice(&mut self) -> &mut [T] {
        // SAFETY: as in `as_slice`.
        unsafe { self.values[..self.len].assume_init_mut() }
    }
}
