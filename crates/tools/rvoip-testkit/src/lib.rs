//! Reusable fakes and conformance suites for testing code built on
//! [`rvoip_core`].
//!
//! - [`FakeConnectionAdapter`] is a scriptable
//!   [`ConnectionAdapter`](rvoip_core::adapter::ConnectionAdapter): the test
//!   pushes [`AdapterEvent`](rvoip_core::adapter::AdapterEvent)s through the
//!   sender it is built with, and reads back every command the orchestrator
//!   sent it from [`FakeConnectionAdapter::calls`].
//! - [`FakeMediaStream`] is a channel-backed
//!   [`MediaStream`](rvoip_core::stream::MediaStream): the test injects
//!   inbound frames and observes the frames written to it.
//! - [`accepted_inbound_call`] wires one fake adapter and stream into a fresh
//!   [`Orchestrator`](rvoip_core::orchestrator::Orchestrator) and accepts one
//!   inbound Connection into a voice Session.
//! - [`conformance`] holds the behaviour every
//!   [`MessageStore`](rvoip_core::store::MessageStore),
//!   [`ConversationStore`](rvoip_core::store::ConversationStore) and
//!   [`VconStore`](rvoip_core::store::VconStore) must show. A backend crate
//!   calls these from its own tests with its own store.
//!
//! There is no fake signaling layer: signaling is internal to each adapter
//! and rvoip-core has no signaling trait to fake. Drive the orchestrator
//! through [`FakeConnectionAdapter`]'s event sender instead.
//!
//! This crate is a dev-dependency. Its fakes never touch the network.

#![warn(missing_docs)]

mod adapter;
mod call;
pub mod conformance;
mod stream;

pub use adapter::{AdapterCall, FakeConnectionAdapter, FakeConnectionAdapterBuilder};
pub use call::{accepted_inbound_call, AcceptedCall};
pub use stream::{FakeMediaStream, DEFAULT_CHANNEL_CAPACITY};

/// Compiles and runs the README's Rust examples as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
