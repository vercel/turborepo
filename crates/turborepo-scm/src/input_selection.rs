//! Shared input selection and hashing for a task's inputs.
//!
//! A task's parsed inputs are resolved once into an [`InputSpec`]. [`select`]
//! asks a [`SourceView`] what files that specification selects, and [`hash`]
//! asks the same view and a [`HashPolicy`] for the hashes of those files.

use std::sync::Arc;

use globwalk::{PackageInput, ValidatedGlob};
use rayon::prelude::*;
use tracing::info;
use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPath, AnchoredSystemPathBuf,
    RelativeUnixPathBuf,
};

use crate::{Error, GitHashes, OidHash, SlowestFiles, source_view::SourceView};

/// One authored input resolved against its package directory.
#[derive(Clone, Debug)]
pub(crate) struct ResolvedInput {
    raw: String,
    glob: ValidatedGlob,
    is_exclusion: bool,
    is_literal: bool,
    reaches_outside_package: bool,
    escapes_repo_root: bool,
}

impl ResolvedInput {
    pub(crate) fn raw(&self) -> &str {
        &self.raw
    }

    pub(crate) fn as_str(&self) -> &str {
        self.glob.as_str()
    }

    pub(crate) fn glob(&self) -> &ValidatedGlob {
        &self.glob
    }

    pub(crate) fn is_exclusion(&self) -> bool {
        self.is_exclusion
    }

    pub(crate) fn is_literal(&self) -> bool {
        self.is_literal
    }

    pub(crate) fn reaches_outside_package(&self) -> bool {
        self.reaches_outside_package
    }

    pub(crate) fn escapes_repo_root(&self) -> bool {
        self.escapes_repo_root
    }
}

/// An input pattern that could not be resolved against its package.
#[derive(Debug)]
pub(crate) struct InputGlobError {
    pub(crate) glob: String,
    pub(crate) source: globwalk::GlobError,
}

impl InputGlobError {
    fn new(raw: &str, source: globwalk::GlobError) -> Self {
        Self {
            glob: raw.to_owned(),
            source,
        }
    }

    pub(crate) fn into_error(self) -> Error {
        Error::from(self.source)
    }
}

fn resolve_input(package_unix_path: &str, raw: &str) -> Result<ResolvedInput, InputGlobError> {
    let input = PackageInput::resolve(package_unix_path, raw)
        .map_err(|error| InputGlobError::new(raw, error))?;
    Ok(ResolvedInput {
        raw: raw.to_owned(),
        is_exclusion: input.is_exclusion(),
        is_literal: input.is_literal(),
        reaches_outside_package: input.reaches_outside_package(),
        escapes_repo_root: input.escapes_repo_root(),
        glob: input.into_glob(),
    })
}

/// A task's parsed inputs for one package.
#[derive(Clone)]
pub struct InputSpec {
    turbo_root: AbsoluteSystemPathBuf,
    package_path: AnchoredSystemPathBuf,
    kind: InputSpecKind,
}

#[derive(Clone)]
pub(crate) enum InputSpecKind {
    /// Explicitly listed inputs and the exclusions they carry.
    Listed {
        inclusions: Vec<ResolvedInput>,
        exclusions: Vec<ResolvedInput>,
    },
    /// Authored inputs whose exclusions remove literal inclusions and
    /// directory trees.
    Exact {
        inclusions: Vec<ResolvedInput>,
        exclusions: Vec<ResolvedInput>,
    },
    /// Explicitly listed inputs combined with the package's default files.
    InputsAndDefaults {
        inclusions: Vec<ResolvedInput>,
        exclusions: Vec<ResolvedInput>,
    },
    /// The package's default files, as reported by the source view.
    DefaultFiles,
}

impl InputSpec {
    /// Resolve a package hashing request into its input specification.
    ///
    /// An empty input list selects the package's default files.
    pub(crate) fn for_package<S: AsRef<str>>(
        turbo_root: &AbsoluteSystemPath,
        package_path: &AnchoredSystemPath,
        inputs: &[S],
        include_default_files: bool,
    ) -> Result<Self, Error> {
        Self::for_package_checked(turbo_root, package_path, inputs, include_default_files)
            .map_err(InputGlobError::into_error)
    }

