//! Turning the machine off (`Power` in `interfaces/system/power.capnp`), for whoever the
//! boot request grants it to. The machine goes off when the supervisor exits, as the root
//! task sees to.

use sap_interfaces::power_capnp::power::{turn_off_params, turn_off_results};
use sap_interfaces::rpc;
use sap_rpc::{Exception, Gives, Request};
use sap_rt::{exit, println};

use crate::compose::Scope;
use crate::objects::new_badged;
use crate::supervisor::{CLIENT_RIGHTS, POWER_BADGE, StartError, Supervisor};

/// How the machine is turned off: the index in the badge of a capability to do it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum How {
    /// Once everything that runs has ended in good order (`crate::finish`).
    InOrder,
    /// Without waiting for anything.
    AtOnce,
}

impl How {
    /// The one with `index`.
    pub fn from_index(index: usize) -> Option<How> {
        let all = [How::InOrder, How::AtOnce];
        all.into_iter().find(|&how| how as usize == index)
    }
}

/// The right to turn the machine off, for one call.
pub struct Power<'a> {
    pub supervisor: &'a mut Supervisor,
    pub how: How,
}

impl rpc::power::Server for Power<'_> {
    fn turn_off(
        &mut self,
        _: &Request<'_>,
        _: turn_off_params::Reader<'_>,
        _: turn_off_results::Builder<'_>,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        match self.how {
            How::InOrder => {
                println!("supervisor: turning off, once everything has ended");
                self.supervisor.finish(Scope::Root);
                Ok(())
            }
            How::AtOnce => {
                println!("supervisor: turning off at once");
                exit(0)
            }
        }
    }
}

impl Supervisor {
    /// A capability to turn the machine off, for the supervisor to hold.
    pub fn power(&self, how: How) -> Result<usize, StartError> {
        new_badged(self.endpoint, CLIENT_RIGHTS, POWER_BADGE + how as u64)
    }
}
