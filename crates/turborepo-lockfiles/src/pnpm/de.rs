use serde::{Deserialize, Deserializer, de::Visitor};

use super::{LockfileVersion, VersionFormat};

impl From<f32> for LockfileVersion {
    fn from(value: f32) -> Self {
        Self {
            version: value.to_string(),
            format: VersionFormat::Float,
        }
    }
}

impl From<String> for LockfileVersion {
    fn from(value: String) -> Self {
        Self {
            version: value,
            format: VersionFormat::String,
        }
    }
}

impl<'de> Deserialize<'de> for LockfileVersion {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct LockfileVersionVisitor;

        impl<'de> Visitor<'de> for LockfileVersionVisitor {
            type Value = LockfileVersion;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a string or number")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(LockfileVersion::from(value.to_owned()))
            }

            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(LockfileVersion::from(value))
            }

            fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Self::Value, E> {
                Ok(LockfileVersion::from(value as f32))
            }

            fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Self::Value, E> {
                Ok(LockfileVersion::from(value as f32))
            }

            fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Self::Value, E> {
                Ok(LockfileVersion::from(value as f32))
            }
        }

        deserializer.deserialize_any(LockfileVersionVisitor)
    }
}
