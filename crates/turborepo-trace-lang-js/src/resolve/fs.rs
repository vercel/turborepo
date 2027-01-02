use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use oxc_resolver::{FileMetadata, FileSystem, ResolveError};
use turborepo_trace_core::{
    DirCache,
    fs::{FileKind, Stat},
};

use super::overlay::{Entry, Overlay};

/// The tracer's [`DirCache`] seen through oxc's filesystem abstraction.
#[derive(Clone, Debug)]
pub struct CachedFs {
    fs: Arc<DirCache>,
    overlay: Option<Arc<Overlay>>,
    loader: bool,
}

impl CachedFs {
    /// Wraps a shared cache.
    pub fn new_shared(fs: Arc<DirCache>) -> Self {
        CachedFs {
            fs,
            overlay: None,
            loader: false,
        }
    }

    /// Wraps a shared cache, seen at the revision of `overlay`.
    pub fn with_overlay(fs: Arc<DirCache>, overlay: Arc<Overlay>) -> Self {
        CachedFs {
            fs,
            overlay: Some(overlay),
            loader: false,
        }
    }

    fn overlaid(&self, path: &Path) -> Option<Entry> {
        self.overlay.as_ref()?.entry(&self.fs, path)
    }

    fn on_disk<'a>(&self, path: &'a Path) -> std::borrow::Cow<'a, Path> {
        match &self.overlay {
            Some(o) => o.on_disk(&self.fs, path),
            None => std::borrow::Cow::Borrowed(path),
        }
    }

    fn bytes(&self, path: &Path) -> io::Result<Arc<[u8]>> {
        if let Some(o) = &self.overlay
            && let Some(r) = o.read(&self.fs, path)
        {
            if r.is_ok() && self.fs.records() {
                turborepo_trace_core::record::read(&o.on_disk(&self.fs, path));
            }
            return r;
        }
        let path = self.on_disk(path);
        if !is_manifest(&path) {
            self.fs.read_cached(&path)
        } else if self.loader {
            self.fs.read_manifest_loader(&path)
        } else {
            self.fs.read_manifest(&path)
        }
    }

    pub(super) fn for_loader(&self) -> Self {
        CachedFs {
            loader: true,
            ..self.clone()
        }
    }

    /// The underlying cache.
    pub fn cache(&self) -> &Arc<DirCache> {
        &self.fs
    }

    pub(super) fn overlay(&self) -> Option<&Arc<Overlay>> {
        self.overlay.as_ref()
    }

    fn is_a_directory(&self, path: &Path) {
        if !self.fs.records() || !turborepo_trace_core::record::is_recording() {
            return;
        }
        if super::in_node_modules(&self.fs, path) && !inside_installed_package(path) {
            return;
        }
        if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
            turborepo_trace_core::record::listing(
                parent,
                &super::literal_glob(&name.to_string_lossy()),
            );
        }
    }

    fn stat(&self, path: &Path) -> io::Result<Stat> {
        self.fs
            .stat(&self.on_disk(path))
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    }
}

fn overlaid_metadata(e: Entry) -> io::Result<FileMetadata> {
    match e {
        Entry::File => Ok(FileMetadata::new(true, false, false)),
        Entry::Dir => Ok(FileMetadata::new(false, true, false)),
        Entry::Absent => Err(io::Error::from(io::ErrorKind::NotFound)),
    }
}

fn inside_installed_package(path: &Path) -> bool {
    let mut after: Option<Vec<&std::ffi::OsStr>> = None;
    for c in path.components() {
        let c = c.as_os_str();
        if c == "node_modules" {
            after = Some(Vec::new());
        } else if let Some(a) = &mut after {
            a.push(c);
        }
    }
    let Some(after) = after else {
        return false;
    };
    let name_len = match after.first() {
        Some(first) if first.as_encoded_bytes().starts_with(b"@") => 2,
        Some(_) => 1,
        None => return false,
    };
    after.len() > name_len
}

fn is_manifest(path: &Path) -> bool {
    path.file_name() == Some(std::ffi::OsStr::new("package.json"))
}

