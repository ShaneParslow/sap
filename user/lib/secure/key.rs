//! The keys that machines know each other by, X25519's, and what `snow` needs from
//! elsewhere to compute with them.

use alloc::boxed::Box;
use core::fmt;
use core::str::FromStr;
use core::sync::atomic::{AtomicBool, Ordering};

use snow::params::{CipherChoice, DHChoice, HashChoice};
use snow::resolvers::{CryptoResolver, DefaultResolver};
use snow::types::{Cipher, Dh, Hash, Random};
use snow::{Error, HandshakeState};

/// What a machine is known by. Written as 64 hexadecimal digits.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PublicKey(pub [u8; 32]);

impl fmt::Display for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PublicKey({self})")
    }
}

/// The text isn't one of a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotAKey;

impl FromStr for PublicKey {
    type Err = NotAKey;

    fn from_str(text: &str) -> Result<Self, NotAKey> {
        let digits = text.as_bytes();
        if digits.len() != 64 {
            return Err(NotAKey);
        }
        let mut key = [0; 32];
        for (byte, digits) in key.iter_mut().zip(digits.chunks(2)) {
            for &digit in digits {
                let value = char::from(digit).to_digit(16).ok_or(NotAKey)?;
                *byte = *byte << 4 | value as u8;
            }
        }
        Ok(PublicKey(key))
    }
}

/// A machine's own key. Who has the private part is that machine to all others.
pub struct KeyPair {
    private: [u8; 32],
    public: PublicKey,
}

impl KeyPair {
    /// The one with this private part, which any 32 random bytes can be.
    pub fn new(private: [u8; 32]) -> Self {
        let mut computed = DefaultResolver
            .resolve_dh(&DHChoice::Curve25519)
            .expect("snow has X25519");
        computed.set(&private);
        let public = computed.pubkey().try_into();
        KeyPair {
            private,
            public: PublicKey(public.expect("a key of 32 bytes")),
        }
    }

    pub fn public(&self) -> PublicKey {
        self.public
    }

    /// The private part, to keep somewhere, and never to show anybody.
    pub fn private(&self) -> &[u8; 32] {
        &self.private
    }
}

/// The key that the other end of `handshake` has, if it has said so by now.
pub fn of_other(handshake: &HandshakeState) -> Option<PublicKey> {
    let key = handshake.get_remote_static()?;
    Some(PublicKey(key.try_into().ok()?))
}

/// The 32 random bytes that one end needs in all, for one key that lasts as long as the
/// connection. They are given once: a second time fails, instead of using them again.
pub struct Once {
    random: [u8; 32],
    is_used: AtomicBool,
}

impl Once {
    pub fn new(random: [u8; 32]) -> Self {
        Once {
            random,
            is_used: AtomicBool::new(false),
        }
    }
}

/// The random bytes, on their way to `snow`: none if they were given before.
struct Taken(Option<[u8; 32]>);

impl Random for Taken {
    fn try_fill_bytes(&mut self, out: &mut [u8]) -> Result<(), Error> {
        let random = self.0.take().ok_or(Error::Rng)?;
        if out.len() != random.len() {
            return Err(Error::Rng);
        }
        out.copy_from_slice(&random);
        Ok(())
    }
}

/// What `snow` computes with: its own, but for the random bytes.
pub struct Resolver(pub Once);

impl CryptoResolver for Resolver {
    fn resolve_rng(&self) -> Option<Box<dyn Random>> {
        let is_first = !self.0.is_used.swap(true, Ordering::Relaxed);
        Some(Box::new(Taken(is_first.then_some(self.0.random))))
    }

    fn resolve_dh(&self, choice: &DHChoice) -> Option<Box<dyn Dh>> {
        DefaultResolver.resolve_dh(choice)
    }

    fn resolve_hash(&self, choice: &HashChoice) -> Option<Box<dyn Hash>> {
        DefaultResolver.resolve_hash(choice)
    }

    fn resolve_cipher(&self, choice: &CipherChoice) -> Option<Box<dyn Cipher>> {
        DefaultResolver.resolve_cipher(choice)
    }
}
