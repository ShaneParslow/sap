//! Messages as `Message` writes them, read by Cap'n Proto itself. There is no schema here, so
//! the tests read the root struct's fields through lists of structs that `capnp` knows
//! (`schema_capnp`): what matters is where numbers, texts and data end up.

use capnp::message::{Builder, HeapAllocator, Reader, ReaderOptions, SegmentArray};
use capnp::schema_capnp::{annotation, code_generator_request, node};

use crate::{Message, as_bytes, to_words};

/// `message` in canonical form, as settings are.
fn canonical(message: Builder<HeapAllocator>) -> Vec<u8> {
    let words = message.into_reader().canonicalize().unwrap();
    capnp::Word::words_to_bytes(&words).to_vec()
}

/// Call `check` with a reader of `message`.
fn read(message: Message, check: impl FnOnce(&Reader<SegmentArray>)) {
    let words = to_words(&message.into_bytes());
    let segment = [as_bytes(&words)];
    check(&Reader::new(
        SegmentArray::new(&segment),
        ReaderOptions::new(),
    ));
}

/// The size of `node` in the schema of schemas: `id` is its first word, `displayName` its first
/// pointer, `displayNamePrefixLength` number 2 of its `UInt32`s.
const DATA: usize = 5;
const POINTERS: usize = 6;

#[test]
fn numbers_and_pointers_go_where_the_struct_has_them() {
    let mut message = Message::new(DATA, POINTERS, &[]).unwrap();
    message.set_number(0, 7).unwrap();
    message.set_number(1, 9).unwrap();
    message.set_number(2, 11).unwrap();
    assert_eq!(message.has(0), Ok(false));
    message.set_text(0, "a name longer than a word").unwrap();
    assert_eq!(message.has(0), Ok(true));

    read(message, |message| {
        let node = message.get_root::<node::Reader>().unwrap();
        assert_eq!(node.get_id(), 9 << 32 | 7);
        assert_eq!(node.get_display_name_prefix_length(), 11);
        let name = node.get_display_name().unwrap();
        assert_eq!(name, "a name longer than a word");
    });
}

#[test]
fn settings_stay_when_the_struct_grows() {
    let mut settings = Builder::new_default();
    let mut node = settings.init_root::<node::Builder>();
    node.set_id(5);
    node.set_display_name("from the settings");
    // The canonical form leaves out the words and pointers after these.
    let settings = canonical(settings);

    let mut message = Message::new(DATA, POINTERS, &settings).unwrap();
    assert_eq!(message.has(0), Ok(true));
    message.set_number(2, 11).unwrap();
    read(message, |message| {
        let node = message.get_root::<node::Reader>().unwrap();
        assert_eq!(node.get_id(), 5);
        assert_eq!(node.get_display_name_prefix_length(), 11);
        assert_eq!(node.get_display_name().unwrap(), "from the settings");
    });
}

#[test]
fn a_message_can_be_put_into_another() {
    let mut other = Builder::new_default();
    let nodes = other.init_root::<capnp::any_pointer::Builder>();
    let mut nodes: capnp::struct_list::Builder<node::Owned> = nodes.initn_as(2);
    nodes.reborrow().get(0).set_id(1);
    let mut second = nodes.get(1);
    second.set_id(2);
    second.set_display_name("the second");
    let other = to_words(other.get_segments_for_output()[0]);

    // `nodes` is the first pointer of this struct, which has no numbers.
    let mut message = Message::new(0, 4, &[]).unwrap();
    message.set_data(3, &[1, 2, 3]).unwrap();
    message.set_message(0, &other).unwrap();
    read(message, |message| {
        let request = message.get_root::<code_generator_request::Reader>();
        let nodes = request.unwrap().get_nodes().unwrap();
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes.get(0).get_id(), 1);
        assert_eq!(nodes.get(1).get_display_name().unwrap(), "the second");
    });
}

#[test]
fn what_doesnt_fit_the_struct_is_refused() {
    let mut message = Message::new(1, 1, &[]).unwrap();
    assert!(message.set_number(2, 1).is_err());
    assert!(message.set_text(1, "text").is_err());
    assert!(message.has(1).is_err());

    // Settings with more pointers than the program knows of.
    let mut settings = Builder::new_default();
    let mut node = settings.init_root::<node::Builder>();
    node.reborrow().set_display_name("a name");
    node.init_annotations(1).get(0).set_id(3);
    assert!(Message::new(DATA, 1, &canonical(settings)).is_err());

    // Not in canonical form: what is left out is written.
    let mut settings = Builder::new_default();
    settings.init_root::<annotation::Builder>();
    let settings = settings.get_segments_for_output()[0].to_vec();
    assert!(Message::new(DATA, POINTERS, &settings).is_err());
}