impl FileSystem for CachedFs {
    fn new() -> Self {
        CachedFs {
            fs: Arc::new(DirCache::new()),
            overlay: None,
            loader: false,
        }
    }

    /// oxc reads `package.json` files through this: it gets their resolution
    /// view ([`turborepo_trace_core::manifest`]), so nothing it resolves
    /// can depend on a field outside the view.
    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        self.bytes(path).map(|b| b.to_vec())
    }

    /// oxc reads only tsconfig files through this (`package.json` goes through
    /// `read`), so this is where a tsconfig's `extends` entries that name a
    /// package nobody installed are redirected to an empty config
    /// ([`MISSING_BASE`], see [`redirect_missing_bases`]).
    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        if path == Path::new(MISSING_BASE) {
            return Ok("{}".to_owned());
        }
        let bytes = self.bytes(path)?;
        let text = String::from_utf8(bytes.to_vec()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "stream did not contain valid UTF-8",
            )
        })?;
        Ok(match redirect_missing_bases(&self.fs, path, &text) {
            Ok(Some(t)) => t,
            Ok(None) => text,
            Err(detail) => {
                return Err(io::Error::new(io::ErrorKind::InvalidData, detail));
            }
        })
    }

    fn metadata(&self, path: &Path) -> io::Result<FileMetadata> {
        if path == Path::new(MISSING_BASE) {
            return Ok(FileMetadata::new(true, false, false));
        }
        if let Some(e) = self.overlaid(path) {
            return overlaid_metadata(e);
        }
        let s = self.stat(path)?;
        if s.kind == FileKind::Dir {
            self.is_a_directory(path);
        }
        Ok(FileMetadata::new(
            s.kind == FileKind::File,
            s.kind == FileKind::Dir,
            false,
        ))
    }

    fn symlink_metadata(&self, path: &Path) -> io::Result<FileMetadata> {
        if path == Path::new(MISSING_BASE) {
            return Ok(FileMetadata::new(true, false, false));
        }
        if let Some(e) = self.overlaid(path) {
            return overlaid_metadata(e);
        }
        let s = self.stat(path)?;
        Ok(if s.is_symlink {
            FileMetadata::new(false, false, true)
        } else {
            if s.kind == FileKind::Dir {
                self.is_a_directory(path);
            }
            FileMetadata::new(s.kind == FileKind::File, s.kind == FileKind::Dir, false)
        })
    }

    fn read_link(&self, path: &Path) -> Result<PathBuf, ResolveError> {
        match self.fs.read_link(path) {
            Some(t) => Ok(t.to_path_buf()),
            None => Err(io::Error::new(io::ErrorKind::InvalidInput, "not a symlink").into()),
        }
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        if path == Path::new(MISSING_BASE) {
            return Ok(path.to_path_buf());
        }
        let real = self.fs.canonicalize(&self.on_disk(path)).path;
        match self.overlaid(path) {
            Some(Entry::Absent) => return Err(io::Error::from(io::ErrorKind::NotFound)),
            Some(_) => return Ok(real),
            None => {}
        }
        if self.fs.exists(&real) {
            Ok(real)
        } else {
            Err(io::Error::from(io::ErrorKind::NotFound))
        }
    }
}

pub(crate) const MISSING_BASE: &str = "/__turbotrace__/missing-tsconfig-base.json";

pub(crate) fn redirect_missing_bases(
    fs: &DirCache,
    path: &Path,
    text: &str,
) -> Result<Option<String>, &'static str> {
    if text.len() > REDIRECT_BUDGET {
        return Err("tsconfig rewrite exceeded the byte budget");
    }
    let Some(dir) = path.parent() else {
        return Ok(None);
    };
    let Some(spans) = extends_strings(text) else {
        return Ok(None);
    };
    if spans.len() > REDIRECT_MAX_SPANS {
        return Err("tsconfig rewrite exceeded the extends budget");
    }
    let mut out = String::new();
    let mut cursor = 0usize;
    let mut changed = false;
    let mut work = text.len();
    for (start, end) in spans {
        work = work.saturating_add(end.saturating_sub(start));
        if work > REDIRECT_BUDGET {
            return Err("tsconfig rewrite exceeded the byte budget");
        }
        if start < cursor || end > text.len() || start + 1 >= end {
            continue;
        }
        let spec = &text[start + 1..end - 1];
        if !missing_package_base(fs, dir, spec) {
            continue;
        }
        if out.is_empty() {
            out.reserve(text.len());
        }
        out.push_str(&text[cursor..start + 1]);
        out.push_str(MISSING_BASE);
        cursor = end - 1;
        changed = true;
    }
    if !changed {
        return Ok(None);
    }
    out.push_str(&text[cursor..]);
    Ok(Some(out))
}

