//! Parser-neutral external dependency declarations and exact resolutions.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt,
    ops::Range,
    sync::Arc,
};

use turbopath::{AnchoredSystemPath, AnchoredSystemPathBuf, RelativeUnixPathBuf};

use crate::{
    knowledge::{RelationshipKnowledge, RepositoryKnowledge},
    relationships::{DependencyKind, Relationship, RelationshipTarget},
    toolchain::ToolchainId,
};

/// One effective unresolved external declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalDeclaration {
    source: String,
    declaration_name: String,
    package_name: String,
    specifier: String,
    kind: DependencyKind,
}

impl ExternalDeclaration {
    pub fn new(
        source: impl Into<String>,
        declaration_name: impl Into<String>,
        package_name: impl Into<String>,
        specifier: impl Into<String>,
        kind: DependencyKind,
    ) -> Self {
        Self {
            source: source.into(),
            declaration_name: declaration_name.into(),
            package_name: package_name.into(),
            specifier: specifier.into(),
            kind,
        }
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn declaration_name(&self) -> &str {
        &self.declaration_name
    }

    pub fn package_name(&self) -> &str {
        &self.package_name
    }

    pub fn specifier(&self) -> &str {
        &self.specifier
    }

    pub fn kind(&self) -> DependencyKind {
        self.kind
    }
}

/// One dependency a package declares, as the repository classified it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DeclaredDependency<'a> {
    /// The name the declaring file uses. [`external_declarations`] deduplicates
    /// on it.
    declaration_name: &'a str,
    /// The package name and specifier when the declaration resolves outside the
    /// repository, and `None` when it resolves to a package inside it.
    external: Option<(&'a str, &'a str)>,
    kind: DependencyKind,
}

impl<'a> DeclaredDependency<'a> {
    /// A declaration from a manifest the caller parsed and classified itself,
    /// where the declared name is the package name, as in `package.json`.
    pub(crate) fn from_manifest(
        declaration_name: &'a str,
        specifier: &'a str,
        kind: DependencyKind,
        is_external: bool,
    ) -> Self {
        Self {
            declaration_name,
            external: is_external.then_some((declaration_name, specifier)),
            kind,
        }
    }

    /// A declaration a package producer already classified into a relationship.
    pub(crate) fn from_relationship(relationship: &'a Relationship) -> Self {
        Self {
            declaration_name: relationship.declaration_name(),
            external: match relationship.target() {
                RelationshipTarget::UnresolvedExternal { name, specifier } => {
                    Some((name.as_str(), specifier.as_str()))
                }
                RelationshipTarget::Internal(_) => None,
            },
            kind: relationship.kind(),
        }
    }
}

/// One external declaration, borrowed from the manifest or relationship that
/// declared it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExternalDeclarationRef<'a> {
    pub(crate) declaration_name: &'a str,
    pub(crate) package_name: &'a str,
    pub(crate) specifier: &'a str,
    pub(crate) kind: DependencyKind,
}

/// What a caller does with peer declarations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PeerDeclarations {
    /// Keep them. A declaration view answers what a package requires, and a
    /// consumer such as framework inference decides for itself whether a peer
    /// counts.
    Keep,
    /// Drop them. A package manager installs no peer, so a peer pins no
    /// lockfile entry.
    Drop,
}

/// The rule that turns a package's declared dependencies into its external
/// declarations, written once for every ecosystem.
///
/// The first declaration of a name wins, and it wins before the declaration is
/// classified: a name whose first declaration resolves to another package in
/// the repository stays inside it when a later group declares an external
/// version of the same name, and a name first declared as a peer stays one.
pub(crate) fn external_declarations<'a>(
    declared: impl IntoIterator<Item = DeclaredDependency<'a>>,
    peers: PeerDeclarations,
) -> Vec<ExternalDeclarationRef<'a>> {
    let mut seen = HashSet::new();
    let mut declarations = Vec::new();
    for declaration in declared {
        if !seen.insert(declaration.declaration_name) {
            continue;
        }
        if peers == PeerDeclarations::Drop
            && matches!(declaration.kind, DependencyKind::Peer { .. })
        {
            continue;
        }
        let Some((package_name, specifier)) = declaration.external else {
            continue;
        };
        declarations.push(ExternalDeclarationRef {
            declaration_name: declaration.declaration_name,
            package_name,
            specifier,
            kind: declaration.kind,
        });
    }
    declarations
}

/// Immutable declaration-side input to external resolution producers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExternalDeclarations {
    declarations: Box<[ExternalDeclaration]>,
    ranges: HashMap<String, Range<usize>>,
}

impl ExternalDeclarations {
    pub(crate) fn build(relationships: &RelationshipKnowledge) -> Self {
        let mut declarations = Vec::new();
        let mut ranges = HashMap::new();
        for group in relationships.groups() {
            let start = declarations.len();
            for declaration in external_declarations(
                group
                    .relationships()
                    .iter()
                    .map(DeclaredDependency::from_relationship),
                PeerDeclarations::Keep,
            ) {
                declarations.push(ExternalDeclaration::new(
                    group.source(),
                    declaration.declaration_name,
                    declaration.package_name,
                    declaration.specifier,
                    declaration.kind,
                ));
            }
            ranges.insert(group.source().to_string(), start..declarations.len());
        }
        Self {
            declarations: declarations.into_boxed_slice(),
            ranges,
        }
    }

    pub fn declarations(&self) -> &[ExternalDeclaration] {
        &self.declarations
    }

    pub fn for_package<'a>(&'a self, source: &'a str) -> PackageExternalDeclarations<'a> {
        let declarations = self
            .ranges
            .get(source)
            .map(|range| &self.declarations[range.clone()])
            .unwrap_or_default();
        PackageExternalDeclarations::new(declarations, source)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PackageExternalDeclarations<'a> {
    declarations: &'a [ExternalDeclaration],
    source: &'a str,
}

impl<'a> PackageExternalDeclarations<'a> {
    pub fn new(declarations: &'a [ExternalDeclaration], source: &'a str) -> Self {
        Self {
            declarations,
            source,
        }
    }

    pub fn iter(self) -> impl DoubleEndedIterator<Item = &'a ExternalDeclaration> + Clone + 'a {
        self.declarations
            .iter()
            .filter(move |declaration| declaration.source() == self.source)
    }
}

/// An exact, opaque external package identity.
///
/// Equality, ordering, and hashing are defined by `(key, version, artifact)`.
/// `human_name` is display metadata captured at observation time so query
/// consumers do not re-read native lockfiles; `artifact` is the bytes the
/// entry installs, when the format records them, so a lockfile that keeps a
/// name and version while swapping the artifact is a different identity.
///
/// The fields live behind one shared allocation: resolution assembly clones
/// an identity into every closure that contains it (workspaces x closure
/// size on large monorepos), so a clone or drop is one reference-count
/// update instead of one per string.
#[derive(Clone)]
pub struct ExternalPackageIdentity {
    inner: Arc<IdentityFields>,
}

#[derive(Clone)]
struct IdentityFields {
    key: Arc<str>,
    version: Arc<str>,
    human_name: Option<Arc<str>>,
    artifact: Option<Arc<str>>,
}

impl fmt::Debug for ExternalPackageIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalPackageIdentity")
            .field("key", &self.inner.key)
            .field("version", &self.inner.version)
            .field("human_name", &self.inner.human_name)
            .field("artifact", &self.inner.artifact)
            .finish()
    }
}

impl PartialEq for ExternalPackageIdentity {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
            || (self.inner.key == other.inner.key
                && self.inner.version == other.inner.version
                && self.inner.artifact == other.inner.artifact)
    }
}

impl Eq for ExternalPackageIdentity {}

impl PartialOrd for ExternalPackageIdentity {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ExternalPackageIdentity {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        if Arc::ptr_eq(&self.inner, &other.inner) {
            return std::cmp::Ordering::Equal;
        }
        (&self.inner.key, &self.inner.version, &self.inner.artifact).cmp(&(
            &other.inner.key,
            &other.inner.version,
            &other.inner.artifact,
        ))
    }
}

