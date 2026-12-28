//! Bounded rustup channel manifests (`channel-rust-*.toml`, v2). Only the
//! release identity, profiles, renames and per-target component tarballs are
//! read; everything else is ignored, never interpreted.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

use crate::lock::MAX_SOURCE_BYTES;

pub const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;
/// A profile names packages, each costs at most one part of one toolchain, and
/// a lock holds at most 64 parts. rustup's own profiles list at most 13.
const MAX_PROFILE_MEMBERS: usize = 64;
const DIST: &str = "https://static.rust-lang.org/dist/";

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("invalid Rust channel manifest")]
    Invalid,
}

#[derive(Deserialize)]
pub struct Manifest {
    #[serde(rename = "manifest-version")]
    manifest_version: String,
    date: String,
    pkg: BTreeMap<String, Package>,
    #[serde(default)]
    renames: BTreeMap<String, Rename>,
    /// A profile names a set of packages, so a member listed twice is one
    /// member: resolution cannot be multiplied by repeating it.
    #[serde(default)]
    profiles: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Deserialize)]
struct Package {
    version: String,
    #[serde(default)]
    target: BTreeMap<String, Target>,
}

#[derive(Deserialize)]
struct Rename {
    to: String,
}

#[derive(Deserialize)]
struct Target {
    available: bool,
    url: Option<String>,
    hash: Option<String>,
    xz_url: Option<String>,
    xz_hash: Option<String>,
    zst_url: Option<String>,
}

/// One official component's gzip and xz tarballs, as rustup's manifest pins
/// them. rustup downloads the xz copy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tarball<'a> {
    pub url: &'a str,
    pub sha256: &'a str,
    pub xz_url: &'a str,
    pub xz_sha256: &'a str,
    /// The archive's single top-level directory.
    pub stem: &'a str,
    /// A zstd copy, which rustup would download instead and turbo.lock never
    /// pins, is also published.
    pub zst: bool,
}

