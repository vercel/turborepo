use std::{
    borrow::Borrow,
    fmt,
    ops::Deref,
    path::{Path, PathBuf},
};

use camino::{Utf8Component, Utf8Components, Utf8Path, Utf8PathBuf};
use serde::{Deserialize, Serialize};

use crate::{AbsoluteSystemPath, AnchoredSystemPath, PathError, PathValidation, check_path};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AnchoredSystemPathBuf(pub(crate) Utf8PathBuf);

impl TryFrom<String> for AnchoredSystemPathBuf {
    type Error = PathError;

    fn try_from(path: String) -> Result<Self, Self::Error> {
        Self::try_from(path.as_str())
    }
}

impl From<AnchoredSystemPathBuf> for String {
    fn from(path: AnchoredSystemPathBuf) -> Self {
        path.0.into_string()
    }
}

fn has_root_or_prefix(path: &Utf8Path) -> bool {
    path.components()
        .any(|component| matches!(component, Utf8Component::Prefix(_) | Utf8Component::RootDir))
}

impl TryFrom<&str> for AnchoredSystemPathBuf {
    type Error = PathError;

    fn try_from(path: &str) -> Result<Self, Self::Error> {
        let path = Utf8Path::new(path);
        if has_root_or_prefix(path) {
            return Err(PathError::NotRelative(path.to_string()));
        }

        Ok(AnchoredSystemPathBuf(path.into()))
    }
}

impl Borrow<AnchoredSystemPath> for AnchoredSystemPathBuf {
    fn borrow(&self) -> &AnchoredSystemPath {
        unsafe { AnchoredSystemPath::new_unchecked(self.0.as_path()) }
    }
}

impl AsRef<AnchoredSystemPath> for AnchoredSystemPathBuf {
    fn as_ref(&self) -> &AnchoredSystemPath {
        self.borrow()
    }
}

impl Deref for AnchoredSystemPathBuf {
    type Target = AnchoredSystemPath;

    fn deref(&self) -> &Self::Target {
        self.borrow()
    }
}

impl TryFrom<&Path> for AnchoredSystemPathBuf {
    type Error = PathError;

    fn try_from(path: &Path) -> Result<Self, Self::Error> {
        let path = path
            .to_str()
            .ok_or_else(|| PathError::InvalidUnicode(path.to_string_lossy().to_string()))?;

        Self::try_from(path)
    }
}

impl fmt::Display for AnchoredSystemPathBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl AnchoredSystemPathBuf {
    /// Note: This does not handle resolutions, so `../` in a path won't
    /// resolve.
    pub fn new(
        root: impl AsRef<AbsoluteSystemPath>,
        path: impl AsRef<AbsoluteSystemPath>,
    ) -> Result<Self, PathError> {
        let root = root.as_ref();
        let path = path.as_ref();
        let stripped_path = path
            .as_path()
            .strip_prefix(root.as_path())
            .map_err(|_| PathError::NotParent(root.to_string(), path.to_string()))?
            .into();

        Ok(AnchoredSystemPathBuf(stripped_path))
    }

    pub fn pop(&mut self) -> bool {
        self.0.pop()
    }

