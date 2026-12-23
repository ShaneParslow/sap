//! The driver of a virtio block device: serves one disk, whose registers,
//! interrupt and memory it gets as arguments, as a `BlockDevice`
//! (`interfaces/system/block.capnp`). `disk` talks to the device; this file is
//! the server around it.
//!
//! It does one call at a time, and waits for the device meanwhile. When the
//! device breaks, so does this program: its supervisor starts it again, which
//! resets the device.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

extern crate alloc;

mod disk;

/// Generated from the component schema of `virtio-block`
/// (`user/programs/<name>/<name>.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod virtio_block_capnp {
        include!(concat!(
            env!("OUT_DIR"),
            "/virtio-block/virtio_block_capnp.rs"
        ));
    }
}

use alloc::vec;

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::virtio_block_capnp::virtio_block_bootstrap;
use sap_interfaces::block_capnp::block_device as methods;
use sap_interfaces::rpc::block_device;
use sap_process::process_slot;
use sap_rpc::{Exception, Gives, Listener, MAX_CAPABILITIES, RETURN_WORDS, Request, Window};
use sap_rt::abi::object;
use sap_rt::channels::{Acceptor, MAX_ANSWER, Place, Room};
use sap_rt::runtime::{self, Memory, Resources};
use sap_rt::slots::{self, slot};
use sap_rt::{account, print, println, startup, untyped};

use disk::{BLOCK_SIZE, Disk, MAX_COUNT, Parts};

/// How many clients have a channel at once, and how many capabilities to the
/// disk each uses on its own: it is one disk, whichever it calls through.
const MAX_CHANNELS: usize = 4;
const MAX_OBJECTS: usize = 4;

/// The longest call on a channel, in words: a write of `MAX_COUNT` blocks, with
/// what a call has more around it.
const CALL_WORDS: usize = MAX_COUNT * BLOCK_SIZE / 8 + 32;

/// Where the channels are mapped: addresses nothing else here uses.
const CHANNELS: usize = 0x3c_0000_0000;

/// Where the heap grows.
const HEAP: core::ops::Range<usize> = 0x08_0000_0000..0x08_4000_0000;

#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record.
    let startup = unsafe { startup::record(startup_record) };
    let free = startup.free;
    runtime::start(Resources {
        cnode_radix: startup.cnode_radix,
        slots: free.start..free.end,
        memory: Memory::Account(process_slot::ACCOUNT),
        vspace: process_slot::VSPACE,
        heap: HEAP,
    });

    let segments = [startup::bootstrap(startup)];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let bootstrap = reader
        .get_root::<virtio_block_bootstrap::Reader>()
        .expect("virtio-block: bootstrap message");
    let import = |index| startup::import(startup, index).expect("virtio-block: no such import");
    print::set_log(import(bootstrap.get_log()));

    let (reply, notification) = new_objects();
    let disk = Disk::start(Parts {
        registers: import(bootstrap.get_registers()),
        interrupt: import(bootstrap.get_interrupt()),
        queue: import(bootstrap.get_queue()),
        buffer: import(bootstrap.get_buffer()),
        notification,
        timer_hz: startup.timer_hz,
    });
    let disk = disk.expect("virtio-block: start the device");
    let kind = if disk.is_read_only() {
        "read-only disk"
    } else {
        "disk"
    };
    println!("a {kind} of {} blocks of {BLOCK_SIZE} bytes", disk.count());

    let listener = Listener {
        endpoint: import(bootstrap.get_endpoint()),
        reply,
        space: process_slot::CNODE,
        // It has no objects to give.
        outgoing: 0,
        window: Window {
            space: process_slot::CNODE,
            first: slots::alloc_range(MAX_CAPABILITIES).expect("virtio-block: slots"),
            count: MAX_CAPABILITIES,
        },
    };
    serve(Service { disk }, &listener)
}

