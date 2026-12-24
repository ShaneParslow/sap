//! Copies of values from messages laid out in different ways.

use super::{Error, Place, copy, field_of, moved_root};

const ROOT: Place = Place {
    segment: 0,
    word: 0,
};

/// The copy of the value that the first word of `segments` is to, and its capabilities.
fn copied(segments: &[&[u64]]) -> Result<(Vec<u64>, Vec<(u32, usize)>), Error> {
    let mut out = [0; 64];
    let mut capabilities = Vec::new();
    let len = copy::<Error>(segments, ROOT, &mut out, |index, word| {
        capabilities.push((index, word));
        Ok(())
    })?;
    Ok((out[..len].to_vec(), capabilities))
}

/// A struct pointer `offset` words on.
fn structure(offset: i32, data: u64, pointers: u64) -> u64 {
    u64::from((offset << 2) as u32) | data << 32 | pointers << 48
}

/// A pointer `offset` words on, to a list of `count` bytes.
fn bytes(offset: i32, count: u64) -> u64 {
    u64::from((offset << 2) as u32) | 1 | 2 << 32 | count << 35
}

/// A far pointer to a pointer at `word` of `segment`, or, if `double`, to two there.
fn far(segment: u64, word: u64, double: bool) -> u64 {
    2 | u64::from(double) << 2 | word << 3 | segment << 32
}

/// The third capability of a message's table.
const THIRD: u64 = 3 | 2 << 32;

/// A struct with one word of data, 7, and pointers to 3 bytes and to a capability.
fn value() -> (Vec<u64>, Vec<(u32, usize)>) {
    let words = vec![structure(0, 1, 2), 7, bytes(1, 3), 0, 0x030201];
    (words, vec![(2, 3)])
}

#[test]
fn one_segment() {
    // With words between the parts, zeros at the struct's ends, and more than the
    // list's bytes in its last word.
    let message = [
        structure(1, 2, 3),
        99,
        7,
        0,
        bytes(3, 3),
        THIRD,
        0,
        99,
        0xff_030201,
    ];
    assert_eq!(copied(&[&message]), Ok(value()));

    let (words, _) = value();
    assert_eq!(field_of(&words, 0, 1), Some(3));
    assert_eq!(field_of(&words, 0, 2), None, "past its pointers");
    assert_eq!(field_of(&words, 2, 0), None, "of a list");
    assert_eq!(field_of(&words, 3, 0), None, "of nothing");
}

#[test]
fn several_segments() {
    // The struct is in the second, behind one far pointer; its list in the third,
    // behind two in the fourth.
    let first = [far(1, 1, false)];
    let second = [99, structure(0, 1, 2), 7, far(3, 0, true), THIRD];
    let third = [99, 0x030201];
    let fourth = [far(2, 1, false), bytes(0, 3)];
    assert_eq!(copied(&[&first, &second, &third, &fourth]), Ok(value()));
}

#[test]
fn malformed() {
    let malformed = Err(Error::Malformed);
    assert_eq!(copied(&[&[structure(0, 1, 0)]]), malformed, "past the end");
    assert_eq!(copied(&[&[structure(-9, 1, 0), 1]]), malformed, "before it");
    assert_eq!(copied(&[&[far(1, 0, false)]]), malformed, "no such segment");
    assert_eq!(
        copied(&[&[far(0, 0, false)]]),
        malformed,
        "to a far pointer"
    );
    assert_eq!(
        copied(&[&[far(0, 0, true), 0]]),
        malformed,
        "to itself twice"
    );
    // A struct whose pointer is to itself, copied for as long as there is room.
    let endless = [structure(0, 0, 1), structure(-1, 0, 1)];
    assert_eq!(copied(&[&endless]), Err(Error::TooLong));

    assert_eq!(copied(&[&[0]]), Err(Error::NotStruct), "left out");
    assert_eq!(
        copied(&[&[bytes(0, 1), 1]]),
        Err(Error::NotStruct),
        "a list"
    );
    assert_eq!(copied(&[&[THIRD]]), Err(Error::NotStruct));
    let long = [structure(0, 64, 0)].into_iter().chain([1; 64]);
    let long: Vec<u64> = long.collect();
    assert_eq!(copied(&[&long]), Err(Error::TooLong));
}

/// A copy put in the middle of a message, with the field that has it.
#[test]
fn placed() {
    let (words, _) = value();
    let mut message = vec![0, 99];
    message.extend(&words);
    message[0] = moved_root(words[0], 2, 0);
    message[2 + 3] = THIRD;
    assert_eq!(copied(&[&message]), Ok(value()));
}
