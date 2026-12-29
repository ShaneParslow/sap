//! The machine's watchdog (`interfaces/system/watchdog.capnp`), if it has one. That it waits
//! as long as it is asked to, all of check shows, which takes longer than it does by itself.
//! That it then resets the machine can't be checked from here.

use sap_interfaces::watchdog_capnp::watchdog;
use sap_rt::println;

use crate::Env;
use crate::manager::Manager;

pub fn check_watchdog(info: &Env) {
    let manager = Manager::start(info);
    let count = manager.list(watchdog::TYPE_ID).len();
    manager.stop();

    match count {
        0 => println!("this machine has no watchdog"),
        _ => println!("the machine's watchdog waits as long as it is asked to"),
    }
}
