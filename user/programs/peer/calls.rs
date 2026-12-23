//! A server of `Calls` (`interfaces/test/calls.capnp`), whose methods check
//! what a call can carry.

use sap_channel::signal;
use sap_interfaces::calls_capnp;
use sap_interfaces::calls_capnp::calls::{
    add_params, add_results, fail_params, fail_results, next_params, next_results, reverse_params,
    reverse_results, stop_params, stop_results, store_params, store_results, swap_params,
    swap_results, take_params, take_results, who_am_i_params, who_am_i_results, who_is_params,
    who_is_results,
};
use sap_interfaces::rpc::calls::{self, Server};
use sap_interfaces::rpc::log;
use sap_process::{channel as channel_end, parent, process_slot};
use sap_rpc::{
    ClientChannel, Exception, Give, Gives, Listener, MAX_CAPABILITIES, NoChannels, Objects,
    Request, Sent, Stash, Window, label,
};
use sap_rt::channels::{Acceptor, Place, Room};
use sap_rt::slots::slot;
use sap_rt::{endpoint, tcb};

use crate::channels::{LANDING, channel, long_buffers};
use crate::{Peer, reply_object};

/// The longest text `reverse` takes, in bytes.
const LONGEST: usize = 1800;

/// Room for an answer, in words: at most half the ring of the channel, which
/// has one data page.
const ANSWER_WORDS: usize = 250;

/// Room for a call that comes through the channel, in words.
const CALL_WORDS: usize = 1000;

/// Where channels opened to it, or by it, are mapped: addresses nothing else
/// here uses.
const CHANNELS: usize = 0x3c_0000_0000;

struct Service {
    /// The slot for what `store` keeps.
    kept: usize,
    stopped: bool,
}

pub fn serve(peer: Peer) {
    let listener = Listener {
        endpoint: peer.endpoint,
        reply: peer.reply,
        space: process_slot::CNODE,
        outgoing: 0,
        window: Window {
            space: process_slot::CNODE,
            first: peer.free + LANDING + MAX_CAPABILITIES,
            count: MAX_CAPABILITIES,
        },
    };
    let mut service = Service {
        kept: peer.free,
        stopped: false,
    };

    // The parent calls through the channel too, with the same badge.
    let bound = tcb::bind_notification(process_slot::TCB, peer.notification);
    bound.expect("peer: bind the notification");
    let [buffer, answer] = long_buffers();
    let mut clients = [Some(ClientChannel {
        badge: calls_capnp::BADGE as usize,
        channel: channel(peer, &mut buffer[..CALL_WORDS]),
        object: Some(calls_capnp::BADGE as usize),
        objects: Objects::none(),
        hang_up: signal::HANG_UP,
    })];

    let answer = &mut answer[..ANSWER_WORDS];
    listener.run(&mut clients, &mut NoChannels, answer, |request, answer| {
        // Whoever asked it to stop has its answer.
        if service.stopped {
            sap_rt::exit(0);
        }
        calls::serve(&mut service, request, answer)
    });
}

/// As a component, for clients that open channels, `PLACES` of them at once.
pub fn serve_opened(peer: Peer) {
    const PLACES: usize = 2;
    /// How many objects each client uses at once.
    const OBJECTS: usize = 4;
    let kept = peer.free;
    let reply = reply_object(kept + 1);
    let window = Window {
        space: process_slot::CNODE,
        first: reply + 1,
        count: MAX_CAPABILITIES,
    };
    let outgoing = window.first + window.count;
    let adopted = outgoing + MAX_CAPABILITIES;
    let channels = adopted + Place::slots(PLACES, OBJECTS);
    let listener = Listener {
        endpoint: peer.endpoint,
        reply,
        space: process_slot::CNODE,
        outgoing,
        window,
    };
    let mut service = Service {
        kept,
        stopped: false,
    };

    let room = Room::new(channels, CHANNELS, PLACES).expect("peer: room for channels");
    let [buffer, answer] = long_buffers();
    let (buffers, _) = buffer.as_chunks_mut::<CALL_WORDS>();
    let buffers = buffers.first_chunk_mut::<PLACES>().expect("one each");
    let mut objects = [[None; OBJECTS]; PLACES];
    let places = Place::each(buffers, &mut objects, adopted);
    let mut acceptor = Acceptor::new(&room, places);
    let mut clients = [const { None }; PLACES];

    let answer = &mut answer[..ANSWER_WORDS];
    listener.run(&mut clients, &mut acceptor, answer, |request, answer| {
        // Whoever asked it to stop has its answer. It fails, to be restarted.
        if service.stopped {
            sap_rt::exit(1);
        }
        calls::serve(&mut service, request, answer)
    });
}

