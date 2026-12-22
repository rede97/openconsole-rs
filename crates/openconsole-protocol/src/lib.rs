//! Local OpenConsole session transport and Windows credentials. No host runtime.
//! The v1 pipe prefix and authentication transcript remain wire-compatible with ReConsole.

mod auth;
pub mod client;
pub mod credential;
pub mod handoff;
pub mod pipe;

pub type Secret = zeroize::Zeroizing<[u8; 32]>;

pub fn generate_key() -> std::io::Result<Secret> {
    let mut key = Secret::default();
    auth::random(&mut key[..])?;
    Ok(key)
}
