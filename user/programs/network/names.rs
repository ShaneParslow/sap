//! The questions to the network's name servers (`Network.resolve`), and the calls that wait
//! for the answers.

use alloc::vec::Vec;

use sap_rpc::{Exception, Waiting};
use smoltcp::socket::dns::{GetQueryResultError, QueryHandle, Socket};
use smoltcp::wire::DnsQueryType;

use crate::answers::{Ready, Results};
use crate::stack::Stack;

/// The questions that aren't answered yet.
#[derive(Default)]
pub struct Names(Vec<(QueryHandle, Waiting)>);

impl Names {
    /// Ask for the addresses of `name`. A machine that isn't on a network yet knows no
    /// servers, and finds none.
    pub fn ask(
        &mut self,
        stack: &mut Stack,
        name: &str,
        wait: impl FnOnce() -> Waiting,
    ) -> Result<(), Exception> {
        let socket = stack.sockets.get_mut::<Socket>(stack.names);
        let query = socket.start_query(stack.interface.context(), name, DnsQueryType::A);
        let query = query.map_err(|_| Exception::failed("not a name"))?;
        self.0.push((query, wait()));
        Ok(())
    }

    /// Answer the calls that can be.
    pub fn progress(&mut self, stack: &mut Stack, ready: &mut Ready) {
        let socket = stack.sockets.get_mut::<Socket>(stack.names);
        for (query, waiting) in core::mem::take(&mut self.0) {
            let results = match socket.get_query_result(query) {
                Err(GetQueryResultError::Pending) => {
                    self.0.push((query, waiting));
                    continue;
                }
                Ok(addresses) if !addresses.is_empty() => Results::Named(addresses.to_vec()),
                Ok(_) | Err(GetQueryResultError::Failed) => {
                    Results::Failed(Exception::failed("no address is known for this name"))
                }
            };
            ready.add(waiting, results);
        }
    }

    /// Client `badge` is gone, and doesn't need its answers.
    pub fn client_ended(&mut self, stack: &mut Stack, badge: u64) {
        let socket = stack.sockets.get_mut::<Socket>(stack.names);
        let own = self
            .0
            .extract_if(.., |(_, waiting)| waiting.client() == Some(badge));
        for (query, _) in own {
            socket.cancel_query(query);
        }
    }
}
