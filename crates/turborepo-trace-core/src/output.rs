//! Shared output path helpers, plus the five `Trace` output formats (`nft`,
//! `json`, `ndjson`, `list` and `summary`) behind the `trace-mode` feature.

use std::path::Path;

#[cfg(feature = "trace-mode")]
mod formats;

#[cfg(feature = "trace-mode")]
pub use formats::*;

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
