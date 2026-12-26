//! Speaks TCP/IP for all programs (`interfaces/system/network.capnp`), over the machine's
//! first Ethernet device. The protocols are by the library `smoltcp`.
//!
//! - `link` is the device: the calls to its driver, none of which this waits for.
//! - `stack` is `smoltcp` over that, and the machine's address.
//! - `tcp` has the connections and listeners of clients, and `names` their questions for
//!   the addresses of names.
//! - `answers` answers their calls, each once there is something to say.
//!
//! One thread does it all: whenever a call, a frame or a point in time comes, it goes over
//! everything once (`Service::run`).
//!
//! TODO: take the driver again when it is started again, instead of ending with it: the
//! connections could go on.

#![no_std]
#![no_main]
#![feature(strict_provenance_lints)]
// Pointers come from `sap_sys::address::mapped`, never from integer casts.
#![deny(implicit_provenance_casts, integer_to_ptr_transmutes)]

extern crate alloc;

mod answers;
mod link;
mod names;
mod object;
mod stack;
mod tcp;

/// Generated from the component schema of `network`
/// (`user/programs/<name>/<name>.capnp`).
mod components {
    #[allow(clippy::all, dead_code)]
    pub mod network_capnp {
        include!(concat!(env!("OUT_DIR"), "/network/network_capnp.rs"));
    }
}

use alloc::vec;
use alloc::vec::Vec;

use capnp::message::{Reader, ReaderOptions, SegmentArray};
use components::network_capnp::network_bootstrap;
use sap_interfaces::methods as ordinals;
use sap_interfaces::network_capnp::{network, tcp_connection};
use sap_interfaces::rpc::{devices, ethernet_device, random};
use sap_interfaces::rpc::{
    network as network_calls, tcp_connection as connection_calls, tcp_listener as listener_calls,
};
use sap_process::process_slot;
use sap_random::Generator;
use sap_rpc::{
    Answer, Answered, Answers, Error, Exception, Give, Listener, MAX_CAPABILITIES,
    Object as Called, RETURN_WORDS, Request, Serve, Waiting, Window,
};
use sap_rt::abi::object as kernel_object;
use sap_rt::channels::{Acceptor, MAX_ANSWER, Room};
use sap_rt::objects::Pool;
use sap_rt::runtime::{self, Resources};
use sap_rt::slots::{self, OwnedSlot};
use sap_rt::timer::Alarm;
use sap_rt::{print, println, startup};
use smoltcp::time::Instant;
use smoltcp::wire::IpEndpoint;

use answers::{Ready, Results};
use link::Link;
use names::Names;
use object::Object;
use stack::{Clock, Stack};
use tcp::Tcp;

