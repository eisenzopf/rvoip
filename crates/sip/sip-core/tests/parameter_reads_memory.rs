//! Reading a parameter or an attribute must give back all the memory it took.

use ordered_float::NotNan;
use rvoip_sip_core::types::param::Param;
use rvoip_sip_core::types::sdp::{MediaDescription, ParsedAttribute};
use rvoip_sip_core::types::{Address, Contact, Uri};
use std::alloc::{GlobalAlloc, Layout, System};
use std::borrow::Cow;
use std::cell::Cell;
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
/// one warm-up run left behind.
fn kept_after(work: impl Fn()) -> isize {
    work();
    let before = LIVE.with(Cell::get);
    for _ in 0..ROUNDS {
        work();
    }
    LIVE.with(Cell::get) - before
}

fn address() -> Address {
    let mut address = Address::new(Uri::from_str("sip:alice@example.com").expect("a uri"));
    address.set_tag("a1");
    address.set_param("note", Some("text"));
    address.params.extend([
        Param::Expires(3600),
        Param::Q(NotNan::new(0.7).unwrap()),
        Param::Received("192.0.2.4".parse().unwrap()),
        Param::Ttl(16),
        Param::Rport(Some(5062)),
        Param::Duration(30),
        Param::Lr,
    ]);
    address
}

#[test]
fn reading_typed_parameters_keeps_no_memory() {
    let address = address();
    for key in ["expires", "q", "received", "ttl", "rport", "duration"] {
        assert!(
            matches!(address.get_param(key), Some(Some(_))),
            "{key} is not read as a value: {:?}",
            address.params
        );
        let kept = kept_after(|| {
            let _ = address.get_param(key);
        });
        assert_eq!(kept, 0, "bytes kept after {ROUNDS} reads of {key}");
    }
}

#[test]
fn the_values_read_are_the_values_written() {
    let address = address();
    assert_eq!(address.get_param("expires"), Some(Some("3600".into())));
    assert_eq!(address.get_param("ttl"), Some(Some("16".into())));
    assert_eq!(address.get_param("rport"), Some(Some("5062".into())));
    assert_eq!(
        address.get_param("received"),
        Some(Some("192.0.2.4".into()))
    );
    assert_eq!(address.get_param("lr"), Some(None));
    assert_eq!(address.get_param("absent"), None);
    // Text is lent, not copied.
    assert!(matches!(
        address.get_param("tag"),
        Some(Some(Cow::Borrowed("a1")))
    ));
    assert!(matches!(
        address.get_param("note"),
        Some(Some(Cow::Borrowed("text")))
    ));
    // A bare `rport` is a flag.
    let mut flagged = address.clone();
    flagged
        .params
        .retain(|param| !matches!(param, Param::Rport(_)));
    flagged.params.push(Param::Rport(None));
    assert_eq!(flagged.get_param("rport"), Some(None));
}

#[test]
fn a_contacts_expires_and_q_keep_no_memory() {
    let contact = Contact::from_str("<sip:alice@example.com>;expires=3600;q=0.7").expect("contact");
    assert_eq!(contact.expires(), Some(3600));
    assert_eq!(contact.q().map(|q| q.into_inner()), Some(0.7));
    let kept = kept_after(|| {
        let _ = contact.expires();
        let _ = contact.q();
    });
    assert_eq!(kept, 0, "bytes kept after {ROUNDS} reads");
}

#[test]
fn reading_the_packet_time_keeps_no_memory() {
    let mut media =
        MediaDescription::new("audio", 49170, "RTP/AVP", vec!["0".to_string()]).with_attribute(
            ParsedAttribute::Value("mid".to_string(), "audio".to_string()),
        );
    media.generic_attributes.push(ParsedAttribute::Ptime(20));
    assert_eq!(
        media.get_generic_attribute_value("ptime"),
        Some(Some("20".into()))
    );
    assert!(matches!(
        media.get_generic_attribute_value("mid"),
        Some(Some(Cow::Borrowed("audio")))
    ));
    let kept = kept_after(|| {
        let _ = media.get_generic_attribute_value("ptime");
    });
    assert_eq!(kept, 0, "bytes kept after {ROUNDS} reads");
}
