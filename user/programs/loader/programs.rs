//! The programs the loader can start, from its bootstrap message, each named by the
//! BLAKE3 hash of its image.

use alloc::vec::Vec;

use sap_rt::println;

use crate::components::loader_capnp::program;

/// A program's name: the BLAKE3 hash of its image.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Hash(pub [u8; 32]);

impl core::fmt::Display for Hash {
    /// The first eight bytes in hex, enough to tell programs apart in a log.
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        self.0[..8].iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

impl core::fmt::Debug for Hash {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        core::fmt::Display::fmt(self, f)
    }
}

/// A program the loader can start.
struct Program {
    hash: Hash,
    image: &'static [u8],
}

/// Every program the loader can start.
pub struct Programs(Vec<Program>);

impl Programs {
    /// Read and print the programs in `list`, whose images stay where they
    /// are.
    pub fn read(
        list: capnp::struct_list::Reader<'static, program::Owned>,
    ) -> capnp::Result<Programs> {
        let mut programs = Vec::new();
        for program in list {
            let hash = program.get_hash()?.try_into();
            let hash = Hash(hash.expect("loader: a program's hash is 32 bytes"));
            let image = program.get_image()?;

            let name = program.get_name()?.to_str()?;
            let size = image.len() / 1024;
            println!("loader: can start {name} {hash} ({size} KiB)");
            programs.push(Program { hash, image });
        }
        Ok(Programs(programs))
    }

    /// The image of the program named `hash`, if there is one and its bytes
    /// still hash to that name.
    pub fn find(&self, hash: &Hash) -> Option<&'static [u8]> {
        let program = self.0.iter().find(|program| program.hash == *hash)?;
        (blake3::hash(program.image).as_bytes() == &hash.0).then_some(program.image)
    }
}