#[unsafe(no_mangle)]
fn sap_main(startup_record: usize, _: usize, _: usize) -> ! {
    // SAFETY: the loader started this process with its startup record.
    let startup = unsafe { startup::record(startup_record) };
    runtime::start(Resources::of(startup));

    let segments = [startup::bootstrap(startup)];
    let reader = Reader::new(SegmentArray::new(&segments), ReaderOptions::new());
    let bootstrap = reader
        .get_root::<network_bootstrap::Reader>()
        .expect("network: bootstrap message");
    let import = |index| startup::import(startup, index).expect("network: no such import");
    print::set_log(import(bootstrap.get_log()));

    // The driver's answers signal the notification that clients' channels do.
    let mut channels = Acceptor::new(sap_rpc::MAX_OBJECTS);
    let timer = channels.timer().expect("network: a timer");

    let device = device(import(bootstrap.get_devices())).expect("network: ask for the device");
    let place = slots::alloc_range(Room::slots(1)).expect("network: slots");
    let room = Room::new(place, 1).expect("network: room for a channel");
    let (mut buffer, mut words) = (vec![0; MAX_ANSWER + 32], vec![0; MAX_ANSWER + 32]);
    let clock = Clock::new(startup.timer_hz);
    let own = bootstrap.get_address().expect("network: its address");
    let own = own.to_str().expect("network: its address");
    let own = (!own.is_empty()).then(|| own.parse().expect("network: its address"));
    let online = match &device {
        Some(device) => {
            let asker = room.open_asker(0, device.number(), Window::NONE, &mut buffer);
            let mut asker = asker.expect("network: a channel to the device");
            let adopted = asker.adopt(Give::copy(device.number()), &mut words);
            let adopted = adopted.expect("network: the device");
            let (address, longest) = info(device).expect("network: what the device is");

            let mut link = Link::new(asker, adopted, longest);
            let random = random(import(bootstrap.get_random())).expect("network: a random key");
            let stack = Stack::new(&mut link, address, own, random, clock.now());
            Some(Online {
                link,
                stack,
                tcp: Tcp::default(),
                names: Names::default(),
                asking: Vec::new(),
            })
        }
        None => {
            println!("this machine has no Ethernet device");
            None
        }
    };

    let mut service = Service {
        online,
        ready: Ready::default(),
        replies: Pool::new(kernel_object::REPLY),
        clock,
        alarm: Alarm::new(timer.number()),
    };
    // It asks for its address.
    service.run();

    // A window for the capabilities in params, and slots for those that answers give.
    let own = slots::alloc_range(2 * MAX_CAPABILITIES).expect("network: slots");
    let listener = Listener {
        endpoint: import(bootstrap.get_endpoint()),
        reply: service.next_reply(),
        space: process_slot::CNODE,
        outgoing: own + MAX_CAPABILITIES,
        window: Window {
            space: process_slot::CNODE,
            first: own,
            count: MAX_CAPABILITIES,
        },
    };
    let mut answer = vec![0; MAX_ANSWER];
    let error = listener.run_with(&mut channels, &mut answer, &mut service);
    panic!("network: receive: {error:?}");
}

/// The first Ethernet device of the device manager at `devices`, if there is any.
fn device(devices: usize) -> Result<Option<OwnedSlot>, Error> {
    let mut words = [0; 64];
    let count = devices::Client(Called::new(devices)).ethernet_devices(&mut words, |_, _| ())?;
    if count.get()?.get_count() == 0 {
        return Ok(None);
    }

    let arrives = OwnedSlot::empty().expect("network: a slot");
    let mut devices = devices::Client(Called {
        capability: devices,
        window: Window {
            space: process_slot::CNODE,
            first: arrives.number(),
            count: 1,
        },
    });
    let reply = devices.ethernet_device(&mut words, |_, _| ())?;
    let device = reply.get()?.device_slot(&reply.capabilities());
    let device = device.and_then(OwnedSlot::take).ok_or(Error::Malformed)?;
    Ok(Some(device))
}

/// The address of `device`, and the length of its longest frame.
fn info(device: &OwnedSlot) -> Result<([u8; 6], usize), Error> {
    let mut words = [0; 64];
    let mut device = ethernet_device::Client(Called::new(device.number()));
    let info = device.info(&mut words, |_, _| ())?;
    let info = info.get()?;
    let address = info.get_address().map_err(|_| Error::Malformed)?;
    let address = address.try_into().map_err(|_| Error::Malformed)?;
    Ok((address, info.get_longest() as usize))
}

/// A generator of random bytes with a key from `source`.
fn random(source: usize) -> Result<Generator, Error> {
    let mut words = [0; 64];
    let mut source = random::Client(Called::new(source));
    let reply = source.bytes(&mut words, |mut params, _| params.set_count(32))?;
    let data = reply.get()?.get_data().map_err(|_| Error::Malformed)?;
    let key = data.try_into().map_err(|_| Error::Malformed)?;
    Ok(Generator::new(key))
}

