//! # Ferrum Desktop Protocol (`fdp-protocol`)
//!
//! Pure-Rust, cross-platform wire framing, authentication, key mapping, and content-adaptive
//! hybrid tile codecs for **FerrumDesk** (`ferrumd`) and **FerrumTerm**.

pub mod auth;
pub mod codec;
pub mod error;
pub mod keysym;
pub mod messages;
pub mod wire;

pub use error::{ProtocolError, Result};
pub use messages::*;
