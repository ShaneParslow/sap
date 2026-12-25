//! Frames on lines that lose and change bytes, and connections that end anyhow.

use super::{Decoder, Error, Frame, MAX_PAYLOAD, Session, begin, checksum, stuff, unstuff};

/// Bytes of all kinds, with zeros in different places.
fn samples() -> Vec<Vec<u8>> {
    let mut samples = vec![vec![], vec![0], vec![0, 0], vec![1], vec![0, 1, 0]];
    for length in [253, 254, 255, 508, 509, MAX_PAYLOAD] {
        samples.push(vec![7; length]);
        samples.push([vec![7; length - 1], vec![0]].concat());
        samples.push((0..length).map(|i| i as u8).collect());
    }
    samples
}

#[test]
fn stuffing() {
    for bytes in samples() {
        let mut stuffed = Vec::new();
        stuff(&bytes, &mut stuffed);
        assert!(!stuffed.contains(&0));
        assert!(stuffed.len() <= bytes.len() + bytes.len() / 254 + 1);
        assert_eq!(unstuff(&stuffed), Some(bytes));
    }
    assert_eq!(unstuff(&[5, 1, 2]), None, "a run that is cut off");
}

#[test]
fn known_checksum() {
    assert_eq!(checksum(&[b"12345", b"6789"]), 0xcbf4_3926);
}

/// The bytes that `frames` bring on the connection of `session`.
fn received(session: &mut Session, frames: Vec<Frame>) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    for frame in frames {
        assert!(session.has(&frame));
        bytes.extend(session.receive(frame)?);
    }
    Ok(bytes)
}

#[test]
fn a_connection() {
    let samples = samples().concat();
    let mut here = Session::open(5);
    let line = here.send(&samples);
    for piece in [1, 100, line.len()] {
        let mut decoder = Decoder::new();
        let frames: Vec<Frame> = line
            .chunks(piece)
            .flat_map(|bytes| decoder.take(bytes))
            .collect();
        let mut there = Session::accept(&frames[0]).expect("it opens one");
        assert_eq!(received(&mut there, frames).as_ref(), Ok(&samples));

        let answer = Decoder::new().take(&there.send(b"yes"));
        assert_eq!(received(&mut Session::open(5), answer), Ok(b"yes".to_vec()));
        let end = Decoder::new().take(&Session::open(5).end());
        assert!(
            Session::accept(&end[0]).is_none(),
            "a goodbye opens nothing"
        );
        assert_eq!(received(&mut Session::open(5), end), Err(Error::Ended));
    }
}

/// Whatever was on the line before, a connection that begins is heard whole.
#[test]
fn after_anything() {
    let other = Session::open(1).send(&[9; 1000]);
    let long = vec![3; 20_000];
    let befores = [&b""[..], &[0], &[0, 0, 0], b"hello", &other[..500], &long];
    for before in befores {
        let mut decoder = Decoder::new();
        assert_eq!(decoder.take(before), []);
        let frames = decoder.take(&Session::open(2).send(b"first"));
        assert_eq!(frames.len(), 1);
        assert_eq!((frames[0].connection, frames[0].place), (2, 0));
        assert_eq!(frames[0].payload, b"first");
    }
}

/// A byte changed or lost anywhere, or a whole frame, is noticed.
#[test]
fn losses() {
    let mut here = Session::open(3);
    let first = here.send(b"one");
    let second = here.send(b"two and a zero\0");
    let third = here.send(b"!");
    let line = [&first[..], &second].concat();
    let expected = b"onetwo and a zero\0";

    for at in 0..line.len() {
        let mut changed = line.clone();
        changed[at] ^= 1;
        let mut lost = line.clone();
        lost.remove(at);
        for line in [changed, lost] {
            let mut decoder = Decoder::new();
            let mut frames = decoder.take(&line);
            // One that comes later, to notice a last one that is missing.
            frames.extend(decoder.take(&third));
            let result = received(&mut Session::open(3), frames);
            let whole = [&expected[..], b"!"].concat();
            assert!(result == Err(Error::Lost) || result == Ok(whole), "{at}");
        }
    }
    let result = received(&mut Session::open(3), Decoder::new().take(&second));
    assert_eq!(result, Err(Error::Lost));
}

/// An end that starts again ends the connections that there were, but not one that it has
/// yet to hear of.
#[test]
fn starting_again() {
    let mut here = Session::open(7);
    let begun = || Decoder::new().take(&begin()).remove(0);
    assert!(!here.has(&begun()), "nothing has arrived on this one");
    assert!(Session::accept(&begun()).is_none(), "it opens nothing");
    assert_eq!(Session::refuse(&begun()), [], "nor is it answered");

    let answer = Decoder::new().take(&Session::open(7).send(b"yes"));
    assert_eq!(received(&mut here, answer), Ok(b"yes".to_vec()));
    assert_eq!(received(&mut here, vec![begun()]), Err(Error::Ended));
}
