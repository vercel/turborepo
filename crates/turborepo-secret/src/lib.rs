//! Values that must not leak through formatting, logging, or serialization.

mod credential;
mod secret;

pub use credential::Credential;
pub use secret::{REDACTED, SecretString};