impl std::hash::Hash for ExternalPackageIdentity {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.inner.key.hash(state);
        self.inner.version.hash(state);
        self.inner.artifact.hash(state);
    }
}

impl ExternalPackageIdentity {
    pub fn new(key: impl Into<Arc<str>>, version: impl Into<Arc<str>>) -> Self {
        Self {
            inner: Arc::new(IdentityFields {
                key: key.into(),
                version: version.into(),
                human_name: None,
                artifact: None,
            }),
        }
    }

    pub fn with_human_name(mut self, human_name: impl Into<Arc<str>>) -> Self {
        Arc::make_mut(&mut self.inner).human_name = Some(human_name.into());
        self
    }

    pub fn with_artifact(mut self, artifact: impl Into<Arc<str>>) -> Self {
        Arc::make_mut(&mut self.inner).artifact = Some(artifact.into());
        self
    }

    pub fn key(&self) -> &str {
        &self.inner.key
    }

    pub fn version(&self) -> &str {
        &self.inner.version
    }

    /// The string the resolution fingerprint hashes in place of the version.
    ///
    /// A consumer's cached result belongs to the bytes it was computed against,
    /// so the artifact joins the hashed resolution and a substitution re-runs
    /// the consumer instead of restoring that result.
    fn hashed_resolution(&self) -> Cow<'_, str> {
        match &self.inner.artifact {
            Some(artifact) => Cow::Owned(format!("{}\u{1f}{artifact}", self.inner.version)),
            None => Cow::Borrowed(&self.inner.version),
        }
    }

    /// Prefer the producer-supplied display name; otherwise the opaque key.
    pub fn display_name(&self) -> &str {
        self.inner.human_name.as_deref().unwrap_or(&self.inner.key)
    }
}

/// Why a resolved generation is incomplete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolutionIncompleteReason {
    code: String,
    message: String,
}

impl ResolutionIncompleteReason {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn code(&self) -> &str {
        &self.code
    }
}

/// Whether all declarations in a resolution domain were resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolutionCompleteness {
    Complete,
    Partial(ResolutionIncompleteReason),
}

/// Why no terminal resolution data is available for a domain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolutionUnavailableReason {
    code: String,
    message: String,
}

impl ResolutionUnavailableReason {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn code(&self) -> &str {
        &self.code
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

/// Generation-owned, byte-compatible fingerprint for one package resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolutionFingerprint(String);

impl ResolutionFingerprint {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

pub(crate) type ExternalFileHashes = BTreeMap<RelativeUnixPathBuf, [u8; 8]>;

/// Exact external identities attributed to one authoritative package.
///
/// The identity list is immutable once constructed (`new` sorts and
/// dedups) and stored behind an `Arc` so packages with identical
/// resolutions — common when many workspaces share the same external
/// closure — can share one materialized list via
/// [`PackageResolution::from_shared`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageResolution {
    package: String,
    identities: Arc<[ExternalPackageIdentity]>,
    file_inputs: Option<Arc<ExternalFileHashes>>,
    fingerprint: Option<ResolutionFingerprint>,
}

impl PackageResolution {
    pub fn new(
        package: impl Into<String>,
        identities: impl IntoIterator<Item = ExternalPackageIdentity>,
    ) -> Self {
        Self {
            package: package.into(),
            identities: Self::shared_identity_list(identities),
            file_inputs: None,
            fingerprint: None,
        }
    }

    /// Build a sorted, deduplicated identity list in shareable form. This is
    /// the single source of truth for the invariant `new` and `from_shared`
    /// rely on, so a caller that constructs the list separately (e.g. in
    /// parallel) and attributes it via `from_shared` stays consistent.
    pub(crate) fn shared_identity_list(
        identities: impl IntoIterator<Item = ExternalPackageIdentity>,
    ) -> Arc<[ExternalPackageIdentity]> {
        let mut identities: Vec<_> = identities.into_iter().collect();
        identities.sort_unstable();
        identities.dedup();
        identities.into()
    }

    /// Attribute an already-materialized identity list to another package.
    /// The list carries `new`'s sorted/deduped invariant with it.
    pub(crate) fn from_shared(
        package: impl Into<String>,
        identities: Arc<[ExternalPackageIdentity]>,
    ) -> Self {
        Self {
            package: package.into(),
            identities,
            file_inputs: None,
            fingerprint: None,
        }
    }

    /// Share this package's immutable, sorted identity list without copying
    /// its identity keys.
    pub(crate) fn shared_identities(&self) -> Arc<[ExternalPackageIdentity]> {
        Arc::clone(&self.identities)
    }

    pub(crate) fn with_file_inputs(mut self, files: Arc<ExternalFileHashes>) -> Self {
        if !files.is_empty() {
            self.file_inputs = Some(files);
        }
        self
    }

    fn compute_fingerprint(&self) -> Result<ResolutionFingerprint, ExternalResolutionError> {
        let resolutions: Vec<Cow<'_, str>> = self
            .identities
            .iter()
            .map(ExternalPackageIdentity::hashed_resolution)
            .collect();
        let base = turborepo_lockfile_hash::hash(
            self.identities
                .iter()
                .zip(&resolutions)
                .map(|(identity, resolution)| (identity.key(), resolution.as_ref())),
        )
        .map_err(ExternalResolutionError::Fingerprint)?;
        let Some(files) = &self.file_inputs else {
            return Ok(ResolutionFingerprint::new(base));
        };

        let mut hash = xxhash_rust::xxh64::Xxh64::new(0);
        hash.update(b"turborepo:external-files:v1\0");
        hash.update(&(base.len() as u64).to_le_bytes());
        hash.update(base.as_bytes());
        hash.update(&(files.len() as u64).to_le_bytes());
        for (path, digest) in files.iter() {
            hash.update(&(path.as_str().len() as u64).to_le_bytes());
            hash.update(path.as_str().as_bytes());
            hash.update(digest);
        }
        Ok(ResolutionFingerprint::new(format!(
            "{:016x}",
            hash.digest()
        )))
    }

    pub fn package(&self) -> &str {
        &self.package
    }

    pub fn identities(&self) -> &[ExternalPackageIdentity] {
        &self.identities
    }

    pub fn fingerprint(&self) -> Option<&ResolutionFingerprint> {
        self.fingerprint.as_ref()
    }

    pub(crate) fn set_fingerprint(&mut self, fingerprint: ResolutionFingerprint) {
        self.fingerprint = Some(fingerprint);
    }
}

/// Terminal resolution data for one domain.
///
/// `Resolved` with an empty package set is intentionally distinct from
/// `Unavailable`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalResolutionData {
    Resolved {
        completeness: ResolutionCompleteness,
        packages: Vec<PackageResolution>,
    },
    Unavailable(ResolutionUnavailableReason),
}

impl ExternalResolutionData {
    /// Finds a package resolution using the ordering established when a
    /// generation is built.
    pub(crate) fn package_resolution(&self, package: &str) -> Option<&PackageResolution> {
        let Self::Resolved { packages, .. } = self else {
            return None;
        };
        packages
            .binary_search_by(|candidate| candidate.package().cmp(package))
            .ok()
            .map(|index| &packages[index])
    }
}

/// Resolution knowledge available to package-scoped consumers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackageResolutionState {
    Resolved {
        completeness: ResolutionCompleteness,
        fingerprint: ResolutionFingerprint,
    },
    /// Resolution was attempted and failed. For contributor-supplied domains
    /// the failure's conservative fallback is routed per-consumer: `fallback`
    /// carries a fingerprint hashed from the domain's declared fallback
    /// inputs, and the domain is excluded from the repo-wide fallback, so
    /// co-selection cannot change unrelated task hashes based on this
    /// domain's availability. The core lockfile-pipeline domain keeps the
    /// historical behavior: `fallback: None`, a stable empty fingerprint, and
    /// the global file fallback.
    Unavailable {
        reason: ResolutionUnavailableReason,
        fallback: Option<ResolutionFingerprint>,
    },
    Missing,
    NotApplicable,
}

