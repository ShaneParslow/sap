//! Installing programs (`Launcher.install` in `interfaces/system/launcher.capnp`): one that
//! didn't come with the boot image is written to the store, started from a launch entry,
//! also by the next launcher, and leaves nothing once neither the launcher's list nor an
//! entry has it.

use alloc::vec;
use alloc::vec::Vec;

use capnp::message::{Builder, SingleSegmentAllocator};
use sap_interfaces::component_capnp::manifest;
use sap_interfaces::rpc::{log, restartable, storage_account};
use sap_process::process_slot;
use sap_ring::as_bytes_mut;
use sap_rpc::{Error, Kind, Object, Window};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::slots::{self, OwnedSlot};
use sap_rt::{account, println, sys};

use crate::Env;
use crate::catalogs::{Declares, Imported};
use crate::launcher::Launcher;
use crate::processes::{Ended, Mode, peer_bootstrap};
use crate::store::{Client, WRITTEN, is_refused};

/// What the launcher's state may take: a few images.
const STATE: u64 = 3 << 20;

/// Interfaces that no program of the boot image serves.
const FIRST: u64 = 0xf00d;
const SECOND: u64 = 0xf00e;

/// What a program exits with here.
const CODE: u32 = 9;

/// The hash of a program.
type Hash = [u8; 32];

/// Memory for the messages of one call.
const WORDS: [u64; MAX_MESSAGE_LENGTH] = [0; MAX_MESSAGE_LENGTH];

impl Launcher {
    /// `Launcher.install`: the program's hash, and what writes its image, unless the
    /// program is there.
    fn install(&self, manifest: &[u8], size: u64) -> Result<(Hash, Option<OwnedSlot>), Error> {
        let window = Window {
            space: process_slot::CNODE,
            first: slots::alloc().expect("a slot"),
            count: 1,
        };
        let object = Object {
            capability: self.export,
            window,
        };
        let mut words = WORDS;
        let mut client = sap_interfaces::rpc::launcher::Client(object);
        let installed = client.install(&mut words, |mut params, _| {
            params.set_manifest(manifest);
            params.set_image_size(size);
        });
        let installed = installed.and_then(|reply| {
            let results = reply.get()?;
            let hash = results.get_program().expect("a hash").try_into();
            let writer = results.image_slot(&reply.capabilities());
            let writer = writer.map(|at| OwnedSlot::take(at).expect("a slot"));
            Ok((hash.expect("a hash"), writer))
        });
        slots::free(window.first);
        installed
    }

    fn complete(&self, program: &Hash) -> Result<(), Error> {
        let mut words = WORDS;
        let mut client = self.client();
        let completed = client.complete_install(&mut words, |mut params, _| {
            params.set_program(program);
        });
        completed.map(drop)
    }

    fn uninstall(&self, program: &Hash) -> Result<(), Error> {
        let mut words = WORDS;
        let mut client = self.client();
        let removed = client.uninstall(&mut words, |mut params, _| params.set_program(program));
        removed.map(drop)
    }

    /// The hashes of the installed programs, the last one first.
    fn installed(&self) -> Vec<Hash> {
        let mut listed: Vec<Hash> = Vec::new();
        loop {
            let mut words = WORDS;
            let mut client = self.client();
            let after = listed.last();
            let reply = client.installed(&mut words, |mut params, _| {
                params.set_after(after.map_or(&[][..], |hash| hash));
            });
            let reply = reply.expect("the installed programs");
            let results = reply.get().expect("the installed programs");
            for program in results.get_programs().expect("the installed programs") {
                let hash = program.get_hash().expect("a hash");
                listed.push(hash.try_into().expect("a hash"));
            }
            if results.get_is_all() {
                return listed;
            }
        }
    }

    /// Add an entry for the installed program with `hash`, which exits with `CODE`.
    fn add_installed(&self, name: &str, hash: &Hash) -> Result<(), Error> {
        self.add_using(name, Some(hash), &[])
    }

