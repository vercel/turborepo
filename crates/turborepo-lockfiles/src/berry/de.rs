use std::collections::BTreeMap;

use super::{BerryPackage, DependencyMeta, LockfileData, Metadata};

const METADATA_KEY: &str = "__metadata";

#[derive(Debug, Default)]
pub(crate) struct Entry {
    pub(crate) version: String,
    pub(crate) language_name: Option<String>,
    pub(crate) dependencies: Option<BTreeMap<String, String>>,
    pub(crate) peer_dependencies: Option<BTreeMap<String, String>>,
    pub(crate) dependencies_meta: Option<BTreeMap<String, DependencyMeta>>,
    pub(crate) peer_dependencies_meta: Option<BTreeMap<String, DependencyMeta>>,
    pub(crate) bin: Option<BTreeMap<String, String>>,
    pub(crate) link_type: Option<String>,
    pub(crate) resolution: Option<String>,
    pub(crate) checksum: Option<String>,
    pub(crate) conditions: Option<String>,
    pub(crate) cache_key: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Missing resolution for entry {0}.")]
    MissingResolution(String),
    #[error("Multiple entry {0} has fields that should only appear in metadata.")]
    InvalidMetadataFields(String),
    #[error("Lockfile missing {METADATA_KEY} entry.")]
    MissingMetadata,
}

impl TryFrom<BTreeMap<String, Entry>> for LockfileData {
    type Error = Error;

    fn try_from(mut value: BTreeMap<String, Entry>) -> Result<Self, Self::Error> {
        let Entry {
            version, cache_key, ..
        } = value.remove(METADATA_KEY).ok_or(Error::MissingMetadata)?;
        let metadata = Metadata { version, cache_key };
        let mut packages = BTreeMap::new();
        for (key, entry) in value {
            let Entry {
                version,
                language_name,
                dependencies,
                peer_dependencies,
                dependencies_meta,
                peer_dependencies_meta,
                bin,
                link_type,
                resolution,
                checksum,
                conditions,
                cache_key,
            } = entry;
            if cache_key.is_some() {
                return Err(Error::InvalidMetadataFields(key));
            }
            let resolution = resolution.ok_or_else(|| Error::MissingResolution(key.clone()))?;
            packages.insert(
                key,
                BerryPackage {
                    version,
                    language_name,
                    dependencies,
                    peer_dependencies,
                    dependencies_meta,
                    peer_dependencies_meta,
                    bin,
                    link_type,
                    resolution,
                    checksum,
                    conditions,
                },
            );
        }

        Ok(LockfileData { metadata, packages })
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_requires_metadata() {
        let data = BTreeMap::new();
        assert!(LockfileData::try_from(data).is_err());
    }

    #[test]
    fn test_rejects_cache_key_in_packages() {
        let mut data = BTreeMap::new();
        data.insert(
            METADATA_KEY.to_string(),
            Entry {
                version: "1".into(),
                cache_key: Some("8".into()),
                ..Default::default()
            },
        );
        data.insert(
            "foo".to_string(),
            Entry {
                version: "1".into(),
                resolution: Some("resolved".into()),
                cache_key: Some("8".into()),
                ..Default::default()
            },
        );
        assert!(LockfileData::try_from(data).is_err());
    }

    #[test]
    fn test_requires_resolution() {
        let mut data = BTreeMap::new();
        data.insert(
            METADATA_KEY.to_string(),
            Entry {
                version: "1".into(),
                cache_key: Some("8".into()),
                ..Default::default()
            },
        );
        data.insert(
            "foo".to_string(),
            Entry {
                version: "1".into(),
                resolution: None,
                ..Default::default()
            },
        );
        assert!(LockfileData::try_from(data).is_err());
    }
}
