//! The store (`interfaces/system/store.capnp`): what is written into a ref comes
//! back, capabilities included, to whoever may have it and nobody else; and
//! what isn't used any more is given back.
//!
//! The checks keep `Sample`s (`check.capnp`) in an account of their own under
//! the store's top one, and end it.

mod blob;
mod channel;
mod saved;

use alloc::string::String;
use alloc::vec::Vec;

use capnp::message::{Builder, SingleSegmentAllocator};
use sap_interfaces::component_capnp::NO_IMPORT;
use sap_interfaces::rpc::{ref_, storage_account, storage_control};
use sap_interfaces::store_capnp::{ACCOUNT_COST, CAPABILITY_COST, REF_COST, ref_::write_params};
use sap_process::process_slot;
use sap_ring::as_bytes_mut;
use sap_rpc::{CALL_WORDS, Error, Give, Kind, MAX_CAPABILITIES, Object, Window, label};
use sap_rt::abi::message::MAX_MESSAGE_LENGTH;
use sap_rt::slots::{self, OwnedSlot, slot};
use sap_rt::{endpoint, println};

pub use self::blob::WRITTEN;
use self::blob::check_blobs;
use self::channel::check_channel;
pub use self::saved::check_saved;
use crate::Env;
use crate::channels::{Random, microseconds, time};
use crate::components::check_capnp::sample;
use crate::components::store_capnp::store_bootstrap;
use crate::processes::{Component, Ended, To, start, stop, wait};

/// The limit of the account the checks use, and of the store's own.
const LIMIT: u64 = 64 * 1024;
const TOP_LIMIT: u64 = 4 << 20;

/// The id that the checks give as `Sample`'s: the store only keeps it.
const SAMPLE: u64 = 0x5a;

/// The longest text that a sample with nothing else can have to be written over
/// another: what the call's own words, its params with a hash, and the sample
/// leave of a message, without the byte that ends the text.
const LONGEST: usize = (MAX_MESSAGE_LENGTH - CALL_WORDS - 3 - 4 - 3) * 8 - 1;

/// Memory for the messages of one call.
type Words = [u64; MAX_MESSAGE_LENGTH];

const fn words() -> Words {
    [0; MAX_MESSAGE_LENGTH]
}

/// The capability in slot `arrived`, out of the way of the next call.
fn keep(arrived: Option<usize>) -> OwnedSlot {
    let arrived = arrived.expect("a capability");
    OwnedSlot::take(arrived).expect("keep a capability")
}

/// What a ref had: a sample, with what its hash and type were.
#[derive(Default)]
struct Found {
    hash: Vec<u8>,
    type_id: u64,
    number: u64,
    text: String,
    links: Vec<Option<OwnedSlot>>,
}

impl Found {
    fn link(&self, index: usize) -> usize {
        self.links[index]
            .as_ref()
            .expect("a capability saved")
            .number()
    }
}

/// Calls the store.
pub struct Client {
    /// Where the capabilities in its answers arrive.
    window: Window,
}

impl Client {
    pub fn new() -> Self {
        Client {
            window: Window {
                space: process_slot::CNODE,
                first: slots::alloc_range(MAX_CAPABILITIES).expect("slots"),
                count: MAX_CAPABILITIES,
            },
        }
    }

    fn object(&self, capability: usize) -> Object {
        Object {
            capability,
            window: self.window,
        }
    }

    /// A new account and its control.
    pub fn child(
        &self,
        account: impl Into<usize>,
        limit: u64,
    ) -> Result<(OwnedSlot, OwnedSlot), Error> {
        let mut words = words();
        let mut account = storage_account::Client(self.object(account.into()));
        let reply = account.child(&mut words, |mut params, _| params.set_limit(limit))?;
        let (results, capabilities) = (reply.get()?, reply.capabilities());
        let account = keep(results.account_slot(&capabilities));
        Ok((account, keep(results.control_slot(&capabilities))))
    }

    fn root(&self, account: impl Into<usize>) -> Result<OwnedSlot, Error> {
        let mut words = words();
        let mut account = storage_account::Client(self.object(account.into()));
        let reply = account.root(&mut words, |_, _| ())?;
        Ok(keep(reply.get()?.ref_slot(&reply.capabilities())))
    }

    pub fn create(&self, account: impl Into<usize>) -> Result<OwnedSlot, Error> {
        let mut words = words();
        let mut account = storage_account::Client(self.object(account.into()));
        let reply = account.create(&mut words, |_, _| ())?;
        Ok(keep(reply.get()?.ref_slot(&reply.capabilities())))
    }

