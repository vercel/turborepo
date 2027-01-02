use std::{
    io::{BufRead, BufReader, Read},
    process::Stdio,
};

use nom::Finish;
use turbopath::{AbsoluteSystemPathBuf, RelativeUnixPathBuf};

use crate::{
    Error, GitHashes, GitRepo, OidHash,
    git_path::{UnsupportedGitPath, parse_git_path, require_git_path},
    wait_for_success,
};

pub(crate) type SortedGitHashes = Vec<(RelativeUnixPathBuf, OidHash)>;

pub(crate) struct GitPathList {
    pub paths: Vec<RelativeUnixPathBuf>,
    pub unsupported_paths: Vec<UnsupportedGitPath>,
}

impl GitPathList {
    fn new() -> Self {
        Self {
            paths: Vec::new(),
            unsupported_paths: Vec::new(),
        }
    }
}

impl GitRepo {
    #[tracing::instrument(skip(self))]
    pub fn git_ls_tree(&self, root_path: &AbsoluteSystemPathBuf) -> Result<GitHashes, Error> {
        let mut hashes = GitHashes::new();
        let mut git = self
            .cli
            .command_in(root_path)
            .args(["ls-tree", "-r", "-z", "HEAD"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| crate::Error::Io {
                operation: "git_ls_tree",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        let stdout = git
            .stdout
            .as_mut()
            .ok_or_else(|| Error::git_error("failed to get stdout for git ls-tree"))?;
        let mut stderr = git
            .stderr
            .take()
            .ok_or_else(|| Error::git_error("failed to get stderr for git ls-tree"))?;
        let parse_result = read_ls_tree(stdout, &mut hashes);
        wait_for_success(git, &mut stderr, "git ls-tree", root_path, parse_result)?;
        Ok(hashes)
    }

    pub(crate) fn git_ls_files_cached_with_unsupported(&self) -> Result<GitPathList, Error> {
        self.git_ls_files(&["--cached"])
    }

    fn git_ls_files(&self, args: &[&str]) -> Result<GitPathList, Error> {
        let mut git = self
            .cli
            .command()
            .args(["ls-files", "-z"])
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| crate::Error::Io {
                operation: "git_ls_files",
                source,
                backtrace: std::backtrace::Backtrace::capture(),
            })?;

        let stdout = git
            .stdout
            .as_mut()
            .ok_or_else(|| Error::git_error("failed to get stdout for git ls-files"))?;
        let mut stderr = git
            .stderr
            .take()
            .ok_or_else(|| Error::git_error("failed to get stderr for git ls-files"))?;
        let mut state = GitPathList::new();
        let parse_result = read_null_terminated_paths_with_unsupported(stdout, &mut state);
        wait_for_success(git, &mut stderr, "git ls-files", self.root(), parse_result)?;
        Ok(state)
    }
}

fn read_ls_tree<R: Read>(reader: R, hashes: &mut GitHashes) -> Result<(), Error> {
    let mut reader = BufReader::with_capacity(64 * 1024, reader);
    let mut buffer = Vec::new();
    while reader
        .read_until(b'\0', &mut buffer)
        .map_err(|source| crate::Error::Io {
            operation: "read_ls_tree",
            source,
            backtrace: std::backtrace::Backtrace::capture(),
        })?
        != 0
    {
        let entry = parse_ls_tree(&buffer)?;
        let object_id = std::str::from_utf8(entry.object_id)
            .map_err(|e| Error::git_error(format!("invalid utf8 in ls-tree object id: {e}")))?;
        let hash = OidHash::from_object_id(object_id).ok_or_else(|| {
            Error::git_error(format!("invalid object id in git ls-tree: {object_id}"))
        })?;
        let path = require_git_path(entry.filename, "git ls-tree filename")?;
        hashes.insert(path, hash);
        buffer.clear();
    }
    Ok(())
}

fn read_null_terminated_paths_with_unsupported<R: Read>(
    reader: R,
    state: &mut GitPathList,
) -> Result<(), Error> {
    let mut reader = BufReader::with_capacity(64 * 1024, reader);
    let mut buffer = Vec::new();
    while reader
        .read_until(b'\0', &mut buffer)
        .map_err(|source| crate::Error::Io {
            operation: "read_null_terminated_paths_with_unsupported",
            source,
            backtrace: std::backtrace::Backtrace::capture(),
        })?
        != 0
    {
        if buffer.last() == Some(&b'\0') {
            buffer.pop();
        }
        if buffer.is_empty() {
            buffer.clear();
            continue;
        }
        match parse_git_path(&buffer, "git ls-files path")? {
            Ok(path) => state.paths.push(path),
            Err(path) => state.unsupported_paths.push(path),
        }
        buffer.clear();
    }
    Ok(())
}

struct LsTreeEntry<'a> {
    filename: &'a [u8],
    object_id: &'a [u8],
}

fn parse_ls_tree(i: &[u8]) -> Result<LsTreeEntry<'_>, Error> {
    let mut parser = nom::combinator::all_consuming(nom_parse_ls_tree);
    match parser(i).finish() {
        Ok((_, entry)) => Ok(entry),
        Err(e) => Err(Error::git_error(format!(
            "failed to parse git-ls-tree: {}",
            String::from_utf8_lossy(e.input)
        ))),
    }
}

