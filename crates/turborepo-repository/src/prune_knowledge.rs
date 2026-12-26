//! Immutable, generation-owned knowledge used to plan and finalize native
//! prune output.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
    fmt::Debug,
    sync::Arc,
};

use turbopath::AbsoluteSystemPath;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PruneDomainId(Cow<'static, str>);

impl PruneDomainId {
    pub const fn from_static(value: &'static str) -> Self {
        Self(Cow::Borrowed(value))
    }

    pub fn new(value: impl Into<Cow<'static, str>>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for PruneDomainId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Inputs every ecosystem sees when planning a prune.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PruneOptions {
    /// Whether development-only dependencies were excluded from the closure.
    pub production: bool,
    /// Every package identity retained by the prune selection, including
    /// packages owned by other prune domains.
    pub retained_packages: Vec<String>,
}

/// Which output layers receive a planned file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PruneFileTarget {
    /// The full project tree and, for Docker output, the manifest layer.
    Project,
    /// The output root and, for Docker output, the manifest layer.
    OutputRootAndDockerJson,
    /// The output root, full project tree, and Docker manifest layer.
    AllLayers,
    /// Only the Docker manifest layer.
    DockerJson,
}

/// A file whose contents a prune domain computes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PruneFile {
    /// Repository-relative unix path to write.
    pub path: String,
    pub contents: Vec<u8>,
    pub target: PruneFileTarget,
}

impl PruneFile {
    pub fn text(
        path: impl Into<String>,
        contents: impl Into<String>,
        target: PruneFileTarget,
    ) -> Self {
        Self {
            path: path.into(),
            contents: contents.into().into_bytes(),
            target,
        }
    }

    pub fn bytes(
        path: impl Into<String>,
        contents: impl Into<Vec<u8>>,
        target: PruneFileTarget,
    ) -> Self {
        Self {
            path: path.into(),
            contents: contents.into(),
            target,
        }
    }
}

/// A file copied verbatim from the repository into planned layers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PruneCopy {
    /// Repository-relative unix path to copy from and to.
    pub path: String,
    pub target: PruneFileTarget,
}

impl PruneCopy {
    pub fn new(path: impl Into<String>, target: PruneFileTarget) -> Self {
        Self {
            path: path.into(),
            target,
        }
    }
}

/// A toolchain's contribution to a pruned repository.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrunePlan {
    /// Packages that must additionally be retained and copied.
    pub extra_packages: Vec<String>,
    /// Files whose contents the ecosystem computes.
    pub files: Vec<PruneFile>,
    /// Repo-relative unix paths to copy verbatim when present.
    pub copies: Vec<PruneCopy>,
    /// Repository-patch paths that need canonical source validation when
    /// copied.
    pub patches: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// An ecosystem-specific planning failure.
    #[error(transparent)]
    Failed(Box<dyn std::error::Error + Send + Sync>),
    #[error("duplicate prune domain {0}")]
    DuplicateDomain(PruneDomainId),
    #[error("scope references unavailable prune domain {0}")]
    MissingDomain(PruneDomainId),
}

/// Immutable discovery output capable of projecting and finalizing a prune.
///
/// Implementations contain only data captured for one repository generation;
/// they are not live toolchains and cannot mutate discovery authority.
pub trait PruneDomain: Debug + Send + Sync {
    fn id(&self) -> &PruneDomainId;
    fn plan(
        &self,
        kept_packages: &[String],
        options: &PruneOptions,
    ) -> Result<Option<PrunePlan>, Error>;

    /// Polish a fully materialized prune and return the repo-relative files
    /// changed so alternate output layers can synchronize them.
    fn finalize(&self, pruned_root: &AbsoluteSystemPath) -> Vec<String> {
        let _ = pruned_root;
        Vec::new()
    }
}

/// Prune implementations consume native lockfile names, but callers select and
/// copy packages using graph identities.
#[derive(Debug)]
struct QualifiedDomain {
    inner: Arc<dyn PruneDomain>,
    identities: HashMap<String, String>,
    native_names: HashMap<String, String>,
}

pub(crate) fn qualified_domain(
    inner: Arc<dyn PruneDomain>,
    identities: &HashMap<String, String>,
) -> Arc<dyn PruneDomain> {
    Arc::new(QualifiedDomain {
        inner,
        identities: identities.clone(),
        native_names: identities
            .iter()
            .map(|(name, id)| (id.clone(), name.clone()))
            .collect(),
    })
}

