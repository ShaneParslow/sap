//! A server of `Calls` (`interfaces/test/calls.capnp`) that calls others to answer: the
//! objects it is given, and one of another machine's that it has from the start. The
//! checks of the bridge give it objects of a Linux program's (`~/src/sap-linux`).

use sap_interfaces::calls_capnp::calls::{
    add_params, add_results, fail_params, fail_results, next_params, next_results, reverse_params,
    reverse_results, stop_params, stop_results, store_params, store_results, swap_params,
    swap_results, take_params, take_results, who_am_i_params, who_am_i_results, who_is_params,
    who_is_results,
};
use sap_interfaces::rpc::calls::{self, Client, Server};
use sap_process::{Startup, process_slot};
use sap_rpc::{
    Error, Exception, Give, Gives, Kind, MAX_CAPABILITIES, Object, Request, Sent, Window,
};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::slots::{self, OwnedSlot};

use crate::Peer;
use crate::calls::{serve_clients, start_runtime};

struct Others {
    /// The other machine's object.
    remote: usize,
    /// What `store` was given.
    kept: Option<OwnedSlot>,
    /// Where capabilities arrive in results.
    window: Window,
}

/// Serve, with `remote` as the other machine's object.
pub fn serve(peer: Peer, startup: &'static Startup, remote: usize) {
    start_runtime(startup);
    let mut others = Others {
        remote,
        kept: None,
        window: Window {
            space: process_slot::CNODE,
            first: slots::alloc_range(MAX_CAPABILITIES).expect("peer: slots"),
            count: MAX_CAPABILITIES,
        },
    };
    serve_clients(peer, |request, answer| {
        calls::serve(&mut others, request, answer)
    });
}

impl Others {
    /// The object at `capability`, to call it.
    fn object(&self, capability: usize) -> Client<Object> {
        Client(Object {
            capability,
            window: self.window,
        })
    }

    /// What `store` was given.
    fn kept(&self) -> Result<usize, Exception> {
        let kept = self.kept.as_ref().map(OwnedSlot::number);
        kept.ok_or_else(|| Exception::failed("nothing stored"))
    }
}

/// A capability that was given, to give back: an object of this server's with badge `own`,
/// or whatever arrived in slot `arrived`.
fn returned(own: Option<usize>, arrived: Option<usize>) -> Option<Sent> {
    let arrived = arrived.map(|arrived| Give::copy(arrived).into());
    own.map(Sent::object).or(arrived)
}

/// What a call that failed says to the caller of this one.
fn passed_on(error: Error) -> Exception {
    match error {
        Error::Exception(exception) => exception,
        _ => Exception::new(Kind::Disconnected, "the object is gone"),
    }
}

impl Server for Others {
    /// What the other machine's object adds up.
    fn add(
        &mut self,
        _: &Request,
        params: add_params::Reader,
        mut results: add_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let mut words = [0; MAX_MESSAGE_LENGTH];
        let added = self
            .object(self.remote)
            .add(&mut words, |mut to_add, _| {
                to_add.set_a(params.get_a());
                to_add.set_b(params.get_b());
            })
            .map_err(passed_on)?;
        results.set_sum(added.get().map_err(passed_on)?.get_sum());
        Ok(())
    }

    /// The text, reversed by what `store` was given, so that it is as it was again.
    fn reverse(
        &mut self,
        _: &Request,
        params: reverse_params::Reader,
        mut results: reverse_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let text = params.get_text()?;
        let mut words = [0; MAX_MESSAGE_LENGTH];
        let reversed = self
            .object(self.kept()?)
            .reverse(&mut words, |mut to_reverse, _| to_reverse.set_text(text))
            .map_err(passed_on)?;
        let text = reversed.get().map_err(passed_on)?.get_text()?.to_str()?;
        let mut back = results.reborrow().init_text(text.len() as u32);
        for c in text.chars().rev() {
            back.push_str(c.encode_utf8(&mut [0; 4]));
        }
        Ok(())
    }

    /// Keep the capability, in place of the last. Without one, keep none.
    fn store(
        &mut self,
        request: &Request,
        params: store_params::Reader,
        _: store_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let given = params.capability_slot(&request.capabilities());
        self.kept = given.and_then(OwnedSlot::take);
        Ok(())
    }

    /// A copy of what is kept; without that, the other machine's object.
    fn take(
        &mut self,
        _: &Request,
        _: take_params::Reader,
        mut results: take_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        let given = self.kept().unwrap_or(self.remote);
        results.give_capability(gives, Give::copy(given));
        Ok(())
    }

    fn swap(
        &mut self,
        request: &Request,
        params: swap_params::Reader,
        mut results: swap_results::Builder,
        gives: &mut Gives,
    ) -> Result<(), Exception> {
        let given = request.capabilities();
        let second = returned(params.second_own(&given), params.second_slot(&given));
        if let Some(second) = second {
            results.give_first(gives, second);
        }
        let first = returned(params.first_own(&given), params.first_slot(&given));
        if let Some(first) = first {
            results.give_second(gives, first);
        }
        Ok(())
    }

    /// As what is kept fails.
    fn fail(
        &mut self,
        _: &Request,
        params: fail_params::Reader,
        _: fail_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let reason = params.get_reason()?;
        let mut words = [0; MAX_MESSAGE_LENGTH];
        let failed = self
            .object(self.kept()?)
            .fail(&mut words, |mut params, _| params.set_reason(reason));
        failed.map(drop).map_err(passed_on)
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

    /// Its badge, or what it says itself if it is another's.
    fn who_is(
        &mut self,
        request: &Request,
        params: who_is_params::Reader,
        mut results: who_is_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        let given = request.capabilities();
        if let Some(badge) = params.calls_own(&given) {
            results.set_badge(badge as u64);
            return Ok(());
        }

        let object = params.calls_slot(&given);
        let object = object.ok_or_else(|| Exception::failed("no capability"))?;
        let mut words = [0; MAX_MESSAGE_LENGTH];
        let said = self
            .object(object)
            .who_am_i(&mut words, |_, _| ())
            .map_err(passed_on)?;
        results.set_badge(said.get().map_err(passed_on)?.get_badge());
        Ok(())
    }

    fn stop(
        &mut self,
        _: &Request,
        _: stop_params::Reader,
        _: stop_results::Builder,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        Err(Exception::unimplemented())
    }
}
