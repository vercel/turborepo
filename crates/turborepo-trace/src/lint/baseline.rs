use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::Finding;

pub(crate) const DEFAULT_FILE: &str = "lint-baseline.json";

const VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Key {
    /// Repo-relative file. First: entries sort by file.
    pub file: String,
    /// Rule name.
    pub rule: String,
    /// [`Finding::key`].
    pub key: String,
}

impl Key {
    pub(crate) fn of(f: &Finding) -> Key {
        Key {
            file: f.file.clone(),
            rule: f.rule.to_owned(),
            key: f.key.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    /// Rule name.
    pub rule: String,
    /// Repo-relative file.
    pub file: String,
    /// [`Finding::key`].
    pub key: String,
    /// Findings of the file with this rule and key.
    #[serde(default = "one")]
    pub count: usize,
}

fn one() -> usize {
    1
}

impl Entry {
    fn id(&self) -> Key {
        Key {
            file: self.file.clone(),
            rule: self.rule.clone(),
            key: self.key.clone(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    version: u32,
    #[serde(default)]
    entries: Vec<Entry>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Baseline {
    /// The entries.
    pub entries: Vec<Entry>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Matched {
    /// Per finding, in the order given: whether an entry accepts it.
    pub baselined: Vec<bool>,
    /// Entries in scope without a finding; `count` is the number missing.
    pub stale: Vec<Entry>,
}

impl Baseline {
    fn from_counts(counts: BTreeMap<Key, usize>) -> Baseline {
        Baseline {
            entries: counts
                .into_iter()
                .filter(|(_, count)| *count > 0)
                .map(|(k, count)| Entry {
                    rule: k.rule,
                    file: k.file,
                    key: k.key,
                    count,
                })
                .collect(),
        }
    }

    pub(crate) fn from_keys(keys: impl IntoIterator<Item = Key>) -> Baseline {
        let mut counts: BTreeMap<Key, usize> = BTreeMap::new();
        for k in keys {
            *counts.entry(k).or_default() += 1;
        }
        Baseline::from_counts(counts)
    }

    pub(crate) fn parse(text: &str) -> Result<Baseline> {
        let raw: RawFile = serde_json::from_str(text)?;
        if raw.version != VERSION {
            bail!(
                "format version {} (this build reads version {VERSION})",
                raw.version
            );
        }
        let mut counts: BTreeMap<Key, usize> = BTreeMap::new();
        for e in &raw.entries {
            *counts.entry(e.id()).or_default() += e.count;
        }
        Ok(Baseline::from_counts(counts))
    }

    pub(crate) fn load(path: &Path) -> Result<Baseline> {
        match std::fs::read_to_string(path) {
            Ok(t) => Baseline::parse(&t).with_context(|| format!("baseline {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Baseline::default()),
            Err(e) => Err(e).with_context(|| format!("cannot read baseline {}", path.display())),
        }
    }

    pub(crate) fn render(&self) -> String {
        let s = |v: &str| serde_json::Value::String(v.to_owned()).to_string();
        let mut out = format!("{{\n  \"version\": {VERSION},\n  \"entries\": [");
        for (i, e) in self.entries.iter().enumerate() {
            out.push_str(if i == 0 { "\n" } else { ",\n" });
            out.push_str(&format!(
                "    {{ \"rule\": {}, \"file\": {}, \"key\": {}, \"count\": {} }}",
                s(&e.rule),
                s(&e.file),
                s(&e.key),
                e.count
            ));
        }
        out.push_str(if self.entries.is_empty() {
            "]\n}\n"
        } else {
            "\n  ]\n}\n"
        });
        out
    }

    pub(crate) fn write(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("cannot create {}", dir.display()))?;
        }
        std::fs::write(path, self.render())
            .with_context(|| format!("cannot write baseline {}", path.display()))
    }

    pub(crate) fn total(&self) -> usize {
        self.entries.iter().map(|e| e.count).sum()
    }

    pub(crate) fn matches(&self, findings: &[Key], in_scope: &dyn Fn(&Entry) -> bool) -> Matched {
        let mut left: BTreeMap<Key, usize> =
            self.entries.iter().map(|e| (e.id(), e.count)).collect();
        let baselined = findings
            .iter()
            .map(|k| match left.get_mut(k) {
                Some(n) if *n > 0 => {
                    *n -= 1;
                    true
                }
                _ => false,
            })
            .collect();
        let stale = self
            .entries
            .iter()
            .filter(|e| in_scope(e))
            .filter_map(|e| match left[&e.id()] {
                0 => None,
                count => Some(Entry { count, ..e.clone() }),
            })
            .collect();
        Matched { baselined, stale }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(file: &str, key: &str) -> Key {
        Key {
            file: file.to_owned(),
            rule: "unconstrained-load".to_owned(),
            key: key.to_owned(),
        }
    }

    fn all(_: &Entry) -> bool {
        true
    }

    #[test]
    fn round_trip_is_sorted_and_one_entry_per_line() {
        let b = Baseline::from_keys([
            key("src/b.js", "k"),
            key("src/a.js", "k2"),
            key("src/b.js", "k"),
        ]);
        let text = b.render();
        assert_eq!(
            text,
            r#"{
  "version": 1,
  "entries": [
    { "rule": "unconstrained-load", "file": "src/a.js", "key": "k2", "count": 1 },
    { "rule": "unconstrained-load", "file": "src/b.js", "key": "k", "count": 2 }
  ]
}
"#
        );
        assert_eq!(Baseline::parse(&text).unwrap(), b);
        assert_eq!(b.total(), 3);
        let odd = Baseline::from_keys([key("a.js", "x \"y\" \\ `z`")]);
        assert_eq!(Baseline::parse(&odd.render()).unwrap(), odd);
        let empty = Baseline::default();
        assert_eq!(
            empty.render(),
            "{\n  \"version\": 1,\n  \"entries\": []\n}\n"
        );
        assert_eq!(Baseline::parse(&empty.render()).unwrap(), empty);
    }

    #[test]
    fn rejects_other_versions_and_unknown_fields() {
        assert!(
            Baseline::parse(r#"{"version": 2, "entries": []}"#)
                .unwrap_err()
                .to_string()
                .contains("format version 2")
        );
        assert!(Baseline::parse(r#"{"version": 1, "entries": [], "x": 1}"#).is_err());
        assert!(Baseline::parse("not json").is_err());
        let b = Baseline::parse(
            r#"{"version": 1, "entries": [
                {"rule": "unconstrained-load", "file": "a.js", "key": "k"},
                {"rule": "unconstrained-load", "file": "a.js", "key": "k", "count": 2}
            ]}"#,
        )
        .unwrap();
        assert_eq!(b.entries.len(), 1);
        assert_eq!(b.entries[0].count, 3);
    }

    #[test]
    fn matches_by_multiset() {
        let b = Baseline::from_keys([key("a.js", "k"), key("a.js", "k"), key("b.js", "k")]);
        let m = b.matches(
            &[key("a.js", "k"), key("a.js", "k"), key("b.js", "k")],
            &all,
        );
        assert_eq!(m.baselined, [true, true, true]);
        assert!(m.stale.is_empty());
        let m = b.matches(
            &[
                key("a.js", "k"),
                key("a.js", "k"),
                key("a.js", "k"),
                key("b.js", "k"),
                key("b.js", "other"),
                key("c.js", "k"),
            ],
            &all,
        );
        assert_eq!(m.baselined, [true, true, false, true, false, false]);
        assert!(m.stale.is_empty());
        let m = b.matches(&[key("a.js", "k")], &all);
        assert_eq!(m.baselined, [true]);
        let stale: Vec<(&str, usize)> =
            m.stale.iter().map(|e| (e.file.as_str(), e.count)).collect();
        assert_eq!(stale, [("a.js", 1), ("b.js", 1)]);
        let m = b.matches(&[], &|e: &Entry| e.file != "a.js");
        let stale: Vec<&str> = m.stale.iter().map(|e| e.file.as_str()).collect();
        assert_eq!(stale, ["b.js"]);
        let other = Key {
            rule: "unconstrained-read".to_owned(),
            ..key("b.js", "k")
        };
        let m = b.matches(&[other], &all);
        assert_eq!(m.baselined, [false]);
    }
}