    pub fn used(&self, account: impl Into<usize>) -> Result<u64, Error> {
        Ok(self.usage(account)?.0)
    }

    /// What `account` uses, and its limit.
    fn usage(&self, account: impl Into<usize>) -> Result<(u64, u64), Error> {
        let mut words = words();
        let mut account = storage_account::Client(self.object(account.into()));
        let reply = account.usage(&mut words, |_, _| ())?;
        let results = reply.get()?;
        assert!(results.get_used() <= results.get_limit());
        Ok((results.get_used(), results.get_limit()))
    }

    fn collect(&self, account: impl Into<usize>) -> Result<(), Error> {
        let mut account = storage_account::Client(self.object(account.into()));
        account.collect(&mut words(), |_, _| ()).map(drop)
    }

    pub fn end(&self, control: impl Into<usize>) -> Result<(), Error> {
        let mut control = storage_control::Client(self.object(control.into()));
        control.end(&mut words(), |_, _| ()).map(drop)
    }

    /// Have everything saved: whether that is on a disk.
    fn save(&self, account: impl Into<usize>) -> Result<bool, Error> {
        let mut client = storage_account::Client(self.object(account.into()));
        let mut words = words();
        let reply = client.save(&mut words, |_, _| ())?;
        Ok(reply.get()?.get_is_saved())
    }

    fn read_only(&self, holder: impl Into<usize>) -> Result<OwnedSlot, Error> {
        let mut words = words();
        let mut holder = ref_::Client(self.object(holder.into()));
        let reply = holder.read_only(&mut words, |_, _| ())?;
        Ok(keep(reply.get()?.ref_slot(&reply.capabilities())))
    }

    /// The sample in `holder`; nothing in it if it was never written.
    fn read(&self, holder: impl Into<usize>) -> Result<Found, Error> {
        let mut words = words();
        let mut holder = ref_::Client(self.object(holder.into()));
        let reply = holder.read(&mut words, |_, _| ())?;
        let results = reply.get()?;
        if !results.has_value() {
            assert!(!results.has_hash() && results.get_type() == 0);
            return Ok(Found::default());
        }

        let sample = results.get_value().get_as::<sample::Reader>();
        let sample = sample.expect("read a sample");
        let capabilities = reply.capabilities();
        let links = sample.get_links().expect("read a sample").iter();
        let links = links.map(|link| link.to_slot(&capabilities));
        Ok(Found {
            hash: results.get_hash().expect("read a sample").into(),
            type_id: results.get_type(),
            number: sample.get_number(),
            text: sample
                .get_text()
                .expect("read a sample")
                .to_str()
                .unwrap()
                .into(),
            links: links.map(|at| at.map(|at| keep(Some(at)))).collect(),
        })
    }

    /// The hash of the value in `holder`, whatever its type.
    fn read_hash(&self, holder: impl Into<usize>) -> Vec<u8> {
        let mut words = words();
        let mut holder = ref_::Client(self.object(holder.into()));
        let reply = holder.read(&mut words, |_, _| ()).expect("read");
        let results = reply.get().expect("read");
        results.get_hash().expect("a hash").into()
    }

