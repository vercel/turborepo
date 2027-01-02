use serde::{Deserialize, Serialize};

use crate::{REDACTED, SecretString};

/// Where a credential was loaded from.
///
/// Loaded credentials keep this with them so consumers rely on the source the
/// loader already selected instead of reading token files again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CredentialOrigin {
    /// The command-line flag that supplied the token, such as `--token`.
    Flag(&'static str),
    /// The environment variable that supplied the token.
    EnvironmentVariable(&'static str),
    /// Turbo's dedicated `auth.json` OAuth session file.
    TurboAuthFile,
    /// The token slot in Turbo's global `config.json`.
    TurboConfigFile,
    /// The Vercel CLI's `auth.json` file.
    LegacyVercelAuthFile,
    /// A repository's local `.turbo/config.json` file.
    LocalConfigFile,
    /// A credential created in memory rather than loaded from a source.
    #[default]
    Unspecified,
}

/// A credential and its inseparable runtime destination restriction.
#[derive(Clone, Debug)]
pub struct Credential {
    secret: SecretString,
    saved_vercel: bool,
    origin: CredentialOrigin,
}

impl Credential {
    pub fn generic(secret: SecretString) -> Self {
        Self {
            secret,
            saved_vercel: false,
            origin: CredentialOrigin::Unspecified,
        }
    }

    pub fn saved_vercel(secret: SecretString) -> Self {
        Self {
            secret,
            saved_vercel: true,
            origin: CredentialOrigin::Unspecified,
        }
    }

    pub fn is_saved_vercel(&self) -> bool {
        self.saved_vercel
    }

    pub fn origin(&self) -> CredentialOrigin {
        self.origin
    }

    pub fn with_origin(mut self, origin: CredentialOrigin) -> Self {
        self.origin = origin;
        self
    }

    /// Secret access for persistence and validated transport boundaries.
    pub fn expose(&self) -> &str {
        self.secret.expose()
    }
}

impl PartialEq for Credential {
    /// Origins describe where a credential came from, not what it is. Two
    /// copies of the same secret with the same destination restriction are the
    /// same credential even after one copy records a different source.
    fn eq(&self, other: &Self) -> bool {
        self.saved_vercel == other.saved_vercel && self.secret == other.secret
    }
}

impl Eq for Credential {}

impl<'de> Deserialize<'de> for Credential {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        SecretString::deserialize(deserializer).map(Self::generic)
    }
}

impl Serialize for Credential {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(REDACTED)
    }
}

impl From<String> for Credential {
    fn from(value: String) -> Self {
        Self::generic(value.into())
    }
}

impl From<&str> for Credential {
    fn from(value: &str) -> Self {
        Self::generic(value.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Serialize, Deserialize)]
    struct CredentialRecord {
        token: Credential,
        team_id: String,
    }

    #[test]
    fn formatting_and_serialization_redact_both_variants() {
        let sentinel = "synthetic-credential-sentinel";
        for credential in [
            Credential::generic(sentinel.into()),
            Credential::saved_vercel(sentinel.into()),
            Credential::generic(sentinel.into()).with_origin(CredentialOrigin::Flag("--token")),
            Credential::saved_vercel(sentinel.into()).with_origin(CredentialOrigin::TurboAuthFile),
        ] {
            let debug = format!("{credential:?}");
            let pretty_debug = format!("{credential:#?}");
            assert!(!debug.contains(sentinel));
            assert!(!pretty_debug.contains(sentinel));
            assert!(debug.contains("***"));
            assert_eq!(serde_json::to_string(&credential).unwrap(), "\"***\"");

            let record = CredentialRecord {
                token: credential,
                team_id: "team_1".to_string(),
            };
            let serialized = serde_json::to_value(&record).unwrap();
            assert_eq!(
                serialized,
                serde_json::json!({ "token": "***", "team_id": "team_1" })
            );
            assert!(!serialized.to_string().contains(sentinel));
        }

        for invalid in [
            r#"{"SavedVercel":"synthetic-credential-sentinel"}"#,
            "null",
            "42",
            "true",
        ] {
            assert!(
                serde_json::from_str::<Credential>(invalid).is_err(),
                "expected {invalid} to fail Credential deserialization"
            );
        }

        let deserialized: Credential =
            serde_json::from_str(r#""synthetic-credential-sentinel""#).unwrap();
        assert!(!deserialized.is_saved_vercel());
        assert_eq!(deserialized.origin(), CredentialOrigin::Unspecified);
        assert_eq!(deserialized.expose(), sentinel);
        assert_eq!(serde_json::to_string(&deserialized).unwrap(), "\"***\"");

        let record: CredentialRecord =
            serde_json::from_str(r#"{"token":"synthetic-credential-sentinel","team_id":"team_1"}"#)
                .unwrap();
        assert_eq!(record.token.expose(), sentinel);
        assert!(!record.token.is_saved_vercel());
        assert_eq!(
            serde_json::to_value(&record).unwrap(),
            serde_json::json!({ "token": "***", "team_id": "team_1" })
        );
    }

    #[test]
    fn destination_restriction_is_part_of_identity() {
        let generic = Credential::generic("same-secret".into());
        let other_generic = Credential::generic("other-secret".into());
        let saved = Credential::saved_vercel("same-secret".into());
        let other_saved = Credential::saved_vercel("other-secret".into());

        assert_ne!(generic, saved);
        assert_ne!(generic, other_generic);
        assert_ne!(saved, other_saved);
        assert_eq!(saved, saved.clone());
        assert!(!generic.is_saved_vercel());
        assert!(saved.is_saved_vercel());
        assert_eq!(generic.expose(), "same-secret");
        assert_eq!(saved.expose(), "same-secret");
        assert_eq!(Credential::from("same-secret"), generic);
        assert_eq!(Credential::from("same-secret".to_string()), generic);
    }

    #[test]
    fn origin_is_carried_without_changing_identity() {
        assert_eq!(CredentialOrigin::default(), CredentialOrigin::Unspecified);

        let origins = [
            CredentialOrigin::Flag("--token"),
            CredentialOrigin::EnvironmentVariable("TURBO_TOKEN"),
            CredentialOrigin::TurboAuthFile,
            CredentialOrigin::TurboConfigFile,
            CredentialOrigin::LegacyVercelAuthFile,
            CredentialOrigin::LocalConfigFile,
            CredentialOrigin::Unspecified,
        ];
        let base = Credential::saved_vercel("same-secret".into());
        for origin in origins {
            let loaded = Credential::saved_vercel("same-secret".into()).with_origin(origin);
            assert_eq!(loaded.origin(), origin);
            assert_eq!(loaded, base);
            assert!(!format!("{loaded:?}").contains("same-secret"));
            assert_eq!(serde_json::to_string(&loaded).unwrap(), "\"***\"");
        }

        assert_eq!(
            Credential::generic("same-secret".into()).origin(),
            CredentialOrigin::Unspecified
        );
        assert_eq!(
            serde_json::from_str::<Credential>("\"same-secret\"")
                .unwrap()
                .origin(),
            CredentialOrigin::Unspecified
        );
    }
}
