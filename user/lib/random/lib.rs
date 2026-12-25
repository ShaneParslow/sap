//! Any number of random bytes from 32 that are.
//!
//! The generator has a key, and nothing else. What it gives is computed from that by
//! BLAKE3, with the next key, which takes the place of the last one at once ("fast key
//! erasure"). So whoever learns the key can't tell what was given before; and what will be,
//! only until something is mixed in that they don't know.
//!
//! The program `random` makes what it gives to others with this, and a program that needs
//! random bytes often makes its own of 32 from there (`interfaces/system/random.capnp`).
//! Its tests run on the host
//! (`cargo test -p sap-random --target x86_64-unknown-linux-gnu`).

#![cfg_attr(not(test), no_std)]

/// What makes random bytes of a key.
pub struct Generator {
    key: [u8; 32],
}

/// What a key is used for: the two never give the same.
const GIVE: &[u8] = b"give";
const MIX: &[u8] = b"mix";

impl Generator {
    /// One whose first key is `seed`, random bytes that nobody else knows.
    pub fn new(seed: [u8; 32]) -> Self {
        Generator { key: seed }
    }

    /// Fill `out`.
    pub fn fill(&mut self, out: &mut [u8]) {
        let mut hasher = blake3::Hasher::new_keyed(&self.key);
        hasher.update(GIVE);
        let mut given = hasher.finalize_xof();
        given.fill(&mut self.key);
        given.fill(out);
    }

    /// The next `N` bytes.
    pub fn next<const N: usize>(&mut self) -> [u8; N] {
        let mut out = [0; N];
        self.fill(&mut out);
        out
    }

    /// Have all that is given from here on depend on `fresh` too. It isn't any worse for
    /// that if somebody knows them.
    pub fn mix(&mut self, fresh: &[u8; 32]) {
        let mut hasher = blake3::Hasher::new_keyed(&self.key);
        hasher.update(MIX);
        hasher.update(fresh);
        self.key = *hasher.finalize().as_bytes();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_comes_twice() {
        let mut generator = Generator::new([7; 32]);
        let first: [u8; 32] = generator.next();
        let second: [u8; 32] = generator.next();
        assert_ne!(first, second);
        // Nor is the key ever what is given.
        assert_ne!(second, generator.key);
        assert_ne!(first, generator.key);
    }

    #[test]
    fn it_depends_on_the_seed_and_what_is_mixed_in_only() {
        let next = |seed: u8, fresh: Option<u8>| {
            let mut generator = Generator::new([seed; 32]);
            if let Some(fresh) = fresh {
                generator.mix(&[fresh; 32]);
            }
            generator.next::<16>()
        };
        assert_eq!(next(1, None), next(1, None));
        assert_eq!(next(1, Some(2)), next(1, Some(2)));
        let all = [
            next(1, None),
            next(2, None),
            next(1, Some(2)),
            next(1, Some(3)),
        ];
        for (i, one) in all.iter().enumerate() {
            assert!(!all[i + 1..].contains(one));
        }
    }

    #[test]
    fn a_long_piece_has_all_values() {
        let mut out = vec![0; 100_000];
        Generator::new([0; 32]).fill(&mut out);
        let mut counts = [0; 256];
        out.iter().for_each(|&byte| counts[usize::from(byte)] += 1);
        // About 390 of each.
        assert!(counts.iter().all(|count| (250..550).contains(count)));
    }
}