/// The program, as `Listener::run_with` serves it.
struct Service<'b> {
    /// None without a device.
    online: Option<Online<'b>>,
    ready: Ready,
    replies: Pool,
    clock: Clock,
    /// For what is to happen at some time.
    alarm: Alarm,
}

/// What there is on a machine with an Ethernet device.
struct Online<'b> {
    link: Link<'b>,
    stack: Stack,
    tcp: Tcp,
    names: Names,
    /// The calls that wait for the machine's own address.
    asking: Vec<Waiting>,
}

impl Service<'_> {
    /// Go over everything that may have something new: the device, the sockets, and the
    /// calls that wait for them. Then set the alarm for what happens next by itself.
    fn run(&mut self) {
        let Some(online) = &mut self.online else {
            return;
        };
        let next = online.run(self.clock.now(), &mut self.ready);
        if let Some(next) = next {
            let set = self.alarm.signal_by(self.clock.time_of(next));
            set.expect("network: its timer");
        }
    }

    /// Note a call, to answer it once that can be. An exception is its answer.
    fn note(&mut self, request: &Request<'_>) -> Result<(), Exception> {
        let object = Object::from_badge(request.badge);
        let object = object.ok_or_else(|| Exception::failed("not an object"))?;
        let offline = || Exception::failed("this machine has no Ethernet device");
        let online = self.online.as_mut().ok_or_else(offline)?;
        let now = self.clock.now();

        let method = usize::from(request.method.ordinal);
        match (request.method.interface, object) {
            (network_calls::INTERFACE, Object::Network) => {
                online.network(method, request, now, &mut self.ready)
            }
            (connection_calls::INTERFACE, Object::Connection(number)) => {
                online.connection(number, method, request, now, &mut self.ready)
            }
            (listener_calls::INTERFACE, Object::Listener(number)) => {
                online.listener(number, method, request, now, &mut self.ready)
            }
            _ => Err(Exception::unimplemented()),
        }
    }
}

