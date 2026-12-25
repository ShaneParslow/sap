//! The machine's watchdog (`interfaces/system/watchdog.capnp`), if it has one. That it waits
//! as long as it is asked to, all of check shows, which takes longer than it does by itself.
//! That it then resets the machine can't be checked from here.

use sap_rpc::Kind;
use sap_rt::println;

use crate::Env;
use crate::manager::Manager;
use crate::store::is_refused;

pub fn check_watchdog(info: &Env) {
    let manager = Manager::start(info);
    let count = manager.watchdogs();
    let none = manager.watchdog(count);
    assert!(is_refused(none, Kind::Failed), "one more than there are");
    manager.stop();

    match count {
        0 => println!("this machine has no watchdog"),
        _ => println!("the machine's watchdog waits as long as it is asked to"),
    }
}
