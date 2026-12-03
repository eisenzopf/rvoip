//! Per-run test credentials and nonces.
//!
//! Generated at run time rather than written into the source: the values
//! only have to match between the two ends of one test, and a fresh value
//! per run keeps fixtures out of static credential scans. Each value mixes
//! upper case, lower case and digits, so it also meets the default
//! `users-core` password policy. Files that need only this include it with
//! `#[path = "support/run_secret.rs"] mod run_secret;`.

#![allow(dead_code)]

use std::sync::OnceLock;

/// A fresh 18-character value with upper case, lower case and digits.
pub fn run_secret() -> String {
    let mut secret = String::with_capacity(18);
    for _ in 0..6 {
        secret.push(char::from(b'A' + rand::random::<u8>() % 26));
        secret.push(char::from(b'a' + rand::random::<u8>() % 26));
        secret.push(char::from(b'0' + rand::random::<u8>() % 10));
    }
    secret
}

/// One value per `slot`, fixed for the life of the test process.
pub fn process_secret(slot: &'static OnceLock<String>) -> &'static str {
    slot.get_or_init(run_secret)
}
