//! The program that checks the runtime and the services, run by the default
//! boot request (`boot/check.capnp`); the kernel's own tests are
//! `test-kernel`. Its bootstrap message (`CheckBootstrap` in `check.capnp`)
//! gives it the ASID pool, to start processes by itself; its untyped memory
//! is chunks of its memory account. Its output goes to the log, which puts
//! the component's name before each line. It reports success by exiting with
//! code 0; a failed check panics, which ends the composition, and with it
//! the boot.
//!
//! The checks are grouped by area, one module each, and run in the order
//! `sap_main` calls them. Helpers they share (`Env`, `slot`, `expect`, the
//! untyped regions) are here.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

extern crate alloc;

mod accounts;
mod addresses;
mod attacks;
mod catalogs;
mod channels;
#[cfg(target_arch = "riscv64")]
mod cheri;
mod disk;
mod ethernet;
mod images;
mod installed;
mod launcher;
mod manager;
mod network;
mod processes;
mod random;
mod resolver;
mod rt;
mod slots;
mod store;
mod threads;
mod timers;
mod watchdog;

/// Generated from the component schemas of `check` and programs it starts
/// (`user/programs/<name>/<name>.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod check_capnp {
        include!(concat!(env!("OUT_DIR"), "/check/check_capnp.rs"));
    }
    #[allow(clippy::all, dead_code)]
    pub mod peer_capnp {
        include!(concat!(env!("OUT_DIR"), "/peer/peer_capnp.rs"));
    }
    #[allow(clippy::all, dead_code)]
    pub mod counter_capnp {
        include!(concat!(env!("OUT_DIR"), "/counter/counter_capnp.rs"));
    }
    #[allow(clippy::all, dead_code)]
    pub mod devices_capnp {
        include!(concat!(env!("OUT_DIR"), "/devices/devices_capnp.rs"));
    }
    #[allow(clippy::all, dead_code)]
    pub mod launcher_capnp {
        include!(concat!(env!("OUT_DIR"), "/launcher/launcher_capnp.rs"));
    }
    #[allow(clippy::all, dead_code)]
    pub mod network_capnp {
        include!(concat!(env!("OUT_DIR"), "/network/network_capnp.rs"));
    }
    #[allow(clippy::all, dead_code)]
    pub mod random_capnp {
        include!(concat!(env!("OUT_DIR"), "/random/random_capnp.rs"));
    }
    #[allow(clippy::all, dead_code)]
    pub mod store_capnp {
        include!(concat!(env!("OUT_DIR"), "/store/store_capnp.rs"));
    }
    #[allow(clippy::all, dead_code)]
    pub mod tally_capnp {
        include!(concat!(env!("OUT_DIR"), "/tally/tally_capnp.rs"));
    }
    include!(concat!(env!("OUT_DIR"), "/rpc.rs"));
}

use accounts::check_accounts;
use addresses::check_addresses;
use attacks::check_attacks;
use capnp::message::{Reader, ReaderOptions, SegmentArray};
use channels::{
    check_calls, check_capabilities, check_capnp, check_echo_service, check_hostile, check_later,
    check_many_clients, check_messages, check_opened, check_supervisor_channel, check_word_echo,
    measure_calls, measure_methods, measure_transfer,
};
#[cfg(target_arch = "riscv64")]
use cheri::check_cheri;
use components::check_capnp::{Part, check_bootstrap};
use disk::check_disk;
use ethernet::check_ethernet;
use images::check_images;
use launcher::check_launcher;
use manager::{Manager, check_memory_of_devices};
use network::check_network;
use processes::{
    check_compose, check_finish, check_instances, check_log, check_process, check_restart,
};
use random::check_random;
use resolver::check_arguments;
use rt::check_heap;
use sap_process::{Startup, process_slot, startup_flags};
use sap_rt::abi::SlotRange;
use sap_rt::abi::root_task::{MAX_BOOT_UNTYPED, UntypedDesc};
use sap_rt::runtime::{self, Resources};
use sap_rt::slots::slot;
use sap_rt::sys::Error;
use sap_rt::{account, println, startup};
use slots::check_slots;
use store::{check_saved, check_store, start_store};
use threads::check_threads;
use timers::check_timers;
use watchdog::check_watchdog;