/// As a component: accept every channel a client opens, and then ignore it, even
/// when the client is gone. Fails at any other call.
pub fn keep_channels(peer: Peer) {
    let reply = reply_object(peer.free);
    let mut ends = reply + 1;
    loop {
        endpoint::set_receive_window(slot(0), 0);
        let message = endpoint::recv(peer.endpoint, reply, &mut []).expect("peer: receive");

        if message.info.label() != label::IN_RING {
            sap_rt::exit(1);
        }

        let give_end = parent::ACCEPT_CHANNEL;
        endpoint::set_receive_window(slot(ends), channel_end::CAPABILITIES);
        endpoint::call(
            process_slot::PARENT,
            give_end,
            &[message.badge],
            &[],
            &mut [],
        )
        .expect("peer: accept a channel");
        ends += channel_end::CAPABILITIES;
        let _ = endpoint::reply(reply, label::IN_RING, &[], &[]);
    }
}

/// Open a channel to the server `peer.endpoint` calls, and exit with it open;
/// with 1 if there is none.
pub fn open_and_exit(peer: Peer) {
    let room = Room::new(peer.free, CHANNELS, 1).expect("peer: room for a channel");
    let mut buffer = [0; 8];
    let opened = room.open(0, peer.endpoint, &mut buffer);
    sap_rt::exit(opened.is_err() as usize)
}

/// Open a channel to the log, write a line and wait, so that the log knows
/// this client, then one much longer than a kernel call without waiting.
pub fn write_to_log(peer: Peer) {
    let room = Room::new(peer.free, CHANNELS, 1).expect("peer: room for a channel");
    let [buffer, words] = long_buffers();
    let Ok(opened) = room.open(0, peer.endpoint, buffer) else {
        sap_rt::exit(1);
    };
    let mut connection = opened.connect(Window::NONE, Stash::none());
    let object = connection.adopt(Give::copy(peer.endpoint), words);
    let object = object.expect("peer: its capability to the log");
    let mut log = log::Client(connection.object(&object));

    let written = log.write(words, |mut params, _| params.set_text("peer: opened\n"));
    written.map(drop).expect("peer: write");
    let line = [b'.'; 1500];
    let line = core::str::from_utf8(&line).expect("peer: ASCII");
    let started = log.start_write(words, |params, _| {
        let mut text = params.init_text(line.len() as u32 + 1);
        text.push_str(line);
        text.push_str("\n");
    });
    started.map(drop).expect("peer: start a write");
    // Its end is this process's: nothing closes the channel.
    core::mem::forget(connection);
    core::mem::forget(room);
}

impl Server for Service {
    fn add(
        &mut self,
        _: &Request,
        params: add_params::Reader,
        mut results: add_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        results.set_sum(u64::from(params.get_a()) + u64::from(params.get_b()));
        Ok(())
    }

    fn reverse(
        &mut self,
        _: &Request,
        params: reverse_params::Reader,
        results: reverse_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let text = params.get_text()?.to_str()?;
        if text.len() > LONGEST {
            return Err(Exception::failed("too long"));
        }
        let mut reversed = results.init_text(text.len() as u32);
        for c in text.chars().rev() {
            reversed.push_str(c.encode_utf8(&mut [0; 4]));
        }
        Ok(())
    }

    fn store(
        &mut self,
        request: &Request,
        params: store_params::Reader,
        _: store_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let given = params.capability_slot(&request.capabilities());
        let given = given.ok_or_else(|| Exception::failed("no capability"))?;
        let _ = slot(self.kept).delete();
        slot(self.kept)
            .move_from(slot(given))
            .map_err(|_| Exception::failed("couldn't keep it"))
    }

    fn take(
        &mut self,
        _: &Request,
        _: take_params::Reader,
        mut results: take_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        if slot(self.kept).identify().is_err() {
            return Err(Exception::failed("nothing stored"));
        }
        results.give_capability(gives, Give::moved(self.kept));
        Ok(())
    }

    fn swap(
        &mut self,
        request: &Request,
        params: swap_params::Reader,
        mut results: swap_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        // One that is missing stays missing.
        let given = request.capabilities();
        if let Some(second) = params.second_slot(&given) {
            results.give_first(gives, Give::moved(second));
        }
        if let Some(first) = params.first_slot(&given) {
            results.give_second(gives, Give::copy(first));
        }
        Ok(())
    }

    fn fail(
        &mut self,
        _: &Request,
        params: fail_params::Reader,
        _: fail_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        Err(Exception::failed(params.get_reason()?.to_str()?))
    }

    fn who_am_i(
        &mut self,
        request: &Request,
        _: who_am_i_params::Reader,
        mut results: who_am_i_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        results.set_badge(request.badge as u64);
        Ok(())
    }

    fn next(
        &mut self,
        request: &Request,
        _: next_params::Reader,
        mut results: next_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        results.give_calls(gives, Sent::object(request.badge + 1));
        Ok(())
    }

    fn who_is(
        &mut self,
        request: &Request,
        params: who_is_params::Reader,
        mut results: who_is_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let badge = params.calls_own(&request.capabilities());
        let badge = badge.ok_or_else(|| Exception::failed("not one of mine"))?;
        results.set_badge(badge as u64);
        Ok(())
    }

    fn stop(
        &mut self,
        _: &Request,
        _: stop_params::Reader,
        _: stop_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        self.stopped = true;
        Ok(())
    }
}