    pub(crate) fn for_package_checked<S: AsRef<str>>(
        turbo_root: &AbsoluteSystemPath,
        package_path: &AnchoredSystemPath,
        inputs: &[S],
        include_default_files: bool,
    ) -> Result<Self, InputGlobError> {
        if inputs.is_empty() {
            Ok(Self::default_files(turbo_root, package_path))
        } else if include_default_files {
            Self::inputs_and_default_files_checked(turbo_root, package_path, inputs)
        } else {
            Self::inputs_only_checked(turbo_root, package_path, inputs)
        }
    }

    /// Select the package's default files from the view.
    pub fn default_files(
        turbo_root: &AbsoluteSystemPath,
        package_path: &AnchoredSystemPath,
    ) -> Self {
        Self {
            turbo_root: turbo_root.to_owned(),
            package_path: package_path.to_owned(),
            kind: InputSpecKind::DefaultFiles,
        }
    }

    pub(crate) fn turbo_root(&self) -> &AbsoluteSystemPath {
        &self.turbo_root
    }

    pub(crate) fn package_path(&self) -> &AnchoredSystemPath {
        &self.package_path
    }

    pub(crate) fn kind(&self) -> &InputSpecKind {
        &self.kind
    }

    /// Whether selection asks the view for the package's default files.
    pub(crate) fn uses_default_files(&self) -> bool {
        matches!(
            self.kind,
            InputSpecKind::DefaultFiles | InputSpecKind::InputsAndDefaults { .. }
        )
    }

    /// Parse the inputs listed without the package's default files.
    ///
    /// Package configuration files are part of the selection, and exclusions
    /// do not remove literal inclusions, matching the walker's behavior.
    pub fn inputs_only<S: AsRef<str>>(
        turbo_root: &AbsoluteSystemPath,
        package_path: &AnchoredSystemPath,
        inputs: &[S],
    ) -> Result<Self, Error> {
        Self::inputs_only_checked(turbo_root, package_path, inputs)
            .map_err(InputGlobError::into_error)
    }

    pub(crate) fn inputs_only_checked<S: AsRef<str>>(
        turbo_root: &AbsoluteSystemPath,
        package_path: &AnchoredSystemPath,
        inputs: &[S],
    ) -> Result<Self, InputGlobError> {
        Self::parse(turbo_root, package_path, inputs, true, false)
    }

    /// Parse explicit authored inputs whose exclusions also remove literal
    /// inclusions and directory trees.
    pub fn exact<S: AsRef<str>>(
        turbo_root: &AbsoluteSystemPath,
        package_path: &AnchoredSystemPath,
        inputs: &[S],
    ) -> Result<Self, Error> {
        Self::exact_checked(turbo_root, package_path, inputs).map_err(InputGlobError::into_error)
    }

    pub(crate) fn exact_checked<S: AsRef<str>>(
        turbo_root: &AbsoluteSystemPath,
        package_path: &AnchoredSystemPath,
        inputs: &[S],
    ) -> Result<Self, InputGlobError> {
        Self::parse(turbo_root, package_path, inputs, false, true)
    }

    /// Parse inputs that are combined with the package's default files.
    pub fn inputs_and_default_files<S: AsRef<str>>(
        turbo_root: &AbsoluteSystemPath,
        package_path: &AnchoredSystemPath,
        inputs: &[S],
    ) -> Result<Self, Error> {
        Self::inputs_and_default_files_checked(turbo_root, package_path, inputs)
            .map_err(InputGlobError::into_error)
    }

    pub(crate) fn inputs_and_default_files_checked<S: AsRef<str>>(
        turbo_root: &AbsoluteSystemPath,
        package_path: &AnchoredSystemPath,
        inputs: &[S],
    ) -> Result<Self, InputGlobError> {
        let package_unix_path = package_path.to_unix();
        let mut inclusions = Vec::new();
        let mut exclusions = Vec::new();
        for raw in inputs {
            let input = resolve_input(package_unix_path.as_str(), raw.as_ref())?;
            if input.is_exclusion() {
                exclusions.push(input);
            } else {
                inclusions.push(input);
            }
        }
        // Config files join an explicit input walk. Default files already
        // include them in the view's selection.
        if !inclusions.is_empty() {
            for name in globwalk::PACKAGE_CONFIG_INPUTS {
                inclusions.push(resolve_input(package_unix_path.as_str(), name)?);
            }
        }

        Ok(Self {
            turbo_root: turbo_root.to_owned(),
            package_path: package_path.to_owned(),
            kind: InputSpecKind::InputsAndDefaults {
                inclusions,
                exclusions,
            },
        })
    }

