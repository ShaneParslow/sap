//! Addresses that the runtime hands out (`sap_rt::addresses`).

use sap_process::process_slot;
use sap_rt::abi::rights;
use sap_rt::address::mapped;
use sap_rt::addresses::Addresses;
use sap_rt::{account, mapping, println, slots, vspace};

use crate::{Env, expect, slot};

/// More pages than one page table has room for.
const MANY: usize = 600;

/// Take addresses, map a page at each end of them, and give them back in several orders:
/// they are then the next to be taken, joined with those next to them.
pub fn check_addresses(info: &Env) {
    let take = |pages| Addresses::new(pages).expect("addresses");
    let start = |addresses: &Addresses| addresses.start();

    // Whatever was given back before is used up first, so that these are together.
    let whole = take(MANY + 2);
    let lowest = whole.start();
    drop(whole);
    let (first, many, last) = (take(1), take(MANY), take(1));
    let all = [&last, &many, &first].map(start);
    assert_eq!(all, [0, 1, MANY + 1].map(|page| lowest + page * 4096));

    // The page tables for them are there.
    let frame = slots::alloc().expect("a slot");
    let used = || account::usage(info.account).expect("check's account").used;
    let before = used();
    let chunk = account::allocate(process_slot::ACCOUNT, 12, slot(frame));
    let chunk = chunk.expect("a page");
    let page = slots::alloc().expect("a slot");
    let made = sap_rt::untyped::retype(frame, sap_rt::abi::object::FRAME_4K, 0, slot(page), 1);
    expect("a frame", made, Ok(()));
    for address in [many.page(0), many.page(MANY - 1)] {
        let granted = rights::READ | rights::WRITE;
        expect("map it", mapping::map(page, address, granted), Ok(()));
        // SAFETY: just mapped read-write, and nothing else uses it.
        unsafe { mapped::<u64>(address).write_volatile(1) };
        expect("unmap it", vspace::unmap_frame(page), Ok(()));
    }
    account::release(process_slot::ACCOUNT, chunk.id).expect("release the page");
    [frame, page].into_iter().for_each(slots::free);
    assert_eq!(used(), before, "page tables are made once");

    // The one in between last, so it is joined with both others.
    drop((first, last));
    drop(many);
    let again = take(MANY + 2);
    assert_eq!(again.start(), lowest, "they are one range again");

    assert!(Addresses::new(usize::MAX).is_err(), "more than there are");
    assert!(Addresses::new(info.user_end / 4096).is_err(), "and again");
    println!("addresses are handed out with page tables, and handed out again");
}