    /// Add an entry for the installed program with `hash`, which exits with `CODE`, or for
    /// the boot image's `counter`. The installed programs `uses` serve it.
    fn add_using(&self, name: &str, hash: Option<&Hash>, uses: &[Hash]) -> Result<(), Error> {
        let settings = hash.map(|_| settings()).unwrap_or_default();
        let mut words = WORDS;
        let mut client = self.client();
        let added = client.add(&mut words, |mut params, _| {
            params.set_name(name);
            let mut program = params.reborrow().init_program();
            match hash {
                Some(hash) => program.set_installed(hash),
                None => program.set_boot("counter"),
            }
            params.set_storage(4096);
            params.set_settings(&settings);
            let mut list = params.init_uses(uses.len() as u32);
            for (i, hash) in uses.iter().enumerate() {
                list.set(i as u32, hash);
            }
        });
        added.map(drop)
    }
}

/// `peer`'s settings to exit with `CODE`, as a canonical message: without the zeros at the
/// end of the struct, and its pointers, which are all null.
fn settings() -> Vec<u8> {
    let (message, _) = peer_bootstrap(Mode::Exit(CODE), 0);
    let words = |at: usize| u64::from_le_bytes(message[at * 8..][..8].try_into().expect("8 bytes"));
    let data_words = (words(0) >> 32) as u16 as usize;
    let used = (1..=data_words).rev().find(|&at| words(at) != 0);
    let used = used.expect("something other than zeros");

    let mut settings = ((used as u64) << 32).to_le_bytes().to_vec();
    settings.extend_from_slice(&message[8..][..used * 8]);
    settings
}

/// The message of the manifest that `declares` describes.
fn manifest_of(declares: &Declares) -> Vec<u8> {
    let mut scratch = vec![0u64; MAX_MESSAGE_LENGTH];
    let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch));
    let mut message = Builder::new(&mut allocator);
    declares.write(message.init_root::<manifest::Builder>());
    message.get_segments_for_output()[0].to_vec()
}

/// Write all of `image` with `writer`.
fn write(store: &Client, writer: &OwnedSlot, image: &[u8]) {
    for part in image.chunks(WRITTEN) {
        store.write_blob(writer, part).expect("write the image");
    }
}

