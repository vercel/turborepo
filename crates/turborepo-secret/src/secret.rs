use std::fmt;

use secrecy::{ExposeSecret, SecretBox, zeroize::Zeroize};
use serde::Deserialize;

/// A wrapper around a secret string that prevents accidental exposure through
/// `Debug`, `Display`, or `Serialize` formatting.
///
/// The inner value is only accessible through [`expose()`](Self::expose).
///
/// Backed by `secrecy::SecretBox<str>`, so the inner value is zeroized on drop.
#[derive(Clone)]
pub struct SecretString(SecretBox<str>);

pub const REDACTED: &str = "***";

impl SecretString {
    pub fn new(mut value: String) -> Self {
        let secret = Self(SecretBox::new(Box::from(value.as_str())));
        value.zeroize();
        secret
    }

    /// Returns a reference to the underlying secret value.
    ///
    /// # Security
    /// The caller is responsible for ensuring the returned value is not
    /// logged, serialized, or otherwise exposed unintentionally.
    pub fn expose(&self) -> &str {
        self.0.expose_secret()
    }
}

impl From<String> for SecretString {
    fn from(s: String) -> Self {
        Self::new(s)
    }
}

impl From<&str> for SecretString {
    fn from(s: &str) -> Self {
        Self(SecretBox::new(Box::from(s)))
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

impl PartialEq for SecretString {
    fn eq(&self, other: &Self) -> bool {
        self.0.expose_secret() == other.0.expose_secret()
    }
}

impl Eq for SecretString {}

impl<'de> Deserialize<'de> for SecretString {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        String::deserialize(deserializer).map(Self::new)
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;

    #[derive(Debug, Deserialize)]
    struct WireTokenRecord {
        token: SecretString,
        team_id: Option<String>,
    }

    #[test]
    fn redacted_constant_and_formatting_never_leak_secret() {
        assert_eq!(REDACTED, "***");

        for sentinel in [
            "synthetic-secret-token",
            "token with \"quotes\" and \\slash\\",
            "",
        ] {
            let secret = SecretString::new(sentinel.to_string());
            let debug_output = format!("{secret:?}");
            let pretty_debug = format!("{secret:#?}");
            let display_output = format!("{secret}");

            assert_eq!(debug_output, "***");
            assert_eq!(pretty_debug, "***");
            assert_eq!(display_output, "***");
            if !sentinel.is_empty() {
                assert!(!debug_output.contains(sentinel));
                assert!(!pretty_debug.contains(sentinel));
                assert!(!display_output.contains(sentinel));
            }
        }

        let record = WireTokenRecord {
            token: SecretString::from("synthetic-nested-token"),
            team_id: Some("team_123".to_string()),
        };
        let record_debug = format!("{record:?}");
        assert!(!record_debug.contains("synthetic-nested-token"));
        assert!(record_debug.contains("token: ***"));
        assert!(record_debug.contains("team_123"));
    }

    #[test]
    fn constructors_clone_and_equality_operate_on_inner_value() {
        let from_new = SecretString::new("synthetic-token".to_string());
        let from_string: SecretString = "synthetic-token".to_string().into();
        let from_str: SecretString = "synthetic-token".into();
        let cloned = from_new.clone();
        let different = SecretString::from("synthetic-other");

        assert_eq!(from_new.expose(), "synthetic-token");
        assert_eq!(from_string.expose(), "synthetic-token");
        assert_eq!(from_str.expose(), "synthetic-token");
        assert_eq!(cloned.expose(), "synthetic-token");
        assert_eq!(format!("{cloned:?}"), "***");
        assert_eq!(format!("{cloned}"), "***");

        assert_eq!(from_new, from_string);
        assert_eq!(from_new, from_str);
        assert_eq!(from_new, cloned);
        assert_ne!(from_new, different);
    }

    #[test]
    fn deserialize_captures_json_strings_and_rejects_non_strings() {
        for (json, expected) in [
            (r#""synthetic-secret-token""#, "synthetic-secret-token"),
            (r#""""#, ""),
            (
                r#""escaped\"quote\\slash\nline""#,
                "escaped\"quote\\slash\nline",
            ),
        ] {
            let secret: SecretString = serde_json::from_str(json).unwrap();
            assert_eq!(secret.expose(), expected);
            assert_eq!(format!("{secret:?}"), "***");
        }

        let record: WireTokenRecord =
            serde_json::from_str(r#"{"token":"synthetic-wire-token","team_id":"team_9"}"#).unwrap();
        assert_eq!(record.token.expose(), "synthetic-wire-token");
        assert_eq!(record.team_id.as_deref(), Some("team_9"));
        assert!(!format!("{record:?}").contains("synthetic-wire-token"));

        for invalid in ["null", "123", "true", r#"{"token":"x"}"#, r#"["x"]"#] {
            assert!(
                serde_json::from_str::<SecretString>(invalid).is_err(),
                "expected {invalid} to fail SecretString deserialization"
            );
        }
    }
}