/// What the checks work with: the startup record, the bootstrap message,
/// and chunks of untyped memory from the account, laid out the way the
/// kernel's boot information is, since the checks were written for the
/// root task.
struct Env {
    timer_hz: u64,
    /// How many CPUs there are.
    cpus: usize,
    /// `sap_process::startup_flags`, passed on to processes the checks start.
    flags: usize,
    /// The end of the addresses that programs may use.
    user_end: usize,
    /// Free slots.
    empty: SlotRange,
    asid_pool: usize,
    /// The Supervisor interface, and the hashes of programs to start with it.
    supervisor: usize,
    peer_hash: [u8; 32],
    counter_hash: [u8; 32],
    store_hash: [u8; 32],
    launcher_hash: [u8; 32],
    devices_hash: [u8; 32],
    virtio_block_hash: [u8; 32],
    virtio_random_hash: [u8; 32],
    virtio_ethernet_hash: [u8; 32],
    network_hash: [u8; 32],
    watchdog_hash: [u8; 32],
    sigmastar_ethernet_hash: [u8; 32],
    sigmastar_random_hash: [u8; 32],
    random_hash: [u8; 32],
    resolver: usize,
    /// Whether user mode may use CHERI capabilities.
    #[cfg(target_arch = "riscv64")]
    cheri: bool,
    log: usize,
    /// A service restarted when it fails.
    restartable: usize,
    /// A server that keeps the channels opened to it until it fails.
    keeper: usize,
    /// What the machine's memory is used for.
    memory_status: usize,
    /// The top storage accounts of a store that check starts (`store::start_store`):
    /// of what is lasting, and of what is temporary.
    store: usize,
    temporary: usize,
    /// The machine's devices.
    machine: usize,
    /// Which checks to run.
    part: Part,
    /// The process's memory account.
    account: usize,
    /// Untyped memory, chunks of the account in consecutive slots,
    /// described in order in `untyped_list`.
    untyped: SlotRange,
    untyped_list: [UntypedDesc; MAX_BOOT_UNTYPED],
}

/// The chunks of untyped memory the checks use, by size, from the account:
/// each check takes the first that is large enough. The runtime takes
/// chunks of its own. In the largest there is room for two processes with the program
/// `peer` at once, of up to half a MiB each on 32-bit Arm.
const CHUNKS: [u8; 3] = [16, 18, 21];

/// Read the bootstrap message into an `Env`, and take the chunks.
fn env(startup: &'static Startup) -> Result<Env, capnp::Error> {
    let segments = [startup::bootstrap(startup)];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let imports = reader.get_root::<check_bootstrap::Reader>()?;
    let import = |index: u32| startup::import(startup, index).expect("check: no such import");
    let first = startup.free.start;
    let mut untyped_list = [UntypedDesc {
        paddr: 0,
        size_bits: 0,
        is_device: 0,
        _pad: [0; 6],
    }; MAX_BOOT_UNTYPED];
    for (i, &bits) in CHUNKS.iter().enumerate() {
        let chunk = account::allocate(process_slot::ACCOUNT, bits, slot(first + i))
            .expect("check: a chunk of the account");
        untyped_list[i] = UntypedDesc {
            paddr: chunk.paddr as usize,
            size_bits: bits,
            is_device: 0,
            _pad: [0; 6],
        };
    }
    let untyped = SlotRange {
        start: first,
        end: first + CHUNKS.len(),
    };
    let hash = |hash: &[u8]| -> [u8; 32] {
        let hash = hash.try_into();
        hash.expect("check: a program's hash is 32 bytes")
    };
    Ok(Env {
        timer_hz: startup.timer_hz,
        cpus: startup.cpus,
        flags: startup.flags,
        user_end: startup.user_end,
        empty: SlotRange {
            start: untyped.end,
            end: startup.free.end,
        },
        asid_pool: import(imports.get_asid_pool()),
        supervisor: import(imports.get_supervisor()),
        peer_hash: hash(imports.get_peer_hash()?),
        counter_hash: hash(imports.get_counter_hash()?),
        store_hash: hash(imports.get_store_hash()?),
        launcher_hash: hash(imports.get_launcher_hash()?),
        devices_hash: hash(imports.get_devices_hash()?),
        virtio_block_hash: hash(imports.get_virtio_block_hash()?),
        virtio_random_hash: hash(imports.get_virtio_random_hash()?),
        virtio_ethernet_hash: hash(imports.get_virtio_ethernet_hash()?),
        network_hash: hash(imports.get_network_hash()?),
        watchdog_hash: hash(imports.get_watchdog_hash()?),
        sigmastar_ethernet_hash: hash(imports.get_sigmastar_ethernet_hash()?),
        sigmastar_random_hash: hash(imports.get_sigmastar_random_hash()?),
        random_hash: hash(imports.get_random_hash()?),
        resolver: import(imports.get_resolver()),
        #[cfg(target_arch = "riscv64")]
        cheri: startup.flags & startup_flags::CHERI != 0,
        log: import(imports.get_log()),
        restartable: import(imports.get_restartable()),
        keeper: import(imports.get_keeper()),
        memory_status: import(imports.get_memory_status()),
        store: 0,
        temporary: 0,
        machine: import(imports.get_machine()),
        part: imports.get_part()?,
        account: process_slot::ACCOUNT,
        untyped,
        untyped_list,
    })
}

