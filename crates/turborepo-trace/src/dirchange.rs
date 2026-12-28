use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::Path,
};

use turborepo_scm::GitBase;
use turborepo_trace_graph::{Change, ChangeKind};

fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.rmatch_indices('/').map(|(i, _)| &path[..i])
}

pub(crate) struct Origin<'a> {
    /// Paths given without a status: `Modified` (or `Added`, without a node in
    /// the graph) says that the path is there now, `Deleted` that it is
    /// not. Neither says what the base has.
    pub bare: &'a HashSet<String>,
    /// Changes between an earlier revision and the base: their kinds are stated
    /// against that revision. A path that they add is new for whoever
    /// starts there, and the base's tree has it.
    pub before: &'a [Change],
}

impl Origin<'_> {
    #[cfg(test)]
    fn diff() -> Origin<'static> {
        static NONE: std::sync::OnceLock<HashSet<String>> = std::sync::OnceLock::new();
        Origin {
            bare: NONE.get_or_init(HashSet::new),
            before: &[],
        }
    }
}

pub(crate) fn dirs(
    root: &Path,
    changes: &[Change],
    git: Option<&GitBase>,
    origin: &Origin<'_>,
    asked: &dyn Fn(&str) -> bool,
) -> Vec<Change> {
    let mut out = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for c in changes.iter().filter(|c| c.kind == ChangeKind::Deleted) {
        for d in ancestors(&c.path) {
            if !seen.insert(d) || root.join(d).is_dir() {
                break;
            }
            if asked(d) {
                out.push(Change::new(ChangeKind::Deleted, d));
            }
        }
    }
    let several = git.is_some_and(|g| g.bases.len() > 1);
    let before: HashSet<&Change> = origin.before.iter().collect();
    let stated = |c: &Change| !several && !origin.bare.contains(&c.path) && !before.contains(c);
    let had: HashSet<&str> = changes
        .iter()
        .filter(|c| c.kind != ChangeKind::Added && stated(c))
        .flat_map(|c| ancestors(&c.path))
        .collect();
    let may_be_new = |c: &Change| {
        c.kind == ChangeKind::Added
            || (c.kind == ChangeKind::Modified && origin.bare.contains(&c.path))
    };
    let new: HashSet<&str> = changes
        .iter()
        .filter(|c| may_be_new(c))
        .map(|c| c.path.as_str())
        .collect();
    let since_before: HashSet<&str> = origin
        .before
        .iter()
        .filter(|c| c.kind == ChangeKind::Added)
        .flat_map(|c| ancestors(&c.path))
        .collect();
    let candidates: BTreeSet<&str> = new
        .iter()
        .flat_map(|p| ancestors(p))
        .filter(|d| !had.contains(d) || since_before.contains(d))
        .collect();
    let candidates: Vec<&str> = candidates
        .into_iter()
        .filter(|d| asked(d) && root.join(d).is_dir())
        .collect();
    let (presumed, candidates): (Vec<&str>, Vec<&str>) = candidates
        .into_iter()
        .partition(|d| since_before.contains(d));
    for d in presumed {
        out.push(Change::new(ChangeKind::Added, d));
    }
    if candidates.is_empty() {
        return out;
    }
    let at_base = match git {
        Some(g) => g
            .dirs_at_base(&candidates)
            .unwrap_or_else(|| vec![false; candidates.len()]),
        None => {
            let mut memo = HashMap::new();
            candidates
                .iter()
                .map(|d| !only_new(root, d, &new, &mut memo))
                .collect()
        }
    };
    for (d, there) in candidates.iter().zip(at_base) {
        if !there {
            out.push(Change::new(ChangeKind::Added, *d));
        }
    }
    out
}

