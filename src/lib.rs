//! Neewer-Bridge: an ArtNet (DMX-over-UDP) to Neewer Bluetooth light bridge.
//!
//! The library crate holds the reusable building blocks; the binary (`main.rs`)
//! wires them into a CLI. The protocol encoders are byte-exact against the
//! official apps' reverse-engineered frames — see the `protocol` module docs.

pub mod artnet;
pub mod ble;
pub mod bridge;
pub mod clock;
pub mod commands;
pub mod config;
pub mod control;
pub mod controller;
pub mod desired;
pub mod driver;
pub mod firmware;
pub mod hci;
pub mod leftover;
pub mod light;
pub mod links;
pub mod logging;
pub mod merge;
pub mod models;
pub mod outage;
pub mod pace;
pub mod profile;
pub mod protocol;
pub mod recovery;
pub mod scan;
pub mod sdnotify;
pub mod shutdown;
pub mod status;
pub mod web;