/// `image` is one of `peer`'s that the boot image doesn't have, and has the hash
/// `image_hash`.
pub fn check_installed(info: &Env, image: &[u8], image_hash: &[u8]) {
    let store = Client::new();
    let memory = || account::usage(info.account).expect("check's account").used;
    let (memory_before, slots_before) = (memory(), slots::in_use());
    let (state, control) = store.child(info.store, STATE).expect("an account");
    let (temporary, temporary_control) = store.child(info.temporary, 4096).expect("an account");
    let start = || Launcher::start(info, state.number(), temporary.number());
    let stored = || store.used(&state).expect("usage");

    let guest = Declares {
        name: "guest",
        image_hash,
        imports: &[
            ("state", Imported::Argument(storage_account::INTERFACE)),
            ("log", Imported::Interface(log::INTERFACE)),
        ],
        exports: ("service", 0),
        memory: 2 << 20,
        more_words: 0,
    };
    let manifest = manifest_of(&guest);
    let size = image.len() as u64;

    // There is no such program until all of it is.
    let launcher = start();
    check_refused(&launcher, &store, &manifest, image, stored);
    let nothing = stored();
    let begun = sys::time();
    let (hash, writer) = launcher.install(&manifest, size).expect("install");
    assert_eq!(&hash, blake3::hash(&manifest).as_bytes(), "its hash");
    write(&store, &writer.expect("what writes the image"), image);
    assert!(is_refused(
        launcher.add_installed("early", &hash),
        Kind::Failed
    ));
    assert!(launcher.installed().is_empty());
    launcher.complete(&hash).expect("complete it");
    let milliseconds = (sys::time() - begun) * 1000 / info.timer_hz;
    assert_eq!(launcher.installed(), [hash]);
    let (again, writer) = launcher.install(&manifest, size).expect("install it again");
    assert!(again == hash && writer.is_none(), "it is there");

    // The next launcher has it too, and what was only begun is gone.
    let one_program = stored();
    launcher.add_installed("guest", &hash).expect("add");
    let with_entry = stored();
    let exited = Ended::Exited(CODE.into());
    assert_eq!(launcher.run("guest"), Ok(exited));
    let other = Declares {
        memory: 3 << 20,
        ..guest
    };
    let other_manifest = manifest_of(&other);
    let (_, unwritten) = launcher.install(&other_manifest, size).expect("install");
    launcher.stop();
    drop(unwritten);
    let launcher = start();
    assert_eq!(launcher.run("guest"), Ok(exited), "from the next launcher");
    assert_eq!(launcher.installed(), [hash]);
    assert_eq!(stored(), with_entry);

    // Another program with the same name is another program, and entries have their own as
    // long as they are there.
    let (other_hash, writer) = launcher.install(&other_manifest, size).expect("install");
    write(&store, &writer.expect("what writes the image"), image);
    launcher.complete(&other_hash).expect("complete it");
    assert_eq!(launcher.installed(), [other_hash, hash]);
    launcher.add_installed("other", &other_hash).expect("add");
    launcher.uninstall(&hash).expect("uninstall");
    assert!(is_refused(launcher.uninstall(&hash), Kind::Failed));
    assert!(is_refused(
        launcher.add_installed("late", &hash),
        Kind::Failed
    ));
    assert_eq!(launcher.installed(), [other_hash]);
    assert_eq!(launcher.run("guest"), Ok(exited), "its entry has it");
    assert_eq!(launcher.run("other"), Ok(exited));

    launcher.remove("other").expect("remove");
    launcher.uninstall(&other_hash).expect("uninstall");
    let left = stored();
    assert!(left > size && left < with_entry, "only the entry has one");
    launcher.remove("guest").expect("remove");
    assert_eq!(stored(), nothing, "nothing is left");
    assert!(one_program > nothing + size);

    launcher.stop();
    store.end(&control).expect("end");
    store.end(&temporary_control).expect("end");
    drop((state, control, temporary, temporary_control));
    assert_eq!(memory(), memory_before, "the memory it took");
    assert_eq!(slots::in_use(), slots_before);
    println!(
        "a program that the boot image doesn't have is installed, in {milliseconds} ms for {} \
         KiB, runs from its entry, also with the next launcher, and is gone once it is \
         uninstalled and its entry removed",
        size / 1024
    );
}