    fn parse<S: AsRef<str>>(
        turbo_root: &AbsoluteSystemPath,
        package_path: &AnchoredSystemPath,
        inputs: &[S],
        include_config_files: bool,
        exact: bool,
    ) -> Result<Self, InputGlobError> {
        let package_unix_path = package_path.to_unix();
        let config_inputs: &[&str] = if include_config_files {
            &globwalk::PACKAGE_CONFIG_INPUTS
        } else {
            &[]
        };
        let all_inputs = inputs
            .iter()
            .map(AsRef::as_ref)
            .chain(config_inputs.iter().copied());

        let mut inclusions = Vec::new();
        let mut exclusions = Vec::new();
        for raw in all_inputs {
            let input = resolve_input(package_unix_path.as_str(), raw)?;
            if input.is_exclusion() {
                exclusions.push(input);
            } else {
                inclusions.push(input);
            }
        }

        let kind = if exact {
            InputSpecKind::Exact {
                inclusions,
                exclusions,
            }
        } else {
            InputSpecKind::Listed {
                inclusions,
                exclusions,
            }
        };

        Ok(Self {
            turbo_root: turbo_root.to_owned(),
            package_path: package_path.to_owned(),
            kind,
        })
    }
}

/// One file selected by an [`InputSpec`].
#[derive(Debug, Clone)]
pub struct SelectedFile {
    package_relative: RelativeUnixPathBuf,
    absolute: AbsoluteSystemPathBuf,
    view_relative: Option<RelativeUnixPathBuf>,
}

impl SelectedFile {
    /// The path relative to the package, which is the key used by hashes.
    pub fn package_relative(&self) -> &RelativeUnixPathBuf {
        &self.package_relative
    }

    /// The absolute path on disk.
    pub fn absolute(&self) -> &AbsoluteSystemPath {
        &self.absolute
    }

    /// The path relative to the view root, when the file is inside it.
    pub fn view_relative(&self) -> Option<&RelativeUnixPathBuf> {
        self.view_relative.as_ref()
    }
}

/// The files an [`InputSpec`] selects for one package.
#[derive(Debug, Clone)]
pub struct SelectedFiles {
    package_path: AnchoredSystemPathBuf,
    files: Vec<SelectedFile>,
}

