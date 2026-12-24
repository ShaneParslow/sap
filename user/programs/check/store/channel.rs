//! The store through a channel, opened with one of the capabilities it gave:
//! longer values than the kernel's calls take, with objects of the store's by
//! their numbers on the connection, and calls started without waiting.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use sap_interfaces::rpc::{ref_, storage_account, storage_control};
use sap_rpc::{
    CALL_WORDS, Caller, Connection, Error, Give, Import, Kind, MAX_CAPABILITIES, Object,
    RETURN_WORDS, Sent, Stash, Window,
};
use sap_rt::channels::{MAX_ANSWER, MAX_CALL, Room};
use sap_rt::{println, slots};

use super::{Client, LIMIT, SAMPLE, is_refused};
use crate::Env;
use crate::channels::{microseconds, time};
use crate::components::check_capnp::sample;

/// Where check maps its end.
const ROOM: usize = 0x3c_0000_0000;

/// For the longest call and answer.
const WORDS: usize = MAX_ANSWER + 32;

/// The longest text of a sample with nothing else that can be read again: what
/// the answer's own words, its results with a hash, and the sample leave,
/// without the byte that ends the text.
const LONGEST: usize = (MAX_ANSWER - RETURN_WORDS - 7 - 2) * 8 - 1;

/// The longest that can be written over another: what the call's own words, its params
/// with a hash, and the sample leave.
const LONGEST_AGAIN: usize = (MAX_CALL - CALL_WORDS - 3 - 4 - 3) * 8 - 1;

/// What a ref had, read on a connection.
#[derive(Default)]
struct Found {
    hash: Vec<u8>,
    number: u64,
    text: String,
    links: Vec<Option<Import>>,
}

/// The sample in `holder`; nothing if it was never written.
fn read(connection: &mut Connection, holder: &Import, words: &mut [u64]) -> Result<Found, Error> {
    let mut holder = ref_::Client(connection.object(holder));
    let reply = holder.read(words, |_, _| ())?;
    let results = reply.get()?;
    if !results.has_value() {
        return Ok(Found::default());
    }

    let sample = results.get_value().get_as::<sample::Reader>();
    let sample = sample.expect("a sample");
    let capabilities = reply.capabilities();
    let links = sample.get_links().expect("a sample").iter();
    Ok(Found {
        hash: results.get_hash().expect("a hash").into(),
        number: sample.get_number(),
        text: sample.get_text().unwrap().to_str().unwrap().into(),
        links: links.map(|link| link.to_import(&capabilities)).collect(),
    })
}

/// Write a sample into `holder` if its value is `expected`: whether it was, and
/// the hash of the value there now.
fn write(
    holder: &mut ref_::Client<impl Caller>,
    words: &mut [u64],
    expected: &[u8],
    (number, text): (u64, &str),
    links: &[Sent],
) -> Result<(bool, Vec<u8>), Error> {
    let reply = holder.write(words, |mut params, gives| {
        params.set_expected(expected);
        params.set_type(SAMPLE);
        let mut sample = params.init_value().init_as::<sample::Builder>();
        sample.set_number(number);
        if !text.is_empty() {
            sample.set_text(text);
        }
        if !links.is_empty() {
            let mut list = sample.init_links(links.len() as u32);
            for (i, &link) in links.iter().enumerate() {
                list.reborrow().get(i as u32).give_to(gives, link);
            }
        }
    })?;
    let results = reply.get()?;
    let hash = results.get_hash().expect("a hash");
    Ok((results.get_written(), hash.into()))
}

