//! What calls are answered with. Every call is answered later (`sap_rpc::Waiting`), if only
//! as soon as the listener asks: so there is one way for those that wait for the network and
//! those that don't.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use sap_interfaces::network_capnp::{network, tcp_connection, tcp_listener};
use sap_rpc::{Answer, Answered, Answers, Exception, Sent, Waiting};
use sap_rt::objects::Pool;
use smoltcp::wire::{IpAddress, IpEndpoint};

use crate::object::Object;

/// The results of a call.
pub enum Results {
    /// Of `Network.addresses`, and of `resolve`.
    Own(Vec<IpAddress>),
    Named(Vec<IpAddress>),
    /// The connection or listener with this number.
    Connected(u64),
    Listening(u64),
    /// And who connected, if they are still there.
    Accepted(u64, Option<IpEndpoint>),
    Read(Vec<u8>),
    /// Nothing, of the method that says it.
    Written,
    WritesEnded,
    ConnectionClosed,
    ListenerClosed,
    Failed(Exception),
}

/// The calls to answer, in order.
#[derive(Default)]
pub struct Ready(VecDeque<(Waiting, Results)>);

impl Ready {
    pub fn add(&mut self, waiting: Waiting, results: Results) {
        self.0.push_back((waiting, results));
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Client `badge` is gone. What was made for it alone is found by its owner.
    pub fn client_ended(&mut self, badge: u64) {
        self.0
            .retain(|(waiting, _)| waiting.client() != Some(badge));
    }

    /// Answer all whose clients have room.
    pub fn give(&mut self, answers: &mut Answers<'_, '_, '_>, replies: &mut Pool) {
        for _ in 0..self.0.len() {
            let Some((waiting, results)) = self.0.pop_front() else {
                return;
            };
            match answers.give(waiting, |answer| write(answer, &results)) {
                Ok(Some(reply)) => replies.give_back(reply),
                Ok(None) => {}
                Err(waiting) => self.0.push_back((waiting, results)),
            }
        }
    }
}

/// The bytes of `address`.
fn bytes(address: &IpAddress) -> [u8; 4] {
    match address {
        IpAddress::Ipv4(address) => address.octets(),
    }
}

fn write(answer: Answer<'_>, results: &Results) -> Answered {
    match results {
        Results::Own(addresses) => {
            answer.results::<network::addresses_results::Owned>(|results, _| {
                write_addresses(results.init_addresses(addresses.len() as u32), addresses);
                Ok(())
            })
        }
        Results::Named(addresses) => {
            answer.results::<network::resolve_results::Owned>(|results, _| {
                write_addresses(results.init_addresses(addresses.len() as u32), addresses);
                Ok(())
            })
        }
        Results::Connected(number) => {
            answer.results::<network::connect_results::Owned>(|mut results, gives| {
                let object = Object::Connection(*number);
                results.give_connection(gives, Sent::object(object.badge()));
                Ok(())
            })
        }
        Results::Listening(number) => {
            answer.results::<network::listen_results::Owned>(|mut results, gives| {
                let object = Object::Listener(*number);
                results.give_listener(gives, Sent::object(object.badge()));
                Ok(())
            })
        }
        Results::Accepted(number, from) => {
            answer.results::<tcp_listener::accept_results::Owned>(|mut results, gives| {
                let object = Object::Connection(*number);
                results.give_connection(gives, Sent::object(object.badge()));
                if let Some(from) = from {
                    results.set_address(&bytes(&from.addr));
                    results.set_port(from.port);
                }
                Ok(())
            })
        }
        Results::Read(data) => {
            answer.results::<tcp_connection::read_results::Owned>(|mut results, _| {
                results.set_data(data);
                Ok(())
            })
        }
        Results::Written => answer.results::<tcp_connection::write_results::Owned>(|_, _| Ok(())),
        Results::WritesEnded => {
            answer.results::<tcp_connection::end_writes_results::Owned>(|_, _| Ok(()))
        }
        Results::ConnectionClosed => {
            answer.results::<tcp_connection::close_results::Owned>(|_, _| Ok(()))
        }
        Results::ListenerClosed => {
            answer.results::<tcp_listener::close_results::Owned>(|_, _| Ok(()))
        }
        Results::Failed(exception) => answer.exception(exception),
    }
}

fn write_addresses(mut list: capnp::data_list::Builder<'_>, addresses: &[IpAddress]) {
    for (i, address) in addresses.iter().enumerate() {
        list.set(i as u32, &bytes(address));
    }
}