/// Programs that serve each other, all installed: `image`, `peer`'s with `image_hash`, under
/// several names.
pub fn check_uses(info: &Env, image: &[u8], image_hash: &[u8]) {
    let store = Client::new();
    let memory = || account::usage(info.account).expect("check's account").used;
    let (memory_before, slots_before) = (memory(), slots::in_use());
    let (state, control) = store.child(info.store, STATE).expect("an account");
    let (temporary, temporary_control) = store.child(info.temporary, 4096).expect("an account");
    let start = || Launcher::start(info, state.number(), temporary.number());
    let launcher = start();
    let install = |launcher: &Launcher, program: &Declares| {
        let manifest = manifest_of(program);
        let (hash, writer) = launcher
            .install(&manifest, image.len() as u64)
            .expect("install");
        write(&store, &writer.expect("what writes the image"), image);
        launcher.complete(&hash).expect("complete it");
        hash
    };

    // `asks` imports what only `helper` serves, and that what only `deeper` does.
    let log = Imported::Interface(log::INTERFACE);
    let asks = Declares {
        name: "asks",
        image_hash,
        imports: &[("other", Imported::Interface(FIRST)), ("log", log)],
        exports: ("asks", 0),
        memory: 2 << 20,
        more_words: 0,
    };
    let helper = Declares {
        name: "helper",
        imports: &[("other", Imported::Interface(SECOND)), ("log", log)],
        exports: ("service", FIRST),
        ..asks
    };
    let deeper = Declares {
        name: "deeper",
        imports: &[],
        exports: ("service", SECOND),
        ..asks
    };
    let [asks, helper, deeper] = [&asks, &helper, &deeper].map(|it| install(&launcher, it));

    let exited = Ended::Exited(CODE.into());
    let add = |name, uses: &[Hash]| launcher.add_using(name, Some(&asks), uses);
    add("alone", &[]).expect("add");
    assert!(launcher.run("alone").is_err(), "nothing serves it");
    add("half", &[helper]).expect("add");
    assert!(launcher.run("half").is_err(), "nothing serves the helper");
    add("whole", &[deeper, helper]).expect("add");
    assert_eq!(launcher.run("whole"), Ok(exited));

    let refused = |added| is_refused(added, Kind::Failed);
    assert!(refused(add("twice", &[helper, helper])), "the same name");
    assert!(refused(add("itself", &[asks])), "its own name");
    assert!(refused(add("nobody", &[[7; 32]])), "it isn't there");
    assert!(refused(add("many", &[helper; 14])), "more than it can have");
    for name in ["alone", "half"] {
        launcher.remove(name).expect("remove");
    }

    // The entry has them all, whatever becomes of the list, and with the next launcher.
    for hash in [asks, helper, deeper] {
        launcher.uninstall(&hash).expect("uninstall");
    }
    launcher.stop();
    let launcher = start();
    assert_eq!(launcher.run("whole"), Ok(exited), "from the next launcher");
    launcher.remove("whole").expect("remove");

    // One that is really called, by a program of the boot image: it exits with 0 once it was
    // answered.
    let serves = Declares {
        name: "serves",
        image_hash,
        imports: &[],
        exports: ("service", restartable::INTERFACE),
        memory: 2 << 20,
        more_words: 0,
    };
    let serves = install(&launcher, &serves);
    launcher.add_using("calls", None, &[serves]).expect("add");
    assert_eq!(launcher.run("calls"), Ok(Ended::Exited(0)));

    launcher.stop();
    store.end(&control).expect("end");
    store.end(&temporary_control).expect("end");
    drop((state, control, temporary, temporary_control));
    assert_eq!(memory(), memory_before, "the memory it took");
    assert_eq!(slots::in_use(), slots_before);
    println!("an entry has the installed programs that serve its own, which end with it");
}

/// What can't be installed, which leaves nothing.
fn check_refused(
    launcher: &Launcher,
    store: &Client,
    manifest: &[u8],
    image: &[u8],
    stored: impl Fn() -> u64,
) {
    let refused = |result| is_refused(result, Kind::Failed);
    let size = image.len() as u64;
    let hash = *blake3::hash(manifest).as_bytes();
    assert!(refused(launcher.complete(&hash)), "nobody began");
    assert!(refused(launcher.uninstall(&hash)), "it isn't there");
    for garbage in [&[][..], &[0; 8], &[0xff; 64]] {
        let installed = launcher.install(garbage, size);
        assert!(refused(installed.map(drop)), "no manifest");
    }
    for too_large in [STATE, u64::MAX] {
        let installed = launcher.install(manifest, too_large);
        assert!(installed.is_err(), "more than the launcher may store");
    }
    // The first refused install may have made the root's value.
    let nothing = stored();

    // Bytes missing, or another image.
    let mut other = image.to_vec();
    other[0] ^= 1;
    for written in [&image[..image.len() - 1], &other] {
        let (_, writer) = launcher.install(manifest, size).expect("install");
        write(store, &writer.expect("what writes the image"), written);
        assert!(refused(launcher.complete(&hash)));
        assert!(refused(launcher.complete(&hash)), "it is over");
        assert!(launcher.installed().is_empty());
    }
    // Whoever begins again starts over, and the other one's writer is of no use.
    let (_, first) = launcher.install(manifest, size).expect("install");
    let (_, second) = launcher.install(manifest, size).expect("install");
    let first = first.expect("what writes the image");
    assert!(store.write_blob(&first, &image[..8]).is_err());
    drop((first, second));
    launcher.uninstall(&hash).expect("give it up");
    assert!(stored() <= nothing + 16, "only the root's value");
}