impl PackageResolutionState {
    /// Existing unavailable and non-applicable states remain cache-eligible.
    /// Partial resolution is explicit and cannot safely participate in caching.
    pub fn cache_eligible(&self) -> bool {
        !matches!(
            self,
            Self::Resolved {
                completeness: ResolutionCompleteness::Partial(_),
                ..
            }
        )
    }

    pub fn task_hash(&self) -> Option<&str> {
        match self {
            Self::Resolved { fingerprint, .. } => Some(fingerprint.as_str()),
            // Contributor-supplied attempted failures contribute a
            // consumer-scoped conservative fingerprint — hashed from the
            // domain's declared fallback inputs — so consumers of the
            // domain's members invalidate when the underlying files change.
            // They never fail the external-deps map; a domain with no
            // fallback inputs keeps the stable empty fingerprint. The core
            // lockfile domain keeps its historical stable empty fingerprint.
            Self::Unavailable { fallback, .. } => Some(match fallback {
                Some(fingerprint) => fingerprint.as_str(),
                None => "",
            }),
            Self::NotApplicable => Some(""),
            Self::Missing => None,
        }
    }
}

/// Open, stable identity for one external-resolution behavior domain.
///
/// IDs are unique within a generation. Each ecosystem module declares its own
/// domain constant; core reserves only the JavaScript lockfile domain to the
/// root JavaScript scope.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ExternalResolutionDomainId(Cow<'static, str>);

impl ExternalResolutionDomainId {
    /// Creates an open domain ID from a static string.
    pub const fn from_static(value: &'static str) -> Self {
        Self(Cow::Borrowed(value))
    }

    /// Creates an open domain ID from borrowed static or owned text.
    pub fn new(value: impl Into<Cow<'static, str>>) -> Self {
        Self(value.into())
    }

    /// Stable text used to identify the domain during composition and lookup.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ExternalResolutionDomainId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One parser-neutral external resolution domain contributed by a producer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalResolutionDomain {
    id: ExternalResolutionDomainId,
    toolchain: ToolchainId,
    root: AnchoredSystemPathBuf,
    members: Vec<String>,
    definition_sources: Vec<AnchoredSystemPathBuf>,
    /// Conservative files to hash when exact resolution is unavailable.
    /// Paths are relative to `root` and apply uniformly to every toolchain.
    fallback_inputs: Vec<AnchoredSystemPathBuf>,
    data: ExternalResolutionData,
    /// Whether a repository contributor supplied this domain, as opposed to
    /// the root JavaScript lockfile domain graph assembly appends. Provenance,
    /// not identity — no toolchain is named — and it does not move with
    /// selection the way preparation state does. Contributor-supplied
    /// unavailable domains route their conservative fallback per-consumer
    /// (member fallback fingerprints) so that co-selection cannot change
    /// unrelated task hashes regardless of the domain's availability; the core
    /// lockfile domain keeps its historical global fallback.
    contributor_supplied: bool,
}

impl ExternalResolutionDomain {
    pub(crate) fn qualify_members(&mut self, names: &HashMap<String, String>) {
        let qualify = |name: &mut String| {
            if let Some(identity) = names.get(name) {
                name.clone_from(identity);
            }
        };
        self.members.iter_mut().for_each(qualify);
        if let ExternalResolutionData::Resolved { packages, .. } = &mut self.data {
            for row in packages {
                qualify(&mut row.package);
            }
        }
    }

    /// Creates a domain with explicit identity, provenance, root, and exclusive
    /// package membership. Complete resolved data must contain exactly one row
    /// for every member; member names use authoritative repository identities.
    pub fn new(
        id: ExternalResolutionDomainId,
        toolchain: ToolchainId,
        root: AnchoredSystemPathBuf,
        members: impl IntoIterator<Item = String>,
        definition_sources: impl IntoIterator<Item = AnchoredSystemPathBuf>,
        data: ExternalResolutionData,
    ) -> Self {
        let definition_sources: Vec<_> = definition_sources.into_iter().collect();
        Self {
            id,
            toolchain,
            root,
            members: members.into_iter().collect(),
            fallback_inputs: definition_sources.clone(),
            definition_sources,
            data,
            contributor_supplied: false,
        }
    }

    /// Marks this domain as supplied by a repository contributor (as opposed
    /// to the root JavaScript lockfile domain). Set by the package graph
    /// builder when collecting contributor observations; not part of the
    /// producer API.
    pub(crate) fn mark_contributor_supplied(&mut self) {
        self.contributor_supplied = true;
    }

    /// Whether a repository contributor supplied this domain. See the field
    /// documentation for the fallback routing this provenance drives.
    pub(crate) fn is_contributor_supplied(&self) -> bool {
        self.contributor_supplied
    }

    /// Adds conservative inputs used when this domain cannot provide exact
    /// package-level resolution. This keeps fallback policy on the generic
    /// contributor boundary rather than in JavaScript-specific engine code.
    pub fn with_fallback_inputs(
        mut self,
        inputs: impl IntoIterator<Item = AnchoredSystemPathBuf>,
    ) -> Self {
        self.fallback_inputs.extend(inputs);
        self
    }

    /// Behavioral domain identity, independent from retained provenance.
    pub fn id(&self) -> &ExternalResolutionDomainId {
        &self.id
    }

    pub fn toolchain(&self) -> &ToolchainId {
        &self.toolchain
    }

    pub fn root(&self) -> &AnchoredSystemPath {
        &self.root
    }

    /// Authoritative package identities exclusively claimed by this domain.
    pub fn members(&self) -> &[String] {
        &self.members
    }

    pub fn definition_sources(&self) -> &[AnchoredSystemPathBuf] {
        &self.definition_sources
    }

    pub fn fallback_inputs(&self) -> &[AnchoredSystemPathBuf] {
        &self.fallback_inputs
    }

    pub fn data(&self) -> &ExternalResolutionData {
        &self.data
    }
}

/// A validated, immutable generation of external resolution knowledge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExternalResolutionGeneration {
    domains: Box<[ExternalResolutionDomain]>,
}

