//! A server of `Calls` (`interfaces/test/calls.capnp`), whose methods check
//! what a call can carry.

use sap_channel::signal;
use sap_interfaces::calls_capnp;
use sap_interfaces::calls_capnp::calls::{
    add_params, add_results, fail_params, fail_results, reverse_params, reverse_results,
    stop_params, stop_results, store_params, store_results, swap_params, swap_results, take_params,
    take_results, who_am_i_params, who_am_i_results,
};
use sap_interfaces::rpc::calls::{self, Server};
use sap_process::process_slot;
use sap_rpc::{ClientChannel, Exception, Give, Gives, Listener, MAX_CAPABILITIES, Request, Window};
use sap_rt::cnode::SlotRef;
use sap_rt::tcb;

use crate::Peer;
use crate::channels::{LANDING, channel, long_buffers};

/// The longest text `reverse` takes, in bytes.
const LONGEST: usize = 1800;

/// Room for an answer, in words: at most half the ring of the channel, which
/// has one data page.
const ANSWER_WORDS: usize = 250;

/// Room for a call that comes through the channel, in words.
const CALL_WORDS: usize = 1000;

/// A slot of this process.
fn slot(index: usize) -> SlotRef {
    SlotRef::new(process_slot::CNODE, index)
}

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
        hang_up: signal::HANG_UP,
    })];

    let answer = &mut answer[..ANSWER_WORDS];
    listener.run(&mut clients, answer, |request, answer| {
        // Whoever asked it to stop has its answer.
        if service.stopped {
            sap_rt::exit(0);
        }
        calls::serve(&mut service, request, answer)
    });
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
