use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, SeqAccess, Visitor},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Json {
    Null,
    Bool(bool),
    Num(String),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl<'de> Deserialize<'de> for Json {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Json, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Json;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("JSON")
            }
            fn visit_unit<E>(self) -> Result<Json, E> {
                Ok(Json::Null)
            }
            fn visit_bool<E>(self, b: bool) -> Result<Json, E> {
                Ok(Json::Bool(b))
            }
            fn visit_i64<E>(self, n: i64) -> Result<Json, E> {
                Ok(Json::Num(n.to_string()))
            }
            fn visit_u64<E>(self, n: u64) -> Result<Json, E> {
                Ok(Json::Num(n.to_string()))
            }
            fn visit_f64<E>(self, n: f64) -> Result<Json, E> {
                Ok(Json::Num(n.to_string()))
            }
            fn visit_str<E>(self, s: &str) -> Result<Json, E> {
                Ok(Json::Str(s.to_owned()))
            }
            fn visit_string<E>(self, s: String) -> Result<Json, E> {
                Ok(Json::Str(s))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Json, A::Error> {
                let mut v = Vec::new();
                while let Some(x) = a.next_element()? {
                    v.push(x);
                }
                Ok(Json::Arr(v))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Json, A::Error> {
                let mut v = Vec::new();
                while let Some((k, x)) = a.next_entry::<String, Json>()? {
                    v.push((k, x));
                }
                Ok(Json::Obj(v))
            }
        }
        d.deserialize_any(V)
    }
}

impl Json {
    pub(crate) fn parse_object(text: &str) -> Option<Json> {
        match serde_json::from_str::<Json>(text).ok()? {
            j @ Json::Obj(_) => Some(j),
            _ => None,
        }
    }

    pub(crate) fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(m) => m.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub(crate) fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }
}