    /// Produces a path from start to end, which may include directory traversal
    /// tokens. Given that both parameters are absolute, we _should_ always be
    /// able to produce such a path. The exception is when crossing drive
    /// letters on Windows, where no such path is possible. Since a
    /// repository is expected to only reside on a single drive, this
    /// shouldn't be an issue.
    pub fn relative_path_between(start: &AbsoluteSystemPath, end: &AbsoluteSystemPath) -> Self {
        // Filter the implicit "RootDir" component that exists for unix paths.
        // For windows paths, we may want an assertion that we aren't crossing drives
        let these_components = start
            .components()
            .skip_while(|c| *c == Utf8Component::RootDir)
            .collect::<Vec<_>>();
        let other_components = end
            .components()
            .skip_while(|c| *c == Utf8Component::RootDir)
            .collect::<Vec<_>>();
        let prefix_len = these_components
            .iter()
            .zip(other_components.iter())
            .take_while(|(a, b)| a == b)
            .count();
        #[cfg(windows)]
        debug_assert!(
            prefix_len >= 1,
            "Cannot traverse drives between {} and {}",
            start,
            end
        );

        let traverse_count = these_components.len() - prefix_len;
        // For every remaining non-matching segment in self, add a directory traversal
        // Then, add every non-matching segment from other
        let path = std::iter::repeat_n(Utf8Component::ParentDir, traverse_count)
            .chain(other_components.into_iter().skip(prefix_len))
            .collect::<Utf8PathBuf>();

        let path: Utf8PathBuf = match path_clean::clean(path).try_into() {
            Ok(path) => path,
            Err(err) => panic!("clean should preserve utf8: {err:?}"),
        };

        Self(path)
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// Takes in a path, validates that it is anchored and constructs an
    /// `AnchoredSystemPathBuf` with no trailing slashes.
    pub fn from_system_path(path: &Path) -> Result<Self, PathError> {
        let path = path
            .to_str()
            .ok_or_else(|| PathError::InvalidUnicode(path.to_string_lossy().to_string()))?;

        #[allow(unused_variables)]
        let PathValidation {
            well_formed,
            windows_safe,
        } = check_path(path);

        if !well_formed {
            return Err(PathError::MalformedPath(path.to_string()));
        }

        #[cfg(windows)]
        {
            if !windows_safe {
                return Err(PathError::WindowsUnsafePath(path.to_string()));
            }
        }

        // Reject prefixes as well as roots: Windows drive-relative paths like
        // `C:foo` replace the anchor during joins despite not being absolute.
        // Check before stripping the trailing slash so `C:/` stays rooted.
        if has_root_or_prefix(Utf8Path::new(path)) {
            return Err(PathError::NotRelative(path.to_string()));
        }

        // Remove trailing slash
        let stripped_path = path.strip_suffix('/').unwrap_or(path);

        let path;
        #[cfg(windows)]
        {
            let windows_path = stripped_path.replace('/', std::path::MAIN_SEPARATOR_STR);
            path = Utf8PathBuf::from(windows_path);
        }
        #[cfg(unix)]
        {
            path = Utf8PathBuf::from(stripped_path);
        }

        Ok(AnchoredSystemPathBuf(path))
    }

    pub fn as_path(&self) -> &Path {
        self.0.as_std_path()
    }

    pub fn push(&mut self, path: impl AsRef<Utf8Path>) {
        self.0.push(path.as_ref());
    }

    pub fn components(&self) -> Utf8Components<'_> {
        self.0.components()
    }

    pub fn join(&self, other: &AnchoredSystemPath) -> AnchoredSystemPathBuf {
        Self(self.0.join(other))
    }
}

impl From<AnchoredSystemPathBuf> for PathBuf {
    fn from(path: AnchoredSystemPathBuf) -> PathBuf {
        path.0.into_std_path_buf()
    }
}

impl AsRef<Utf8Path> for AnchoredSystemPathBuf {
    fn as_ref(&self) -> &Utf8Path {
        self.0.as_ref()
    }
}

