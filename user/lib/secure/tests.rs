//! Both ends against each other, with what carries the bytes between them doing what it
//! likes.

use super::*;

const ALICE: [u8; 32] = [1; 32];
const BOB: [u8; 32] = [2; 32];

/// Two ends, the first of which connects, and what each has received.
struct Pair {
    ends: [Secure; 2],
    received: [Vec<u8>; 2],
}

impl Pair {
    fn new(expected: Option<PublicKey>) -> Self {
        Pair {
            ends: [
                Secure::connect(&KeyPair::new(ALICE), expected, [3; 32]),
                Secure::accept(&KeyPair::new(BOB), [4; 32]),
            ],
            received: Default::default(),
        }
    }

    /// Carry what there is, in pieces of `size` bytes, until neither end has any more.
    fn carry(&mut self, size: usize) -> Result<(), Error> {
        loop {
            let mut is_any = false;
            for from in [0, 1] {
                let to = 1 - from;
                for piece in self.ends[from].take_output().chunks(size) {
                    is_any = true;
                    let received = self.ends[to].receive(piece)?;
                    self.received[to].extend(received);
                }
            }
            if !is_any {
                return Ok(());
            }
        }
    }
}

fn public(private: [u8; 32]) -> PublicKey {
    KeyPair::new(private).public()
}

#[test]
fn both_hear_who_the_other_is_and_what_it_says() {
    for size in [1, 7, 4096, usize::MAX] {
        let mut pair = Pair::new(Some(public(BOB)));
        // Before anything is known, and more than a record has.
        let long: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
        pair.ends[0].send(b"early, ");
        pair.ends[1].send(b"also early");
        pair.ends[0].send(&long);
        assert_eq!(pair.ends[0].other(), None);
        pair.carry(size).unwrap();

        assert_eq!(pair.ends[0].other(), Some(public(BOB)));
        assert_eq!(pair.ends[1].other(), Some(public(ALICE)));
        assert_eq!(pair.received[0], b"also early");
        assert_eq!(pair.received[1], [&b"early, "[..], &long].concat());

        pair.ends[1].send(b", and later");
        pair.carry(size).unwrap();
        assert_eq!(pair.received[0], b"also early, and later");
    }
}

#[test]
fn nothing_goes_to_another_than_the_one_expected() {
    let mut pair = Pair::new(Some(public([5; 32])));
    pair.ends[0].send(b"secret");
    assert_eq!(pair.carry(100), Err(Error::OtherKey(public(BOB))));
    assert_eq!(pair.ends[0].other(), None);
    assert!(pair.ends[0].take_output().is_empty());
    assert_eq!(pair.ends[0].receive(b""), Err(Error::Ended));
}

/// Whatever single byte is changed on the way, whoever receives it notices, and hears
/// nothing that wasn't said.
#[test]
fn a_changed_byte_ends_it() {
    let script = |change: Option<usize>| {
        let mut pair = Pair::new(Some(public(BOB)));
        pair.ends[0].send(b"question");
        let mut at = 0;
        let mut result = Ok(());
        for from in [0, 1, 0, 1] {
            if from == 1 && pair.ends[1].other().is_some() {
                pair.ends[1].send(b"answer");
            }
            let mut bytes = pair.ends[from].take_output();
            if let Some(change) = change
                && (at..at + bytes.len()).contains(&change)
            {
                bytes[change - at] ^= 1;
            }
            at += bytes.len();
            match pair.ends[1 - from].receive(&bytes) {
                Ok(received) => pair.received[1 - from].extend(received),
                Err(error) => {
                    result = Err(error);
                    break;
                }
            }
        }
        (at, result, pair.received)
    };

    let (length, result, received) = script(None);
    assert_eq!(result, Ok(()));
    assert_eq!(received, [b"answer".to_vec(), b"question".to_vec()]);

    for change in 0..length {
        let (_, result, [answer, question]) = script(Some(change));
        assert!(answer.is_empty() || answer == b"answer");
        assert!(question.is_empty() || question == b"question");
        // Where a length is larger now, the end waits for more, and can still say
        // something itself.
        let is_all = !answer.is_empty() && !question.is_empty();
        assert!(!is_all, "byte {change}: {result:?}");
    }
}

#[test]
fn records_that_come_twice_or_not_at_all_end_it() {
    for skip in [false, true] {
        let mut pair = Pair::new(None);
        pair.carry(1000).unwrap();
        pair.ends[0].send(b"one");
        let one = pair.ends[0].take_output();
        pair.ends[0].send(b"two");
        let two = pair.ends[0].take_output();

        let bob = &mut pair.ends[1];
        if !skip {
            assert_eq!(bob.receive(&one).unwrap(), b"one");
            assert_eq!(bob.receive(&one), Err(Error::Forged));
        } else {
            assert_eq!(bob.receive(&two), Err(Error::Forged));
        }
        assert_eq!(bob.receive(&two), Err(Error::Ended));
    }
}

#[test]
fn another_protocol_is_refused_at_its_first_wrong_byte() {
    let mut bob = Secure::accept(&KeyPair::new(BOB), [4; 32]);
    assert_eq!(bob.receive(b"sap"), Ok(Vec::new()));
    assert_eq!(bob.receive(b"!"), Err(Error::OtherProtocol));
}

/// It is what others mean by the name: a connection with `snow` as it comes, whose random
/// bytes are its own.
#[test]
fn the_other_end_can_be_any_noise() {
    let key = KeyPair::new(ALICE);
    let mut alice = builder(&key, [9; 32]).build_initiator().unwrap();
    let mut bob = Secure::accept(&KeyPair::new(BOB), [4; 32]);
    let mut message = [0; 200];

    let length = alice.write_message(&[], &mut message).unwrap();
    // The first message is a public key.
    assert_eq!(length, 32);
    let mut wire = PREAMBLE.to_vec();
    append_record(&mut wire, &message[..length]);
    bob.receive(&wire).unwrap();

    let answer = bob.take_output();
    alice.read_message(&answer[LENGTH..], &mut message).unwrap();
    let length = alice.write_message(&[], &mut message).unwrap();
    let mut wire = Vec::new();
    append_record(&mut wire, &message[..length]);
    bob.receive(&wire).unwrap();
    assert_eq!(bob.other(), Some(key.public()));
}

/// From RFC 7748, section 6.1.
#[test]
fn public_keys_are_x25519s() {
    let private = hex("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
    let public = "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a";
    assert_eq!(KeyPair::new(private).public().to_string(), public);
}

#[test]
fn keys_are_read_as_they_are_written() {
    let key = public(ALICE);
    assert_eq!(key.to_string().parse(), Ok(key));
    let not_keys = ["", "12", &"g".repeat(64), &"+1".repeat(32), &"1".repeat(65)];
    for text in not_keys {
        assert_eq!(text.parse::<PublicKey>(), Err(NotAKey));
    }
}

fn hex(text: &str) -> [u8; 32] {
    core::array::from_fn(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).unwrap())
}
