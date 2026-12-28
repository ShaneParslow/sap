//! Several CPUs at once: threads that run, talk to each other and are stopped, moved and
//! deleted on others than this one, and what they use taken away from them meanwhile.
//!
//! Each test uses all the machine's CPUs, one after another, or none if there is only this
//! one (`SAP_QEMU_CPUS` gives QEMU more).

use core::hint::spin_loop;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use sap_rt::abi::root_task::BootInfo;
use sap_rt::abi::{error, fault, object, reg, rights, root_task};
use sap_rt::address::mapped;
use sap_rt::endpoint::{self, Give};
use sap_rt::{notification, println, sys, tcb, vspace};

use crate::support::{
    AUDIT, CNODE, Entry, SPAWN_SLOTS, TCB, addresses, fails, make, make_many, map_data, map_table,
    ok, slot, spawn_with, try_retype, untyped_at_least,
};

/// How often each test does what it does, fewer times under the audit.
const ROUNDS: usize = if AUDIT { 20 } else { 200 };

/// How many messages or signals go back and forth between two CPUs.
const EXCHANGES: usize = if AUDIT { 50 } else { 5000 };

/// Counted by the threads on other CPUs, so that this one sees them run.
static COUNT: AtomicUsize = AtomicUsize::new(0);
static OTHER_COUNT: AtomicUsize = AtomicUsize::new(0);

/// All the tests.
pub fn several(info: &BootInfo) {
    let place = Place {
        cpus: info.cpus,
        hz: info.timer_hz,
        parent: untyped_at_least(info, 18),
        slots: info.empty.start + 48,
    };
    let beyond = tcb::set_cpu(TCB, 0);
    fails("move this thread", beyond, error::ILLEGAL_OPERATION);
    if info.cpus == 1 {
        println!("one CPU, so nothing to see of others");
        return;
    }

    running(&place);
    in_system_calls(&place);
    calls(&place);
    signals(&place);
    signals_after_revoking(&place);
    pages_taken_away(&place);
    spaces_taken_away(&place);
    println!("threads on {} CPUs behave", info.cpus);
}

/// Where the tests make things: slots from `slots` on, objects from `parent`.
struct Place {
    cpus: usize,
    hz: u64,
    parent: usize,
    slots: usize,
}

impl Place {
    /// One of the other CPUs, a different one each round.
    fn other(&self, round: usize) -> usize {
        1 + round % (self.cpus - 1)
    }

    /// Make a thread at `entry(args)` on CPU `cpu`, number `index` of those that a test has
    /// at once, that doesn't run yet.
    fn spawn(&self, index: usize, cpu: usize, entry: Entry, args: [usize; 3]) -> usize {
        let slots = self.slots + 20 + index * SPAWN_SLOTS;
        let thread = spawn_with(self.parent, slots, addresses(index), entry, args, false);
        ok("place a thread", tcb::set_cpu(thread, cpu));
        thread
    }

    /// Wait until `condition` holds, for five seconds at most.
    #[track_caller]
    fn wait_until(&self, what: &str, condition: impl Fn() -> bool) {
        let start = sys::time();
        while !condition() {
            let took = sys::time() - start;
            assert!(took < self.hz * 5, "{what}: it didn't happen");
            spin_loop();
        }
    }

    /// Check that `count` goes on.
    #[track_caller]
    fn goes_on(&self, what: &str, count: &AtomicUsize) {
        let before = count.load(Ordering::Relaxed);
        self.wait_until(what, || count.load(Ordering::Relaxed) != before);
    }

    /// Delete everything a test made.
    fn clear(&self) {
        ok("revoke", slot(self.parent).revoke());
    }
}

/// Check that `count` doesn't change for a while.
#[track_caller]
fn stands_still(what: &str, count: &AtomicUsize) {
    let before = count.load(Ordering::Relaxed);
    for _ in 0..1000 {
        spin_loop();
    }
    assert_eq!(count.load(Ordering::Relaxed), before, "{what}");
}

extern "C" fn counter(_: usize, _: usize, _: usize) -> ! {
    loop {
        COUNT.fetch_add(1, Ordering::Relaxed);
    }
}

extern "C" fn other_counter(_: usize, _: usize, _: usize) -> ! {
    loop {
        OTHER_COUNT.fetch_add(1, Ordering::Relaxed);
    }
}

