//! Values that must not leak through formatting, logging, or serialization.

mod credential;
mod secret;

pub use credential::{Credential, CredentialOrigin};
pub use secret::{REDACTED, SecretString};
