//! Portable APAC tools for `mapac`. Inspect configurations with [`config::parse_cookie`],
//! export audio with [`decode::decode_sq_to_file`] and compare PCM with [`compare::compare`].

pub mod compare;
pub mod config;
pub mod decode;
pub mod implementation;
mod input;
pub mod model;
pub mod output;
pub mod packets;
pub mod parse_packets;
pub mod signal;

pub mod error;
use apac_core::{identity, inspect};
