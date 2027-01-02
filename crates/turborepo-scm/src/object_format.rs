//! The hash function that names the objects of a repository.

use turbopath::{AbsoluteSystemPath, MAX_CONFIG_FILE_BYTES, read_regular_file_bounded_bytes};

/// The hash function a repository names its objects with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ObjectFormat {
    #[default]
    Sha1,
    Sha256,
}

impl ObjectFormat {
    /// Reads `extensions.objectFormat` from the config of the repository at
    /// `git_root`. Git honors it only there, never in an included file.
    ///
    /// Every run that builds an index needs the answer, so this spawns no git
    /// process.
    pub(crate) fn detect(git_root: &AbsoluteSystemPath) -> Self {
        let config = crate::ignore_snapshot::discover_git_dir(git_root.as_std_path())
            .and_then(|(_, common_dir)| {
                read_regular_file_bounded_bytes(common_dir.join("config"), MAX_CONFIG_FILE_BYTES)
                    .ok()
            })
            .unwrap_or_default();
        Self::from_config(&String::from_utf8_lossy(&config))
    }

    fn from_config(config: &str) -> Self {
        let mut format = Self::Sha1;
        let mut in_extensions = false;
        for line in uncommented_lines(config).lines() {
            let mut setting = line.trim_start_matches('\u{feff}');
            while let Some(header) = setting.trim_start().strip_prefix('[') {
                let (section, rest) = header.split_once(']').unwrap_or((header, ""));
                in_extensions = section.eq_ignore_ascii_case("extensions");
                setting = rest;
            }
            let Some((key, value)) = setting.split_once('=') else {
                continue;
            };
            if in_extensions && key.trim().eq_ignore_ascii_case("objectformat") {
                format = match value.trim().replace('"', "").as_str() {
                    "sha256" => Self::Sha256,
                    _ => Self::Sha1,
                };
            }
        }
        format
    }
}

/// Removes the comments of a git config and joins the lines that a backslash
/// continues. A comment ends with its line, also after a backslash.
fn uncommented_lines(config: &str) -> String {
    let mut lines = String::with_capacity(config.len());
    let mut in_comment = false;
    let mut in_quotes = false;
    let mut chars = config.chars().filter(|c| *c != '\r');
    while let Some(c) = chars.next() {
        match c {
            '\n' => {
                in_comment = false;
                in_quotes = false;
                lines.push(c);
            }
            _ if in_comment => {}
            '\\' => match chars.next() {
                Some('\n') | None => {}
                Some(escaped) => lines.extend([c, escaped]),
            },
            '#' | ';' if !in_quotes => in_comment = true,
            '"' => {
                in_quotes = !in_quotes;
                lines.push(c);
            }
            _ => lines.push(c),
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;
    use crate::test_utils;

    #[test_case("[extensions]\n\tobjectformat = sha256\n"; "as git writes it")]
    #[test_case("[extensions]\r\n\tobjectFormat = sha256\r\n"; "crlf and case")]
    #[test_case("\u{feff}[extensions] objectformat = sha256\n"; "one line after a bom")]
    #[test_case("[core] [extensions] objectformat = sha256\n"; "two sections on one line")]
    #[test_case("[extensions] # c\nobjectformat = sha256 ; c\n"; "comments")]
    #[test_case("[extensions]\nobjectformat = sha\"256\"\n"; "quoted in part")]
    #[test_case("[extensions]\nobjectformat = \\\nsha256\n"; "continued line")]
    #[test_case("[extensions]\n# D:\\repos\\\nobjectformat = sha256\n"; "comment that ends in a backslash")]
    #[test_case("[extensions]\nobjectformat = sha256\n[tool]\nobjectformat = sha1\n"; "same key in a later section")]
    fn reads_sha256(config: &str) {
        assert_eq!(ObjectFormat::from_config(config), ObjectFormat::Sha256);
    }

    #[test_case(""; "empty")]
    #[test_case("[core]\n\tbare = false\n"; "no setting")]
    #[test_case("[extensions]\n\tobjectformat = sha1\n"; "sha1")]
    #[test_case("[extensions]\n# objectformat = sha256\n"; "commented out")]
    #[test_case("[extensions]\nobjectformat = sha256\nobjectformat = sha1\n"; "last one wins")]
    #[test_case("[tool]\nobjectformat = sha256\n"; "another section")]
    #[test_case("[extensions \"tool\"]\nobjectformat = sha256\n"; "a subsection")]
    fn reads_sha1(config: &str) {
        assert_eq!(ObjectFormat::from_config(config), ObjectFormat::Sha1);
    }

    #[test_case("sha1", ObjectFormat::Sha1)]
    #[test_case("sha256", ObjectFormat::Sha256)]
    fn detects_the_format_in_main_and_linked_worktrees(name: &str, expected: ObjectFormat) {
        let (_tmp, tmp_root) = test_utils::tmp_dir();
        let main = tmp_root.join_component("main");
        main.create_dir_all().unwrap();
        test_utils::init_repo_with_object_format(&main, name);
        main.join_component("file")
            .create_with_contents("a")
            .unwrap();
        test_utils::commit_all(&main);
        let linked = tmp_root.join_component("linked");
        test_utils::require_git_cmd(&main, &["worktree", "add", linked.as_str(), "-b", "linked"]);

        assert_eq!(ObjectFormat::detect(&main), expected);
        assert_eq!(ObjectFormat::detect(&linked), expected);
    }

    #[test]
    fn detects_the_format_in_a_separate_common_directory() {
        let (_tmp, root) = test_utils::tmp_dir();
        test_utils::init_repo_with_object_format(&root, "sha256");
        let git_dir = root.join_component(".git");
        let common_dir = root.join_component("common");
        common_dir.create_dir_all().unwrap();
        git_dir
            .join_component("config")
            .rename(&common_dir.join_component("config"))
            .unwrap();
        git_dir
            .join_component("commondir")
            .create_with_contents("../common\n")
            .unwrap();

        assert_eq!(ObjectFormat::detect(&root), ObjectFormat::Sha256);
    }
}
