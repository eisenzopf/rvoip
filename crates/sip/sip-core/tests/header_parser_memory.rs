//! Parsing a header value must give back all the memory it took.
//!
//! The first input was found by the `header` fuzz target.

use rvoip_sip_core::parser::headers::www_authenticate::parse_www_authenticate;
use rvoip_sip_core::types::Contact;
use rvoip_sip_core::{parse_message, Header, HeaderName, TypedHeader};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::convert::TryFrom;
use std::str::FromStr;

struct Counting;

thread_local! {
    /// Bytes this thread holds: what it took less what it gave back.
    static LIVE: Cell<isize> = const { Cell::new(0) };
}

fn count(change: isize) {
    // A thread that is being torn down counts nothing.
    let _ = LIVE.try_with(|live| live.set(live.get() + change));
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size() as isize);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count(-(layout.size() as isize));
        System.dealloc(ptr, layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count(new_size as isize - layout.size() as isize);
        System.realloc(ptr, layout, new_size)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const ROUNDS: usize = 2_000;

/// Bytes this thread still holds after `ROUNDS` runs of `work`, beyond what
/// one warm-up run left behind. The parsers work on the calling thread.
fn kept_after(work: impl Fn()) -> isize {
    work();
    let before = LIVE.with(Cell::get);
    for _ in 0..ROUNDS {
        work();
    }
    LIVE.with(Cell::get) - before
}

/// As the fuzz target reads its input: a name, a colon, a value.
fn typed(input: &[u8]) {
    let input = std::str::from_utf8(input).expect("text");
    let (name, value) = input.split_once(':').expect("a header line");
    let name = HeaderName::from_str(name.trim()).expect("a header name");
    let header = Header::text(name, value.trim());
    let _ = TypedHeader::try_from(&header);
}

const FOUND: &[u8] = b"www-authenticate:\x004Cnhenticateref%sp/1refsspaCK`/\nRSeq: 7+\n\t\t+Ptent\x04\x083\x00-+\n\t\t+Ptent\x04\x08&\x00-P/1}\n\t\t+Pt\x00-+\x01;I`B";

const FOLDED: &[u8] =
    b"Digest realm=\"example.com\",\r\n nonce=\"dcd98b7102dd2f0e8b11d0f600bfb0c093\",\r\n\talgorithm=MD5";

#[test]
fn the_found_input_keeps_no_memory() {
    let kept = kept_after(|| typed(FOUND));
    assert_eq!(kept, 0, "bytes kept after {ROUNDS} values");
}

#[test]
fn a_folded_challenge_keeps_no_memory() {
    let kept = kept_after(|| {
        let (rest, challenges) = parse_www_authenticate(FOLDED).expect("a challenge");
        assert!(rest.is_empty());
        assert_eq!(challenges.len(), 1);
    });
    assert_eq!(kept, 0, "bytes kept after {ROUNDS} values");
}

/// A message as it comes from the network. The message parser joins folded
/// lines itself, but a line feed alone before a folded line is left in the
/// value, and the header parser then sees a fold of its own.
#[test]
fn a_received_message_keeps_no_memory() {
    for value in [
        &b"Digest realm=\"example.com\",\r\n nonce=\"dcd98b7102dd2f0e\""[..],
        &b"Digest realm=\"example.com\",\n\r\n nonce=\"dcd98b7102dd2f0e\""[..],
        &b"Digest realm=\"example.com\",\n\n\tnonce=\"dcd98b7102dd2f0e\""[..],
    ] {
        let mut message = b"SIP/2.0 401 Unauthorized\r\n\
Via: SIP/2.0/UDP pc33.atlanta.example.com;branch=z9hG4bK776asdhds\r\n\
To: Bob <sip:bob@biloxi.example.com>;tag=a6c85cf\r\n\
From: Alice <sip:alice@atlanta.example.com>;tag=1928301774\r\n\
Call-ID: a84b4c76e66710@pc33.atlanta.example.com\r\n\
CSeq: 314159 INVITE\r\n\
WWW-Authenticate: "
            .to_vec();
        message.extend_from_slice(value);
        message.extend_from_slice(b"\r\nContent-Length: 0\r\n\r\n");
        parse_message(&message).expect("the message parses");
        let kept = kept_after(|| {
            let _ = parse_message(&message);
        });
        assert_eq!(
            kept,
            0,
            "bytes kept after {ROUNDS} messages with {:?}",
            String::from_utf8_lossy(value)
        );
    }
}

/// What is left over is told in the caller's own bytes, and a folded value
/// gives the same challenges as the same value on one line.
#[test]
fn a_folded_value_reads_as_the_same_value_on_one_line() {
    let one_line =
        b"Digest realm=\"example.com\", nonce=\"dcd98b7102dd2f0e8b11d0f600bfb0c093\", algorithm=MD5";
    let (rest, folded) = parse_www_authenticate(FOLDED).expect("folded");
    let (_, plain) = parse_www_authenticate(one_line).expect("one line");
    assert_eq!(folded, plain);
    let input = FOLDED.as_ptr_range();
    assert!(input.contains(&rest.as_ptr()) || rest.as_ptr() == input.end);

    // Something the parser leaves over stays left over, inside the input.
    let mut trailing = FOLDED.to_vec();
    trailing.extend_from_slice(b" @@");
    if let Ok((rest, _)) = parse_www_authenticate(&trailing) {
        assert!(!rest.is_empty());
        let input = trailing.as_ptr_range();
        assert!(input.contains(&rest.as_ptr()));
    }
}

/// The answer to a REGISTER is read this way, once per contact.
#[test]
fn reading_a_contacts_expiry_and_preference_keeps_no_memory() {
    for value in [
        "<sip:alice@example.com>;expires=3600;q=0.7",
        "<sip:alice@example.com>;expires=\"3600\";q=\"0.7\"",
    ] {
        let contact = Contact::from_str(value).expect("a contact");
        assert_eq!(contact.expires(), Some(3600), "{value}");
        assert_eq!(contact.q().map(|q| q.into_inner()), Some(0.7), "{value}");
        let kept = kept_after(|| {
            let _ = contact.expires();
            let _ = contact.q();
        });
        assert_eq!(kept, 0, "bytes kept after {ROUNDS} reads of {value}");
    }
}