impl Manifest {
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(Error::Invalid);
        }
        let text = std::str::from_utf8(bytes).map_err(|_| Error::Invalid)?;
        let manifest: Self = toml::from_str(text).map_err(|_| Error::Invalid)?;
        let date = manifest.date.as_bytes();
        if manifest.manifest_version != "2"
            || date.len() != 10
            || !date.iter().enumerate().all(|(i, b)| {
                if i == 4 || i == 7 {
                    *b == b'-'
                } else {
                    b.is_ascii_digit()
                }
            })
        {
            return Err(Error::Invalid);
        }
        // Bound each profile before anything is resolved from it.
        if manifest
            .profiles
            .values()
            .any(|members| members.len() > MAX_PROFILE_MEMBERS)
        {
            return Err(Error::Invalid);
        }
        Ok(manifest)
    }

    pub fn date(&self) -> &str {
        &self.date
    }

    /// `1.99.0` or `1.101.0-nightly` from `pkg.rust.version`.
    pub fn rust_version(&self) -> Option<&str> {
        self.pkg.get("rust")?.version.split(' ').next()
    }

    pub fn profile(&self, name: &str) -> Option<&BTreeSet<String>> {
        self.profiles.get(name)
    }

    /// Short names (`clippy`) map to their published package
    /// (`clippy-preview`).
    pub fn package<'a>(&'a self, component: &'a str) -> &'a str {
        self.renames
            .get(component)
            .map_or(component, |rename| rename.to.as_str())
    }

    /// The tarballs for this host target, or the target-independent `*` ones.
    /// Unavailable and off-origin entries, entries without both a gzip and a
    /// matching xz copy, and URLs the lock cannot pin, are absent, not errors.
    pub fn tarball(&self, package: &str, target: &str) -> Option<Tarball<'_>> {
        let targets = &self.pkg.get(package)?.target;
        let entry = targets.get(target).or_else(|| targets.get("*"))?;
        let url = entry.url.as_deref().filter(|_| entry.available)?;
        let (sha256, xz_sha256) = (entry.hash.as_deref()?, entry.xz_hash.as_deref()?);
        let xz_url = entry.xz_url.as_deref()?;
        if url.len() > MAX_SOURCE_BYTES || xz_url.len() > MAX_SOURCE_BYTES {
            return None;
        }
        let file = url.strip_prefix(DIST)?.rsplit('/').next()?;
        let stem = file.strip_suffix(".tar.gz")?;
        let hex = |digest: &str| {
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        };
        (hex(sha256)
            && hex(xz_sha256)
            && !stem.is_empty()
            && xz_url.strip_suffix(".tar.xz") == url.strip_suffix(".tar.gz"))
        .then_some(Tarball {
            url,
            sha256,
            xz_url,
            xz_sha256,
            stem,
            zst: entry.zst_url.is_some(),
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use sha2::{Digest, Sha256};

    use super::*;

    pub(crate) const HOSTS: [&str; 2] = ["x86_64-unknown-linux-gnu", "aarch64-apple-darwin"];

    /// A trimmed official-shaped manifest for two hosts plus wasm and `*`.
    pub(crate) fn fixture(version: &str, date: &str) -> String {
        let name = if version.contains("nightly") {
            "nightly"
        } else {
            version
        };
        let mut text = format!(
            "manifest-version = \"2\"\ndate = \"{date}\"\n[renames.clippy]\nto = \
             \"clippy-preview\"\n[profiles]\nminimal = [\"rustc\", \"cargo\", \"rust-std\", \
             \"rust-mingw\"]\ndefault = [\"rustc\", \"cargo\", \"rust-std\", \
             \"clippy-preview\"]\n[pkg.rust]\nversion = \"{version} (b940084d7 {date})\"\n"
        );
        let std = [HOSTS[0], HOSTS[1], "wasm32-unknown-unknown"];
        for (package, file, targets) in [
            ("rustc", "rustc", &HOSTS[..]),
            ("cargo", "cargo", &HOSTS[..]),
            ("rust-std", "rust-std", &std[..]),
            ("clippy-preview", "clippy", &HOSTS[..]),
            ("rust-src", "rust-src", &["*"][..]),
        ] {
            text.push_str(&format!("[pkg.{package}]\nversion = \"{version}\"\n"));
            for target in targets {
                let suffix = if *target == "*" {
                    String::new()
                } else {
                    format!("-{target}")
                };
                let url = format!("{DIST}{date}/{file}-{name}{suffix}.tar");
                let [hash, xz_hash] = [".gz", ".xz"].map(|ext| Sha256::digest(url.clone() + ext));
                text.push_str(&format!(
                    "[pkg.{package}.target.\"{target}\"]\navailable = true\nurl = \
                     \"{url}.gz\"\nhash = \"{hash:x}\"\nxz_url = \"{url}.xz\"\nxz_hash = \
                     \"{xz_hash:x}\"\n"
                ));
            }
        }
        text
    }

    #[test]
    fn identity_profiles_renames_and_tarballs() {
        let manifest = Manifest::parse(fixture("1.99.0", "2026-10-01").as_bytes()).unwrap();
        assert_eq!(manifest.date(), "2026-10-01");
        assert_eq!(manifest.rust_version(), Some("1.99.0"));
        assert_eq!(manifest.profile("minimal").unwrap().len(), 4);
        assert_eq!(manifest.package("clippy"), "clippy-preview");
        assert_eq!(manifest.package("rustc"), "rustc");
        let clippy = manifest
            .tarball("clippy-preview", "aarch64-apple-darwin")
            .unwrap();
        assert_eq!(clippy.stem, "clippy-1.99.0-aarch64-apple-darwin");
        assert!(
            clippy
                .url
                .ends_with("/2026-10-01/clippy-1.99.0-aarch64-apple-darwin.tar.gz")
        );
        assert_eq!(clippy.xz_url, clippy.url.replace(".tar.gz", ".tar.xz"));
        assert_eq!(
            clippy.xz_sha256,
            format!("{:x}", Sha256::digest(clippy.xz_url))
        );
        assert!(!clippy.zst);
        assert_eq!(
            manifest
                .tarball("rust-src", "aarch64-apple-darwin")
                .unwrap()
                .stem,
            "rust-src-1.99.0"
        );
        assert_eq!(
            manifest.tarball("rust-mingw", "x86_64-unknown-linux-gnu"),
            None
        );
        assert_eq!(manifest.tarball("rustc", "x86_64-pc-windows-msvc"), None);
    }

    #[test]
    fn malformed_unavailable_and_off_origin_entries_are_rejected() {
        let base = fixture("1.99.0", "2026-10-01");
        for invalid in [
            base.replace("manifest-version = \"2\"", "manifest-version = \"1\""),
            base.replace("date = \"2026-10-01\"", "date = \"yesterday\""),
            base.replace("[pkg.rust]\n", "[pkg.rust]\n[pkg.rust]\n"),
            "\u{0}".into(),
        ] {
            assert_eq!(
                Manifest::parse(invalid.as_bytes()).err(),
                Some(Error::Invalid)
            );
        }
        assert!(Manifest::parse(&vec![b' '; MAX_MANIFEST_BYTES + 1]).is_err());
        let host = "x86_64-unknown-linux-gnu";
        for (from, to) in [
            ("available = true", "available = false"),
            (
                "https://static.rust-lang.org/dist/",
                "https://mirror.example/dist/",
            ),
            (".tar.gz\"", ".tar.zst\""),
            ("xz_url", "xz_url_missing"),
            (".tar.xz\"", "-other.tar.xz\""),
            ("xz_hash = \"", "xz_hash = \"A"),
        ] {
            let manifest = Manifest::parse(base.replacen(from, to, 1).as_bytes()).unwrap();
            assert_eq!(manifest.tarball("rustc", host), None, "{from}");
        }
        let zst = base.replacen("xz_url", "zst_url = \"x\"\nxz_url", 1);
        let manifest = Manifest::parse(zst.as_bytes()).unwrap();
        assert!(manifest.tarball("rustc", host).unwrap().zst);
    }

    #[test]
    fn a_profile_member_is_one_package_however_often_it_is_listed() {
        let base = fixture("1.99.0", "2026-10-01");
        let repeated = base.replace(
            "minimal = [\"rustc\", \"cargo\", \"rust-std\", \"rust-mingw\"]",
            &format!(
                "minimal = [\"rustc\", \"cargo\", \"rust-std\", \"rust-mingw\"{}]",
                ", \"rustc\"".repeat(200_000)
            ),
        );
        let manifest = Manifest::parse(repeated.as_bytes()).unwrap();
        let members = manifest.profile("minimal").unwrap();
        assert_eq!(members.len(), 4);
        assert!(members.contains("rustc") && members.contains("cargo"));
    }

    #[test]
    fn a_profile_beyond_the_member_limit_is_rejected() {
        let base = fixture("1.99.0", "2026-10-01");
        let profile = |members: usize| {
            let members = (0..members)
                .map(|member| format!("\"package-{member}\""))
                .collect::<Vec<_>>()
                .join(", ");
            base.replace(
                "minimal = [\"rustc\", \"cargo\", \"rust-std\", \"rust-mingw\"]",
                &format!("minimal = [{members}]"),
            )
        };
        assert!(
            Manifest::parse(profile(MAX_PROFILE_MEMBERS).as_bytes())
                .unwrap()
                .profile("minimal")
                .is_some_and(|members| members.len() == MAX_PROFILE_MEMBERS)
        );
        assert_eq!(
            Manifest::parse(profile(MAX_PROFILE_MEMBERS + 1).as_bytes()).err(),
            Some(Error::Invalid)
        );
    }

    #[test]
    fn a_tarball_url_the_lock_cannot_pin_is_absent() {
        let base = fixture("1.99.0", "2026-10-01");
        let host = "x86_64-unknown-linux-gnu";
        let padding = "x".repeat(MAX_SOURCE_BYTES);
        let padded = base.replace(
            &[DIST, "2026-10-01/rustc-"].concat(),
            &format!("{DIST}2026-10-01/{padding}/rustc-"),
        );
        assert!(padded.len() < MAX_MANIFEST_BYTES);
        let manifest = Manifest::parse(padded.as_bytes()).unwrap();
        assert_eq!(manifest.tarball("rustc", host), None);
        // The same manifest resolves its other packages: one oversized entry is
        // absent, not a reason to refuse the manifest.
        assert!(manifest.tarball("cargo", host).is_some());
    }
}
