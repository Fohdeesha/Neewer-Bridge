//! New firmware for a light: what can be checked about an image before a light
//! gets it, and sending it. The `ota` command and the web page both go through
//! here.
//!
//! A light takes any image whose bytes add up, another model's too, and one that
//! does not start cannot be put right over the air. So everything that can be
//! said against an image is said here first: its size, whether it looks like a
//! program for a light at all ([`Image::new`]), and which light it is for
//! ([`name`]).

pub mod name;
mod transfer;

use anyhow::{bail, Result};

use crate::protocol::ota::Header;

pub use transfer::{block_kind, transfer, Link, Progress, Sink, FRAGMENT_GAP, MAX_FRAGMENT_GAP};

/// Smaller than this is no program, larger no light has room for.
const MIN_SIZE: usize = 1024;
pub const MAX_SIZE: usize = 1024 * 1024;

/// An image that has passed every check that needs no light.
#[derive(Clone)]
pub struct Image {
    bytes: Vec<u8>,
    header: Header,
    names: Vec<String>,
}

/// Not the bytes: this ends up in logs.
impl std::fmt::Debug for Image {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Image({} bytes, {:?})", self.bytes.len(), self.header.version)
    }
}

impl Image {
    /// `version` is what the light will say it runs; `name` goes along for show.
    pub fn new(bytes: Vec<u8>, version: [u8; 3], name: &str) -> Result<Self> {
        if bytes.len() < MIN_SIZE {
            bail!("it is only {} bytes, that is no firmware", bytes.len());
        }
        if bytes.len() > MAX_SIZE {
            bail!("it is {} KB, no light has room for that", bytes.len() / 1024);
        }
        // Most images start with where the stack begins (in RAM) and where the
        // program does (odd, for the instruction set these chips have), the others
        // have the Bluetooth name of their light in them. A web page saved by
        // mistake or a zip has neither.
        let names = name::names_inside(&bytes);
        let word = |at: usize| u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
        let program = (0x2000_0000..0x2008_0000).contains(&word(0)) && word(4) % 2 == 1;
        if !program && names.is_empty() {
            bail!("it does not look like firmware for a light (it begins {:08x} {:08x})", word(0), word(4));
        }
        let header = Header::for_image(&bytes, version, name);
        Ok(Self { bytes, header, names })
    }

    pub fn size(&self) -> usize {
        self.bytes.len()
    }

    pub fn version(&self) -> [u8; 3] {
        self.header.version
    }

    /// The Bluetooth names in it, see [`name::check_model`].
    pub fn names(&self) -> &[String] {
        &self.names
    }

    /// What the light adds up and compares before it installs anything.
    pub fn check_code(&self) -> u32 {
        self.header.check_code
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A plausible image of `len` bytes, no two blocks of it alike.
    pub(crate) fn program(len: usize) -> Vec<u8> {
        let mut bytes: Vec<u8> = (0..len).map(|i| (i / 128 + i % 7) as u8).collect();
        bytes[..8].copy_from_slice(&[0x80, 0x0e, 0x00, 0x20, 0x81, 0x21, 0x00, 0x00]);
        bytes
    }

    #[test]
    fn only_what_looks_like_a_program_becomes_an_image() {
        let image = Image::new(program(5000), [0, 1, 4], "TL21C").unwrap();
        assert_eq!((image.size(), image.version()), (5000, [0, 1, 4]));
        assert_eq!(image.check_code(), program(5000).iter().map(|&b| u32::from(b)).sum::<u32>());
        assert_eq!(format!("{image:?}"), "Image(5000 bytes, [0, 1, 4])");

        let refused = |bytes: Vec<u8>| format!("{:#}", Image::new(bytes, [1, 0, 0], "x").unwrap_err());
        assert!(refused(program(1000)).contains("only 1000 bytes"));
        assert!(refused(program(MAX_SIZE + 1)).contains("no light has room"));
        let mut page = b"<!DOCTYPE html><html><head><title>404</title>".to_vec();
        page.resize(4000, b' ');
        assert!(refused(page).contains("does not look like firmware"));
        let mut zip = program(4000);
        zip[..4].copy_from_slice(b"PK\x03\x04");
        assert!(refused(zip).contains("does not look like firmware"));
        // Cut off at the front: a stack in RAM, but nowhere to start.
        let mut even = program(4000);
        even[4] = 0x80;
        assert!(refused(even.clone()).contains("does not look like firmware"));
        // The larger lights have another chip, whose images begin differently.
        even[2000..2013].copy_from_slice(b"NW-20230108&\0");
        assert_eq!(Image::new(even, [1, 0, 0], "x").unwrap().names(), ["NW-20230108"]);
    }
}