/// A thread that only computes: beside this one although its priority is lower, stopped,
/// sent somewhere else, moved from CPU to CPU, and deleted while it runs.
fn running(place: &Place) {
    let thread = place.spawn(0, 1, counter, [0; 3]);
    let nowhere = tcb::set_cpu(thread, place.cpus);
    fails("a CPU there isn't", nowhere, error::RANGE_ERROR);
    ok("lower priority", tcb::set_priority(thread, TCB, 100));
    ok("start", tcb::resume(thread));

    for round in 0..ROUNDS {
        place.goes_on("it runs", &COUNT);
        ok("suspend", tcb::suspend(thread));
        stands_still("a suspended thread ran", &COUNT);
        ok(
            "move while suspended",
            tcb::set_cpu(thread, place.other(round)),
        );
        stands_still("a suspended thread ran", &COUNT);
        ok("resume", tcb::resume(thread));

        place.goes_on("it runs again", &COUNT);
        ok(
            "move while running",
            tcb::set_cpu(thread, place.other(round + 1)),
        );
        place.goes_on("it runs elsewhere", &COUNT);

        // Its registers, while it runs. It goes on with others where it was sent.
        let mut regs = ok("read registers", tcb::read_registers(thread));
        let entry = (counter as *const ()).addr();
        let is_inside = (entry..entry + 0x100).contains(&regs[reg::PC]);
        assert!(is_inside, "pc {:#x} isn't in counter", regs[reg::PC]);
        regs[reg::PC] = (other_counter as *const ()).addr();
        ok("send it away", tcb::write_registers(thread, false, &regs));
        stands_still("it runs where it was", &COUNT);
        place.goes_on("it runs where it was sent", &OTHER_COUNT);
        regs[reg::PC] = entry;
        ok("send it back", tcb::write_registers(thread, false, &regs));
    }

    // On this CPU it has to wait for this thread.
    ok("move it here", tcb::set_cpu(thread, 0));
    stands_still("a thread of lower priority ran", &COUNT);
    place.clear();

    for round in 0..ROUNDS {
        let thread = place.spawn(0, place.other(round), counter, [0; 3]);
        ok("start", tcb::resume(thread));
        place.goes_on("it runs", &COUNT);
        // Its memory is something else's in the next round.
        place.clear();
        stands_still("a deleted thread ran", &COUNT);
    }
}

/// Copy the capability in slot `from` to slot `to` and delete the copy, for good.
extern "C" fn copier(from: usize, to: usize, _: usize) -> ! {
    loop {
        ok("copy", slot(to).copy_from(slot(from), rights::ALL));
        ok("delete", slot(to).delete());
        COUNT.fetch_add(1, Ordering::Relaxed);
    }
}

/// Threads that are in system calls all the time, for the same lock as this one, stopped,
/// moved and looked at: none of their calls may be lost or done twice, which would fail.
fn in_system_calls(place: &Place) {
    let from = place.slots;
    make(place.parent, object::ENDPOINT, from);
    let threads = [0, 1].map(|index| {
        let to = place.slots + 1 + index;
        let thread = place.spawn(index, place.other(index), copier, [from, to, 0]);
        ok("start", tcb::resume(thread));
        thread
    });

    for round in 0..ROUNDS * 5 {
        let thread = threads[round % 2];
        match round % 3 {
            0 => {
                ok("suspend", tcb::suspend(thread));
                ok("resume", tcb::resume(thread));
            }
            1 => ok("move", tcb::set_cpu(thread, place.other(round / 3))),
            _ => drop(ok("read registers", tcb::read_registers(thread))),
        }
        if round % 16 == 0 {
            place.goes_on("they go on", &COUNT);
        }
    }

    place.clear();
    stands_still("a deleted thread ran", &COUNT);
}

/// Answer calls on `ep` with their first word and one more, and with the capability they
/// brought, for good.
extern "C" fn echo(ep: usize, reply: usize, window: usize) -> ! {
    endpoint::set_receive_window(slot(window), 1);
    let mut words = [0; 1];
    let mut got = ok("receive", endpoint::recv(ep, reply, &mut words));
    loop {
        let answer = [words[0] + 1];
        let moved = [Give::moved(window)];
        let gives = &moved[..got.info.extra_caps()];
        let next = endpoint::reply_recv(ep, reply, 0, &answer, gives, &mut words);
        got = ok("answer", next);
    }
}

