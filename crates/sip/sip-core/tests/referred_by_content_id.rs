//! The Referred-By content ID is returned however its value is stored.

use std::str::FromStr;

use rvoip_sip_core::types::address::Address;
use rvoip_sip_core::types::param::{GenericValue, Param};
use rvoip_sip_core::types::referred_by::ReferredBy;
use rvoip_sip_core::types::uri::Uri;

fn stored(value: GenericValue) -> ReferredBy {
    let mut address = Address::new(Uri::from_str("sip:alice@example.com").unwrap());
    address
        .params
        .push(Param::Other("cid".to_string(), Some(value)));
    ReferredBy::new(address)
}

#[test]
fn a_content_id_stored_as_a_token_is_returned() {
    let header = stored(GenericValue::Token("12345@example.com".to_string()));
    assert_eq!(header.cid(), Some("12345@example.com"));
}

#[test]
fn a_content_id_stored_as_quoted_text_is_returned() {
    let header = stored(GenericValue::Quoted("12345@example.com".to_string()));
    assert_eq!(header.cid(), Some("12345@example.com"));
}

#[test]
fn a_content_id_that_was_set_is_returned() {
    let address = Address::new(Uri::from_str("sip:alice@example.com").unwrap());
    let header = ReferredBy::new(address).with_cid("12345@example.com");
    assert_eq!(header.cid(), Some("12345@example.com"));
    // Setting it again replaces the value.
    let header = header.with_cid("67890@example.org");
    assert_eq!(header.cid(), Some("67890@example.org"));
}

#[test]
fn a_received_content_id_is_returned_in_every_written_form() {
    for (wire, expected) in [
        (
            "<sip:alice@example.com>;cid=12345@example.com",
            "12345@example.com",
        ),
        (
            "<sip:alice@example.com>;cid=\"12345@example.com\"",
            "12345@example.com",
        ),
        ("<sip:alice@example.com>;cid=abc123", "abc123"),
        ("<sip:alice@example.com>;cid=example.com", "example.com"),
        ("<sip:alice@example.com>;cid=192.0.2.7", "192.0.2.7"),
        ("<sip:alice@example.com>;CID=abc123", "abc123"),
        ("<sip:alice@example.com>;other=1;cid=abc123", "abc123"),
    ] {
        let header = ReferredBy::from_str(wire).unwrap_or_else(|error| panic!("{wire}: {error}"));
        assert_eq!(header.cid(), Some(expected), "{wire}");
    }
}

#[test]
fn a_header_without_a_content_id_has_none() {
    let header = ReferredBy::from_str("<sip:alice@example.com>;other=1").unwrap();
    assert_eq!(header.cid(), None);
}