impl AsRef<Path> for AnchoredSystemPathBuf {
    fn as_ref(&self) -> &Path {
        self.0.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde::{Deserialize, Serialize};
    use test_case::test_case;

    use crate::{AbsoluteSystemPathBuf, AnchoredSystemPathBuf};

    #[test_case(&["a", "b", "c", "..", "c"], &["..", "c"] ; "re-entry self")]
    #[test_case(&["a", "b", "c", "d", "..", "d"], &["d"] ; "re-entry child")]
    // TODO reorder
    #[test_case(&["a"], &["..", ".."] ; "parent")]
    #[test_case(&["a", "b", "c"], &["."] ; "empty self")]
    #[test_case(&["a", "b", "d"], &["..", "d"] ; "sibling")]
    #[test_case(&["a", "b", "c", "d"], &["d"] ; "child")]
    #[test_case(&["e", "f"], &["..", "..", "..", "e", "f"] ; "ancestor sibling")]
    #[test_case(&[], &["..", "..", ".."] ; "root")]
    fn test_relative_path_to(input: &[&str], expected: &[&str]) {
        #[cfg(unix)]
        let root_token = "/";
        #[cfg(windows)]
        let root_token = "C:\\";

        let root = AbsoluteSystemPathBuf::new(
            [root_token, "a", "b", "c"].join(std::path::MAIN_SEPARATOR_STR),
        )
        .unwrap();
        let mut parts = vec![root_token];
        parts.extend_from_slice(input);
        let target = AbsoluteSystemPathBuf::new(parts.join(std::path::MAIN_SEPARATOR_STR)).unwrap();
        let expected =
            AnchoredSystemPathBuf::try_from(expected.join(std::path::MAIN_SEPARATOR_STR)).unwrap();

        let result = AnchoredSystemPathBuf::relative_path_between(&root, &target);

        assert_eq!(result, expected);
    }

    #[cfg(windows)]
    #[test_case("C:/Windows/Temp/evil.txt" ; "drive-qualified file")]
    #[test_case("C:/Windows/Temp/evil/" ; "drive-qualified directory")]
    #[test_case("C:/" ; "drive root")]
    #[test_case("C:evil.txt" ; "drive-relative file")]
    #[test_case("C:evil/" ; "drive-relative directory")]
    fn test_from_system_path_rejects_windows_prefixed_path(path: &str) {
        assert!(matches!(
            AnchoredSystemPathBuf::from_system_path(Path::new(path)),
            Err(crate::PathError::NotRelative(_))
        ));
    }

    #[test]
    fn test_try_from_rejects_absolute_path() {
        #[cfg(unix)]
        let path = "/absolute/path";
        #[cfg(windows)]
        let path = "C:\\absolute\\path";

        assert!(matches!(
            AnchoredSystemPathBuf::try_from(path),
            Err(crate::PathError::NotRelative(_))
        ));
    }

    #[cfg(windows)]
    #[test_case("C:/Windows/Temp/evil.txt" ; "drive-qualified file")]
    #[test_case("C:/" ; "drive root")]
    #[test_case("C:evil.txt" ; "drive-relative file")]
    #[test_case("\\\\server\\share\\path" ; "unc path")]
    fn test_try_from_rejects_windows_prefixed_path(path: &str) {
        assert!(matches!(
            AnchoredSystemPathBuf::try_from(path),
            Err(crate::PathError::NotRelative(_))
        ));
    }

    #[derive(Debug, Serialize, Deserialize)]
    struct TestSchema {
        field: AnchoredSystemPathBuf,
    }

    #[test]
    fn test_deserialization_roundtrip() {
        let value = serde_json::json!({ "field": "relative/path" });
        let parsed: TestSchema = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(parsed.field.as_str(), "relative/path");
        assert_eq!(serde_json::to_value(parsed).unwrap(), value);
    }

    #[test]
    fn test_deserialization_matches_try_from_validation() {
        for path in ["", ".", "..", "relative/path"] {
            let parsed: TestSchema =
                serde_json::from_value(serde_json::json!({ "field": path })).unwrap();
            let constructed = AnchoredSystemPathBuf::try_from(path).unwrap();
            assert_eq!(parsed.field, constructed);
        }
    }

    #[test]
    fn test_deserialization_rejects_absolute_path() {
        #[cfg(unix)]
        let path = "/absolute/path";
        #[cfg(windows)]
        let path = "C:\\absolute\\path";

        let err = serde_json::from_value::<TestSchema>(serde_json::json!({ "field": path }))
            .expect_err("deserialization must reject absolute paths");
        assert_eq!(err.to_string(), format!("Path is not relative: {path}"));
        assert_eq!(
            AnchoredSystemPathBuf::try_from(path)
                .expect_err("constructor must reject absolute paths")
                .to_string(),
            err.to_string()
        );
    }

    #[cfg(windows)]
    #[test]
    fn test_deserialization_rejects_windows_absolute_paths() {
        for path in [
            "C:/absolute/path",
            "C:\\absolute\\path",
            "\\\\server\\share\\path",
        ] {
            assert!(
                serde_json::from_value::<TestSchema>(serde_json::json!({ "field": path })).is_err(),
                "expected {path} to be rejected"
            );
        }
    }

    #[test_case(Path::new("test.txt"), Ok("test.txt"), Ok("test.txt") ; "hello world")]
    #[test_case(Path::new("something/"), Ok("something"), Ok("something") ; "Unix directory")]
    #[test_case(Path::new("something\\"), Ok("something\\"), Err("Path is not safe for windows: something\\".to_string()) ; "Windows unsafe")]
    #[test_case(Path::new("//"), Err("path is malformed: //".to_string()), Err("path is malformed: //".to_string()) ; "malformed name")]
    fn test_from_system_path(
        file_name: &Path,
        expected_unix: Result<&'static str, String>,
        expected_windows: Result<&'static str, String>,
    ) {
        let result = AnchoredSystemPathBuf::from_system_path(file_name).map_err(|e| e.to_string());
        let expected = if cfg!(windows) {
            expected_windows
        } else {
            expected_unix
        };
        match (result, expected) {
            (Ok(result), Ok(expected)) => {
                assert_eq!(result.as_str(), expected)
            }
            (Err(result), Err(expected)) => assert_eq!(result, expected),
            (result, expected) => panic!("Expected {expected:?}, got {result:?}"),
        }
    }
}