impl SelectedFiles {
    pub fn package_path(&self) -> &AnchoredSystemPath {
        &self.package_path
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &SelectedFile> {
        self.files.iter()
    }

    pub fn package_relative_paths(&self) -> Vec<&str> {
        self.files
            .iter()
            .map(|file| file.package_relative.as_str())
            .collect()
    }
}

/// Decide which files an [`InputSpec`] selects.
pub fn select(spec: &InputSpec, view: &dyn SourceView) -> Result<SelectedFiles, Error> {
    let full_package_path = spec.turbo_root.resolve(&spec.package_path);
    let view_root = view.root();
    let mut selected = match &spec.kind {
        InputSpecKind::Listed {
            inclusions,
            exclusions,
        } => select_listed(
            spec,
            view_root,
            &full_package_path,
            inclusions,
            exclusions,
            false,
        )?,
        InputSpecKind::Exact {
            inclusions,
            exclusions,
        } => select_listed(
            spec,
            view_root,
            &full_package_path,
            inclusions,
            exclusions,
            true,
        )?,
        InputSpecKind::InputsAndDefaults {
            inclusions,
            exclusions,
        } => select_inputs_and_default_files(
            spec,
            view,
            view_root,
            &full_package_path,
            inclusions,
            exclusions,
        )?,
        InputSpecKind::DefaultFiles => select_default_files(
            spec,
            view,
            view_root,
            &full_package_path,
            &[] as &[ValidatedGlob],
        )?,
    };
    selected.sort_by(|left, right| left.package_relative.cmp(&right.package_relative));
    selected.dedup_by(|left, right| left.package_relative == right.package_relative);

    Ok(SelectedFiles {
        package_path: spec.package_path.clone(),
        files: selected,
    })
}

fn resolved_globs(inputs: &[ResolvedInput]) -> Vec<ValidatedGlob> {
    inputs.iter().map(|input| input.glob().clone()).collect()
}

fn select_listed(
    spec: &InputSpec,
    view_root: &AbsoluteSystemPath,
    full_package_path: &AbsoluteSystemPath,
    inclusions: &[ResolvedInput],
    exclusions: &[ResolvedInput],
    exact: bool,
) -> Result<Vec<SelectedFile>, Error> {
    let exact_exclusions = if exact {
        crate::package_deps::exclusion_matcher(exclusions.iter().map(ResolvedInput::as_str))?
    } else {
        None
    };
    let inclusion_globs = resolved_globs(inclusions);
    let exclusion_globs = resolved_globs(exclusions);
    let files = globwalk::globwalk_with_settings(
        &spec.turbo_root,
        &inclusion_globs,
        &exclusion_globs,
        globwalk::WalkType::Files,
        globwalk::Settings::default().follow_links_within_base(),
    )?;
    let mut selected = Vec::with_capacity(files.len());
    for entry in files {
        if let Some(exact_exclusions) = exact_exclusions.as_ref() {
            let root_relative =
                AnchoredSystemPathBuf::relative_path_between(&spec.turbo_root, &entry);
            if exact_exclusions.is_excluded(&root_relative) {
                continue;
            }
        }
        selected.push(selected_file(view_root, full_package_path, entry));
    }
    Ok(selected)
}

fn selected_file(
    view_root: &AbsoluteSystemPath,
    full_package_path: &AbsoluteSystemPath,
    absolute: AbsoluteSystemPathBuf,
) -> SelectedFile {
    let package_relative =
        AnchoredSystemPathBuf::relative_path_between(full_package_path, &absolute).to_unix();
    let view_relative = view_root.anchor(&absolute).ok().map(|path| path.to_unix());
    SelectedFile {
        package_relative,
        absolute,
        view_relative,
    }
}

fn select_inputs_and_default_files(
    spec: &InputSpec,
    view: &dyn SourceView,
    view_root: &AbsoluteSystemPath,
    full_package_path: &AbsoluteSystemPath,
    inclusions: &[ResolvedInput],
    exclusions: &[ResolvedInput],
) -> Result<Vec<SelectedFile>, Error> {
    let inclusion_globs = resolved_globs(inclusions);
    let exclusion_globs = resolved_globs(exclusions);
    let mut selected =
        select_default_files(spec, view, view_root, full_package_path, &exclusion_globs)?;
    if !inclusion_globs.is_empty() {
        let files = globwalk::globwalk_with_settings(
            &spec.turbo_root,
            &inclusion_globs,
            &exclusion_globs,
            globwalk::WalkType::Files,
            globwalk::Settings::default().follow_links_within_base(),
        )?;
        selected.reserve(files.len());
        for entry in files {
            selected.push(selected_file(view_root, full_package_path, entry));
        }
    }

    let exclude_matcher =
        crate::package_deps::exclusion_matcher(exclusions.iter().map(ResolvedInput::as_str))?;
    if let Some(exclude_matcher) = exclude_matcher {
        let package_unix_path = spec.package_path.to_unix();
        selected.retain(|file| {
            let Some(repo_relative) = globwalk::resolve_package_path(
                package_unix_path.as_str(),
                file.package_relative.as_str(),
            ) else {
                return true;
            };
            !exclude_matcher.is_excluded(repo_relative.as_ref())
        });
    }
    Ok(selected)
}

fn select_default_files(
    spec: &InputSpec,
    view: &dyn SourceView,
    view_root: &AbsoluteSystemPath,
    full_package_path: &AbsoluteSystemPath,
    exclusions: &[ValidatedGlob],
) -> Result<Vec<SelectedFile>, Error> {
    let view_package_path = view_root.anchor(full_package_path)?;
    let default_files = view.default_files(&view_package_path)?;
    let mut selected = Vec::with_capacity(default_files.len());
    let mut linked_directories = Vec::new();
    for view_relative in default_files {
        let absolute = view_root.join_unix_path(&view_relative);
        // A view can report a symlinked directory as one entry. Keep the link,
        // and select the files it names within the repository.
        let is_linked_directory = absolute
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.file_type().is_symlink())
            && std::fs::metadata(&absolute).is_ok_and(|metadata| metadata.is_dir());
        if is_linked_directory {
            let relative = spec.turbo_root.anchor(&absolute)?.to_unix();
            linked_directories.push(
                relative
                    .as_str()
                    .parse::<ValidatedGlob>()
                    .map_err(Error::from)?,
            );
        }
        selected.push(selected_file(view_root, full_package_path, absolute));
    }
    if !linked_directories.is_empty() {
        for entry in globwalk::globwalk_with_settings(
            &spec.turbo_root,
            &linked_directories,
            exclusions,
            globwalk::WalkType::Files,
            globwalk::Settings::default().follow_links_within_base(),
        )? {
            selected.push(selected_file(view_root, full_package_path, entry));
        }
    }
    Ok(selected)
}

