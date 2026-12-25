//! Turning the machine off, or starting it again (`Power` in
//! `interfaces/system/power.capnp`), for whoever the boot request grants it to. That happens
//! when the supervisor exits, as the root task sees to.

use sap_interfaces::power_capnp::power as methods;
use sap_interfaces::rpc;
use sap_rpc::{Exception, Gives, Request};
use sap_rt::println;

use crate::compose::Scope;
use crate::objects::new_badged;
use crate::supervisor::{CLIENT_RIGHTS, POWER_BADGE, StartError, Supervisor};

/// How what runs is ended before the machine is turned off or starts again: the index in the
/// badge of a capability to do it.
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

/// The right to turn the machine off or start it again, for one call.
pub struct Power<'a> {
    pub supervisor: &'a mut Supervisor,
    pub how: How,
}

impl Power<'_> {
    /// End everything, and then start the machine again if `restarts`, or else turn it off.
    /// The last one who asks decides which.
    fn end(&mut self, restarts: bool) {
        self.supervisor.restarts = restarts;
        let what = match restarts {
            true => "restarting",
            false => "turning off",
        };
        match self.how {
            How::InOrder => {
                println!("supervisor: {what}, once everything has ended");
                self.supervisor.finish(Scope::Root);
            }
            How::AtOnce => {
                println!("supervisor: {what} at once");
                self.supervisor.exit()
            }
        }
    }
}

impl rpc::power::Server for Power<'_> {
    fn turn_off(
        &mut self,
        _: &Request<'_>,
        _: methods::turn_off_params::Reader<'_>,
        _: methods::turn_off_results::Builder<'_>,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        self.end(false);
        Ok(())
    }

    fn restart(
        &mut self,
        _: &Request<'_>,
        _: methods::restart_params::Reader<'_>,
        _: methods::restart_results::Builder<'_>,
        _: &mut Gives,
    ) -> Result<(), Exception> {
        self.end(true);
        Ok(())
    }
}

impl Supervisor {
    /// A capability to turn the machine off or start it again, for the supervisor to hold.
    pub fn power(&self, how: How) -> Result<usize, StartError> {
        new_badged(self.endpoint, CLIENT_RIGHTS, POWER_BADGE + how as u64)
    }
}