impl PruneDomain for QualifiedDomain {
    fn id(&self) -> &PruneDomainId {
        self.inner.id()
    }

    fn plan(
        &self,
        kept_packages: &[String],
        options: &PruneOptions,
    ) -> Result<Option<PrunePlan>, Error> {
        let native = kept_packages
            .iter()
            .map(|id| self.native_names.get(id).unwrap_or(id).clone())
            .collect::<Vec<_>>();
        let mut plan = self.inner.plan(&native, options)?;
        if let Some(plan) = &mut plan {
            for name in &mut plan.extra_packages {
                if let Some(id) = self.identities.get(name) {
                    name.clone_from(id);
                }
            }
        }
        Ok(plan)
    }

    fn finalize(&self, pruned_root: &AbsoluteSystemPath) -> Vec<String> {
        self.inner.finalize(pruned_root)
    }
}

/// All prune domains retained by a package-graph generation. Runtime
/// orchestration never consults the live discovery producer.
#[derive(Debug, Default)]
pub struct PruneKnowledge {
    domains: BTreeMap<PruneDomainId, Arc<dyn PruneDomain>>,
}

impl PruneKnowledge {
    pub(crate) fn new(
        domains: Vec<Arc<dyn PruneDomain>>,
        referenced: impl IntoIterator<Item = PruneDomainId>,
    ) -> Result<Self, Error> {
        let mut retained = BTreeMap::new();
        for domain in domains {
            let replaced = retained.insert(domain.id().clone(), domain);
            if let Some(replaced) = replaced {
                return Err(Error::DuplicateDomain(replaced.id().clone()));
            }
        }
        for domain in referenced {
            if !retained.contains_key(&domain) {
                return Err(Error::MissingDomain(domain));
            }
        }
        Ok(Self { domains: retained })
    }

    pub fn domains(&self) -> impl Iterator<Item = &PruneDomainId> {
        self.domains.keys()
    }

    pub fn plan(
        &self,
        domain: &PruneDomainId,
        kept_packages: &[String],
        options: &PruneOptions,
    ) -> Result<Option<PrunePlan>, Error> {
        self.domains
            .get(domain)
            .map(|domain| domain.plan(kept_packages, options))
            .transpose()
            .map(Option::flatten)
    }

    pub fn finalize(
        &self,
        domain: &PruneDomainId,
        pruned_root: &AbsoluteSystemPath,
    ) -> Vec<String> {
        self.domains
            .get(domain)
            .map_or_else(Vec::new, |domain| domain.finalize(pruned_root))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct FakeDomain(PruneDomainId);

    impl PruneDomain for FakeDomain {
        fn id(&self) -> &PruneDomainId {
            &self.0
        }

        fn plan(
            &self,
            _kept_packages: &[String],
            _options: &PruneOptions,
        ) -> Result<Option<PrunePlan>, Error> {
            Ok(None)
        }
    }

    #[test]
    fn rejects_duplicate_and_missing_domains() {
        let domain = PruneDomainId::new("native");
        let duplicate = PruneKnowledge::new(
            vec![
                Arc::new(FakeDomain(domain.clone())),
                Arc::new(FakeDomain(domain.clone())),
            ],
            [],
        );
        assert!(matches!(duplicate, Err(Error::DuplicateDomain(id)) if id == domain));

        let missing = PruneKnowledge::new(
            vec![Arc::new(FakeDomain(domain))],
            [PruneDomainId::new("missing")],
        );
        assert!(
            matches!(missing, Err(Error::MissingDomain(id)) if id == PruneDomainId::new("missing"))
        );
    }

    #[test]
    fn ecosystem_prune_domain_constants_are_stable_and_distinct() {
        let cargo_domain = PruneDomainId::from_static("cargo");
        let go_domain = PruneDomainId::from_static("go");
        let uv_domain = PruneDomainId::from_static("python");
        assert_eq!(cargo_domain.as_str(), "cargo");
        assert_eq!(go_domain.as_str(), "go");
        assert_eq!(uv_domain.as_str(), "python");
        assert_eq!(
            crate::package_graph::javascript_prune::PRUNE_DOMAIN.as_str(),
            "javascript"
        );
        assert_ne!(cargo_domain, go_domain);
        assert_ne!(cargo_domain, uv_domain);
        assert_ne!(go_domain, uv_domain);
    }
}