/// How a [`SourceView`]'s files are hashed when a recorded hash cannot be
/// reused.
pub struct HashPolicy<'a> {
    file_root: &'a AbsoluteSystemPath,
    attrs_root: &'a AbsoluteSystemPath,
    cached_attrs: Option<&'a crate::crlf::GitAttrs>,
    slowest_files: Option<&'a Arc<SlowestFiles>>,
}

impl<'a> HashPolicy<'a> {
    /// Use `root` for both file reads and `.gitattributes` lookup.
    pub fn new(root: &'a AbsoluteSystemPath) -> Self {
        Self {
            file_root: root,
            attrs_root: root,
            cached_attrs: None,
            slowest_files: None,
        }
    }

    pub(crate) fn with_attrs(
        file_root: &'a AbsoluteSystemPath,
        attrs_root: &'a AbsoluteSystemPath,
        cached_attrs: Option<&'a crate::crlf::GitAttrs>,
        slowest_files: Option<&'a Arc<SlowestFiles>>,
    ) -> Self {
        Self {
            file_root,
            attrs_root,
            cached_attrs,
            slowest_files,
        }
    }
}

/// Hash the files in `set`, reusing a recorded hash when the view has one for
/// a clean, non-symlinked, non-`.env.local` file.
pub fn hash(
    set: &SelectedFiles,
    view: &dyn SourceView,
    policy: &HashPolicy<'_>,
) -> Result<GitHashes, Error> {
    let mut hashes = GitHashes::with_capacity(set.files.len());
    let mut to_hash = Vec::new();

    for file in &set.files {
        let known = file.view_relative.as_ref().and_then(|view_relative| {
            if crate::crlf::is_env_local(view_relative.as_str()) {
                return None;
            }
            let hash = view.known_hash(view_relative)?;
            if crate::hash_object::has_symlink(policy.file_root, &file.absolute) {
                return None;
            }
            Some(hash)
        });
        match known {
            Some(hash) => {
                hashes.insert(file.package_relative.clone(), hash);
            }
            None => to_hash.push(file),
        }
    }

    if to_hash.is_empty() {
        return Ok(hashes);
    }

    let mut owned_attrs = None;
    let attrs =
        crate::crlf::resolve_or_load(policy.cached_attrs, policy.attrs_root, &mut owned_attrs);

    let results: Vec<Result<Option<(RelativeUnixPathBuf, OidHash)>, Error>> = to_hash
        .par_iter()
        .map_init(
            || attrs.map(|attrs| attrs.new_outcome()),
            |outcome, file| {
                let attr_path =
                    AnchoredSystemPathBuf::relative_path_between(policy.attrs_root, &file.absolute)
                        .to_unix();
                let text_attr = match (attrs, outcome.as_mut()) {
                    (Some(attrs), Some(outcome)) => {
                        attrs.resolve_text_attr_with(attr_path.as_str(), outcome)
                    }
                    _ => crate::crlf::TextAttr::Unspecified,
                };

                let _guard = policy.slowest_files.and_then(|slowest| {
                    policy
                        .attrs_root
                        .anchor(&file.absolute)
                        .ok()
                        .map(|path| slowest.start(path.to_unix()))
                });
                let hash_result = crate::hash_object::with_emfile_retry(|| {
                    crate::crlf::hash_file_as_git_blob(policy.file_root, &file.absolute, text_attr)
                });
                drop(_guard);

                match hash_result {
                    Ok(Some(hash)) => Ok(Some((file.package_relative.clone(), hash))),
                    Ok(None) => {
                        info!(path = %file.absolute, "skipping non-regular hash candidate");
                        Ok(None)
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        info!(path = %file.absolute, "discovered hash candidate disappeared");
                        Ok(None)
                    }
                    Err(error) => Err(Error::hash_file(file.absolute.clone(), error)),
                }
            },
        )
        .collect();

    for result in results {
        if let Some((path, hash)) = result? {
            hashes.insert(path, hash);
        }
    }

    Ok(hashes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FileHashMode, GitHashes, SCM, source_view::DirectoryWalkView, test_utils};

    fn write(root: &AbsoluteSystemPath, path: &str, body: &str) {
        let path = root.join_unix_path(RelativeUnixPathBuf::new(path).unwrap());
        path.ensure_dir().unwrap();
        path.create_with_contents(body).unwrap();
    }

    fn package() -> AnchoredSystemPathBuf {
        AnchoredSystemPathBuf::from_system_path(std::path::Path::new("packages/a")).unwrap()
    }

    fn names(hashes: &GitHashes) -> Vec<&str> {
        let mut names: Vec<&str> = hashes.keys().map(|key| key.as_str()).collect();
        names.sort_unstable();
        names
    }

    #[test]
    fn select_inputs_only_keeps_ignored_paths_and_drops_excluded_or_unmatched_files() {
        let (_tmp, root) = test_utils::tmp_dir();
        write(&root, ".gitignore", "packages/a/src/ignored.log\n");
        write(&root, "packages/a/package.json", "{}");
        write(&root, "packages/a/src/keep.ts", "keep");
        write(&root, "packages/a/src/skip.ts", "skip");
        write(&root, "packages/a/src/ignored.log", "ignored");
        write(&root, "packages/a/other.txt", "other");

        let package = package();
        let view = DirectoryWalkView::new(&root, None);
        let spec = InputSpec::inputs_only(&root, &package, &["src/**", "!src/skip.ts"]).unwrap();
        let selected = select(&spec, &view).unwrap();
        assert_eq!(
            selected.package_relative_paths(),
            vec!["package.json", "src/ignored.log", "src/keep.ts"]
        );

        let missing = InputSpec::exact(&root, &package, &["missing/**"]).unwrap();
        assert!(select(&missing, &view).unwrap().is_empty());
    }

    #[test]
    fn select_inputs_and_defaults_unions_defaults_with_ignored_inputs_and_exclusions() {
        let (_tmp, root) = test_utils::tmp_dir();
        write(
            &root,
            ".gitignore",
            "packages/a/ignored.log\npackages/a/src/ignored.log\n",
        );
        write(&root, "packages/a/package.json", "{}");
        write(&root, "packages/a/src/keep.ts", "keep");
        write(&root, "packages/a/src/skip.ts", "skip");
        write(&root, "packages/a/src/ignored.log", "ignored");
        write(&root, "packages/a/ignored.log", "ignored");
        write(&root, "packages/a/other.txt", "other");

        let package = package();
        let view = DirectoryWalkView::new(&root, None);
        let spec = InputSpec::inputs_and_default_files(
            &root,
            &package,
            &[
                "src/**",
                "ignored.log",
                "!src/skip.ts",
                "!other.txt",
                "missing/**",
            ],
        )
        .unwrap();
        assert_eq!(
            select(&spec, &view).unwrap().package_relative_paths(),
            vec![
                "ignored.log",
                "package.json",
                "src/ignored.log",
                "src/keep.ts",
            ]
        );
    }

    #[test]
    fn select_default_files_skips_ignored_paths_and_a_missing_package_is_empty() {
        let (_tmp, root) = test_utils::tmp_dir();
        write(&root, ".gitignore", "packages/a/ignored.log\n");
        write(&root, "packages/a/package.json", "{}");
        write(&root, "packages/a/src/keep.ts", "keep");
        write(&root, "packages/a/ignored.log", "ignored");

        let package = package();
        let view = DirectoryWalkView::new(&root, None);
        let spec = InputSpec::default_files(&root, &package);
        assert_eq!(
            select(&spec, &view).unwrap().package_relative_paths(),
            vec!["package.json", "src/keep.ts"]
        );

        let missing = AnchoredSystemPathBuf::try_from("packages/missing").unwrap();
        let missing_spec = InputSpec::default_files(&root, &missing);
        assert!(select(&missing_spec, &view).unwrap().is_empty());
    }

    #[test]
    fn default_files_follow_the_package_into_each_views_root() {
        let (_tmp, repo_root) = test_utils::tmp_dir();
        test_utils::init_repo(&repo_root);
        write(&repo_root, "subdir/my-pkg/package.json", "{}");
        write(&repo_root, "subdir/my-pkg/src/index.ts", "index");
        test_utils::commit_all(&repo_root);

        let turbo_root = repo_root.join_component("subdir");
        let package = AnchoredSystemPathBuf::try_from("my-pkg").unwrap();
        let scm = SCM::new_with_git_root(&turbo_root, repo_root.clone());
        let index = scm.build_repo_index(16).unwrap();
        let walk = DirectoryWalkView::new(&turbo_root, Some(&repo_root));
        let spec = InputSpec::default_files(&turbo_root, &package);

        let expected = vec!["package.json", "src/index.ts"];
        assert_eq!(
            select(&spec, &index).unwrap().package_relative_paths(),
            expected
        );
        assert_eq!(
            select(&spec, &walk).unwrap().package_relative_paths(),
            expected
        );

        let SCM::Git(git) = &scm else {
            panic!("expected git SCM");
        };
        let git_package =
            crate::source_view::GitPackageView::load(git, &turbo_root, &package).unwrap();
        assert_eq!(
            select(&spec, &git_package)
                .unwrap()
                .package_relative_paths(),
            expected
        );
    }

    #[cfg(unix)]
    #[test]
    fn select_default_files_expands_linked_directories_reported_by_the_view() {
        let (_tmp, root) = test_utils::tmp_dir();
        test_utils::init_repo(&root);
        write(&root, "packages/a/package.json", "{}");
        write(&root, "shared/y.txt", "y");
        std::os::unix::fs::symlink(
            "../../shared",
            root.join_unix_path(RelativeUnixPathBuf::new("packages/a/linked").unwrap())
                .as_std_path(),
        )
        .unwrap();
        test_utils::commit_all(&root);

        let package = package();
        let scm = SCM::new(&root);
        let index = scm.build_repo_index(16).unwrap();
        let spec = InputSpec::default_files(&root, &package);
        assert_eq!(
            select(&spec, &index).unwrap().package_relative_paths(),
            vec!["linked", "linked/y.txt", "package.json"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn inputs_and_defaults_excludes_a_linked_directory_before_target_dedup() {
        let (_tmp, root) = test_utils::tmp_dir();
        test_utils::init_repo(&root);
        write(&root, "packages/a/package.json", "{}");
        write(&root, "payload/file.txt", "payload");
        root.join_component("shared").create_dir_all().unwrap();
        for linked in ["a", "b"] {
            std::os::unix::fs::symlink(
                "../payload",
                root.join_unix_path(
                    RelativeUnixPathBuf::new(format!("shared/{linked}").as_str()).unwrap(),
                )
                .as_std_path(),
            )
            .unwrap();
        }
        std::os::unix::fs::symlink(
            "../../shared",
            root.join_unix_path(RelativeUnixPathBuf::new("packages/a/vendor").unwrap())
                .as_std_path(),
        )
        .unwrap();
        test_utils::commit_all(&root);

        let package = package();
        let scm = SCM::new(&root);
        let index = scm.build_repo_index(16).unwrap();
        let spec =
            InputSpec::inputs_and_default_files(&root, &package, &["$TURBO_DEFAULT$", "!vendor/a"])
                .unwrap();
        assert_eq!(
            select(&spec, &index).unwrap().package_relative_paths(),
            vec!["package.json", "vendor", "vendor/b/file.txt"]
        );
    }

    #[test]
    fn inputs_only_preserves_literal_inclusions_that_exclusions_match() {
        let (_tmp, root) = test_utils::tmp_dir();
        write(&root, "packages/a/package.json", "{}");
        write(&root, "packages/a/literal.txt", "literal");

        let package = package();
        let view = DirectoryWalkView::new(&root, None);
        let inputs = ["literal.txt", "!literal.txt"];

        let inputs_only = InputSpec::inputs_only(&root, &package, &inputs).unwrap();
        assert_eq!(
            select(&inputs_only, &view)
                .unwrap()
                .package_relative_paths(),
            vec!["literal.txt", "package.json"]
        );

        let exact = InputSpec::exact(&root, &package, &inputs).unwrap();
        assert!(select(&exact, &view).unwrap().is_empty());
    }

    struct FixedView {
        root: AbsoluteSystemPathBuf,
        hash: OidHash,
    }

    impl SourceView for FixedView {
        fn root(&self) -> &AbsoluteSystemPath {
            &self.root
        }

        fn default_files(
            &self,
            _package_path: &AnchoredSystemPath,
        ) -> Result<Vec<RelativeUnixPathBuf>, Error> {
            Ok(Vec::new())
        }

        fn known_hash(&self, _path: &RelativeUnixPathBuf) -> Option<OidHash> {
            Some(self.hash)
        }

        fn is_tracked(&self, _path: &RelativeUnixPathBuf) -> bool {
            true
        }
    }

    #[test]
    fn hash_uses_known_hashes_but_rehashes_env_local_and_symlinks() {
        let (_tmp, root) = test_utils::tmp_dir();
        write(&root, "plain.txt", "plain");
        write(&root, ".env.local", "VERCEL_OIDC_TOKEN=one\n");
        let mut inputs = vec!["plain.txt", ".env.local"];
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("plain.txt", root.join_component("linked.txt")).unwrap();
            inputs.push("linked.txt");
        }

        let sentinel = OidHash::from_hex_str("0123456789abcdef0123456789abcdef01234567");
        let view = FixedView {
            root: root.clone(),
            hash: sentinel,
        };
        let package = AnchoredSystemPath::empty().to_owned();
        let spec = InputSpec::exact(&root, &package, &inputs).unwrap();
        let selected = select(&spec, &view).unwrap();
        let hashes = hash(&selected, &view, &HashPolicy::new(&root)).unwrap();

        assert_eq!(
            hashes[&RelativeUnixPathBuf::new("plain.txt").unwrap()],
            sentinel
        );
        assert_ne!(
            hashes[&RelativeUnixPathBuf::new(".env.local").unwrap()],
            sentinel
        );
        #[cfg(unix)]
        assert_ne!(
            hashes[&RelativeUnixPathBuf::new("linked.txt").unwrap()],
            sentinel
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn manual_hasher_selects_colon_filename_like_git() {
        let (_tmp, root) = test_utils::tmp_dir();
        test_utils::init_repo(&root);
        write(&root, "packages/a/package.json", "{}");
        write(&root, "packages/a/foo:bar.txt", "colon");
        test_utils::commit_all(&root);

        let package = package();
        let inputs = ["foo:bar.txt"];
        let git = SCM::new(&root);
        let index = git.build_repo_index(16);
        let manual = SCM::Manual(FileHashMode::ContentOnly);

        let expected_keys = vec!["foo:bar.txt", "package.json"];
        let run = |scm: &SCM, repo_index: Option<&crate::RepoGitIndex>| {
            let hashes = scm
                .get_package_file_hashes(&root, &package, &inputs, false, None, repo_index)
                .unwrap();
            assert_eq!(names(&hashes), expected_keys);
            hashes
        };
        let git_hashes = run(&git, None);
        let indexed_hashes = run(&git, index.as_ref());
        let manual_hashes = run(&manual, None);
        assert_eq!(git_hashes, indexed_hashes);
        assert_eq!(git_hashes, manual_hashes);

        let exact = git
            .get_explicit_input_file_hashes(&root, &package, &inputs, index.as_ref())
            .unwrap();
        assert_eq!(names(&exact), vec!["foo:bar.txt"]);
        let manual_exact = manual
            .get_explicit_input_file_hashes(&root, &package, &inputs, None)
            .unwrap();
        assert_eq!(exact, manual_exact);
    }
}