impl Online<'_> {
    /// `Service::run`: when something is next to happen by itself, if ever.
    fn run(&mut self, now: Instant, ready: &mut Ready) -> Option<Instant> {
        let Online {
            link,
            stack,
            tcp,
            names,
            asking,
        } = self;
        link.take().expect("network: the device's driver");
        stack.receive(link, now, |stack| tcp.frame_taken(stack));
        if stack.is_configured() {
            for waiting in asking.drain(..) {
                let addresses = stack.interface.ip_addrs().iter();
                let addresses = addresses.map(|address| address.address());
                ready.add(waiting, Results::Own(addresses.collect()));
            }
        }

        // What is sent may make room for what calls write, and that is sent too, until there
        // is nothing more.
        names.progress(stack, ready);
        tcp.progress(stack, now, ready);
        stack.send(link, now);
        tcp.progress(stack, now, ready);
        stack.send(link, now);
        link.ask().expect("network: the device's driver");

        // With a full link, `smoltcp` would go on at once, and can't: the next is when the
        // driver has taken something.
        let own = (!link.is_full()).then(|| stack.interface.poll_at(now, &stack.sockets));
        own.flatten().into_iter().chain(tcp.next()).min()
    }

    /// Note a call on `Network`.
    fn network(
        &mut self,
        method: usize,
        request: &Request<'_>,
        now: Instant,
        ready: &mut Ready,
    ) -> Result<(), Exception> {
        use ordinals::network as methods;

        let stack = &mut self.stack;
        match method {
            methods::ADDRESSES => self.asking.push(request.wait()),
            methods::CONNECT => {
                let params = request.params::<network::connect_params::Owned>()?;
                let to = IpEndpoint {
                    addr: tcp::address(params.get_address()?)?,
                    port: params.get_port(),
                };
                let wait = || request.wait();
                self.tcp.connect(stack, owner(request)?, to, now, wait)?;
            }
            methods::LISTEN => {
                let params = request.params::<network::listen_params::Owned>()?;
                let number = self.tcp.listen(stack, owner(request)?, params.get_port())?;
                ready.add(request.wait(), Results::Listening(number));
            }
            methods::RESOLVE => {
                let params = request.params::<network::resolve_params::Owned>()?;
                let name = params.get_name()?.to_str();
                let name = name.map_err(|_| Exception::failed("not a name"))?;
                self.names.ask(stack, name, || request.wait())?;
            }
            _ => return Err(Exception::unimplemented()),
        }
        Ok(())
    }

    /// Note a call on connection `number`.
    fn connection(
        &mut self,
        number: u64,
        method: usize,
        request: &Request<'_>,
        now: Instant,
        ready: &mut Ready,
    ) -> Result<(), Exception> {
        use ordinals::tcp_connection as methods;

        let (stack, wait) = (&mut self.stack, || request.wait());
        match method {
            methods::READ => {
                // Besides the bytes: the answer's own words, and the results' pointer.
                let room = request.room.saturating_sub(RETURN_WORDS + 1);
                self.tcp.read(number, room * size_of::<u64>(), wait)?;
            }
            methods::WRITE => {
                let params = request.params::<tcp_connection::write_params::Owned>()?;
                self.tcp.write(number, params.get_data()?, wait)?;
            }
            methods::END_WRITES => {
                self.tcp.end_writes(stack, number)?;
                ready.add(wait(), Results::WritesEnded);
            }
            methods::CLOSE => {
                self.tcp.close_connection(stack, number, now, ready)?;
                ready.add(wait(), Results::ConnectionClosed);
            }
            _ => return Err(Exception::unimplemented()),
        }
        Ok(())
    }

    /// Note a call on listener `number`.
    fn listener(
        &mut self,
        number: u64,
        method: usize,
        request: &Request<'_>,
        now: Instant,
        ready: &mut Ready,
    ) -> Result<(), Exception> {
        use ordinals::tcp_listener as methods;

        match method {
            methods::ACCEPT => self.tcp.accept(number, || request.wait())?,
            methods::CLOSE => {
                self.tcp
                    .close_listener(&mut self.stack, number, now, ready)?;
                ready.add(request.wait(), Results::ListenerClosed);
            }
            _ => return Err(Exception::unimplemented()),
        }
        Ok(())
    }
}

/// The client that is to have what `request` asks for, until its channel ends.
fn owner(request: &Request<'_>) -> Result<u64, Exception> {
    let reason = "connections are for clients with a channel";
    request.client().ok_or_else(|| Exception::failed(reason))
}

impl Serve for Service<'_> {
    fn call(&mut self, request: &Request<'_>, answer: Answer<'_>) -> Answered {
        match self.note(request) {
            Ok(()) => {
                self.run();
                answer.postponed()
            }
            Err(exception) => answer.exception(&exception),
        }
    }

    /// The driver answered, or it is time for something.
    fn signalled(&mut self) {
        self.run();
    }

    fn sleeps(&mut self) -> bool {
        match &mut self.online {
            Some(online) => online.link.sleeps(),
            None => true,
        }
    }

    fn woke(&mut self, signals: u64) {
        if let Some(online) = &mut self.online {
            online.link.woke(signals);
        }
    }

    fn has_answers(&self) -> bool {
        !self.ready.is_empty()
    }

    fn answer_waiting(&mut self, answers: &mut Answers<'_, '_, '_>) {
        self.ready.give(answers, &mut self.replies);
    }

    fn client_ended(&mut self, badge: u64) {
        self.ready.client_ended(badge);
        if let Some(online) = &mut self.online {
            let (stack, now) = (&mut online.stack, self.clock.now());
            online
                .asking
                .retain(|waiting| waiting.client() != Some(badge));
            online.names.client_ended(stack, badge);
            online.tcp.client_ended(stack, badge, now, &mut self.ready);
            self.run();
        }
    }

    fn next_reply(&mut self) -> usize {
        self.replies.take().expect("network: a reply object")
    }
}
