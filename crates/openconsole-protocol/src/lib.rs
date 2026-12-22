#![doc = include_str!("../README.md")]

pub use sdk::{Client, VtStream};

mod auth;
pub mod client;
pub mod credential;
pub mod handoff;
/// Named-pipe transport, namespace validation and peer identity checks.
pub mod pipe;
mod sdk;

/// Per-session capability, cleared on drop. Never send this over the wire.
pub type Secret = zeroize::Zeroizing<[u8; 32]>;

/// Generate a new independent 256-bit capability using the operating system.
pub fn generate_key() -> std::io::Result<Secret> {
    let mut key = Secret::default();
    auth::random(&mut key[..])?;
    Ok(key)
}
