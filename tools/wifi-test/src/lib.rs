#![cfg(test)]
#![allow(dead_code)]
extern crate alloc;
// Siblings, as in src/net/wifi/mod.rs, so that their `use super::` works.
#[path = "../../../src/net/wifi/ap.rs"]
mod ap;
#[path = "../../../src/net/wifi/crypto.rs"]
mod crypto;
#[path = "../../../src/net/wifi/frame.rs"]
mod frame;
#[path = "../../../src/net/wifi/station.rs"]
mod station;
#[path = "../../../src/net/wifi/wpa.rs"]
mod wpa;

mod crypto_tests;
mod station_tests;