pub(crate) const FIELDS: &[&str] = &[
    "exports",
    "imports",
    "main",
    "module",
    "browser",
    "types",
    "typings",
    "typesVersions",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Shape(pub String);

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Outcome {
    /// What a runtime resolver gets differs.
    pub runtime: bool,
    /// What type resolution gets differs.
    pub types: bool,
}

impl Outcome {
    pub(crate) fn any(self) -> bool {
        self.runtime || self.types
    }
}

fn check_target(t: &Json, field: &str) -> Result<(), Shape> {
    match t {
        Json::Str(_) | Json::Null => Ok(()),
        Json::Arr(a) => a.iter().try_for_each(|x| check_target(x, field)),
        Json::Obj(m) => m.iter().try_for_each(|(k, v)| {
            if k.starts_with('.') || k.starts_with('#') {
                return Err(Shape(format!(
                    "`{field}` nests the subpath `{k}` inside conditions"
                )));
            }
            check_target(v, field)
        }),
        _ => Err(Shape(format!("`{field}` has a target that is not a path"))),
    }
}

fn subpath_map(exports: &Json) -> Result<Vec<(String, Json)>, Shape> {
    let map = match exports {
        Json::Obj(m) if m.iter().any(|(k, _)| k.starts_with('.')) => {
            if !m.iter().all(|(k, _)| k.starts_with('.')) {
                return Err(Shape("`exports` mixes subpaths and conditions".into()));
            }
            m.clone()
        }
        Json::Obj(_) | Json::Str(_) | Json::Arr(_) | Json::Null => {
            vec![(".".to_owned(), exports.clone())]
        }
        _ => return Err(Shape("`exports` is not a path, map or array".into())),
    };
    for (_, t) in &map {
        check_target(t, "exports")?;
    }
    Ok(map)
}

fn imports_map(imports: &Json) -> Result<Vec<(String, Json)>, Shape> {
    let Json::Obj(m) = imports else {
        return Err(Shape("`imports` is not an object".into()));
    };
    for (k, t) in m {
        if !k.starts_with('#') {
            return Err(Shape(format!("`imports` has the key `{k}` without `#`")));
        }
        check_target(t, "imports")?;
    }
    Ok(m.clone())
}

fn pattern_wins(a: &str, b: &str) -> bool {
    let base = |k: &str| k.find('*').map_or(k.len(), |i| i + 1);
    (base(a), a.len()) > (base(b), b.len())
}

fn best_key<'a>(
    keys: impl Iterator<Item = &'a str>,
    request: &str,
) -> Option<(&'a str, Option<String>)> {
    let mut best: Option<(&'a str, String, String)> = None;
    for key in keys {
        if key == request && !key.contains('*') && !key.ends_with('/') {
            return Some((key, None));
        }
        let pattern = if key.ends_with('/') {
            format!("{key}*")
        } else {
            key.to_owned()
        };
        let Some(star) = pattern.find('*') else {
            continue;
        };
        if pattern[star + 1..].contains('*') {
            continue;
        }
        let (base, trailer) = (&pattern[..star], &pattern[star + 1..]);
        if request.len() >= pattern.len()
            && request.starts_with(base)
            && request.ends_with(trailer)
            && best.as_ref().is_none_or(|b| pattern_wins(&pattern, &b.2))
        {
            let matched = request[base.len()..request.len() - trailer.len()].to_owned();
            best = Some((key, matched, pattern));
        }
    }
    best.map(|(k, m, _)| (k, Some(m)))
}

const MAX_SUBSTITUTION_BYTES: usize = 256 * 1024;

struct SubstitutionBudget {
    remaining: usize,
}

impl SubstitutionBudget {
    fn new() -> Self {
        Self {
            remaining: MAX_SUBSTITUTION_BYTES,
        }
    }

    fn exceeded() -> Shape {
        Shape(format!(
            "wildcard target expansion exceeds {MAX_SUBSTITUTION_BYTES} bytes"
        ))
    }

    fn charge_replacement(
        &mut self,
        template_len: usize,
        stars: usize,
        matched_len: usize,
    ) -> Result<usize, Shape> {
        let literal_len = template_len.checked_sub(stars).ok_or_else(Self::exceeded)?;
        let expanded = stars
            .checked_mul(matched_len)
            .and_then(|replacement| literal_len.checked_add(replacement))
            .ok_or_else(Self::exceeded)?;
        self.remaining = self
            .remaining
            .checked_sub(expanded)
            .ok_or_else(Self::exceeded)?;
        Ok(expanded)
    }
}

fn substitute_str(
    template: &str,
    matched: &str,
    budget: &mut SubstitutionBudget,
) -> Result<String, Shape> {
    let stars = template.bytes().filter(|&b| b == b'*').count();
    let expanded = budget.charge_replacement(template.len(), stars, matched.len())?;
    if stars == 0 {
        return Ok(template.to_owned());
    }
    let mut out = String::with_capacity(expanded);
    let mut first = true;
    for part in template.split('*') {
        if !first {
            out.push_str(matched);
        }
        first = false;
        out.push_str(part);
    }
    Ok(out)
}

fn substitute(tree: &Json, matched: &str, budget: &mut SubstitutionBudget) -> Result<Json, Shape> {
    match tree {
        Json::Str(s) => substitute_str(s, matched, budget).map(Json::Str),
        Json::Arr(a) => a
            .iter()
            .map(|x| substitute(x, matched, budget))
            .collect::<Result<Vec<_>, _>>()
            .map(Json::Arr),
        Json::Obj(m) => m
            .iter()
            .map(|(k, v)| Ok((k.clone(), substitute(v, matched, budget)?)))
            .collect::<Result<Vec<_>, _>>()
            .map(Json::Obj),
        other => Ok(other.clone()),
    }
}

fn runtime_view(tree: &Json) -> Json {
    match tree {
        Json::Arr(a) => Json::Arr(a.iter().map(runtime_view).collect()),
        Json::Obj(m) => Json::Obj(
            m.iter()
                .filter(|(k, _)| k != "types")
                .map(|(k, v)| (k.clone(), runtime_view(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn lookup(
    map: &[(String, Json)],
    request: &str,
    budget: &mut SubstitutionBudget,
) -> Result<Option<Json>, Shape> {
    let Some((key, matched)) = best_key(map.iter().map(|(k, _)| k.as_str()), request) else {
        return Ok(None);
    };
    let Some(tree) = map.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v) else {
        return Ok(None);
    };
    Ok(Some(match matched {
        Some(matched) => substitute(tree, &matched, budget)?,
        None => tree.clone(),
    }))
}

fn types_versions_lookup(
    tv: &Json,
    request: &str,
    budget: &mut SubstitutionBudget,
) -> Result<Vec<(String, Option<Json>)>, Shape> {
    let Json::Obj(ranges) = tv else {
        return Err(Shape("`typesVersions` is not an object".into()));
    };
    let mut out = Vec::new();
    for (range, paths) in ranges {
        let Json::Obj(paths) = paths else {
            return Err(Shape("a `typesVersions` range is not a path map".into()));
        };
        out.push((range.clone(), lookup(paths, request, budget)?));
    }
    Ok(out)
}

fn both<'a, T>(
    old: &'a Json,
    new: &'a Json,
    field: &str,
    read: impl Fn(&'a Json) -> Result<T, Shape>,
) -> Result<Option<(T, T)>, Shape> {
    match (old.get(field), new.get(field)) {
        (None, None) => Ok(None),
        (Some(a), Some(b)) => Ok(Some((read(a)?, read(b)?))),
        _ => Err(Shape(format!(
            "`{field}` exists at one revision only: every request of the package changes meaning"
        ))),
    }
}

pub(crate) fn request_changed(old: &Json, new: &Json, request: &str) -> Result<Outcome, Shape> {
    let mut out = Outcome::default();
    let mut budget = SubstitutionBudget::new();
    if request.starts_with('#') {
        if let Some((a, b)) = both(old, new, "imports", imports_map)? {
            let ta = lookup(&a, request, &mut budget)?;
            let tb = lookup(&b, request, &mut budget)?;
            out.types = ta != tb;
            out.runtime = ta.as_ref().map(runtime_view) != tb.as_ref().map(runtime_view);
        }
        return Ok(out);
    }
    if let Some((a, b)) = both(old, new, "exports", subpath_map)? {
        let ta = lookup(&a, request, &mut budget)?;
        let tb = lookup(&b, request, &mut budget)?;
        out.types |= ta != tb;
        out.runtime |= ta.as_ref().map(runtime_view) != tb.as_ref().map(runtime_view);
    }
    if request == "." {
        for f in ["main", "module", "browser"] {
            let (a, b) = (old.get(f), new.get(f));
            if a == b {
                continue;
            }
            if !matches!(a, None | Some(Json::Str(_))) || !matches!(b, None | Some(Json::Str(_))) {
                return Err(Shape(format!("`{f}` is not a path")));
            }
            out.runtime = true;
            out.types = true;
        }
        for f in ["types", "typings", "typesVersions"] {
            out.types |= old.get(f) != new.get(f);
        }
    } else {
        let (a, b) = (old.get("browser"), new.get("browser"));
        if a != b && (matches!(a, Some(Json::Obj(_))) || matches!(b, Some(Json::Obj(_)))) {
            return Err(Shape("`browser` remaps files".into()));
        }
        let sub = request.strip_prefix("./").unwrap_or(request);
        let mut tv = |m: &Json| match m.get("typesVersions") {
            Some(tv) => types_versions_lookup(tv, sub, &mut budget).map(Some),
            None => Ok(None),
        };
        let old_tv = tv(old)?;
        let new_tv = tv(new)?;
        out.types |= old_tv != new_tv;
    }
    Ok(out)
}

pub(crate) fn runtime_changed(old: &Json, new: &Json) -> Result<bool, Shape> {
    match (old.get("exports"), new.get("exports")) {
        (None, None) => {}
        (Some(a), Some(b)) => {
            let (a, b) = (subpath_map(a)?, subpath_map(b)?);
            if runtime_view(&Json::Obj(a)) != runtime_view(&Json::Obj(b)) {
                return Ok(true);
            }
        }
        _ => {
            return Err(Shape(
                "`exports` exists at one revision only: every request of the package changes \
                 meaning"
                    .into(),
            ));
        }
    }
    match (old.get("imports"), new.get("imports")) {
        (None, None) => {}
        (Some(a), Some(b)) => {
            let (a, b) = (imports_map(a)?, imports_map(b)?);
            if runtime_view(&Json::Obj(a)) != runtime_view(&Json::Obj(b)) {
                return Ok(true);
            }
        }
        _ => {
            return Err(Shape(
                "`imports` exists at one revision only: every request of the package changes \
                 meaning"
                    .into(),
            ));
        }
    }
    for f in ["main", "module"] {
        let (a, b) = (old.get(f), new.get(f));
        if a != b {
            if !matches!(a, None | Some(Json::Str(_))) || !matches!(b, None | Some(Json::Str(_))) {
                return Err(Shape(format!("`{f}` is not a path")));
            }
            return Ok(true);
        }
    }
    Ok(old.get("browser") != new.get("browser"))
}

pub(crate) fn fields_differ(old: &Json, new: &Json) -> Vec<&'static str> {
    FIELDS
        .iter()
        .copied()
        .filter(|f| old.get(f) != new.get(f))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changed(old: &str, new: &str, request: &str) -> Result<Outcome, Shape> {
        request_changed(
            &Json::parse_object(old).unwrap(),
            &Json::parse_object(new).unwrap(),
            request,
        )
    }

    const SAME: Outcome = Outcome {
        runtime: false,
        types: false,
    };
    const BOTH: Outcome = Outcome {
        runtime: true,
        types: true,
    };
    const TYPES: Outcome = Outcome {
        runtime: false,
        types: true,
    };

    #[test]
    fn subpaths_change_alone() {
        let old = r#"{"exports":{".":"./src/index.js","./a":"./src/a.js","./b":"./src/b.js"}}"#;
        let new = r#"{"exports":{".":"./src/index.js","./a":"./src/a2.js","./c":"./src/c.js"}}"#;
        assert_eq!(changed(old, new, "."), Ok(SAME));
        assert_eq!(changed(old, new, "./a"), Ok(BOTH));
        assert_eq!(changed(old, new, "./b"), Ok(BOTH));
        assert_eq!(changed(old, new, "./c"), Ok(BOTH));
        assert_eq!(changed(old, new, "./never"), Ok(SAME));
        assert_eq!(
            changed(
                r#"{"exports":"./a.js"}"#,
                r#"{"exports":{".":"./a.js"}}"#,
                "."
            ),
            Ok(SAME)
        );
        assert_eq!(
            changed(
                r#"{"exports":"./a.js"}"#,
                r#"{"exports":{"default":"./a.js"}}"#,
                "."
            ),
            Ok(BOTH)
        );
    }

    #[test]
    fn patterns_capture_and_rank() {
        let old = r#"{"exports":{".":"./i.js","./x":"./x.js"}}"#;
        let new = r#"{"exports":{".":"./i.js","./x":"./x.js","./*":"./src/*.js"}}"#;
        assert_eq!(changed(old, new, "./x"), Ok(SAME));
        assert_eq!(changed(old, new, "./y"), Ok(BOTH));
        assert_eq!(changed(old, new, "./deep/z"), Ok(BOTH));
        assert_eq!(changed(old, new, "."), Ok(SAME));
        let old = r#"{"exports":{"./*":"./src/*.js"}}"#;
        let new = r#"{"exports":{"./*":"./src/*.js","./lib/*":"./lib/*.js"}}"#;
        assert_eq!(changed(old, new, "./a"), Ok(SAME));
        assert_eq!(changed(old, new, "./lib/a"), Ok(BOTH));
        let new = r#"{"exports":{"./*":"./dist/*.js"}}"#;
        assert_eq!(changed(old, new, "./a"), Ok(BOTH));
        let old = r#"{"exports":{"./f/*.js":"./f/*.js"}}"#;
        let new = r#"{"exports":{"./f/*.js":"./f/*.js","./f/internal/*":null}}"#;
        assert_eq!(changed(old, new, "./f/a.js"), Ok(SAME));
        assert_eq!(changed(old, new, "./f/internal/a.js"), Ok(BOTH));
        assert_eq!(
            best_key(["./*", "./a/*", "./a/*.js"].into_iter(), "./a/b.js")
                .unwrap()
                .0,
            "./a/*.js"
        );
        assert_eq!(
            best_key(["./*", "./a/*"].into_iter(), "./a/b").unwrap(),
            ("./a/*", Some("b".to_owned()))
        );
        assert_eq!(
            best_key(["./dir/"].into_iter(), "./dir/x").unwrap(),
            ("./dir/", Some("x".to_owned()))
        );
        assert_eq!(best_key(["./a"].into_iter(), "./a").unwrap(), ("./a", None));
        assert!(best_key(["./a/*"].into_iter(), "./a/").is_none());
    }

    #[test]
    fn exact_key_targets_keep_literal_asterisks() {
        let old = r#"{"exports":{"./a":"./src/a.js"}}"#;
        let new = r#"{"exports":{"./a":"./src/a*.js"}}"#;
        assert_eq!(changed(old, new, "./a"), Ok(BOTH));
        assert_eq!(changed(new, old, "./a"), Ok(BOTH));
        assert_eq!(changed(new, new, "./a"), Ok(SAME));
        let old = r##"{"imports":{"#a":"./src/a.js"}}"##;
        let new = r##"{"imports":{"#a":"./src/a*.js"}}"##;
        assert_eq!(changed(old, new, "#a"), Ok(BOTH));
        assert_eq!(changed(new, old, "#a"), Ok(BOTH));
        assert_eq!(changed(new, new, "#a"), Ok(SAME));
        let old = r#"{"exports":{"./a*":"./src/a*"}}"#;
        let new = r#"{"exports":{"./a*":"./src/a.js"}}"#;
        assert_eq!(changed(old, new, "./ab"), Ok(BOTH));
    }

    #[test]
    fn conditions_order_and_types() {
        let old = r#"{"exports":{".":{"import":"./a.mjs","default":"./a.js"}}}"#;
        let new = r#"{"exports":{".":{"default":"./a.js","import":"./a.mjs"}}}"#;
        assert_eq!(changed(old, new, "."), Ok(BOTH));
        let old = r#"{"exports":{"./a":{"node":{"import":"./n.mjs","require":"./n.cjs"},"default":["./x.js","./y.js"]}}}"#;
        let new = r#"{"exports":{"./a":{"node":{"import":"./n.mjs","require":"./n2.cjs"},"default":["./x.js","./y.js"]}}}"#;
        assert_eq!(changed(old, new, "./a"), Ok(BOTH));
        let new = r#"{"exports":{"./a":{"node":{"import":"./n.mjs","require":"./n.cjs"},"default":["./y.js","./x.js"]}}}"#;
        assert_eq!(changed(old, new, "./a"), Ok(BOTH));
        let old = r#"{"exports":{"./a":{"types":"./a.d.ts","default":"./a.js"}}}"#;
        let new = r#"{"exports":{"./a":{"types":"./a2.d.ts","default":"./a.js"}}}"#;
        assert_eq!(changed(old, new, "./a"), Ok(TYPES));
        let new = r#"{"exports":{"./a":{"default":"./a.js"}}}"#;
        assert_eq!(changed(old, new, "./a"), Ok(TYPES));
    }

    #[test]
    fn entry_fields_are_the_root_request() {
        let old = r#"{"main":"a.js","types":"a.d.ts"}"#;
        assert_eq!(
            changed(old, r#"{"main":"b.js","types":"a.d.ts"}"#, "."),
            Ok(BOTH)
        );
        assert_eq!(
            changed(old, r#"{"main":"b.js","types":"a.d.ts"}"#, "./deep/x"),
            Ok(SAME)
        );
        assert_eq!(
            changed(old, r#"{"main":"a.js","types":"b.d.ts"}"#, "."),
            Ok(TYPES)
        );
        assert_eq!(
            changed(
                old,
                r#"{"main":"a.js","typings":"b.d.ts","types":"a.d.ts"}"#,
                "."
            ),
            Ok(TYPES)
        );
        assert_eq!(
            changed(
                old,
                r#"{"main":"a.js","types":"a.d.ts","module":"a.mjs"}"#,
                "."
            ),
            Ok(BOTH)
        );
        assert_eq!(
            changed(
                old,
                r#"{"main":"a.js","types":"a.d.ts","browser":"a.browser.js"}"#,
                "."
            ),
            Ok(BOTH)
        );
        assert!(
            changed(
                old,
                r#"{"main":"a.js","types":"a.d.ts","browser":{"./a.js":"./b.js"}}"#,
                "."
            )
            .is_err()
        );
        assert!(
            changed(
                old,
                r#"{"main":"a.js","types":"a.d.ts","browser":{"./a.js":"./b.js"}}"#,
                "./x"
            )
            .is_err()
        );
    }

    #[test]
    fn imports_and_types_versions() {
        let old = r##"{"imports":{"#a":"./a.js","#lib/*":"./lib/*.js"}}"##;
        let new =
            r##"{"imports":{"#a":"./a.js","#lib/*":"./src/lib/*.js","#b":{"node":"./b.js"}}}"##;
        assert_eq!(changed(old, new, "#a"), Ok(SAME));
        assert_eq!(changed(old, new, "#lib/x"), Ok(BOTH));
        assert_eq!(changed(old, new, "#b"), Ok(BOTH));
        assert_eq!(changed(old, new, "."), Ok(SAME));
        let old = r#"{"typesVersions":{"*":{"a":["dist/a.d.ts"],"x/*":["dist/x/*"]}}}"#;
        let new = r#"{"typesVersions":{"*":{"a":["dist/a.d.ts"],"x/*":["dist/x/*"],"b":["dist/b.d.ts"]}}}"#;
        assert_eq!(changed(old, new, "./a"), Ok(SAME));
        assert_eq!(changed(old, new, "./x/y"), Ok(SAME));
        assert_eq!(changed(old, new, "./b"), Ok(TYPES));
        assert_eq!(changed(old, new, "."), Ok(TYPES));
        let new = r#"{"typesVersions":{">=5":{"a":["dist/a.d.ts"],"x/*":["dist/x/*"]}}}"#;
        assert_eq!(changed(old, new, "./a"), Ok(TYPES));
    }

    #[test]
    fn shapes_outside_the_model() {
        let with = r#"{"exports":{".":"./a.js"}}"#;
        assert!(changed("{}", with, ".").is_err());
        assert!(changed(with, r#"{"main":"a.js"}"#, "./x").is_err());
        assert!(changed("{}", r##"{"imports":{"#a":"./a.js"}}"##, "#a").is_err());
        assert!(changed(with, r#"{"exports":{".":"./a.js","import":"./b.js"}}"#, ".").is_err());
        assert!(changed(with, r#"{"exports":{".":1}}"#, ".").is_err());
        assert!(
            changed(
                with,
                r#"{"exports":{".":{"import":{"./x":"./a.js"}}}}"#,
                "."
            )
            .is_err()
        );
        assert!(changed(with, r#"{"exports":true}"#, ".").is_err());
        assert!(
            changed(
                r##"{"imports":{"#a":"./a.js"}}"##,
                r#"{"imports":{"a":"./a.js"}}"#,
                "#a"
            )
            .is_err()
        );
        assert!(
            changed(
                r#"{"typesVersions":{"*":{}}}"#,
                r#"{"typesVersions":[]}"#,
                "./a"
            )
            .is_err()
        );
        assert_eq!(
            changed(r#"{"exports":null}"#, r#"{"exports":null}"#, "."),
            Ok(SAME)
        );
    }

    #[test]
    fn runtime_changed_ignores_type_only_fields() {
        let old = Json::parse_object(
            r#"{"exports":{".":{"types":"./a.d.ts","default":"./a.js"}},"main":"./a.js"}"#,
        )
        .unwrap();
        let nested_types = Json::parse_object(
            r#"{"exports":{".":{"types":"./b.d.ts","default":"./a.js"}},"main":"./a.js"}"#,
        )
        .unwrap();
        let top_level_types = Json::parse_object(
            r#"{"exports":{".":{"types":"./a.d.ts","default":"./a.js"}},"main":"./a.js","types":"./b.d.ts"}"#,
        )
        .unwrap();
        let runtime = Json::parse_object(
            r#"{"exports":{".":{"types":"./a.d.ts","default":"./b.js"}},"main":"./a.js"}"#,
        )
        .unwrap();
        assert_eq!(runtime_changed(&old, &nested_types), Ok(false));
        assert_eq!(runtime_changed(&old, &top_level_types), Ok(false));
        assert_eq!(runtime_changed(&old, &runtime), Ok(true));
    }

    #[test]
    fn field_order_is_seen() {
        let a = Json::parse_object(
            r#"{"exports":{".":{"import":"./a.mjs","default":"./a.js"}},"main":"a.js"}"#,
        )
        .unwrap();
        let b = Json::parse_object(
            r#"{"main":"a.js","exports":{".":{"default":"./a.js","import":"./a.mjs"}}}"#,
        )
        .unwrap();
        assert_eq!(fields_differ(&a, &b), ["exports"]);
        assert!(fields_differ(&a, &a).is_empty());
        assert!(Json::parse_object("[]").is_none());
        assert!(Json::parse_object("{").is_none());
    }

    #[test]
    fn wildcard_substitution_rejects_oversized_expansion() {
        let capture = "a".repeat(100_000);
        let stars = "*".repeat(100_000);
        let old = r#"{"exports":{"./*":"./src/*.js"}}"#;
        let new =
            format!(r#"{{"exports":{{"./*":{{"inactive":"{stars}","default":"./src/*.js"}}}}}}"#);
        let req = format!("./{capture}");
        assert!(changed(old, &new, &req).is_err());

        let old_imp = r##"{"imports":{"#*":"./src/*.js"}}"##;
        let new_imp = format!(r##"{{"imports":{{"#*":"{stars}"}}}}"##);
        let imp_req = format!("#{capture}");
        assert!(changed(old_imp, &new_imp, &imp_req).is_err());

        let mut budget = SubstitutionBudget::new();
        assert!(
            budget
                .charge_replacement(usize::MAX, usize::MAX, 2)
                .is_err()
        );
    }

    #[test]
    fn wildcard_substitution_bounds_aggregate_target_tree() {
        let capture = "a".repeat(4096);
        let req = format!("./{capture}");
        let entries = vec!["\"*\""; 100].join(",");
        let old = r#"{"exports":{"./*":"./src/*.js"}}"#;
        let new = format!(r#"{{"exports":{{"./*":[{entries}]}}}}"#);
        assert!(changed(old, &new, &req).is_err());

        let ranges = (0..100)
            .map(|i| format!(r#""{i}.0":{{"*":["*"]}}"#))
            .collect::<Vec<_>>()
            .join(",");
        let old_tv = r#"{"typesVersions":{"*":{"*":["dist/*"]}}}"#;
        let new_tv = format!(r#"{{"typesVersions":{{{ranges}}}}}"#);
        assert!(changed(old_tv, &new_tv, &req).is_err());

        let half = MAX_SUBSTITUTION_BYTES / 2;
        let exact_req = format!("./{}", "a".repeat(half));
        let exact_manifest = r#"{"exports":{"./*":"*"}}"#;
        assert_eq!(
            changed(exact_manifest, exact_manifest, &exact_req),
            Ok(SAME)
        );
        let over_req = format!("./{}", "a".repeat(half + 1));
        assert!(changed(exact_manifest, exact_manifest, &over_req).is_err());
    }
}