impl ExternalResolutionGeneration {
    pub(crate) fn build(
        repository: &RepositoryKnowledge,
        mut domains: Vec<ExternalResolutionDomain>,
    ) -> Result<Self, ExternalResolutionError> {
        for domain in &mut domains {
            domain.members.sort();
            domain.members.dedup();
            domain.definition_sources.sort();
            domain.definition_sources.dedup();
            domain.fallback_inputs.sort();
            domain.fallback_inputs.dedup();
            if let ExternalResolutionData::Resolved { packages, .. } = &mut domain.data {
                use rayon::prelude::*;

                let input_key = |package: &PackageResolution| {
                    (
                        Arc::as_ptr(&package.identities),
                        package.file_inputs.as_ref().map(Arc::as_ptr),
                    )
                };
                let mut index_of = HashMap::new();
                let mut distinct = Vec::new();
                for package in packages.iter() {
                    index_of.entry(input_key(package)).or_insert_with(|| {
                        distinct.push(package);
                        distinct.len() - 1
                    });
                }

                let fingerprints = distinct
                    .par_iter()
                    .map(|package| package.compute_fingerprint())
                    .collect::<Result<Vec<_>, ExternalResolutionError>>()?;
                drop(distinct);

                for package in packages.iter_mut() {
                    package.set_fingerprint(fingerprints[index_of[&input_key(package)]].clone());
                }
                packages.sort_by(|left, right| left.package.cmp(&right.package));
            }
        }
        domains.sort_by(|left, right| left.id.cmp(&right.id));

        if let Some(duplicate) = domains.windows(2).find(|pair| pair[0].id == pair[1].id) {
            return Err(ExternalResolutionError::DuplicateDomain {
                id: duplicate[0].id.clone(),
            });
        }

        let mut claimed = HashMap::<String, ExternalResolutionDomainId>::new();
        for domain in &mut domains {
            if domain.id == crate::package_graph::javascript::RESOLUTION_DOMAIN
                && (domain.toolchain != ToolchainId::JAVASCRIPT
                    || !domain.root.as_str().is_empty()
                    || repository.root_javascript_scope().is_none())
            {
                return Err(ExternalResolutionError::InvalidBuiltinDomain {
                    id: domain.id.clone(),
                    toolchain: domain.toolchain.clone(),
                    root: domain.root.clone(),
                });
            }
            if !repository.workspace_roots().any(|root| {
                root.toolchain() == &domain.toolchain && root.path() == domain.root.as_ref()
            }) {
                return Err(ExternalResolutionError::UnknownDomain {
                    id: domain.id.clone(),
                    root: domain.root.clone(),
                });
            }

            for member in &domain.members {
                let is_authoritative = (member == "//"
                    && repository.root_javascript_scope().is_some())
                    || repository.scope(member).is_some();
                if !is_authoritative {
                    return Err(ExternalResolutionError::UnknownPackage {
                        id: domain.id.clone(),
                        identity: member.clone(),
                    });
                }
                if let Some(existing) = claimed.insert(member.clone(), domain.id.clone()) {
                    return Err(ExternalResolutionError::DuplicateMembership {
                        identity: member.clone(),
                        first: existing,
                        second: domain.id.clone(),
                    });
                }
            }

            let ExternalResolutionData::Resolved { packages, .. } = &mut domain.data else {
                continue;
            };
            if let Some(duplicate) = packages
                .windows(2)
                .find(|pair| pair[0].package == pair[1].package)
            {
                return Err(ExternalResolutionError::DuplicatePackage {
                    id: domain.id.clone(),
                    identity: duplicate[0].package.clone(),
                });
            }
            for package in packages {
                if domain
                    .members
                    .binary_search_by(|member| member.as_str().cmp(package.package()))
                    .is_err()
                {
                    return Err(ExternalResolutionError::PackageOutsideDomain {
                        id: domain.id.clone(),
                        identity: package.package.clone(),
                    });
                }
            }
            if let ExternalResolutionData::Resolved {
                completeness: ResolutionCompleteness::Complete,
                packages,
                ..
            } = &domain.data
            {
                let package_names = packages
                    .iter()
                    .map(|package| package.package())
                    .collect::<Vec<_>>();
                let members = domain
                    .members
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>();
                if package_names != members {
                    return Err(ExternalResolutionError::IncompleteDomain {
                        id: domain.id.clone(),
                    });
                }
            }
        }
        Ok(Self {
            domains: domains.into_boxed_slice(),
        })
    }

    pub(crate) fn domains(&self) -> &[ExternalResolutionDomain] {
        &self.domains
    }

