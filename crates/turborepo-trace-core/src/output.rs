//! Shared output markers and path helpers, plus the five `Trace` output
//! formats (`nft`, `json`, `ndjson`, `list` and `summary`) behind the
//! `trace-mode` feature.

use std::path::Path;

#[cfg(feature = "trace-mode")]
mod formats;

#[cfg(feature = "trace-mode")]
pub use formats::*;

/// Spec prefix that marks edges added by package special cases; `summary` lists
/// them.
pub const SPECIAL_CASE_PREFIX: &str = "special-case ";

/// How the specifier of an edge starts that stands for one reading of a path
/// which leaves the repository by the way it is written (an absolute path, a
/// climb above the root): the repository seen from another place
/// ([`crate::fs::seen_from_elsewhere`]). The rest is the reading in one
/// sentence ([`crate::fs::Elsewhere::sentence`]), which `--explain` prints.
pub const ELSEWHERE_PREFIX: &str = "elsewhere ";

/// How the detail of the record ends that a read below a temporary directory
/// keeps (a path the code writes out as `/tmp/…`: [`crate::fs::TEMP_DIRS`]).
/// What is there is made at run time, under a name of that run: the path names
/// no file of the repository, also when a build step copies one there. That is
/// an assumption, so the read keeps a `generated_file` record: ignored by
/// default, open under `--strict` and with `TURBO_TRACE_DEBUG_TEMP_READS=0`.
/// The query crate finds the record by this text
/// (`turborepo_trace_graph::output::TEMP_READ_NOTE`, the same).
pub const TEMP_READ_NOTE: &str = "is below a temporary directory: what is there is made at run \
                                  time, not a file of the repository";

/// How the detail of the record ends that a read keeps whose path has a
/// computed directory directly below an absolute directory the repository may
/// be mounted at (`` `/app/${dir}/x.json` ``, [`crate::fs::mounted_at`]). Read
/// as the repository mounted there it would be `*/x.json` from the root, a glob
/// over the whole repository: it is not read that way (the reading "mounted at
/// `/`", `app/*/x.json`, is). That is an assumption, so the read keeps a
/// `generated_file` record: ignored by default, open under `--strict` and with
/// `TURBO_TRACE_DEBUG_MOUNT_READS=0`. The query crate finds the record by
/// this text (`turborepo_trace_graph::output::MOUNT_READ_NOTE`, the same).
pub const MOUNT_READ_NOTE: &str = "is below a directory that is computed directly below a place \
                                   the repository may be mounted at: not read as a path of the \
                                   repository";

/// The package a path belongs to, from its last `node_modules/<name>` (or
/// `node_modules/@scope/<name>`) segment; `None` for project files.
pub fn package_of(path: &Path) -> Option<String> {
    use crate::os::OsStrExt;
    let b = path.as_os_str().as_bytes();
    let i = memchr_rfind(b, b"/node_modules/")? + b"/node_modules/".len();
    let rest = &b[i..];
    let mut parts = rest.split(|&c| c == b'/');
    let first = parts.next()?;
    let name = if first.starts_with(b"@") {
        let second = parts.next()?;
        [first, b"/", second].concat()
    } else {
        first.to_vec()
    };
    Some(String::from_utf8_lossy(&name).into_owned())
}

fn memchr_rfind(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).rposition(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packages_from_paths() {
        assert_eq!(package_of(Path::new("/a/src/x.js")), None);
        assert_eq!(
            package_of(Path::new("/a/node_modules/react/index.js")).as_deref(),
            Some("react")
        );
        assert_eq!(
            package_of(Path::new("/a/node_modules/@img/sharp-linux-x64/lib/x.node")).as_deref(),
            Some("@img/sharp-linux-x64")
        );
        assert_eq!(
            package_of(Path::new(
                "/a/node_modules/.pnpm/foo@1.0.0/node_modules/foo/index.js"
            ))
            .as_deref(),
            Some("foo")
        );
    }
}