pub fn check_channel(info: &Env, client: &Client, top: usize) {
    let (account, control) = client.child(top, LIMIT).expect("an account");
    let root = client.root(&account).expect("its root");
    let other = client.create(&account).expect("a ref");
    client.set(&other, 7, &[]);

    let count = Room::slots(1);
    let first = slots::alloc_range(count).expect("slots");
    let room = Room::new(first, ROOM, 1).expect("room for a channel");
    let mut buffer = vec![0; WORDS];
    let mut kept = vec![0; 512];
    let opened = room.open(0, root.number(), &mut buffer);
    let opened = opened.expect("open with a ref");
    let on_channel = opened.server;
    let stash = Stash {
        words: &mut kept,
        window: Window::NONE,
    };
    let mut connection = opened.connect(client.window, stash);

    // It is to no object of the store's, the top account least of all.
    let mut words = vec![0; WORDS];
    let used = storage_account::Client(&mut connection).usage(&mut words, |_, _| ());
    assert!(is_refused(used, Kind::Failed), "by the connection");
    let used = storage_account::Client(Object::new(on_channel)).usage(&mut words, |_, _| ());
    assert!(is_refused(used, Kind::Failed), "by its capability");

    let on_root = connection.adopt(Give::copy(root.number()), &mut words);
    let on_root = on_root.expect("adopt a ref");
    let on_other = connection.adopt(Give::copy(other.number()), &mut words);
    let on_other = on_other.expect("adopt another");
    check_long(client, &mut connection, (&root, &on_root), &mut words);
    check_numbers(info, client, &mut connection, (&root, &on_root), &on_other);
    check_accounts(&mut connection, &account, &mut words);
    check_started(client, &mut connection, &account, &mut words);
    measure(info, &mut connection, &on_root, &on_other);

    // What ends is gone on the connection too.
    client.end(&control).expect("end");
    let gone = read(&mut connection, &on_root, &mut words);
    assert!(is_refused(gone, Kind::Failed), "a ref that is gone");
    drop(connection);
    drop(room);
    slots::free_range(first, count);
}

/// The longest value there may be, which the kernel's calls can't read, but
/// can replace.
fn check_long(
    client: &Client,
    connection: &mut Connection,
    (root, on_root): (&slots::OwnedSlot, &Import),
    words: &mut [u64],
) {
    let empty = read(connection, on_root, words).expect("read");
    assert!(empty.hash.is_empty(), "never written");

    let text: String = ('a'..='z').cycle().take(LONGEST + 1).collect();
    let mut holder = ref_::Client(connection.object(on_root));
    let more = write(&mut holder, words, &[], (0, &text), &[]);
    assert!(is_refused(more, Kind::Failed), "longer than can be read");
    let text = &text[..LONGEST];
    let written = write(&mut holder, words, &[], (0, text), &[]);
    let (written, hash) = written.expect("the longest write");
    assert!(written);
    let found = read(connection, on_root, words).expect("the longest read");
    assert!(found.text == text && found.hash == hash);

    let by_kernel = client.read(root);
    assert!(is_refused(by_kernel, Kind::Failed), "too long for a reply");
    let short = client.write(root, &hash, 1, "short", &[]);
    let (written, hash) = short.expect("write by the kernel");
    assert!(written);
    let found = read(connection, on_root, words).expect("read");
    assert_eq!((found.number, &*found.text), (1, "short"));
    assert_eq!(found.hash, hash);
}

/// Capabilities in values as numbers, which are to what the capabilities are.
fn check_numbers(
    info: &Env,
    client: &Client,
    connection: &mut Connection,
    (root, on_root): (&slots::OwnedSlot, &Import),
    on_other: &Import,
) {
    let mut words = vec![0; WORDS];
    let last = client.read(root).expect("read").hash;
    let links = [Sent::from(on_other); MAX_CAPABILITIES];
    let mut holder = ref_::Client(connection.object(on_root));
    let written = write(&mut holder, &mut words, &last, (2, ""), &links);
    let (written, hash) = written.expect("write numbers");
    assert!(written);

    let foreign = [Sent::from(Give::copy(info.log))];
    let refused = write(&mut holder, &mut words, &hash, (3, ""), &foreign);
    assert!(is_refused(refused, Kind::Failed), "another capability");

    // Each answer gives new numbers, until they are released.
    for _ in 0..8 {
        let found = read(connection, on_root, &mut words).expect("read");
        assert!(found.hash == hash && found.links.len() == MAX_CAPABILITIES);
        for link in found.links {
            let link = link.expect("a number");
            let to = read(connection, &link, &mut words).expect("read");
            assert_eq!(to.number, 7, "the other ref");
            connection.release(link).expect("release");
        }
    }

    // By the kernel they are capabilities, and the value is the same.
    let found = client.read(root).expect("read by the kernel");
    assert_eq!(client.read(found.link(0)).expect("read").number, 7);
    let links: Vec<usize> = (0..MAX_CAPABILITIES).map(|i| found.link(i)).collect();
    let same = client.write(root, &hash, 2, "", &links);
    assert_eq!(same, Ok((true, hash)), "the same value has the same hash");
}