    pub(crate) fn domain(
        &self,
        id: &ExternalResolutionDomainId,
    ) -> Option<&ExternalResolutionDomain> {
        self.domains
            .binary_search_by(|domain| domain.id.cmp(id))
            .ok()
            .map(|index| &self.domains[index])
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ExternalResolutionError {
    #[error("failed to fingerprint normalized package resolution")]
    Fingerprint(#[source] turborepo_lockfile_hash::Error),
    #[error("external resolution domain {id} was contributed more than once")]
    DuplicateDomain { id: ExternalResolutionDomainId },
    #[error("external resolution domain {id} has unknown root {root}")]
    UnknownDomain {
        id: ExternalResolutionDomainId,
        root: AnchoredSystemPathBuf,
    },
    #[error("built-in resolution domain {id} has invalid producer {toolchain} or root {root}")]
    InvalidBuiltinDomain {
        id: ExternalResolutionDomainId,
        toolchain: ToolchainId,
        root: AnchoredSystemPathBuf,
    },
    #[error("external resolution domain {id} claims unknown package {identity}")]
    UnknownPackage {
        id: ExternalResolutionDomainId,
        identity: String,
    },
    #[error("external resolution domain {id} resolved package {identity} outside its membership")]
    PackageOutsideDomain {
        id: ExternalResolutionDomainId,
        identity: String,
    },
    #[error("package {identity} is claimed by both resolution domains {first} and {second}")]
    DuplicateMembership {
        identity: String,
        first: ExternalResolutionDomainId,
        second: ExternalResolutionDomainId,
    },
    #[error("external resolution domain {id} resolved package {identity} more than once")]
    DuplicatePackage {
        id: ExternalResolutionDomainId,
        identity: String,
    },
    #[error("complete external resolution domain {id} does not contain exactly one row per member")]
    IncompleteDomain { id: ExternalResolutionDomainId },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalResolutionChanges {
    All,
    Packages(Vec<PackageResolutionChange>),
}

/// One package whose external resolution differs between two resolution files.
///
/// Shared by core's comparison and every ecosystem's
/// [`crate::resolution_diff::ResolutionDiff`]: core resolves the package name
/// to a directory, so a comparison needs no other graph knowledge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageResolutionChange {
    pub package: String,
    /// External identities the current file adds to this package.
    pub added: Vec<ExternalPackageIdentity>,
    /// External identities the current file drops from this package.
    pub removed: Vec<ExternalPackageIdentity>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExternalResolutionComparisonError {
    #[error("external resolution unavailable")]
    Unavailable,
    #[error("previous external resolution is missing package {0}")]
    MissingPackage(String),
}

/// Compares two complete, normalized resolution domains without knowing which
/// ecosystem produced them.
pub fn compare_resolution_data(
    current: &ExternalResolutionData,
    previous: &ExternalResolutionData,
    invalidate_all: bool,
    root_package: &str,
) -> Result<ExternalResolutionChanges, ExternalResolutionComparisonError> {
    fn resolved_packages(
        data: &ExternalResolutionData,
    ) -> Result<&[PackageResolution], ExternalResolutionComparisonError> {
        match data {
            ExternalResolutionData::Resolved {
                completeness: ResolutionCompleteness::Complete,
                packages,
                ..
            } => Ok(packages),
            ExternalResolutionData::Resolved {
                completeness: ResolutionCompleteness::Partial(_),
                ..
            }
            | ExternalResolutionData::Unavailable(_) => {
                Err(ExternalResolutionComparisonError::Unavailable)
            }
        }
    }
    let current = resolved_packages(current)?;
    let previous = resolved_packages(previous)?;
    if invalidate_all {
        return Ok(ExternalResolutionChanges::All);
    }

    let previous_by_package: BTreeMap<_, _> = previous
        .iter()
        .map(|package| (package.package(), package))
        .collect();
    let mut changes = Vec::new();
    for package in current {
        let previous = previous_by_package.get(package.package()).ok_or_else(|| {
            ExternalResolutionComparisonError::MissingPackage(package.package().to_string())
        })?;
        if package.identities() == previous.identities() {
            continue;
        }
        if package.package() == root_package {
            return Ok(ExternalResolutionChanges::All);
        }

        let (added, removed) =
            sorted_identity_difference(package.identities(), previous.identities()).unwrap_or_else(
                || set_identity_difference(package.identities(), previous.identities()),
            );
        changes.push(PackageResolutionChange {
            package: package.package().to_string(),
            added,
            removed,
        });
    }
    Ok(ExternalResolutionChanges::Packages(changes))
}

/// Returns `(current \ previous, previous \ current)` in ascending order.
fn set_identity_difference(
    current: &[ExternalPackageIdentity],
    previous: &[ExternalPackageIdentity],
) -> (Vec<ExternalPackageIdentity>, Vec<ExternalPackageIdentity>) {
    let previous: BTreeSet<_> = previous.iter().collect();
    let current: BTreeSet<_> = current.iter().collect();
    (
        current
            .difference(&previous)
            .map(|identity| (*identity).clone())
            .collect(),
        previous
            .difference(&current)
            .map(|identity| (*identity).clone())
            .collect(),
    )
}

/// Same result as [`set_identity_difference`] with one merge pass, or `None`
/// if either list is not strictly increasing.
///
/// Identity lists are sorted and deduplicated when they are built
/// ([`PackageResolution::shared_identity_list`]), so the merge gives the same
/// result as set difference without building two ordered sets per package.
fn sorted_identity_difference(
    current: &[ExternalPackageIdentity],
    previous: &[ExternalPackageIdentity],
) -> Option<(Vec<ExternalPackageIdentity>, Vec<ExternalPackageIdentity>)> {
    let strictly_increasing =
        |identities: &[ExternalPackageIdentity]| identities.windows(2).all(|w| w[0] < w[1]);
    if !strictly_increasing(current) || !strictly_increasing(previous) {
        return None;
    }

    let mut added = Vec::new();
    let mut removed = Vec::new();
    let (mut current_index, mut previous_index) = (0, 0);
    while let (Some(current_identity), Some(previous_identity)) =
        (current.get(current_index), previous.get(previous_index))
    {
        match current_identity.cmp(previous_identity) {
            std::cmp::Ordering::Less => {
                added.push(current_identity.clone());
                current_index += 1;
            }
            std::cmp::Ordering::Greater => {
                removed.push(previous_identity.clone());
                previous_index += 1;
            }
            std::cmp::Ordering::Equal => {
                current_index += 1;
                previous_index += 1;
            }
        }
    }
    added.extend_from_slice(&current[current_index..]);
    removed.extend_from_slice(&previous[previous_index..]);
    Some((added, removed))
}

#[cfg(test)]
mod tests {
    use std::{hint::black_box, time::Instant};

    static CARGO_RESOLUTION_DOMAIN: ExternalResolutionDomainId =
        ExternalResolutionDomainId::from_static("cargo");
    static UV_RESOLUTION_DOMAIN: ExternalResolutionDomainId =
        ExternalResolutionDomainId::from_static("python");
    static GO_RESOLUTION_DOMAIN: ExternalResolutionDomainId =
        ExternalResolutionDomainId::from_static("go");

    use turbopath::AbsoluteSystemPathBuf;

    use super::*;
    use crate::{
        knowledge::{
            PackageScopeObservation, RelationshipGroup, ScopeKind, WorkspaceRootObservation,
        },
        relationships::Relationship,
        toolchain::WorkspaceRoot,
    };

    fn repository() -> RepositoryKnowledge {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        RepositoryKnowledge::build(
            &root,
            Some(Some("root".to_string())),
            &[
                PackageScopeObservation {
                    identity: Some("app".to_string()),
                    name_source: None,
                    definition_path: root.join_components(&["apps", "app", "package.json"]),
                    toolchain: ToolchainId::JAVASCRIPT,
                    scope_kind: ScopeKind::Package,
                    task_contract: crate::task_contracts::ScopeTaskContract::javascript(),
                },
                PackageScopeObservation {
                    identity: Some("crate".to_string()),
                    name_source: None,
                    definition_path: root.join_components(&["crates", "crate", "Cargo.toml"]),
                    toolchain: ToolchainId::RUST,
                    scope_kind: ScopeKind::Package,
                    task_contract: crate::task_contracts::ScopeTaskContract::empty(),
                },
            ],
            &[
                WorkspaceRootObservation::new(
                    WorkspaceRoot::new("npm", root.clone()),
                    ToolchainId::JAVASCRIPT,
                ),
                WorkspaceRootObservation::new(
                    WorkspaceRoot::new("cargo", root.clone()),
                    ToolchainId::RUST,
                ),
            ],
        )
        .unwrap()
    }

    fn resolved(packages: Vec<PackageResolution>) -> ExternalResolutionData {
        ExternalResolutionData::Resolved {
            completeness: ResolutionCompleteness::Complete,
            packages,
        }
    }

    #[test]
    fn declaration_view_preserves_effective_external_declarations() {
        let repository = repository();
        let relationships = RelationshipKnowledge::build(
            &repository,
            vec![RelationshipGroup::new(
                "app",
                vec![
                    Relationship::new(
                        "alias",
                        DependencyKind::Production,
                        RelationshipTarget::UnresolvedExternal {
                            name: "package".to_string(),
                            specifier: "1.0.0".to_string(),
                        },
                    ),
                    Relationship::new(
                        "alias",
                        DependencyKind::Development,
                        RelationshipTarget::UnresolvedExternal {
                            name: "ignored-duplicate".to_string(),
                            specifier: "2.0.0".to_string(),
                        },
                    ),
                    Relationship::new(
                        "peer",
                        DependencyKind::Peer { optional: false },
                        RelationshipTarget::UnresolvedExternal {
                            name: "peer".to_string(),
                            specifier: "3.0.0".to_string(),
                        },
                    ),
                ],
            )],
        )
        .unwrap();

        let view = ExternalDeclarations::build(&relationships);
        assert_eq!(view.declarations().len(), 2);
        let declaration = &view.declarations()[0];
        assert_eq!(declaration.source(), "app");
        assert_eq!(declaration.declaration_name(), "alias");
        assert_eq!(declaration.package_name(), "package");
        assert_eq!(declaration.specifier(), "1.0.0");
        assert_eq!(declaration.kind(), DependencyKind::Production);
    }

    fn declared<'a>(
        declaration_name: &'a str,
        specifier: &'a str,
        kind: DependencyKind,
        is_external: bool,
    ) -> DeclaredDependency<'a> {
        DeclaredDependency::from_manifest(declaration_name, specifier, kind, is_external)
    }

    #[test]
    fn first_declaration_of_a_name_wins_before_classification() {
        let internal_first = external_declarations(
            [
                declared("lib", "workspace:*", DependencyKind::Production, false),
                declared("lib", "1.0.0", DependencyKind::Development, true),
            ],
            PeerDeclarations::Drop,
        );
        assert!(
            internal_first.is_empty(),
            "a name declared against a workspace stays internal, got {internal_first:?}"
        );

        let external_first = external_declarations(
            [
                declared("lib", "1.0.0", DependencyKind::Production, true),
                declared("lib", "2.0.0", DependencyKind::Development, true),
            ],
            PeerDeclarations::Drop,
        );
        assert_eq!(
            external_first,
            vec![ExternalDeclarationRef {
                declaration_name: "lib",
                package_name: "lib",
                specifier: "1.0.0",
                kind: DependencyKind::Production,
            }]
        );
    }

    #[test]
    fn peer_declarations_follow_the_callers_policy() {
        let peer = DependencyKind::Peer { optional: false };
        let dropped = external_declarations(
            [
                declared("react", "*", peer, true),
                declared("react", "19.0.0", DependencyKind::Production, true),
            ],
            PeerDeclarations::Drop,
        );
        assert!(
            dropped.is_empty(),
            "a peer that wins a name pins no lockfile entry and blocks later declarations of it, \
             got {dropped:?}"
        );

        let kept =
            external_declarations([declared("react", "*", peer, true)], PeerDeclarations::Keep);
        assert_eq!(
            kept,
            vec![ExternalDeclarationRef {
                declaration_name: "react",
                package_name: "react",
                specifier: "*",
                kind: peer,
            }]
        );
    }

    #[test]
    fn classified_relationships_and_manifests_produce_the_same_declarations() {
        let relationships = RelationshipKnowledge::build(
            &repository(),
            vec![RelationshipGroup::new(
                "app",
                vec![
                    Relationship::new(
                        "prod",
                        DependencyKind::Production,
                        RelationshipTarget::UnresolvedExternal {
                            name: "prod".to_string(),
                            specifier: "^1.0.0".to_string(),
                        },
                    ),
                    Relationship::new(
                        "crate",
                        DependencyKind::Production,
                        RelationshipTarget::Internal("crate".to_string()),
                    ),
                    Relationship::new(
                        "crate",
                        DependencyKind::Development,
                        RelationshipTarget::UnresolvedExternal {
                            name: "crate".to_string(),
                            specifier: "^2.0.0".to_string(),
                        },
                    ),
                    Relationship::new(
                        "react",
                        DependencyKind::Peer { optional: true },
                        RelationshipTarget::UnresolvedExternal {
                            name: "react".to_string(),
                            specifier: "*".to_string(),
                        },
                    ),
                ],
            )],
        )
        .unwrap();
        let manifest_is_internal =
            |name: &str, specifier: &str| name == "crate" && specifier == "workspace:*";
        let manifest = [
            ("prod", "^1.0.0", DependencyKind::Production),
            ("crate", "workspace:*", DependencyKind::Production),
            ("crate", "^2.0.0", DependencyKind::Development),
            ("react", "*", DependencyKind::Peer { optional: true }),
        ];

        for peers in [PeerDeclarations::Keep, PeerDeclarations::Drop] {
            assert_eq!(
                external_declarations(
                    relationships.groups()[0]
                        .relationships()
                        .iter()
                        .map(DeclaredDependency::from_relationship),
                    peers,
                ),
                external_declarations(
                    manifest.iter().map(|(name, specifier, kind)| {
                        DeclaredDependency::from_manifest(
                            name,
                            specifier,
                            *kind,
                            !manifest_is_internal(name, specifier),
                        )
                    }),
                    peers,
                )
            );
        }
    }

    #[test]
    fn resolved_package_lookup_uses_sorted_package_names() {
        let data = resolved(vec![
            PackageResolution::new("alpha", Vec::new()),
            PackageResolution::new("middle", Vec::new()),
            PackageResolution::new("zebra", Vec::new()),
        ]);

        assert_eq!(
            data.package_resolution("alpha")
                .map(PackageResolution::package),
            Some("alpha")
        );
        assert_eq!(
            data.package_resolution("middle")
                .map(PackageResolution::package),
            Some("middle")
        );
        assert_eq!(
            data.package_resolution("zebra")
                .map(PackageResolution::package),
            Some("zebra")
        );
        assert_eq!(data.package_resolution("missing"), None);
        assert_eq!(
            ExternalResolutionData::Unavailable(ResolutionUnavailableReason::new("missing", ""))
                .package_resolution("alpha"),
            None
        );
    }

    #[test]
    #[ignore = "benchmark; run with cargo test --release -p turborepo-repository \
                resolved_package_lookup_benchmark -- --ignored --nocapture"]
    fn resolved_package_lookup_benchmark() {
        for package_count in [100, 1_000, 5_000, 20_000] {
            let data = resolved(
                (0..package_count)
                    .map(|index| PackageResolution::new(format!("package-{index:05}"), Vec::new()))
                    .collect(),
            );
            let ExternalResolutionData::Resolved { packages, .. } = &data else {
                unreachable!("resolved helper always returns resolved data");
            };
            let queries = (0..1_000)
                .map(|index| format!("package-{:05}", index * package_count / 1_000))
                .collect::<Vec<_>>();

            let linear_started = Instant::now();
            for package in &queries {
                assert!(
                    black_box(
                        packages
                            .iter()
                            .find(|candidate| candidate.package() == package)
                    )
                    .is_some()
                );
            }
            let linear_elapsed = linear_started.elapsed();

            let binary_started = Instant::now();
            for package in &queries {
                assert!(black_box(data.package_resolution(package)).is_some());
            }
            let binary_elapsed = binary_started.elapsed();

            println!(
                "{package_count:>6} packages: linear {linear_elapsed:?}, binary \
                 {binary_elapsed:?}, {:.1}x faster",
                linear_elapsed.as_secs_f64() / binary_elapsed.as_secs_f64(),
            );
        }
    }

    #[test]
    fn resolved_empty_is_distinct_from_unavailable() {
        let complete_empty = ExternalResolutionGeneration::build(
            &repository(),
            vec![ExternalResolutionDomain::new(
                crate::package_graph::javascript::RESOLUTION_DOMAIN.clone(),
                ToolchainId::JAVASCRIPT,
                AnchoredSystemPathBuf::default(),
                Vec::new(),
                [AnchoredSystemPathBuf::try_from("package-lock.json").unwrap()],
                resolved(Vec::new()),
            )],
        )
        .unwrap();
        let unavailable = ExternalResolutionGeneration::build(
            &repository(),
            vec![ExternalResolutionDomain::new(
                crate::package_graph::javascript::RESOLUTION_DOMAIN.clone(),
                ToolchainId::JAVASCRIPT,
                AnchoredSystemPathBuf::default(),
                Vec::new(),
                [AnchoredSystemPathBuf::try_from("package-lock.json").unwrap()],
                ExternalResolutionData::Unavailable(ResolutionUnavailableReason::new(
                    "missing-definition",
                    "package-lock.json does not exist",
                )),
            )],
        )
        .unwrap();

        assert_ne!(complete_empty, unavailable);
    }

    #[test]
    fn package_resolution_state_preserves_hash_and_cache_semantics() {
        let core_unavailable = PackageResolutionState::Unavailable {
            reason: ResolutionUnavailableReason::new("missing", "missing lockfile"),
            fallback: None,
        };
        let contributor_unavailable = PackageResolutionState::Unavailable {
            reason: ResolutionUnavailableReason::new("missing", "missing native lockfile"),
            fallback: Some(ResolutionFingerprint::new("fallback-hash")),
        };
        let partial = PackageResolutionState::Resolved {
            completeness: ResolutionCompleteness::Partial(ResolutionIncompleteReason::new(
                "partial",
                "partial resolution",
            )),
            fingerprint: ResolutionFingerprint::new("partial-hash"),
        };

        // The core lockfile domain keeps its historical semantics: a stable
        // empty fingerprint, with its fallback delivered globally instead.
        assert_eq!(core_unavailable.task_hash(), Some(""));
        assert!(core_unavailable.cache_eligible());
        // Contributor-supplied attempted failures contribute a consumer-scoped
        // conservative fingerprint instead, so consumers of the domain's
        // members invalidate on the underlying files — the domain's
        // availability can no longer move co-selected task hashes.
        assert_eq!(contributor_unavailable.task_hash(), Some("fallback-hash"));
        assert!(contributor_unavailable.cache_eligible());
        assert_eq!(PackageResolutionState::Missing.task_hash(), None);
        assert!(!partial.cache_eligible());
    }

    #[test]
    fn resolution_domain_id_is_open_and_constants_are_distinct() {
        let custom = ExternalResolutionDomainId::new("custom");
        assert_eq!(custom.as_str(), "custom");
        assert_eq!(
            crate::package_graph::javascript::RESOLUTION_DOMAIN.as_str(),
            "javascript"
        );
        assert_eq!(CARGO_RESOLUTION_DOMAIN.as_str(), "cargo");
        assert_eq!(UV_RESOLUTION_DOMAIN.as_str(), "python");
        assert_eq!(GO_RESOLUTION_DOMAIN.as_str(), "go");
        assert_ne!(
            crate::package_graph::javascript::RESOLUTION_DOMAIN,
            CARGO_RESOLUTION_DOMAIN
        );
        assert_ne!(CARGO_RESOLUTION_DOMAIN, UV_RESOLUTION_DOMAIN);
        assert_ne!(CARGO_RESOLUTION_DOMAIN, GO_RESOLUTION_DOMAIN);
        assert_ne!(UV_RESOLUTION_DOMAIN, GO_RESOLUTION_DOMAIN);
    }

    #[test]
    fn generation_normalizes_all_ordering() {
        let source_a = AnchoredSystemPathBuf::try_from("a.lock").unwrap();
        let source_z = AnchoredSystemPathBuf::try_from("z.lock").unwrap();
        let identity_a = ExternalPackageIdentity::new("a", "1");
        let identity_z = ExternalPackageIdentity::new("z", "2");
        let make = |reverse: bool| {
            let (sources, identities) = if reverse {
                (
                    vec![source_z.clone(), source_a.clone(), source_z.clone()],
                    vec![identity_z.clone(), identity_a.clone(), identity_z.clone()],
                )
            } else {
                (
                    vec![source_a.clone(), source_z.clone()],
                    vec![identity_a.clone(), identity_z.clone()],
                )
            };
            let javascript = ExternalResolutionDomain::new(
                crate::package_graph::javascript::RESOLUTION_DOMAIN.clone(),
                ToolchainId::JAVASCRIPT,
                AnchoredSystemPathBuf::default(),
                vec!["app".to_string()],
                sources,
                resolved(vec![PackageResolution::new("app", identities)]),
            );
            let rust = ExternalResolutionDomain::new(
                CARGO_RESOLUTION_DOMAIN.clone(),
                ToolchainId::RUST,
                AnchoredSystemPathBuf::default(),
                vec!["crate".to_string()],
                [AnchoredSystemPathBuf::try_from("Cargo.lock").unwrap()],
                resolved(vec![PackageResolution::new("crate", Vec::new())]),
            );
            let domains = if reverse {
                vec![rust, javascript]
            } else {
                vec![javascript, rust]
            };
            ExternalResolutionGeneration::build(&repository(), domains).unwrap()
        };

        let ordered = make(false);
        let reversed = make(true);
        assert_eq!(ordered, reversed);
        assert_eq!(ordered.domains()[0].id(), &CARGO_RESOLUTION_DOMAIN);
        let javascript = ordered
            .domain(&crate::package_graph::javascript::RESOLUTION_DOMAIN)
            .unwrap();
        let ExternalResolutionData::Resolved { packages, .. } = javascript.data() else {
            panic!("expected resolved data")
        };
        assert_eq!(packages[0].identities(), &[identity_a, identity_z]);
    }

    #[test]
    fn no_file_fingerprints_match_the_existing_lockfile_hash() {
        for identities in [
            Vec::new(),
            vec![
                ExternalPackageIdentity::new("z", "2"),
                ExternalPackageIdentity::new("a", "1"),
                ExternalPackageIdentity::new("a", "1"),
            ],
        ] {
            let package = PackageResolution::new("app", identities);
            let expected = turborepo_lockfile_hash::hash(
                package
                    .identities()
                    .iter()
                    .map(|identity| (identity.key(), identity.version())),
            )
            .unwrap();
            let with_empty_files = package
                .clone()
                .with_file_inputs(Arc::new(ExternalFileHashes::new()));
            assert_eq!(package.compute_fingerprint().unwrap().as_str(), expected);
            assert_eq!(
                with_empty_files.compute_fingerprint().unwrap().as_str(),
                expected
            );
        }
    }

    #[test]
    fn fingerprint_memoization_includes_files_with_shared_identities() {
        let identities =
            PackageResolution::shared_identity_list([ExternalPackageIdentity::new("foo", "1")]);
        let package = |name: &str, path: &str, digest| {
            PackageResolution::from_shared(name, Arc::clone(&identities)).with_file_inputs(
                Arc::new(BTreeMap::from([(
                    RelativeUnixPathBuf::new(path).unwrap(),
                    digest,
                )])),
            )
        };
        let root = package("//", "foo.patch", [1; 8]);
        let expected = root.compute_fingerprint().unwrap();
        for app in [
            package("app", "foo.patch", [2; 8]),
            package("app", "renamed.patch", [1; 8]),
            PackageResolution::from_shared("app", Arc::clone(&identities)),
        ] {
            let previous = resolved(vec![
                PackageResolution::new("//", identities.iter().cloned()),
                PackageResolution::new("app", identities.iter().cloned()),
            ]);
            let generation = ExternalResolutionGeneration::build(
                &repository(),
                vec![ExternalResolutionDomain::new(
                    crate::package_graph::javascript::RESOLUTION_DOMAIN.clone(),
                    ToolchainId::JAVASCRIPT,
                    AnchoredSystemPathBuf::default(),
                    vec!["//".to_string(), "app".to_string()],
                    Vec::new(),
                    resolved(vec![root.clone(), app]),
                )],
            )
            .unwrap();
            let data = generation
                .domain(&crate::package_graph::javascript::RESOLUTION_DOMAIN)
                .unwrap()
                .data();
            assert_eq!(
                data.package_resolution("//").unwrap().fingerprint(),
                Some(&expected)
            );
            assert_ne!(
                data.package_resolution("//").unwrap().fingerprint(),
                data.package_resolution("app").unwrap().fingerprint()
            );
            assert_eq!(
                compare_resolution_data(data, &previous, false, "//").unwrap(),
                ExternalResolutionChanges::Packages(Vec::new())
            );
        }
    }

    #[test]
    fn generation_rejects_duplicate_domains_and_unknown_packages() {
        let domain = || {
            ExternalResolutionDomain::new(
                crate::package_graph::javascript::RESOLUTION_DOMAIN.clone(),
                ToolchainId::JAVASCRIPT,
                AnchoredSystemPathBuf::default(),
                Vec::new(),
                Vec::new(),
                resolved(Vec::new()),
            )
        };
        assert!(matches!(
            ExternalResolutionGeneration::build(&repository(), vec![domain(), domain()]),
            Err(ExternalResolutionError::DuplicateDomain { id })
                if id == crate::package_graph::javascript::RESOLUTION_DOMAIN
        ));

        let outside = ExternalResolutionDomain::new(
            crate::package_graph::javascript::RESOLUTION_DOMAIN.clone(),
            ToolchainId::JAVASCRIPT,
            AnchoredSystemPathBuf::default(),
            vec!["app".to_string()],
            Vec::new(),
            resolved(vec![PackageResolution::new("crate", Vec::new())]),
        );
        assert!(matches!(
            ExternalResolutionGeneration::build(&repository(), vec![outside]),
            Err(ExternalResolutionError::PackageOutsideDomain { identity, .. })
                if identity == "crate"
        ));

        let first = ExternalResolutionDomain::new(
            ExternalResolutionDomainId::new("first"),
            ToolchainId::JAVASCRIPT,
            AnchoredSystemPathBuf::default(),
            vec!["app".to_string()],
            Vec::new(),
            resolved(vec![PackageResolution::new("app", Vec::new())]),
        );
        let second = ExternalResolutionDomain::new(
            ExternalResolutionDomainId::new("second"),
            ToolchainId::RUST,
            AnchoredSystemPathBuf::default(),
            vec!["app".to_string()],
            Vec::new(),
            resolved(vec![PackageResolution::new("app", Vec::new())]),
        );
        assert!(matches!(
            ExternalResolutionGeneration::build(&repository(), vec![first, second]),
            Err(ExternalResolutionError::DuplicateMembership { identity, .. })
                if identity == "app"
        ));

        let spoofed_builtin = ExternalResolutionDomain::new(
            crate::package_graph::javascript::RESOLUTION_DOMAIN.clone(),
            ToolchainId::RUST,
            AnchoredSystemPathBuf::default(),
            vec!["crate".to_string()],
            Vec::new(),
            resolved(vec![PackageResolution::new("crate", Vec::new())]),
        );
        assert!(matches!(
            ExternalResolutionGeneration::build(&repository(), vec![spoofed_builtin]),
            Err(ExternalResolutionError::InvalidBuiltinDomain { .. })
        ));

        let incomplete = ExternalResolutionDomain::new(
            ExternalResolutionDomainId::new("custom"),
            ToolchainId::JAVASCRIPT,
            AnchoredSystemPathBuf::default(),
            vec!["app".to_string()],
            Vec::new(),
            resolved(Vec::new()),
        );
        assert!(matches!(
            ExternalResolutionGeneration::build(&repository(), vec![incomplete]),
            Err(ExternalResolutionError::IncompleteDomain { .. })
        ));

        let unknown = ExternalResolutionDomain::new(
            CARGO_RESOLUTION_DOMAIN.clone(),
            ToolchainId::RUST,
            AnchoredSystemPathBuf::default(),
            vec!["missing".to_string()],
            Vec::new(),
            resolved(vec![PackageResolution::new("missing", Vec::new())]),
        );
        assert!(matches!(
            ExternalResolutionGeneration::build(&repository(), vec![unknown]),
            Err(ExternalResolutionError::UnknownPackage { identity, .. })
                if identity == "missing"
        ));
    }

    #[test]
    fn ecosystem_domains_share_workspace_root_validation() {
        let root =
            AbsoluteSystemPathBuf::new(if cfg!(windows) { r"C:\repo" } else { "/repo" }).unwrap();
        let gleam = ToolchainId::new("gleam");
        let repository = RepositoryKnowledge::build(
            &root,
            None,
            &[
                PackageScopeObservation {
                    identity: Some("rust-crate".to_string()),
                    name_source: None,
                    definition_path: root.join_components(&["services", "rust", "Cargo.toml"]),
                    toolchain: ToolchainId::RUST,
                    scope_kind: ScopeKind::Package,
                    task_contract: crate::task_contracts::ScopeTaskContract::empty(),
                },
                PackageScopeObservation {
                    identity: Some("py-pkg".to_string()),
                    name_source: None,
                    definition_path: root.join_components(&["services", "py", "pyproject.toml"]),
                    toolchain: ToolchainId::PYTHON,
                    scope_kind: ScopeKind::Package,
                    task_contract: crate::task_contracts::ScopeTaskContract::empty(),
                },
                PackageScopeObservation {
                    identity: Some("go-mod".to_string()),
                    name_source: None,
                    definition_path: root.join_components(&["services", "go", "go.mod"]),
                    toolchain: ToolchainId::GO,
                    scope_kind: ScopeKind::Package,
                    task_contract: crate::task_contracts::ScopeTaskContract::empty(),
                },
                PackageScopeObservation {
                    identity: Some("gleam-pkg".to_string()),
                    name_source: None,
                    definition_path: root.join_components(&["services", "gleam", "gleam.toml"]),
                    toolchain: gleam.clone(),
                    scope_kind: ScopeKind::Package,
                    task_contract: crate::task_contracts::ScopeTaskContract::empty(),
                },
            ],
            &[
                WorkspaceRootObservation::new(
                    WorkspaceRoot::new("cargo", root.join_components(&["services", "rust"])),
                    ToolchainId::RUST,
                ),
                WorkspaceRootObservation::new(
                    WorkspaceRoot::new("uv", root.join_components(&["services", "py"])),
                    ToolchainId::PYTHON,
                ),
                WorkspaceRootObservation::new(
                    WorkspaceRoot::new("go", root.join_components(&["services", "go"])),
                    ToolchainId::GO,
                ),
                WorkspaceRootObservation::new(
                    WorkspaceRoot::new("gleam", root.join_components(&["services", "gleam"])),
                    gleam.clone(),
                ),
            ],
        )
        .unwrap();

        let gleam_domain = ExternalResolutionDomainId::from_static("gleam");
        let generation = ExternalResolutionGeneration::build(
            &repository,
            vec![
                ExternalResolutionDomain::new(
                    CARGO_RESOLUTION_DOMAIN.clone(),
                    ToolchainId::RUST,
                    AnchoredSystemPathBuf::try_from("services/rust").unwrap(),
                    vec!["rust-crate".to_string()],
                    Vec::new(),
                    resolved(vec![PackageResolution::new("rust-crate", Vec::new())]),
                ),
                ExternalResolutionDomain::new(
                    UV_RESOLUTION_DOMAIN.clone(),
                    ToolchainId::PYTHON,
                    AnchoredSystemPathBuf::try_from("services/py").unwrap(),
                    vec!["py-pkg".to_string()],
                    Vec::new(),
                    resolved(vec![PackageResolution::new("py-pkg", Vec::new())]),
                ),
                ExternalResolutionDomain::new(
                    GO_RESOLUTION_DOMAIN.clone(),
                    ToolchainId::GO,
                    AnchoredSystemPathBuf::try_from("services/go").unwrap(),
                    vec!["go-mod".to_string()],
                    Vec::new(),
                    resolved(vec![PackageResolution::new("go-mod", Vec::new())]),
                ),
                ExternalResolutionDomain::new(
                    gleam_domain.clone(),
                    gleam.clone(),
                    AnchoredSystemPathBuf::try_from("services/gleam").unwrap(),
                    vec!["gleam-pkg".to_string()],
                    Vec::new(),
                    resolved(vec![PackageResolution::new("gleam-pkg", Vec::new())]),
                ),
            ],
        )
        .unwrap();
        assert_eq!(generation.domains().len(), 4);
        assert!(generation.domain(&CARGO_RESOLUTION_DOMAIN).is_some());
        assert!(generation.domain(&UV_RESOLUTION_DOMAIN).is_some());
        assert!(generation.domain(&GO_RESOLUTION_DOMAIN).is_some());
        assert!(generation.domain(&gleam_domain).is_some());

        let unregistered = ExternalResolutionDomain::new(
            CARGO_RESOLUTION_DOMAIN.clone(),
            ToolchainId::RUST,
            AnchoredSystemPathBuf::default(),
            vec!["rust-crate".to_string()],
            Vec::new(),
            resolved(vec![PackageResolution::new("rust-crate", Vec::new())]),
        );
        assert!(matches!(
            ExternalResolutionGeneration::build(&repository, vec![unregistered]),
            Err(ExternalResolutionError::UnknownDomain { id, .. })
                if id == CARGO_RESOLUTION_DOMAIN
        ));

        let javascript_without_root_scope = ExternalResolutionDomain::new(
            crate::package_graph::javascript::RESOLUTION_DOMAIN.clone(),
            ToolchainId::JAVASCRIPT,
            AnchoredSystemPathBuf::default(),
            Vec::new(),
            Vec::new(),
            resolved(Vec::new()),
        );
        assert!(matches!(
            ExternalResolutionGeneration::build(&repository, vec![javascript_without_root_scope]),
            Err(ExternalResolutionError::InvalidBuiltinDomain { id, .. })
                if id == crate::package_graph::javascript::RESOLUTION_DOMAIN
        ));
    }

    #[test]
    fn sorted_identity_difference_matches_set_difference() {
        fn ids(entries: &[(&str, &str, &str)]) -> Vec<ExternalPackageIdentity> {
            entries
                .iter()
                .map(|(key, version, name)| {
                    ExternalPackageIdentity::new(*key, *version).with_human_name(*name)
                })
                .collect()
        }
        fn display(list: &[ExternalPackageIdentity]) -> Vec<String> {
            list.iter()
                .map(|i| format!("{}@{} ({})", i.key(), i.version(), i.display_name()))
                .collect()
        }

        let a = ids(&[
            ("a", "1.0.0", "a"),
            ("b", "1.0.0", "b"),
            ("c", "2.0.0", "c"),
        ]);
        let b = ids(&[
            ("a", "1.0.0", "a-previous"),
            ("b", "1.0.1", "b"),
            ("d", "1.0.0", "d"),
        ]);
        let empty = ids(&[]);
        for (current, previous) in [
            (&a, &b),
            (&b, &a),
            (&a, &a),
            (&a, &empty),
            (&empty, &b),
            (&empty, &empty),
        ] {
            let (added, removed) =
                sorted_identity_difference(current, previous).expect("sorted inputs");
            let (expected_added, expected_removed) = set_identity_difference(current, previous);
            assert_eq!(display(&added), display(&expected_added));
            assert_eq!(display(&removed), display(&expected_removed));
        }

        let unsorted = ids(&[("b", "1.0.0", "b"), ("a", "1.0.0", "a")]);
        let duplicated = ids(&[("a", "1.0.0", "a"), ("a", "1.0.0", "a")]);
        assert!(sorted_identity_difference(&unsorted, &a).is_none());
        assert!(sorted_identity_difference(&a, &duplicated).is_none());
    }
}