fn nom_parse_ls_tree(i: &[u8]) -> nom::IResult<&[u8], LsTreeEntry<'_>> {
    let (i, _) = nom::bytes::complete::is_not(" ")(i)?;
    let (i, _) = nom::character::complete::space1(i)?;
    let (i, _) = nom::bytes::complete::is_not(" ")(i)?;
    let (i, _) = nom::character::complete::space1(i)?;
    let (i, object_id) = nom::bytes::complete::is_not("\t")(i)?;
    let (i, _) = nom::bytes::complete::take(1usize)(i)?;
    let (i, filename) = nom::bytes::complete::is_not("\0")(i)?;
    let (i, _) = nom::combinator::opt(nom::bytes::complete::tag(b"\0"))(i)?;
    Ok((
        i,
        LsTreeEntry {
            filename,
            object_id,
        },
    ))
}

#[cfg(test)]
mod tests {
    use std::{assert_matches, collections::HashMap};

    use turbopath::RelativeUnixPathBuf;

    use crate::{Error, GitHashes, OidHash, ls_tree::read_ls_tree};

    fn to_hash_map(pairs: &[(&str, &str)]) -> GitHashes {
        HashMap::from_iter(pairs.iter().map(|(path, hash)| {
            (
                RelativeUnixPathBuf::new(*path).unwrap(),
                OidHash::from_hex_str(hash),
            )
        }))
    }

    #[test]
    fn test_ls_tree() {
        let tests: &[(&str, &[(&str, &str)])] = &[
            (
                "100644 blob e69de29bb2d1d6434b8b29ae775ad8c2e48c5391\tpackage.json\0",
                &[("package.json", "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391")],
            ),
            (
                "100644 blob e69de29bb2d1d6434b8b29ae775ad8c2e48c5391\tpackage.json",
                &[("package.json", "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391")],
            ),
            (
                #[allow(clippy::octal_escapes)]
                "100644 blob e69de29bb2d1d6434b8b29ae775ad8c2e48c5391\t\t\000100644 blob \
                 e69de29bb2d1d6434b8b29ae775ad8c2e48c5391\t\"\000100644 blob \
                 5b999efa470b056e329b4c23a73904e0794bdc2f\t\n\000100644 blob \
                 f44f57fff95196c5f7139dfa0b96875f1e9650a9\t.gitignore\000100644 blob \
                 33dbaf21275ca2a5f460249d941cbc27d5da3121\tREADME.md\000040000 tree \
                 7360f2d292aec95907cebdcbb412a6bf2bd10f8a\tapps\000100644 blob \
                 9ec2879b24ce2c817296eebe2cb3846f8e4751ea\tpackage.json\000040000 tree \
                 5759aadaea2cde55468a61e7104eb0a9d86c1d30\tpackages\000100644 blob \
                 33d0621ee2f4da4a2f6f6bdd51a42618d181e337\tturbo.json\000100644 blob \
                 579f273c9536d324c20b2e8f0d7fe4784ed0d9df\tfile with spaces\0",
                &[
                    ("\t", "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"),
                    ("\"", "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"),
                    ("\n", "5b999efa470b056e329b4c23a73904e0794bdc2f"),
                    (".gitignore", "f44f57fff95196c5f7139dfa0b96875f1e9650a9"),
                    ("README.md", "33dbaf21275ca2a5f460249d941cbc27d5da3121"),
                    ("apps", "7360f2d292aec95907cebdcbb412a6bf2bd10f8a"),
                    ("package.json", "9ec2879b24ce2c817296eebe2cb3846f8e4751ea"),
                    ("packages", "5759aadaea2cde55468a61e7104eb0a9d86c1d30"),
                    ("turbo.json", "33d0621ee2f4da4a2f6f6bdd51a42618d181e337"),
                    (
                        "file with spaces",
                        "579f273c9536d324c20b2e8f0d7fe4784ed0d9df",
                    ),
                ],
            ),
        ];
        for (input, expected) in tests {
            let input_bytes = input.as_bytes();
            let mut hashes = GitHashes::new();
            let expected = to_hash_map(expected);
            read_ls_tree(input_bytes, &mut hashes).unwrap();
            assert_eq!(hashes, expected);
        }
    }

    #[test]
    fn test_ls_tree_reads_sha256_object_ids() {
        let input = b"100644 blob \
                      473a0f4c3be8a93681a267e3b1e9a7dcda1185436fe141f7749120a303721813\tsrc/a.ts\0\
                      160000 commit \
                      6e340b9cffb37a989ca544e6bb780a2c78901d3fb33738768511a30617afa01d\tvendor\0";
        let mut hashes = GitHashes::new();
        read_ls_tree(&input[..], &mut hashes).unwrap();

        assert_eq!(
            hashes,
            to_hash_map(&[
                ("src/a.ts", "473a0f4c3be8a93681a267e3b1e9a7dcda118543"),
                ("vendor", "6e340b9cffb37a989ca544e6bb780a2c78901d3f"),
            ])
        );
    }

    #[test]
    fn test_ls_tree_rejects_an_incomplete_object_id() {
        let input = b"100644 blob e69de29bb2d1d6434b8b29ae775ad8c2e48c53\tpackage.json\0";
        let err = read_ls_tree(&input[..], &mut GitHashes::new()).unwrap_err();

        assert_matches!(err, Error::Git(_, _));
    }

    #[test]
    fn test_ls_tree_rejects_non_utf8_filename() {
        let input = b"100644 blob e69de29bb2d1d6434b8b29ae775ad8c2e48c5391\tbad-\xff\0";
        let mut hashes = GitHashes::new();
        let err = read_ls_tree(&input[..], &mut hashes).unwrap_err();

        match err {
            Error::UnsupportedGitPath { origin, path, .. } => {
                assert_eq!(origin, "git ls-tree filename");
                assert_eq!(path, "bad-\\xff");
            }
            _ => panic!("expected unsupported git path error"),
        }
    }
}