/// An answer with two objects: an account made on the connection, and its
/// control, each what it should be.
fn check_accounts(connection: &mut Connection, account: &slots::OwnedSlot, words: &mut [u64]) {
    let on_account = connection.adopt(Give::copy(account.number()), words);
    let on_account = on_account.expect("adopt an account");
    let mut client = storage_account::Client(connection.object(&on_account));
    let made = client.child(words, |mut params, _| params.set_limit(4096));
    let (inner, control) = {
        let made = made.expect("a child");
        let (results, capabilities) = (made.get().expect("results"), made.capabilities());
        let inner = results.account_import(&capabilities);
        (inner, results.control_import(&capabilities))
    };
    let (inner, control) = (inner.expect("a number"), control.expect("another"));

    let mut client = storage_account::Client(connection.object(&inner));
    let usage = client.usage(words, |_, _| ()).expect("the account");
    assert_eq!(usage.get().expect("results").get_limit(), 4096);
    let mut client = storage_control::Client(connection.object(&control));
    client.end(words, |_, _| ()).map(drop).expect("its control");
    let mut client = storage_account::Client(connection.object(&inner));
    let gone = client.usage(words, |_, _| ());
    assert!(is_refused(gone, Kind::Failed), "it has ended");
    for object in [on_account, inner, control] {
        connection.release(object).expect("release");
    }
}

/// Writes started one after the other, each longer than a kernel call, and
/// only then waited for.
fn check_started(
    client: &Client,
    connection: &mut Connection,
    account: &slots::OwnedSlot,
    words: &mut [u64],
) {
    const COUNT: usize = 4;
    let text: String = ('a'..='z').cycle().take(2000).collect();
    let made = [(); COUNT].map(|()| client.create(account).expect("a ref"));
    let on_made = made.each_ref().map(|made| {
        let object = connection.adopt(Give::copy(made.number()), words);
        object.expect("adopt")
    });
    let started = on_made.each_ref().map(|object| {
        let mut holder = ref_::Client(connection.object(object));
        let started = holder.start_write(words, |mut params, _| {
            params.set_type(SAMPLE);
            let mut sample = params.init_value().init_as::<sample::Builder>();
            sample.set_text(&*text);
        });
        started.expect("start a write")
    });
    for write in started {
        let reply = connection.wait(write, words).expect("its answer");
        assert!(reply.get().expect("results").get_written());
    }
    for object in on_made {
        let found = read(connection, &object, words).expect("read");
        assert_eq!(found.text, text);
        connection.release(object).expect("release");
    }
}

/// How long reading and writing takes: a small value, one with a capability, and
/// the longest. As `super::measure`, which does it by the kernel.
fn measure(info: &Env, connection: &mut Connection, on_root: &Import, on_other: &Import) {
    let mut words = vec![0; WORDS];
    let text: String = ('a'..='z').cycle().take(LONGEST_AGAIN).collect();
    let mut last = read(connection, on_root, &mut words).expect("read").hash;
    let link = [Sent::from(on_other)];
    let kinds: [(&str, &[Sent]); 3] = [("", &[]), ("", &link), (&text, &[])];
    let times = kinds.map(|(text, links)| {
        let write = time(info, |number| {
            // The longest has no number.
            let number = if text.is_empty() { number } else { 0 };
            let mut holder = ref_::Client(connection.object(on_root));
            let written = write(&mut holder, &mut words, &last, (number, text), links);
            last = written.expect("write").1;
        });
        let read = time(info, |_| {
            let found = read(connection, on_root, &mut words).expect("read");
            for link in found.links.into_iter().flatten() {
                connection.release(link).expect("release");
            }
        });
        (microseconds(read), microseconds(write))
    });

    let [plain, linked, long] = times;
    println!(
        "store calls on a channel: read {}, write {}; with a capability in the value {} and {}; \
         {LONGEST_AGAIN} bytes {} and {}",
        plain.0, plain.1, linked.0, linked.1, long.0, long.1
    );
}