/// Calls to a thread on another CPU, some with a capability there and back.
fn calls(place: &Place) {
    let ep = place.slots;
    let reply = ep + 1;
    let given = ep + 2;
    let window = ep + 3;
    let back = ep + 4;
    make_many(place.parent, object::ENDPOINT, ep, 1);
    make(place.parent, object::REPLY, reply);
    make(place.parent, object::NOTIFICATION, given);
    let server = place.spawn(0, 1, echo, [ep, reply, window]);
    ok("start", tcb::resume(server));

    let mut words = [0; 1];
    let start = sys::time();
    for i in 0..EXCHANGES as u64 {
        ok("call", endpoint::call(ep, 0, &[i], &[], &mut words));
        assert_eq!(words[0], i + 1, "the answer");
    }
    let took = sys::time() - start;

    endpoint::set_receive_window(slot(back), 1);
    for i in 0..ROUNDS {
        ok("move the server", tcb::set_cpu(server, i % place.cpus));
        let gives = [Give::copy(given)];
        let got = endpoint::call(ep, 0, &[0], &gives, &mut words);
        let caps = ok("call with a capability", got).info.extra_caps();
        assert_eq!(caps, 1, "the capability came back");
        ok("delete it", slot(back).delete());
    }

    let nanos = took * 1_000_000_000 / place.hz / EXCHANGES as u64;
    println!("a call to another CPU and back takes {nanos} ns");
    place.clear();
}

/// Signal `there` for each signal on `here`, for good.
extern "C" fn responder(here: usize, there: usize, _: usize) -> ! {
    loop {
        ok("wait", notification::wait(here));
        ok("signal", notification::signal(there));
    }
}

/// Signal `ntfn` again and again, and count.
extern "C" fn signaller(ntfn: usize, _: usize, _: usize) -> ! {
    // Until the capability is gone.
    while notification::signal(ntfn).is_ok() {
        COUNT.fetch_add(1, Ordering::Relaxed);
    }
    OTHER_COUNT.fetch_add(1, Ordering::Relaxed);
    loop {
        spin_loop();
    }
}

/// Signals back and forth: none is lost, or both sides would wait for good. Then to a thread
/// that is bound to the notification while it begins to receive.
fn signals(place: &Place) {
    let here = place.slots;
    let there = here + 1;
    let ep = here + 2;
    let bound = here + 3;
    let badged = here + 4;
    make_many(place.parent, object::NOTIFICATION, here, 2);
    let responder = place.spawn(0, 1, responder, [there, here, 0]);
    ok("start", tcb::resume(responder));
    for _ in 0..EXCHANGES {
        ok("signal", notification::signal(there));
        ok("wait", notification::wait(here));
    }

    make(place.parent, object::ENDPOINT, ep);
    make(place.parent, object::NOTIFICATION, bound);
    ok(
        "badge",
        slot(badged).mint_from(slot(bound), rights::WRITE, 1),
    );
    let receiver = place.spawn(1, 1, receiver, [ep, 0, 0]);
    ok("start", tcb::resume(receiver));
    for round in 0..ROUNDS {
        let before = COUNT.load(Ordering::Relaxed);
        ok("signal", notification::signal(badged));
        // It is somewhere on the way into its next RECV.
        for _ in 0..round {
            spin_loop();
        }
        ok("bind", tcb::bind_notification(receiver, bound));
        let has_come = || COUNT.load(Ordering::Relaxed) != before;
        place.wait_until("the signal", has_come);
        ok("unbind", tcb::unbind_notification(receiver));
    }
    place.clear();
}

/// Receive on `ep`, where only signals come, and count them.
extern "C" fn receiver(ep: usize, _: usize, _: usize) -> ! {
    loop {
        let got = ok("receive", endpoint::recv(ep, 0, &mut []));
        assert_eq!(got.badge, 1, "the signal");
        COUNT.fetch_add(1, Ordering::Relaxed);
    }
}

/// When revoking a capability returns, nothing sent with it arrives any more.
fn signals_after_revoking(place: &Place) {
    let ntfn = place.slots;
    let middle = ntfn + 1;
    let badged = ntfn + 2;
    for round in 0..ROUNDS {
        make(place.parent, object::NOTIFICATION, ntfn);
        ok("copy", slot(middle).copy_from(slot(ntfn), rights::ALL));
        ok(
            "badge",
            slot(badged).mint_from(slot(middle), rights::WRITE, 1),
        );
        let thread = place.spawn(0, place.other(round), signaller, [badged, 0, 0]);
        ok("start", tcb::resume(thread));
        place.goes_on("signals", &COUNT);

        let ended = OTHER_COUNT.load(Ordering::Relaxed);
        ok("delete", slot(badged).delete());
        ok("take the last signals", notification::poll(ntfn));
        let has_ended = || OTHER_COUNT.load(Ordering::Relaxed) != ended;
        place.wait_until("the signaller's end", has_ended);
        let late = ok("poll", notification::poll(ntfn));
        assert!(
            late.is_none(),
            "a signal came after its capability was gone"
        );
        place.clear();
    }
}

