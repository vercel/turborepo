use std::{collections::HashMap, sync::OnceLock};

const KIND_METHODS: &[&[u8]] = &[
    b"isDirectory",
    b"isFile",
    b"isSymbolicLink",
    b"isFIFO",
    b"isSocket",
    b"isBlockDevice",
    b"isCharacterDevice",
];

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn skip_ws(src: &[u8], mut i: usize) -> usize {
    while i < src.len() && src[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn skip_ws_back(src: &[u8], mut i: usize) -> usize {
    while i > 0 && src[i - 1].is_ascii_whitespace() {
        i -= 1;
    }
    i
}

fn ident_back(src: &[u8], end: usize) -> (&[u8], usize) {
    let mut s = end;
    while s > 0 && is_ident_byte(src[s - 1]) {
        s -= 1;
    }
    (&src[s..end], s)
}

fn kind_method_at(src: &[u8], i: usize) -> bool {
    let mut j = skip_ws(src, i);
    if src[j..].starts_with(b"?.") {
        j += 2;
    } else if src.get(j) == Some(&b'.') {
        j += 1;
    } else {
        return false;
    }
    j = skip_ws(src, j);
    let s = j;
    while j < src.len() && is_ident_byte(src[j]) {
        j += 1;
    }
    KIND_METHODS.contains(&&src[s..j]) && src.get(skip_ws(src, j)) == Some(&b'(')
}

pub(crate) struct Uses<'s> {
    src: &'s [u8],
    asks_kind: OnceLock<HashMap<&'s [u8], bool>>,
}

impl<'s> Uses<'s> {
    pub(crate) fn of(src: &'s [u8]) -> Uses<'s> {
        Uses {
            src,
            asks_kind: OnceLock::new(),
        }
    }

    fn classify(src: &'s [u8]) -> HashMap<&'s [u8], bool> {
        let mut asks_kind: HashMap<&'s [u8], bool> = HashMap::new();
        let mut k = 0;
        while k < src.len() {
            if !is_ident_byte(src[k]) || (k > 0 && is_ident_byte(src[k - 1])) {
                k += 1;
                continue;
            }
            let mut end = k + 1;
            while end < src.len() && is_ident_byte(src[end]) {
                end += 1;
            }
            let asks_for_kind = {
                let before = skip_ws_back(src, k);
                let property = before > 0 && src[before - 1] == b'.';
                let declared = matches!(ident_back(src, before).0, b"const" | b"let" | b"var");
                property || declared || kind_method_at(src, end)
            };
            *asks_kind.entry(&src[k..end]).or_insert(true) &= asks_for_kind;
            k = end;
        }
        asks_kind
    }

    fn every_use_asks_kind(&self, name: &[u8]) -> bool {
        self.asks_kind
            .get_or_init(|| Uses::classify(self.src))
            .get(name)
            .copied()
            .unwrap_or(false)
    }

    pub(crate) fn kind_only(&self, start: usize, end: usize) -> bool {
        let src = self.src;
        if start > end || end > src.len() {
            return false;
        }
        if kind_method_at(src, end) {
            return true;
        }
        let mut expr = skip_ws_back(src, start);
        let awaited = ident_back(src, expr).0 == b"await";
        if awaited {
            expr = skip_ws_back(src, ident_back(src, expr).1);
        }
        let prev = expr.checked_sub(1).map(|i| src[i]);
        let after = skip_ws(src, end);
        let next = src.get(after).copied();
        if awaited && prev == Some(b'(') && next == Some(b')') {
            return kind_method_at(src, after + 1);
        }
        if matches!(prev, None | Some(b';' | b'{' | b'}')) && matches!(next, Some(b';' | b'}')) {
            return true;
        }
        let ends_statement =
            matches!(next, None | Some(b';' | b'}')) || src[end..after].contains(&b'\n');
        if prev != Some(b'=') || !ends_statement {
            return false;
        }
        let eq = expr - 1;
        if eq > 0
            && matches!(
                src[eq - 1],
                b'=' | b'!'
                    | b'<'
                    | b'>'
                    | b'+'
                    | b'-'
                    | b'*'
                    | b'/'
                    | b'%'
                    | b'&'
                    | b'|'
                    | b'^'
                    | b'?'
            )
        {
            return false;
        }
        let (name, name_start) = ident_back(src, skip_ws_back(src, eq));
        if name.is_empty() || name[0].is_ascii_digit() {
            return false;
        }
        if ident_back(src, skip_ws_back(src, name_start)).0 != b"const" {
            return false;
        }
        self.every_use_asks_kind(name)
    }
}

#[cfg(test)]
mod tests {
    use super::Uses;

    fn check(src: &str) -> bool {
        let b = src.as_bytes();
        let call = [
            "fs.lstatSync(",
            "fs.statSync(",
            "fsp.stat(",
            "statSync(",
            "stat(",
        ]
        .iter()
        .find_map(|c| src.find(c))
        .expect("a stat call");
        let open = call + src[call..].find('(').unwrap();
        let mut depth = 0;
        let mut end = open;
        for (i, c) in src[open..].char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = open + i + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        Uses::of(b).kind_only(call, end)
    }

    #[test]
    fn kind_asked_right_away() {
        assert!(check("if (fs.statSync(p).isDirectory()) walk(p);"));
        assert!(check("return fs.lstatSync(p).isSymbolicLink();"));
        assert!(check("const d = fs.statSync(p)\n  ?.isFile();"));
        assert!(check("const d = (await fsp.stat(p)).isDirectory();"));
        assert!(!check("return fs.statSync(p).size;"));
        assert!(!check("return fs.statSync(p).mtimeMs > since;"));
        assert!(!check("const d = (await fsp.stat(p)).size;"));
        assert!(!check("const { size } = fs.statSync(p);"));
    }

    #[test]
    fn result_dropped() {
        assert!(check(
            "try { fs.statSync(p); return true; } catch { return false; }"
        ));
        assert!(check("try { await fsp.stat(p) } catch { return false }"));
        assert!(!check("return fs.statSync(p);"));
        assert!(!check("use(fs.statSync(p));"));
        assert!(!check("const all = [fs.statSync(p)];"));
    }

    #[test]
    fn bound_result_used_for_the_kind_only() {
        assert!(check(
            "const st = fs.statSync(p);\nif (st.isDirectory()) walk(p);\nelse if (st.isFile()) \
             out.push(p);"
        ));
        assert!(check(
            "const st = await fsp.stat(p)\nif (st?.isDirectory()) walk(p)"
        ));
        assert!(check(
            "function a(p) { const st = fs.statSync(p); return st.isFile(); }\nfunction b(q) { \
             const st = fs.lstatSync(q); return st.isDirectory(); }"
        ));
        assert!(check(
            "const stat = fs.statSync(p);\nlog(o.stat);\nreturn stat.isFile();"
        ));
        assert!(!check(
            "const st = fs.statSync(p);\nreturn st.isFile() && st.size > 0;"
        ));
        assert!(!check("const st = fs.statSync(p);\nreturn st.mtimeMs;"));
        assert!(!check("const st = fs.statSync(p);\ncache.set(p, st);"));
        assert!(!check("const st = fs.statSync(p);\nreturn st;"));
        assert!(!check("const st = fs.statSync(p);\nconst { size } = st;"));
        assert!(!check("let st = fs.statSync(p);\nreturn st.isFile();"));
        assert!(!check("st = fs.statSync(p);\nreturn st.isFile();"));
        assert!(!check(
            "const st = fs.statSync(p) || fallback;\nreturn st.isFile();"
        ));
        assert!(!check(
            "const st: Stats = fs.statSync(p);\nreturn st.isFile();"
        ));
        assert!(!check(
            "const st = fs.statSync(p);\nreturn st.isFile; // not called"
        ));
        assert!(!check("const st = fs.statSync(p);\nreturn st['size'];"));
        assert!(!check(
            "const st = fs.statSync(p); // st is fresh\nreturn st.isFile();"
        ));
    }

    #[test]
    fn comparisons_are_not_bindings() {
        assert!(!check("ok = a == fs.statSync(p);"));
        assert!(!check("const f = () => fs.statSync(p);"));
        assert!(!check("x += fs.statSync(p);"));
    }
}