const REDIRECT_BUDGET: usize = 1 << 20;
const REDIRECT_MAX_SPANS: usize = 256;

fn missing_package_base(fs: &DirCache, dir: &Path, spec: &str) -> bool {
    if spec.is_empty() || spec.starts_with(['.', '/', '#']) || spec.contains('\\') {
        return false;
    }
    let mut parts = spec.split('/');
    let name = match (parts.next(), spec.starts_with('@')) {
        (Some(scope), true) => match parts.next() {
            Some(n) => format!("{scope}/{n}"),
            None => return false,
        },
        (Some(n), false) => n.to_owned(),
        (None, _) => return false,
    };
    !package_reachable(fs, dir, &name)
}

fn package_reachable(fs: &DirCache, dir: &Path, name: &str) -> bool {
    let mut cur = Some(dir);
    let mut scope_found = false;
    while let Some(d) = cur {
        if fs.exists(&d.join("node_modules").join(name)) {
            return true;
        }
        let manifest = d.join("package.json");
        if !scope_found && fs.is_file(&manifest) {
            scope_found = true;
            if fs.read_manifest_loader(&manifest).is_ok_and(|b| {
                serde_json::from_slice::<serde_json::Value>(&b).map_or(true, |v| {
                    v.get("name").and_then(|n| n.as_str()) == Some(name)
                })
            }) {
                return true;
            }
        }
        cur = d.parent();
    }
    false
}