    /// Write what `build` does into `holder`, if its value is `expected`: whether
    /// it was, and the hash of the value there now.
    fn write_with(
        &self,
        holder: impl Into<usize>,
        expected: &[u8],
        build: impl FnOnce(write_params::Builder<'_>, &mut sap_rpc::Gives),
    ) -> Result<(bool, Vec<u8>), Error> {
        let mut words = words();
        let mut holder = ref_::Client(self.object(holder.into()));
        let reply = holder.write(&mut words, |mut params, gives| {
            params.set_expected(expected);
            params.set_type(SAMPLE);
            build(params, gives);
        })?;
        let results = reply.get()?;
        let hash = results.get_hash().expect("a hash");
        Ok((results.get_written(), hash.into()))
    }

    /// Write a sample into `holder`, with capabilities to `links`.
    fn write(
        &self,
        holder: impl Into<usize>,
        expected: &[u8],
        number: u64,
        text: &str,
        links: &[usize],
    ) -> Result<(bool, Vec<u8>), Error> {
        self.write_with(holder, expected, |params, gives| {
            fill(params, gives, number, text, links);
        })
    }

    /// Make a sample the value of `holder`, whatever it had: its hash.
    fn set(&self, holder: &OwnedSlot, number: u64, links: &[usize]) -> Vec<u8> {
        let before = self.read(holder).expect("read before a write").hash;
        let (written, hash) = self
            .write(holder, &before, number, "", links)
            .expect("write a sample");
        assert!(written, "nobody else writes");
        hash
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        slots::free_range(self.window.first, self.window.count);
    }
}

fn fill(
    params: write_params::Builder,
    gives: &mut sap_rpc::Gives,
    number: u64,
    text: &str,
    links: &[usize],
) {
    let mut sample = params.init_value().init_as::<sample::Builder>();
    sample.set_number(number);
    if !text.is_empty() {
        sample.set_text(text);
    }
    if !links.is_empty() {
        let mut list = sample.init_links(links.len() as u32);
        for (i, &link) in links.iter().enumerate() {
            let mut entry = list.reborrow().get(i as u32);
            entry.give_to(gives, Give::copy(link));
        }
    }
}

/// Whether the store itself refused a call, as `kind`.
pub fn is_refused<T>(result: Result<T, Error>, kind: Kind) -> bool {
    matches!(result, Err(Error::Exception(exception)) if exception.kind == kind)
}

/// Start a store in memory for the checks, which goes with them: its two top accounts,
/// of what is lasting and of what is temporary.
pub fn start_store(info: &Env) -> (usize, usize) {
    let (_, lasting) = start_in_memory(info, "store", 8 << 20);
    (lasting, lasting + 1)
}

/// Start a store called `name` without a disk, with `memory` bytes: its handle, and
/// the first of its two exports.
fn start_in_memory(info: &Env, name: &str, memory: u64) -> (usize, usize) {
    let mut scratch = [0u64; 16];
    let mut allocator = SingleSegmentAllocator::new(as_bytes_mut(&mut scratch));
    let mut message = Builder::new(&mut allocator);
    let mut bootstrap = message.init_root::<store_bootstrap::Builder>();
    bootstrap.set_endpoint(0);
    bootstrap.set_limit(TOP_LIMIT);
    bootstrap.set_devices(NO_IMPORT);
    bootstrap.set_log(1);
    let segments = message.get_segments_for_output();
    let component = Component {
        routes: &[To::Serve, To::Client("log", "log")],
        exports: &["lasting", "temporary"],
        takes_channels: true,
        reservation: memory,
        stack_pages: 16,
        ..Component::new(name, &info.store_hash, segments[0])
    };
    start(info, &component, &[]).expect("start a store")
}

pub fn check_store(info: &Env) {
    let client = Client::new();
    let top = info.store;
    let before = client.used(top).expect("usage");
    let slots_before = slots::in_use();

    check_values(&client, top);
    check_links(info, &client, top);
    check_collect(&client, top);
    check_limits(&client, top);
    check_temporary(&client, top, info.temporary);
    let refused = check_damaged_writes(info, &client, top);
    measure(info, &client, top);
    check_channel(info, &client, top);
    check_blobs(info, &client, top, info.temporary);
    let filled = fill_store(&client, top);
    check_small_store(info, &client);

    for top in [top, info.temporary] {
        let ended = client.end(top);
        assert!(is_refused(ended, Kind::Unimplemented), "a top account");
    }
    assert_eq!(client.used(top), Ok(before), "all of it is given back");
    assert_eq!(slots::in_use(), slots_before, "and every slot");
    drop(client);
    println!(
        "the store gives back what was written, with its capabilities, and frees what no root \
         reaches; it refuses other programs' capabilities, stale writes, {refused} of 3000 \
         damaged ones, more than its limit ({filled} refs), and what is temporary in what is \
         lasting; a channel takes longer values"
    );
}

/// How long reading and writing a small value takes, with a capability in it and
/// without.
fn measure(info: &Env, client: &Client, top: usize) {
    let (account, control) = client.child(top, LIMIT).expect("an account");
    let root = client.root(&account).expect("its root");

    let times = [&[][..], &[root.number()]].map(|links| {
        let mut last = client.read(&root).expect("read").hash;
        let write = time(info, |number| {
            let written = client.write(&root, &last, number, "", links);
            last = written.expect("write").1;
        });
        let read = time(info, |_| {
            client.read(&root).expect("read");
        });
        (microseconds(read), microseconds(write))
    });
    client.end(control.number()).expect("end");

    let [plain, linked] = times;
    println!(
        "store calls: read {}, write {}; with a capability in the value {} and {}",
        plain.0, plain.1, linked.0, linked.1
    );
}

/// Values: what is written is read, under a hash that is the same for the same
/// value only; and a writer who hasn't seen the last value doesn't replace it.
fn check_values(client: &Client, top: usize) {
    let (account, control) = client.child(top, LIMIT).expect("an account");
    let root = client.root(&account).expect("its root");
    let empty = client.read(&root).expect("read");
    assert!(empty.hash.is_empty(), "a new root is empty");
    assert_eq!(client.used(&account), Ok(0), "a new account");

    let (written, first) = client.write(&root, &[], 1, "one", &[]).expect("write");
    assert!(written && first.len() == 32);
    let found = client.read(&root).expect("read");
    assert_eq!((found.number, &*found.text), (1, "one"));
    assert_eq!((&found.hash, found.type_id), (&first, SAMPLE));
    // The pointer to the struct, its number and two pointers, and the text.
    let used = client.used(&account);
    assert_eq!(used, Ok(8 * 4), "what the value costs");

    // Two who both read the first value: one's write is there, the other's
    // isn't, and it learns of it.
    let same = client.root(&account).expect("the root again");
    let (written, second) = client.write(&root, &first, 2, "", &[]).expect("write");
    assert!(written && second != first);
    let late = client.write(&same, &first, 3, "", &[]);
    assert_eq!(late, Ok((false, second.clone())), "a stale write");
    let late = client.write(&same, &[], 3, "", &[]);
    assert_eq!(
        late,
        Ok((false, second.clone())),
        "a write for an empty ref"
    );
    assert_eq!(client.read(&root).expect("read").number, 2);
    let (written, third) = client.write(&same, &second, 1, "one", &[]).expect("retry");
    assert!(written, "a write that has seen the last value");
    assert_eq!(third, first, "the same value has the same hash");

    // The same laid out otherwise: written in another order, over a longer text.
    let messy = client.write_with(&root, &third, |params, _| {
        let mut sample = params.init_value().init_as::<sample::Builder>();
        sample.set_text("something longer");
        sample.set_text("one");
        sample.set_number(1);
    });
    assert_eq!(messy, Ok((true, first.clone())), "the same value again");
    let other_type = client.write_with(&root, &first, |mut params, gives| {
        params.set_type(SAMPLE + 1);
        fill(params, gives, 1, "one", &[]);
    });
    let (_, other_type) = other_type.expect("write");
    assert_ne!(other_type, first, "the type is part of a value");

    // Longest: written over another value and read again.
    let long: String = ('a'..='z').cycle().take(LONGEST).collect();
    let longest = client.write(&root, &other_type, 0, &long, &[]);
    let (written, hash) = longest.expect("the longest write");
    assert!(written);
    let found = client.read(&root).expect("read the longest");
    assert!(found.text == long && found.hash == hash);

    // What isn't a struct.
    let nothing = client.write_with(&root, &hash, |_, _| ());
    assert!(is_refused(nothing, Kind::Failed), "no value");
    let list = client.write_with(&root, &hash, |params, _| {
        params.init_value().initn_as::<capnp::data::Builder>(8);
    });
    assert!(is_refused(list, Kind::Failed), "a list");
    assert_eq!(client.read(&root).expect("read").hash, hash, "unchanged");

    // Each object has its own interface only.
    let wrong = client.used(&root);
    assert!(
        is_refused(wrong, Kind::Unimplemented),
        "a ref isn't an account"
    );
    client.end(&control).expect("end");
}

/// Capabilities in values: to each kind of object, which work and allow what
/// they did; not to anything else.
fn check_links(info: &Env, client: &Client, top: usize) {
    let (account, control) = client.child(top, LIMIT).expect("an account");
    let (inner, inner_control) = client.child(&account, 4096).expect("one under it");
    let root = client.root(&account).expect("its root");
    let other = client.create(&account).expect("a ref");
    let reader = client.read_only(&other).expect("for reading");
    client.set(&other, 7, &[]);
    assert_eq!(client.read(&reader).expect("read").number, 7);
    let hash = client.read(&reader).expect("read").hash;
    let written = client.write(&reader, &hash, 8, "", &[]);
    assert!(is_refused(written, Kind::Failed), "a write by a reader");

    // Everything this program holds of the account goes, and is found again.
    let before = client.used(&account).expect("usage");
    let links = [
        other.number(),
        reader.number(),
        inner.number(),
        inner_control.number(),
        root.number(),
    ];
    client.set(&root, 1, &links);
    // The pointer to the struct, the struct, and the list's tag and pointers.
    let cost = 8 * (1 + 3 + 1 + 5) + 5 * CAPABILITY_COST;
    assert_eq!(client.used(&account), Ok(before + cost), "what it costs");
    drop((other, reader, inner, inner_control));
    let found = client.read(&root).expect("read");
    assert_eq!(found.links.len(), 5);

    let [other, reader, inner, inner_control, itself] = [0, 1, 2, 3, 4].map(|i| found.link(i));
    let hash = client.read(other).expect("read").hash;
    let (written, hash) = client.write(other, &hash, 9, "", &[]).expect("write");
    assert!(written, "the ref still can be written");
    assert_eq!(client.read(reader).expect("read").number, 9);
    let written = client.write(reader, &hash, 8, "", &[]);
    assert!(
        is_refused(written, Kind::Failed),
        "and the reader still can't"
    );
    let made = client.read_only(reader).expect("for reading");
    let written = client.write(&made, &hash, 8, "", &[]);
    assert!(is_refused(written, Kind::Failed), "nor one made of it");
    assert_eq!(client.read(itself).expect("read").hash, found.hash);

    // Saved again, they are the same capabilities, in another ref too.
    let same = client.write(
        &root,
        &found.hash,
        1,
        "",
        &[other, reader, inner, inner_control, itself],
    );
    assert_eq!(same, Ok((true, found.hash.clone())), "the same links");
    let fewer = client.write(
        &root,
        &found.hash,
        1,
        "",
        &[reader, reader, inner, inner_control, itself],
    );
    assert_ne!(
        fewer.expect("write").1,
        found.hash,
        "a reader isn't the ref"
    );

    // An object that is gone is left out, and calls on it fail.
    client.create(inner).expect("use the inner account");
    client.end(inner_control).expect("end the inner account");
    assert!(is_refused(client.used(inner), Kind::Failed), "it is gone");
    let found = client.read(&root).expect("read");
    let is_there = found.links.iter().map(Option::is_some);
    let is_there: Vec<bool> = is_there.collect();
    assert_eq!(
        is_there,
        [true, true, false, false, true],
        "links to it too"
    );

    // As many as a message takes; not more, though one may be in it twice.
    let many: Vec<usize> = (0..MAX_CAPABILITIES).map(|_| root.number()).collect();
    client.set(&root, 2, &many);
    let found = client.read(&root).expect("read");
    assert!(found.links.len() == MAX_CAPABILITIES);
    assert!(found.links.iter().all(Option::is_some));

    // Not the store's objects: the log, an empty slot, the store's export.
    for foreign in [info.log, slots::alloc().expect("a slot"), info.store] {
        let written = client.write(&root, &found.hash, 3, "", &[root.number(), foreign]);
        assert!(is_refused(written, Kind::Failed), "another capability");
        if slot(foreign).identify().is_err() {
            slots::free(foreign);
        }
    }
    let unchanged = client.read(&root).expect("read");
    assert_eq!(unchanged.hash, found.hash, "refused writes change nothing");
    client.end(&control).expect("end");
}

/// What is made with a temporary account works as the rest does, and may have
/// capabilities to it; only a lasting ref takes none to anything temporary, by
/// itself or among others, whichever kind of object that is.
fn check_temporary(client: &Client, lasting: usize, temporary: usize) {
    let before = [lasting, temporary].map(|top| client.used(top).expect("usage"));
    let (account, control) = client.child(lasting, LIMIT).expect("a lasting account");
    let (scratch, scratch_control) = client.child(temporary, LIMIT).expect("a temporary one");
    let used = client.used(&account).expect("usage");

    // One under it is temporary, too.
    let (inner, inner_control) = client.child(&scratch, 4096).expect("one under it");
    let holder = client.create(&inner).expect("a ref");
    let reader = client.read_only(&holder).expect("for reading");
    client.set(&holder, 5, &[]);
    assert_eq!(client.used(&account), Ok(used), "on the other account");
    assert_eq!(client.save(&inner), Ok(false), "never saved");

    // Lasting ones in a temporary value are what they were.
    let kept = client.create(&account).expect("a ref");
    let scratch_root = client.root(&scratch).expect("its root");
    let links = [&kept, &holder, &inner_control].map(OwnedSlot::number);
    client.set(&scratch_root, 1, &links);
    client.collect(&scratch).expect("collect");
    let found = client.read(&scratch_root).expect("read");
    client.write(found.link(0), &[], 6, "", &[]).expect("write");
    assert_eq!(client.read(&kept).expect("read").number, 6);
    assert_eq!(client.read(found.link(1)).expect("read").number, 5);

    // The other way round, none is taken.
    let root = client.root(&account).expect("its root");
    let hash = client.set(&root, 2, &[kept.number()]);
    let objects = [&holder, &reader, &scratch, &inner_control, &scratch_root];
    for object in objects.map(OwnedSlot::number) {
        for links in [&[object][..], &[kept.number(), object]] {
            let refused = client.write(&root, &hash, 3, "", links);
            assert!(is_refused(refused, Kind::Failed), "a temporary object");
        }
    }
    assert_eq!(
        client.read_hash(&root),
        hash,
        "refused writes change nothing"
    );

    client
        .end(&scratch_control)
        .expect("end the temporary account");
    let gone = client.read(&holder).map(drop);
    assert!(is_refused(gone, Kind::Failed), "with what is under it");
    assert_eq!(client.read(&kept).expect("read").number, 6);
    client.end(&control).expect("end the lasting account");
    let after = [lasting, temporary].map(|top| client.used(top).expect("usage"));
    assert_eq!(after, before);
}

/// `collect` keeps what the root reaches, through refs of the account's own, and
/// frees the rest: cycles and the accounts it made as well.
fn check_collect(client: &Client, top: usize) {
    let (account, control) = client.child(top, LIMIT).expect("an account");
    let (stranger, stranger_control) = client.child(top, LIMIT).expect("another");
    let root = client.root(&account).expect("its root");
    let create = || client.create(&account).expect("a ref");
    let used = || client.used(&account).expect("usage");

    // Kept: root -> a -> b -> a, root -> e -> f, and an account. Not: c -> d -> c,
    // though c reaches the root; another account, with something in it.
    let [a, b, c, d, e, f] = [(); 6].map(|()| create());
    let (kept, kept_control) = client.child(&account, LIMIT).expect("an account");
    client.create(&kept).expect("a ref in it");
    client.set(&root, 0, &[a.number(), e.number(), kept_control.number()]);
    client.set(&e, 7, &[f.number()]);
    client.set(&a, 1, &[b.number()]);
    client.set(&b, 2, &[a.number()]);
    let expected = used() - 2 * REF_COST;

    client.set(&c, 3, &[d.number(), root.number()]);
    client.set(&d, 4, &[c.number()]);
    let (lost, _) = client.child(&account, LIMIT).expect("an account");
    let in_lost = client.create(&lost).expect("a ref in it");
    client.set(&in_lost, 5, &[]);

    // Another account's link doesn't keep c.
    let theirs = client.root(&stranger).expect("its root");
    client.set(&theirs, 6, &[c.number()]);
    client.collect(&account).expect("collect");
    assert_eq!(used(), expected, "what isn't reached is freed");
    for kept in [&root, &a, &b, &e, &f] {
        client.read(kept).expect("a ref that is reached");
    }
    client.used(&kept).expect("an account that is reached");
    for gone in [&c, &d, &in_lost] {
        let read = client.read(gone);
        assert!(is_refused(read, Kind::Failed), "a ref that isn't reached");
    }
    assert!(is_refused(client.used(&lost), Kind::Failed));
    assert!(client.read(&theirs).expect("read").links[0].is_none());

    // Again changes nothing; without its links, the root is all there is.
    client.collect(&account).expect("collect again");
    assert_eq!(used(), expected);
    // Nor does a link to another account's ref keep what that links to.
    client.set(&a, 1, &[theirs.number()]);
    client.set(&theirs, 6, &[b.number()]);
    client.collect(&account).expect("collect");
    assert!(
        is_refused(client.read(&b), Kind::Failed),
        "through another's"
    );
    client.set(&root, 0, &[]);
    client.collect(&account).expect("collect");
    assert_eq!(used(), 8, "an empty struct");

    // New refs aren't mistaken for those freed.
    let new = [(); 4].map(|()| create());
    assert!(is_refused(client.read(&a), Kind::Failed), "a ref freed");
    drop(new);

    client.end(&control).expect("end");
    client.end(&stranger_control).expect("end");
    for gone in [client.used(&account), client.collect(&account).map(|()| 0)] {
        assert!(is_refused(gone, Kind::Failed), "an account that ended");
    }
    assert!(is_refused(client.read(&root), Kind::Failed), "and its root");
    assert!(
        is_refused(client.end(&control), Kind::Failed),
        "ending it twice"
    );
}

/// Limits: an account's own, and those above it, hold for refs, values and
/// accounts; what is refused costs nothing, and what is freed can be used again.
fn check_limits(client: &Client, top: usize) {
    let (account, control) = client.child(top, LIMIT).expect("an account");
    let too_high = client.child(&account, LIMIT + 1);
    assert!(is_refused(too_high, Kind::Failed), "a limit above its own");
    let (first, _) = client.child(&account, LIMIT).expect("one under it");
    let (second, _) = client.child(&account, 10 * REF_COST + 8).expect("another");
    assert_eq!(client.used(&account), Ok(2 * ACCOUNT_COST));

    // The second one's own limit: ten refs, and one word of a value.
    for _ in 0..10 {
        client.create(&second).expect("within its limit");
    }
    assert!(is_refused(client.create(&second), Kind::Overloaded));
    let root = client.root(&second).expect("its root");
    client.set(&root, 0, &[]);
    let hash = client.read(&root).expect("read").hash;
    let more = client.write(&root, &hash, 1, "", &[]);
    assert!(is_refused(more, Kind::Overloaded), "a value over the limit");
    let unchanged = client.read(&root).expect("read");
    assert!(unchanged.hash == hash && unchanged.number == 0);
    assert_eq!(client.used(&second), Ok(10 * REF_COST + 8));

    // The first one's is as high as that of the account they share.
    let mut made = 0;
    while client.create(&first).is_ok() {
        made += 1;
    }
    let left = LIMIT - 2 * ACCOUNT_COST - (10 * REF_COST + 8);
    assert_eq!(made, left / REF_COST, "what the account above has left");
    let refused = client.child(&first, 0);
    assert!(is_refused(refused, Kind::Overloaded), "another account");
    client.collect(&first).expect("collect");
    assert_eq!(client.used(&first), Ok(0));
    client.create(&first).expect("room again");

    // One under the other, up to a depth.
    let mut deepest = client.child(&first, LIMIT).expect("an account");
    let mut depth = 3;
    let refused = loop {
        match client.child(&deepest.0, LIMIT) {
            Ok(deeper) => deepest = deeper,
            refused => break refused,
        }
        depth += 1;
    };
    assert!(is_refused(refused, Kind::Failed) && depth == 16, "{depth}");
    client.end(&control).expect("end");
    for gone in [&account, &first, &second, &deepest.0] {
        let used = client.used(gone);
        assert!(is_refused(used, Kind::Failed), "all accounts under it");
    }
    assert!(is_refused(client.read(&root), Kind::Failed));
}

/// Writes with bits flipped, or of anything: most are refused, and what a ref
/// holds afterwards is a value that can be read. How many were refused.
fn check_damaged_writes(info: &Env, client: &Client, top: usize) -> usize {
    let (account, control) = client.child(top, LIMIT).expect("an account");
    let root = client.root(&account).expect("its root");

    // Calling an empty slot leaves the call's words where they were written.
    let nowhere = slots::alloc().expect("a slot");
    let mut good = words();
    let called = ref_::Client(Object::new(nowhere)).write(&mut good, |mut params, gives| {
        params.set_type(SAMPLE);
        fill(
            params,
            gives,
            1,
            "damaged soon",
            &[root.number(), root.number()],
        );
    });
    assert!(called.is_err());
    slots::free(nowhere);
    let used = good.iter().rposition(|&word| word != 0).expect("a call") + 1;

    let mut random = Random(11);
    let mut refused = 0;
    for round in 0..3000 {
        // The first isn't damaged; half of those with bits flipped only in the
        // second half, where the value is.
        let mut message = good;
        let mut len = message.len();
        match round % 4 {
            0 if round == 0 => {}
            0 => {
                len = random.below(MAX_MESSAGE_LENGTH + 1);
                message[used / 2..].fill_with(|| random.next());
            }
            1 => len = random.below(used),
            kind => {
                let from = if kind == 2 { 0 } else { used / 2 };
                for _ in 0..=random.below(3) {
                    message[from + random.below(used - from)] ^= 1 << random.below(64);
                }
            }
        }

        // To a new ref each, as only a write to an empty one is looked at.
        let holder = client.create(&account).expect("a ref");
        let second = if round % 16 == 7 {
            info.log
        } else {
            root.number()
        };
        let gives = [Give::copy(root.number()), Give::copy(second)];
        let gives = &gives[..if round % 16 == 3 { 1 } else { 2 }];
        let mut answer = [0; MAX_MESSAGE_LENGTH];
        let message = &message[..len];
        let reply = endpoint::call(holder.number(), label::MESSAGE, message, gives, &mut answer);
        let reply = reply.expect("the store answers");
        assert_eq!(reply.info.label(), label::MESSAGE);

        // As in the checks of calls: 1 for an exception.
        let is_refused = answer[3] >> 48 == 1;
        assert!(round > 0 || !is_refused, "the call before any damage");
        refused += usize::from(is_refused);
        let hash = client.read_hash(&holder);
        let over = client.write(&holder, &hash, 0, "", &[]);
        assert!(over.expect("write over any value").0);
        if round % 100 == 99 {
            client.collect(&account).expect("collect");
        }
    }
    client.end(&control).expect("end");
    refused
}

/// Refs up to the limit of the whole store, which goes on: how many.
fn fill_store(client: &Client, top: usize) -> u64 {
    let (account, control) = client.child(top, TOP_LIMIT).expect("an account");
    let mut made = 0;
    let refused = loop {
        match client.create(&account) {
            Ok(_) => made += 1,
            Err(refused) => break refused,
        }
    };
    assert!(
        is_refused::<()>(Err(refused), Kind::Overloaded),
        "over its limit"
    );
    client.end(&control).expect("end");
    made
}

/// A store with less memory than its accounts may use: it refuses what it has no
/// room for, keeps what it has, and takes more once some is freed.
fn check_small_store(info: &Env, client: &Client) {
    let (handle, store) = start_in_memory(info, "small-store", 2 << 20);
    let temporary = store + 1;
    let root = client.root(store).expect("its root");
    client.create(temporary).expect("a temporary ref");

    // Every length, in a chain, so that pieces of each size are freed later.
    let text: String = ('a'..='z').cycle().take(LONGEST / 2).collect();
    let mut made = 0;
    let refused = loop {
        let last = client.read(&root).expect("read");
        let next = match client.create(store) {
            Ok(next) => next,
            Err(refused) => break refused,
        };
        let links: Vec<usize> = last
            .links
            .iter()
            .flatten()
            .map(|link| link.number())
            .collect();
        let written = client
            .write(
                &next,
                &[],
                made,
                &text[made as usize % text.len()..],
                &links,
            )
            .and_then(|_| client.write(&root, &last.hash, made, "", &[next.number()]));
        if let Err(refused) = written {
            break refused;
        }
        made += 1;
    };
    assert!(is_refused::<()>(Err(refused), Kind::Overloaded));
    let used = client.used(store).expect("usage");
    assert!(used < TOP_LIMIT * 3 / 4, "its memory was the limit");
    assert!(made > 1000, "{made} refs");

    // Nor for refs alone, or longer values; a shorter one it takes.
    while client.create(store).is_ok() {}
    assert!(client.create(temporary).is_err(), "nor for temporary ones");
    client.collect(temporary).expect("collect without memory");
    let mut at = client.read(&root).expect("read");
    loop {
        let holder = at.link(0);
        let next = client.read(holder).expect("read");
        let links = [next.link(0)];
        match client.write(holder, &next.hash, next.number, &text, &links) {
            Ok(_) => at = next,
            Err(refused) => {
                assert!(is_refused::<()>(Err(refused), Kind::Overloaded));
                let shorter = client.write(holder, &next.hash, next.number, "", &links);
                assert!(shorter.expect("room for less").0);
                break;
            }
        }
    }

    // All of them are still there, each with the one made before it.
    let mut at = client.read(&root).expect("read");
    for number in (0..made).rev() {
        at = client.read(at.link(0)).expect("read");
        assert_eq!(at.number, number);
    }

    // Without the last three quarters, it takes new ones again.
    let mut at = client.read(&root).expect("read");
    for _ in 0..made * 3 / 4 {
        at = client.read(at.link(0)).expect("read");
    }
    client.set(&root, 0, &[at.link(0)]);
    client.collect(store).expect("collect");
    for _ in 0..made / 2 {
        let new = client.create(store).expect("room again");
        client.write(&new, &[], 0, &text, &[]).expect("room again");
    }
    stop(handle);
    assert_eq!(wait(handle), Ok(Ended::Stopped));
    slots::free_range(handle, 3);
}