/// The checks hand out slots below this by hand; the runtime's slot
/// allocator has the rest.
const CHECK_SLOTS: usize = 1024;

/// The first untyped region of at least `2^bits` bytes.
fn untyped_at_least(info: &Env, bits: u8) -> usize {
    (info.untyped.start..info.untyped.end)
        .zip(&info.untyped_list)
        .find(|&(_, u)| u.size_bits >= bits && u.is_device == 0)
        .map(|(cptr, _)| cptr)
        .unwrap_or_else(|| panic!("no untyped region of 2^{bits} bytes"))
}

#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record.
    let startup = unsafe { startup::record(startup_record) };
    let env = env(startup).expect("check: bootstrap message");
    sap_rt::print::set_log(env.log);
    let mut resources = Resources::of(startup);
    resources.slots = env.empty.start + CHECK_SLOTS..env.empty.end;
    runtime::start(resources);
    // Before anything else allocates: it checks that the heap starts empty. It also makes
    // that as large as any check needs. As a heap doesn't shrink, those that compare the
    // memory in use would otherwise take its growth for something left behind.
    check_heap(&env);
    let has = |part| env.part == Part::All || env.part == part;
    if has(Part::Runtime) {
        Manager::with(&env, || check_runtime(&env));
    }
    if has(Part::Supervisor) {
        Manager::with(&env, || check_supervisor(&env));
    }
    if has(Part::Services) {
        check_services(env);
    }
    println!("all checks passed");
    sap_rt::exit(0)
}

/// Check the runtime, processes, channels and calls.
fn check_runtime(info: &Env) {
    check_addresses(info);
    check_slots(info);
    check_threads(info.cpus);
    check_timers(info);
    check_process(info);
    check_word_echo(info);
    check_echo_service(info);
    check_messages(info);
    check_capabilities(info);
    check_hostile();
    check_calls(info);
    measure_transfer(info);
    measure_calls(info);
    measure_methods(info);
    check_capnp();
}

/// Check what the supervisor does for components: starting and ending them, their channels,
/// and what is composed of several.
fn check_supervisor(info: &Env) {
    check_instances(info);
    check_opened(info);
    check_later(info);
    check_many_clients(info);
    check_supervisor_channel(info);
    check_compose(info);
    check_finish(info);
    check_log(info);
    check_restart(info);
    check_arguments(info);
}

/// Check the store, the launcher, disks and memory accounts, and attacks on all of it.
fn check_services(mut env: Env) {
    (env.store, env.temporary) = start_store(&env);
    Manager::with(&env, || check_store(&env));
    // These take most of check's memory, but not long.
    check_images(&env);
    check_launcher(&env);

    // With managers of their own.
    check_watchdog(&env);
    check_disk(&env);
    check_memory_of_devices(&env);
    check_random(&env);
    let connected = check_ethernet(&env);
    check_network(&env, connected);
    check_saved(&env);

    Manager::with(&env, || {
        check_accounts(&env);
        check_attacks(&env);
        #[cfg(target_arch = "riscv64")]
        check_cheri(&env);
    });
}

fn expect(what: &str, result: Result<(), Error>, wanted: Result<(), usize>) {
    let got = result.map_err(|e| e.0);
    if got != wanted {
        panic!("{what}: got {got:?}, wanted {wanted:?}");
    }
}