fn only_new(root: &Path, dir: &str, new: &HashSet<&str>, memo: &mut HashMap<String, bool>) -> bool {
    if let Some(v) = memo.get(dir) {
        return *v;
    }
    let v = match std::fs::read_dir(root.join(dir)) {
        Ok(entries) => entries.flatten().all(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if name == "node_modules" || name == ".git" {
                return true;
            }
            let p = format!("{dir}/{name}");
            match e.file_type() {
                Ok(t) if t.is_dir() => only_new(root, &p, new, memo),
                _ => new.contains(p.as_str()),
            }
        }),
        Err(_) => false,
    };
    memo.insert(dir.to_owned(), v);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, rel: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "x\n").unwrap();
    }

    fn paths(v: &[Change], kind: ChangeKind) -> Vec<&str> {
        let mut out: Vec<&str> = v
            .iter()
            .filter(|c| c.kind == kind)
            .map(|c| c.path.as_str())
            .collect();
        out.sort_unstable();
        out
    }

    #[test]
    fn made_and_removed_directories_without_a_base() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        write(r, "a/old.ts");
        write(r, "a/new/x.ts");
        write(r, "a/new/deep/y.ts");
        write(r, "a/kept/z.ts");
        write(r, "a/kept/added.ts");
        write(r, "b/still/there.ts");
        let changes = [
            Change::new(ChangeKind::Added, "a/new/x.ts"),
            Change::new(ChangeKind::Added, "a/new/deep/y.ts"),
            Change::new(ChangeKind::Added, "a/kept/added.ts"),
            Change::new(ChangeKind::Deleted, "gone/dir/f.ts"),
            Change::new(ChangeKind::Deleted, "b/still/f.ts"),
            Change::new(ChangeKind::Modified, "c/m.ts"),
            Change::new(ChangeKind::Added, "c/sub/n.ts"),
        ];
        let got = dirs(r, &changes, None, &Origin::diff(), &|_| true);
        assert_eq!(paths(&got, ChangeKind::Added), ["a/new", "a/new/deep"]);
        assert_eq!(paths(&got, ChangeKind::Deleted), ["gone", "gone/dir"]);
        let got = dirs(r, &changes, None, &Origin::diff(), &|d| {
            d == "a/new/deep" || d == "gone"
        });
        assert_eq!(paths(&got, ChangeKind::Added), ["a/new/deep"]);
        assert_eq!(paths(&got, ChangeKind::Deleted), ["gone"]);
    }

    fn set(paths: &[&str]) -> HashSet<String> {
        paths.iter().map(|p| (*p).to_owned()).collect()
    }

    #[test]
    fn paths_without_a_status_say_nothing_about_before() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        write(r, "a/new/x.ts");
        write(r, "a/new/deep/y.ts");
        write(r, "a/kept/z.ts");
        write(r, "a/kept/edited.ts");
        write(r, "a/half/one.ts");
        let changes = [
            Change::new(ChangeKind::Modified, "a/new/x.ts"),
            Change::new(ChangeKind::Added, "a/new/deep/y.ts"),
            Change::new(ChangeKind::Modified, "a/kept/edited.ts"),
            Change::new(ChangeKind::Modified, "a/half/one.ts"),
            Change::new(ChangeKind::Deleted, "a/half/gone.ts"),
        ];
        let bare = set(&[
            "a/new/x.ts",
            "a/new/deep/y.ts",
            "a/kept/edited.ts",
            "a/half/one.ts",
            "a/half/gone.ts",
        ]);
        let origin = Origin {
            bare: &bare,
            before: &[],
        };
        let got = dirs(r, &changes, None, &origin, &|_| true);
        assert_eq!(
            paths(&got, ChangeKind::Added),
            ["a/half", "a/new", "a/new/deep"]
        );
        let got = dirs(r, &changes, None, &Origin::diff(), &|_| true);
        assert_eq!(paths(&got, ChangeKind::Added), ["a/new/deep"]);
        let bare = set(&["a/new/x.ts"]);
        let origin = Origin {
            bare: &bare,
            before: &[],
        };
        let got = dirs(r, &changes, None, &origin, &|_| true);
        assert_eq!(paths(&got, ChangeKind::Added), ["a/new", "a/new/deep"]);
    }

    #[test]
    fn a_directory_made_before_the_base_is_made() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        write(r, "a/since/x.ts");
        write(r, "a/since/other.ts");
        write(r, "a/old/y.ts");
        write(r, "a/old/other.ts");
        let before = [
            Change::new(ChangeKind::Added, "a/since/x.ts"),
            Change::new(ChangeKind::Modified, "a/old/y.ts"),
        ];
        let changes = [
            Change::new(ChangeKind::Added, "a/since/x.ts"),
            Change::new(ChangeKind::Modified, "a/since/x.ts"),
            Change::new(ChangeKind::Modified, "a/old/y.ts"),
        ];
        let none = HashSet::new();
        let origin = Origin {
            bare: &none,
            before: &before,
        };
        let got = dirs(r, &changes, None, &origin, &|d| d != "a");
        assert_eq!(paths(&got, ChangeKind::Added), ["a/since"]);
        let got = dirs(r, &changes[1..], None, &Origin::diff(), &|d| d != "a");
        assert_eq!(paths(&got, ChangeKind::Added), [] as [&str; 0]);
    }
}