fn extends_strings(text: &str) -> Option<Vec<(usize, usize)>> {
    let b = text.as_bytes();
    let mut i = 0usize;
    let mut depth = 0i32;
    let skip = |mut i: usize| -> usize {
        loop {
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            if b[i..].starts_with(b"//") {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            } else if b[i..].starts_with(b"/*") {
                i = memchr::memmem::find(&b[i + 2..], b"*/").map_or(b.len(), |e| i + 2 + e + 2);
            } else {
                return i;
            }
        }
    };
    let string_end = |i: usize| -> Option<usize> {
        let mut j = i + 1;
        while j < b.len() {
            match b[j] {
                b'\\' => j += 2,
                b'"' => return Some(j + 1),
                _ => j += 1,
            }
        }
        None
    };
    while i < b.len() {
        i = skip(i);
        if i >= b.len() {
            break;
        }
        match b[i] {
            b'{' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                depth -= 1;
                i += 1;
            }
            b'"' => {
                let end = string_end(i)?;
                let is_key = depth == 1 && &b[i..end] == b"\"extends\"";
                i = end;
                if !is_key {
                    continue;
                }
                let mut j = skip(i);
                if b.get(j) != Some(&b':') {
                    continue;
                }
                j = skip(j + 1);
                let mut spans = Vec::new();
                match b.get(j) {
                    Some(b'"') => spans.push((j, string_end(j)?)),
                    Some(b'[') => {
                        j = skip(j + 1);
                        while b.get(j) == Some(&b'"') {
                            let e = string_end(j)?;
                            spans.push((j, e));
                            j = skip(e);
                            if b.get(j) == Some(&b',') {
                                j = skip(j + 1);
                            }
                        }
                    }
                    _ => {}
                }
                return Some(spans);
            }
            _ => i += 1,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn missing_package_bases_become_the_empty_config() {
        let t = tempfile::tempdir().unwrap();
        let r = turborepo_trace_core::fs::normalize(t.path());
        fs::create_dir_all(r.join("app/node_modules/@installed/base")).unwrap();
        fs::write(
            r.join("package.json"),
            "{\"name\":\"@me/root\",\"devDependencies\":{\"@tsconfig/node24\":\"24.0.3\",\"\
             missing-pkg\":\"1.0.0\"}}",
        )
        .unwrap();
        let cache = DirCache::new();
        let at = r.join("app/tsconfig.json");
        let redirect = |text: &str| redirect_missing_bases(&cache, &at, text);
        let rewritten = |text: &str| redirect(text).unwrap().unwrap();
        assert_eq!(
            rewritten("{ // c\n \"extends\": \"@tsconfig/node24/tsconfig.json\", \"x\": 1 }"),
            format!("{{ // c\n \"extends\": \"{MISSING_BASE}\", \"x\": 1 }}")
        );
        assert_eq!(
            rewritten(
                "{\"extends\": [\"./base.json\", \"missing-pkg\", \"@installed/base/x.json\"]}"
            ),
            format!(
                "{{\"extends\": [\"./base.json\", \"{MISSING_BASE}\", \
                 \"@installed/base/x.json\"]}}"
            )
        );
        for keep in [
            "@installed/base/tsconfig.json",
            "./base.json",
            "../base.json",
            "/abs/base.json",
            "#config",
            "@me/root/tsconfig.base.json",
        ] {
            assert_eq!(
                redirect(&format!("{{\"extends\": \"{keep}\"}}")),
                Ok(None),
                "{keep}"
            );
        }
        assert_eq!(
            redirect("{\"compilerOptions\": {\"extends\": \"missing-pkg\"}, \"a\": \"extends\"}"),
            Ok(None)
        );
        assert_eq!(redirect("{}"), Ok(None));
        assert_eq!(redirect("not json \"extends"), Ok(None));
        let huge = "x".repeat(REDIRECT_BUDGET + 1);
        assert!(redirect(&huge).is_err());

        fs::write(&at, "{\"extends\": \"missing-pkg/tsconfig.json\"}").unwrap();
        let cfs = CachedFs::new_shared(Arc::new(DirCache::new()));
        assert!(cfs.read_to_string(&at).unwrap().contains(MISSING_BASE));
        assert_eq!(cfs.read_to_string(Path::new(MISSING_BASE)).unwrap(), "{}");
        assert!(cfs.metadata(Path::new(MISSING_BASE)).unwrap().is_file());
    }

    #[test]
    fn answers_from_the_shared_cache() {
        let t = tempfile::tempdir().unwrap();
        let r = turborepo_trace_core::fs::normalize(t.path());
        fs::create_dir(r.join("d")).unwrap();
        fs::write(r.join("d/package.json"), "{\"name\":\"x\"}").unwrap();
        turborepo_trace_core::os::symlink("d", r.join("link")).unwrap();
        let cache = Arc::new(DirCache::new());
        let cfs = CachedFs::new_shared(Arc::clone(&cache));

        assert!(cfs.metadata(&r.join("d")).unwrap().is_dir());
        assert!(cfs.metadata(&r.join("d/package.json")).unwrap().is_file());
        assert!(cfs.metadata(&r.join("link")).unwrap().is_dir());
        assert!(cfs.symlink_metadata(&r.join("link")).unwrap().is_symlink());
        assert!(!cfs.symlink_metadata(&r.join("d")).unwrap().is_symlink());
        assert_eq!(
            cfs.metadata(&r.join("missing")).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            cfs.read_to_string(&r.join("link/package.json")).unwrap(),
            "{\"name\":\"x\"}"
        );
        assert_eq!(cfs.read_link(&r.join("link")).unwrap(), PathBuf::from("d"));
        assert!(cfs.read_link(&r.join("d")).is_err());
        assert_eq!(
            cfs.canonicalize(&r.join("link/package.json")).unwrap(),
            turborepo_trace_core::fs::normalize(
                &fs::canonicalize(r.join("d/package.json")).unwrap()
            )
        );
        assert!(cache.stats().dirs_read > 0);
    }
}