/// A reply object and a notification, from a page of the driver's account.
fn new_objects() -> (usize, usize) {
    let page = slots::alloc().expect("virtio-block: a slot");
    account::allocate(process_slot::ACCOUNT, 12, slot(page))
        .expect("virtio-block: a page of its account");

    let reply = slots::alloc().expect("virtio-block: a slot");
    untyped::retype(page, object::REPLY, 0, slot(reply), 1).expect("virtio-block: reply object");
    let notification = slots::alloc().expect("virtio-block: a slot");
    untyped::retype(page, object::NOTIFICATION, 0, slot(notification), 1)
        .expect("virtio-block: notification");
    (reply, notification)
}

/// Answer the calls that `listener` receives, by the kernel and on channels.
fn serve(mut service: Service, listener: &Listener) -> ! {
    let first = slots::alloc_range(Room::slots(MAX_CHANNELS)).expect("virtio-block: slots");
    let room = Room::new(first, CHANNELS, MAX_CHANNELS).expect("virtio-block: room for channels");
    let mut buffers = vec![[0; CALL_WORDS]; MAX_CHANNELS];
    let buffers = buffers.first_chunk_mut::<MAX_CHANNELS>().expect("as many");
    let mut objects = [[None; MAX_OBJECTS]; MAX_CHANNELS];
    let adopted = slots::alloc_range(Place::slots(MAX_CHANNELS, MAX_OBJECTS));
    let places = Place::each(buffers, &mut objects, adopted.expect("virtio-block: slots"));
    let mut acceptor = Acceptor::new(&room, places);
    let mut channels = [const { None }; MAX_CHANNELS];

    let mut answer = vec![0; MAX_ANSWER];
    let error = listener.run(
        &mut channels,
        &mut acceptor,
        &mut answer,
        |request, answer| block_device::serve(&mut service, request, answer),
    );
    panic!("virtio-block: receive: {error:?}");
}

/// The disk, as every client has it.
struct Service {
    disk: Disk,
}

impl Service {
    /// Check that a call is for blocks there are, and no more than one can have.
    fn check(&self, first: u64, count: usize) -> Result<(), Exception> {
        if count == 0 || count > MAX_COUNT {
            return Err(Exception::failed("no blocks, or more than a call may have"));
        }
        let end = first.checked_add(count as u64);
        if end.is_none_or(|end| end > self.disk.count()) {
            return Err(Exception::failed("blocks past the end"));
        }
        Ok(())
    }
}

impl block_device::Server for Service {
    fn info(
        &mut self,
        _: &Request,
        _: methods::info_params::Reader,
        mut results: methods::info_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        results.set_block_size(BLOCK_SIZE as u32);
        results.set_count(self.disk.count());
        results.set_max_count(MAX_COUNT as u32);
        results.set_read_only(self.disk.is_read_only());
        Ok(())
    }

    fn read(
        &mut self,
        request: &Request,
        params: methods::read_params::Reader,
        results: methods::read_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let count = params.get_count() as usize;
        self.check(params.get_first(), count)?;
        // The answer's own words, the results' pointer, and the blocks.
        let length = count * BLOCK_SIZE;
        if RETURN_WORDS + 1 + length / 8 > request.room {
            return Err(Exception::failed(
                "more blocks than the answer has room for",
            ));
        }

        let out = results.init_data(length as u32);
        self.disk.read(params.get_first(), out)
    }

    fn write(
        &mut self,
        _: &Request,
        params: methods::write_params::Reader,
        _: methods::write_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let data = params.get_data()?;
        if !data.len().is_multiple_of(BLOCK_SIZE) {
            return Err(Exception::failed("a part of a block"));
        }
        self.check(params.get_first(), data.len() / BLOCK_SIZE)?;
        self.disk.write(params.get_first(), data)
    }

    fn flush(
        &mut self,
        _: &Request,
        _: methods::flush_params::Reader,
        _: methods::flush_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        self.disk.flush()
    }
}