/// Write 1, 2, 3, ... to `address`, for good.
extern "C" fn writer(address: usize, _: usize, _: usize) -> ! {
    // SAFETY: `pages_taken_away` maps a frame there, for this thread alone, and again
    // whenever this one faults.
    let to = unsafe { &*mapped::<AtomicU64>(address) };
    let mut next = 1;
    loop {
        to.store(next, Ordering::Relaxed);
        next += 1;
    }
}

/// When unmapping a page returns, no CPU writes to it any more.
fn pages_taken_away(place: &Place) {
    let ep = place.slots;
    let reply = ep + 1;
    let frame = ep + 2;
    let view = ep + 3;
    make(place.parent, object::ENDPOINT, ep);
    make(place.parent, object::REPLY, reply);
    make(place.parent, object::FRAME_4K, frame);
    ok("copy", slot(view).copy_from(slot(frame), rights::ALL));

    // Beside the thread's stack and buffer (`spawn_with`).
    let there = addresses(0) + 0x8000;
    let here = addresses(0) + 0x9000;
    let thread = place.spawn(0, 1, writer, [there, 0, 0]);
    ok("fault handler", tcb::set_fault_handler(thread, Some(ep)));
    map_data(view, here);
    // SAFETY: just mapped; both threads use it only as this atomic.
    let seen = unsafe { &*mapped::<AtomicU64>(here) };
    let value = || seen.load(Ordering::Relaxed);

    map_data(frame, there);
    ok("start", tcb::resume(thread));
    for round in 0..ROUNDS {
        let before = value();
        place.wait_until("writes", || value() != before);
        ok("unmap", vspace::unmap_frame(frame));
        let last = value();
        for _ in 0..1000 {
            spin_loop();
        }
        assert_eq!(value(), last, "a write to a page that was unmapped");

        let mut words = [0; 3];
        let got = ok("receive the fault", endpoint::recv(ep, reply, &mut words));
        assert_eq!(got.info.label(), fault::VM, "the kind of fault");
        assert_eq!(words[fault::ADDRESS], there as u64, "where");
        ok("move", tcb::set_cpu(thread, place.other(round)));
        map_data(frame, there);
        ok("let it go on", endpoint::reply(reply, 0, &[], &[]));
    }
    place.clear();
}

/// The machine's instruction that jumps to itself.
#[cfg(target_arch = "arm")]
const LOOP: u32 = 0xeaff_fffe;
#[cfg(target_arch = "riscv64")]
const LOOP: u32 = 0x0000_006f;

/// Address spaces deleted while a thread on another CPU runs in them, and the memory of the
/// root table used for something else at once. The rest of the page tables and the code stay,
/// so that nothing else than the root's end stops the thread. The kernel suspends it, and
/// says so.
fn spaces_taken_away(place: &Place) {
    const ROOT_BITS: usize = 13;
    const REST_BITS: usize = 16;
    const SPACES: usize = 20;

    let region = place.slots;
    let thread = region + 1;
    let root = region + 2;
    let tables = region + 3;
    let code = region + 5;
    let window = region + 6;
    let rest = region + 7;
    let va = addresses(0);
    make(place.parent, object::TCB, thread);
    make(place.parent, object::PAGE_TABLE, window);
    map_table(window, va);
    for (carved, bits) in [(region, ROOT_BITS), (rest, REST_BITS)] {
        let result = try_retype(place.parent, object::UNTYPED, bits, carved, 1);
        ok("carve", result);
    }

    for round in 0..SPACES {
        make(region, object::PAGE_TABLE, root);
        make_many(rest, object::PAGE_TABLE, tables, 2);
        make(rest, object::FRAME_4K, code);

        // The code, written here.
        map_data(code, va);
        // SAFETY: just mapped, and nobody else's.
        unsafe { mapped::<u32>(va).write_volatile(LOOP) };
        ok("unmap", vspace::unmap_frame(code));

        let asid = vspace::assign_asid(root_task::slot::ASID_POOL, root);
        ok("ASID", asid);
        for table in [tables, tables + 1] {
            ok("map a table", vspace::map_page_table(table, root, va));
        }
        let map = vspace::map_frame(code, root, va, rights::READ, 0);
        ok("map the code", map);

        ok("configure", tcb::configure(thread, CNODE, root, None));
        ok("place", tcb::set_cpu(thread, place.other(round)));
        let mut regs = [0; reg::COUNT];
        regs[reg::PC] = va;
        ok("start", tcb::write_registers(thread, true, &regs));
        // At times it begins to run only now.
        for _ in 0..round * 500 {
            spin_loop();
        }

        ok("revoke", slot(region).revoke());
        // Zeroes it.
        make(region, object::FRAME_4K, root);
        ok("revoke", slot(region).revoke());
        ok("revoke the rest", slot(rest).revoke());
    }
    place.clear();
}
