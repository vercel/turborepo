use std::{
    cell::Cell,
    collections::{BTreeMap, HashMap},
    rc::Rc,
};

use serde_yaml_ng::{
    Mapping, Number, Value,
    value::{Tag, TaggedValue},
};

use super::{
    DependenciesMeta, Dependency, DependencyInfo, Error, Format, LockfileSettings, LockfileVersion,
    Map, PackageResolution, PackageSnapshot, PackageSnapshotV7, Packages, PatchFile, PnpmLockfile,
    ProjectSnapshot, RootDependency, Snapshots,
};
use crate::pnpm::VersionFormat;

#[path = "data_scanner.rs"]
mod scanner;

use scanner::{Document, Event, ScalarStyle};

const MAX_DEPTH: usize = 128;

type PResult<T> = Result<T, Error>;

fn syntax(detail: impl Into<String>) -> Error {
    Error::LegacySyntax(detail.into().to_string())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TagKind {
    None,
    Str,
    Int,
    Float,
    Bool,
    Null,
    Map,
    Seq,
    Custom,
}

fn classify_tag(tag: Option<&str>) -> TagKind {
    let Some(tag) = tag else {
        return TagKind::None;
    };
    let normalized = if let Some(rest) = tag.strip_prefix("!<") {
        rest.strip_suffix('>').unwrap_or(rest)
    } else if let Some(rest) = tag.strip_prefix("!!") {
        match rest {
            "str" => return TagKind::Str,
            "int" => return TagKind::Int,
            "float" => return TagKind::Float,
            "bool" => return TagKind::Bool,
            "null" => return TagKind::Null,
            "map" => return TagKind::Map,
            "seq" => return TagKind::Seq,
            _ => return TagKind::Custom,
        }
    } else if let Some(rest) = tag.strip_prefix('!') {
        rest
    } else {
        tag
    };
    match normalized {
        "tag:yaml.org,2002:str" => TagKind::Str,
        "tag:yaml.org,2002:int" => TagKind::Int,
        "tag:yaml.org,2002:float" => TagKind::Float,
        "tag:yaml.org,2002:bool" => TagKind::Bool,
        "tag:yaml.org,2002:null" => TagKind::Null,
        "tag:yaml.org,2002:map" => TagKind::Map,
        "tag:yaml.org,2002:seq" => TagKind::Seq,
        _ => TagKind::Custom,
    }
}

fn is_yaml_null(value: &str) -> bool {
    matches!(value, "" | "null" | "Null" | "NULL" | "~")
}

fn parse_bool(value: &str) -> Option<bool> {
    match value {
        "true" | "True" | "TRUE" => Some(true),
        "false" | "False" | "FALSE" => Some(false),
        _ => None,
    }
}

fn parse_unsigned_int(value: &str) -> Option<u64> {
    let unpositive = value.strip_prefix('+').unwrap_or(value);
    if let Some(rest) = unpositive.strip_prefix("0x") {
        if rest.starts_with(['+', '-']) {
            return None;
        }
        if let Ok(int) = u64::from_str_radix(rest, 16) {
            return Some(int);
        }
    }
    if let Some(rest) = unpositive.strip_prefix("0o") {
        if rest.starts_with(['+', '-']) {
            return None;
        }
        if let Ok(int) = u64::from_str_radix(rest, 8) {
            return Some(int);
        }
    }
    if let Some(rest) = unpositive.strip_prefix("0b") {
        if rest.starts_with(['+', '-']) {
            return None;
        }
        if let Ok(int) = u64::from_str_radix(rest, 2) {
            return Some(int);
        }
    }
    if unpositive.starts_with(['+', '-']) {
        return None;
    }
    if digits_but_not_number(value) {
        return None;
    }
    unpositive.parse::<u64>().ok()
}

fn parse_negative_int(value: &str) -> Option<i64> {
    if let Some(rest) = value.strip_prefix("-0x") {
        let negative = format!("-{rest}");
        if let Ok(int) = i64::from_str_radix(&negative, 16) {
            return Some(int);
        }
    }
    if let Some(rest) = value.strip_prefix("-0o") {
        let negative = format!("-{rest}");
        if let Ok(int) = i64::from_str_radix(&negative, 8) {
            return Some(int);
        }
    }
    if let Some(rest) = value.strip_prefix("-0b") {
        let negative = format!("-{rest}");
        if let Ok(int) = i64::from_str_radix(&negative, 2) {
            return Some(int);
        }
    }
    if digits_but_not_number(value) {
        return None;
    }
    value.parse::<i64>().ok()
}

fn digits_but_not_number(value: &str) -> bool {
    let value = value.strip_prefix(['-', '+']).unwrap_or(value);
    value.len() > 1 && value.starts_with('0') && value[1..].bytes().all(|b| b.is_ascii_digit())
}

fn parse_f64(value: &str) -> Option<f64> {
    let unpositive = if let Some(unpositive) = value.strip_prefix('+') {
        if unpositive.starts_with(['+', '-']) {
            return None;
        }
        unpositive
    } else {
        value
    };
    if let ".inf" | ".Inf" | ".INF" = unpositive {
        return Some(f64::INFINITY);
    }
    if let "-.inf" | "-.Inf" | "-.INF" = value {
        return Some(f64::NEG_INFINITY);
    }
    if let ".nan" | ".NaN" | ".NAN" = value {
        return Some(f64::NAN.copysign(1.0));
    }
    value.parse::<f64>().ok().filter(|f| f.is_finite())
}

fn parse_unsigned_int_u128(value: &str) -> Option<u128> {
    let unpositive = value.strip_prefix('+').unwrap_or(value);
    if let Some(rest) = unpositive.strip_prefix("0x") {
        if rest.starts_with(['+', '-']) {
            return None;
        }
        if let Ok(int) = u128::from_str_radix(rest, 16) {
            return Some(int);
        }
    }
    if let Some(rest) = unpositive.strip_prefix("0o") {
        if rest.starts_with(['+', '-']) {
            return None;
        }
        if let Ok(int) = u128::from_str_radix(rest, 8) {
            return Some(int);
        }
    }
    if let Some(rest) = unpositive.strip_prefix("0b") {
        if rest.starts_with(['+', '-']) {
            return None;
        }
        if let Ok(int) = u128::from_str_radix(rest, 2) {
            return Some(int);
        }
    }
    if unpositive.starts_with(['+', '-']) {
        return None;
    }
    if digits_but_not_number(value) {
        return None;
    }
    unpositive.parse::<u128>().ok()
}

fn parse_negative_int_i128(value: &str) -> Option<i128> {
    if let Some(rest) = value.strip_prefix("-0x") {
        let negative = format!("-{rest}");
        if let Ok(int) = i128::from_str_radix(&negative, 16) {
            return Some(int);
        }
    }
    if let Some(rest) = value.strip_prefix("-0o") {
        let negative = format!("-{rest}");
        if let Ok(int) = i128::from_str_radix(&negative, 8) {
            return Some(int);
        }
    }
    if let Some(rest) = value.strip_prefix("-0b") {
        let negative = format!("-{rest}");
        if let Ok(int) = i128::from_str_radix(&negative, 2) {
            return Some(int);
        }
    }
    if digits_but_not_number(value) {
        return None;
    }
    value.parse::<i128>().ok()
}

fn integer_overflows_64(value: &str) -> bool {
    if parse_unsigned_int(value).is_some() || parse_negative_int(value).is_some() {
        return false;
    }
    parse_unsigned_int_u128(value).is_some() || parse_negative_int_i128(value).is_some()
}

fn number_from_scalar(value: &str) -> Option<Number> {
    if let Some(int) = parse_unsigned_int(value) {
        return Some(Number::from(int));
    }
    if let Some(int) = parse_negative_int(value) {
        return Some(Number::from(int));
    }
    None
}

fn kind_from_tag<'a>(tags: &'a [&'a str], tag: u32) -> TagKind {
    if tag == scanner::NO_TAG {
        TagKind::None
    } else {
        classify_tag(tags.get(tag as usize).copied())
    }
}

#[derive(Default)]
enum DepField {
    #[default]
    Absent,
    Null,
    Map(Vec<(String, RawDep)>),
    Other,
}

enum RawDep {
    Scalar(String),
    Structured(Dependency),
    Invalid,
}

struct Reader<'ctx, 'a: 'ctx> {
    doc: &'ctx Document<'a>,
    pos: usize,
    jumpcount: Rc<Cell<usize>>,
    depth: usize,
}

impl<'ctx, 'a: 'ctx> Reader<'ctx, 'a> {
    fn new(doc: &'ctx Document<'a>) -> Self {
        Self {
            doc,
            pos: 0,
            jumpcount: Rc::new(Cell::new(0)),
            depth: 0,
        }
    }

    fn alias_limit(&self) -> usize {
        self.doc.events.len().saturating_mul(100).max(1)
    }

    fn bump_alias_count(&mut self) -> PResult<()> {
        let jumps = self.jumpcount.get().saturating_add(1);
        if jumps > self.alias_limit() {
            return Err(syntax("alias expansion limit exceeded"));
        }
        self.jumpcount.set(jumps);
        Ok(())
    }

    fn at_end(&self) -> bool {
        self.pos >= self.doc.events.len()
    }

    fn peek_event(&self) -> Option<&'ctx Event<'a>> {
        self.doc.events.get(self.pos)
    }

    fn next_event(&mut self) -> Option<&'ctx Event<'a>> {
        let event = self.doc.events.get(self.pos)?;
        self.pos += 1;
        Some(event)
    }

    fn tag_kind(&self, tag: u32) -> TagKind {
        kind_from_tag(&self.doc.tags, tag)
    }

    fn try_alias(&mut self) -> PResult<Option<Reader<'ctx, 'a>>> {
        let Some(Event::Alias(target)) = self.peek_event() else {
            return Ok(None);
        };
        let target = *target;
        self.pos += 1;
        self.bump_alias_count()?;
        if self.depth >= MAX_DEPTH {
            return Err(syntax("nesting exceeds the supported depth"));
        }
        Ok(Some(Reader {
            doc: self.doc,
            pos: target,
            jumpcount: Rc::clone(&self.jumpcount),
            depth: self.depth + 1,
        }))
    }

    fn scalar(&mut self) -> PResult<(&'ctx str, ScalarStyle, TagKind)> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.scalar();
        }
        let Some(event) = self.next_event() else {
            return Err(syntax("unexpected end of document"));
        };
        match event {
            Event::Scalar(value, style, tag) => Ok((value.as_ref(), *style, self.tag_kind(*tag))),
            _ => Err(syntax("expected a scalar")),
        }
    }

    fn string_raw(&mut self) -> PResult<&'ctx str> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.string_raw();
        }
        let Some(event) = self.next_event() else {
            return Err(syntax("unexpected end of document"));
        };
        match event {
            Event::Scalar(value, _, _) => Ok(value.as_ref()),
            _ => Err(syntax("expected a scalar string")),
        }
    }

    fn opt_string(&mut self) -> PResult<Option<String>> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.opt_string();
        }
        let Some(event) = self.peek_event() else {
            return Err(syntax("unexpected end of document"));
        };
        let Event::Scalar(value, style, tag) = event else {
            return Err(syntax("expected a scalar string"));
        };
        let value = value.as_ref();
        let style = *style;
        let tag_kind = self.tag_kind(*tag);
        if style == ScalarStyle::Plain {
            match tag_kind {
                TagKind::Null => {
                    if !is_yaml_null(value) {
                        return Err(syntax("invalid null scalar"));
                    }
                    self.pos += 1;
                    return Ok(None);
                }
                TagKind::None if is_yaml_null(value) => {
                    self.pos += 1;
                    return Ok(None);
                }
                _ => {}
            }
        }
        if matches!(tag_kind, TagKind::Null) {
            return Err(syntax("invalid null scalar"));
        }
        self.pos += 1;
        Ok(Some(value.to_owned()))
    }

    fn parse_bool_scalar(&self, value: &str, style: ScalarStyle, tag: TagKind) -> PResult<bool> {
        let allowed =
            style == ScalarStyle::Plain || (style == ScalarStyle::Literal && tag == TagKind::Bool);
        if !allowed {
            return Err(syntax("expected a boolean"));
        }
        parse_bool(value).ok_or_else(|| syntax("expected a boolean"))
    }

    fn opt_bool(&mut self) -> PResult<Option<bool>> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.opt_bool();
        }
        let Some(event) = self.peek_event() else {
            return Err(syntax("unexpected end of document"));
        };
        let Event::Scalar(value, style, tag) = event else {
            return Err(syntax("expected a boolean"));
        };
        let value = value.as_ref();
        let style = *style;
        let tag_kind = self.tag_kind(*tag);
        if style == ScalarStyle::Plain
            && is_yaml_null(value)
            && (tag_kind == TagKind::Null || tag_kind == TagKind::None)
        {
            self.pos += 1;
            return Ok(None);
        }
        if tag_kind == TagKind::Null {
            return Err(syntax("invalid null scalar"));
        }
        let parsed = self.parse_bool_scalar(value, style, tag_kind)?;
        self.pos += 1;
        Ok(Some(parsed))
    }

    fn bool_value(&mut self) -> PResult<bool> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.bool_value();
        }
        let (value, style, tag) = self.scalar()?;
        self.parse_bool_scalar(value, style, tag)
    }

    fn opt_u32(&mut self) -> PResult<Option<u32>> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.opt_u32();
        }
        let Some(event) = self.peek_event() else {
            return Err(syntax("unexpected end of document"));
        };
        let Event::Scalar(value, style, tag) = event else {
            return Err(syntax("expected an integer"));
        };
        let value = value.as_ref();
        let style = *style;
        let tag_kind = self.tag_kind(*tag);
        if style == ScalarStyle::Plain
            && is_yaml_null(value)
            && matches!(tag_kind, TagKind::None | TagKind::Null)
        {
            self.pos += 1;
            return Ok(None);
        }
        let allowed = style == ScalarStyle::Plain
            || (style == ScalarStyle::Literal && tag_kind == TagKind::Int);
        if !allowed {
            return Err(syntax("expected an integer"));
        }
        let int = parse_unsigned_int(value).ok_or_else(|| syntax("expected an integer"))?;
        let int = u32::try_from(int).map_err(|_| syntax("integer out of range"))?;
        self.pos += 1;
        Ok(Some(int))
    }

    fn is_next_empty_scalar(&mut self) -> PResult<bool> {
        if let Some(Event::Alias(target)) = self.peek_event() {
            let target = *target;
            self.bump_alias_count()?;
            if self.depth + 1 >= MAX_DEPTH {
                return Err(syntax("alias expansion limit exceeded"));
            }
            let mut probe = Reader {
                doc: self.doc,
                pos: target,
                jumpcount: Rc::clone(&self.jumpcount),
                depth: self.depth + 1,
            };
            if probe.is_next_empty_scalar()? {
                self.pos += 1;
                return Ok(true);
            }
            return Ok(false);
        }
        let Some(Event::Scalar(value, ScalarStyle::Plain, _)) = self.peek_event() else {
            return Ok(false);
        };
        if value.is_empty() {
            self.pos += 1;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn mapping_start_or_empty(&mut self) -> PResult<bool> {
        if self.is_next_empty_scalar()? {
            return Ok(true);
        }
        let _ = self.mapping_start()?;
        Ok(false)
    }

    fn mapping_start(&mut self) -> PResult<u32> {
        let Some(event) = self.next_event() else {
            return Err(syntax("unexpected end of document"));
        };
        match event {
            Event::MappingStart(tag) => Ok(*tag),
            _ => Err(syntax("expected a mapping")),
        }
    }

    fn sequence_start(&mut self) -> PResult<u32> {
        let Some(event) = self.next_event() else {
            return Err(syntax("unexpected end of document"));
        };
        match event {
            Event::SequenceStart(tag) => Ok(*tag),
            _ => Err(syntax("expected a sequence")),
        }
    }

    fn at_mapping_end(&mut self) -> PResult<bool> {
        if matches!(self.peek_event(), Some(Event::MappingEnd)) {
            self.pos += 1;
            return Ok(true);
        }
        if self.at_end() {
            return Err(syntax("unterminated mapping"));
        }
        Ok(false)
    }

    fn at_sequence_end(&mut self) -> PResult<bool> {
        if matches!(self.peek_event(), Some(Event::SequenceEnd)) {
            self.pos += 1;
            return Ok(true);
        }
        if self.at_end() {
            return Err(syntax("unterminated sequence"));
        }
        Ok(false)
    }

    fn skip_node(&mut self) -> PResult<()> {
        enum Nest {
            Seq,
            Map,
        }
        let mut stack = Vec::new();
        loop {
            let Some(event) = self.next_event() else {
                return Err(syntax("unexpected end of document while skipping"));
            };
            match event {
                Event::Scalar(..) | Event::Alias(_) => {}
                Event::SequenceStart(_) => stack.push(Nest::Seq),
                Event::MappingStart(_) => stack.push(Nest::Map),
                Event::SequenceEnd => match stack.pop() {
                    Some(Nest::Seq) => {}
                    _ => return Err(syntax("unexpected sequence end")),
                },
                Event::MappingEnd => match stack.pop() {
                    Some(Nest::Map) => {}
                    _ => return Err(syntax("unexpected mapping end")),
                },
            }
            if stack.is_empty() {
                return Ok(());
            }
        }
    }

    fn parse_string_map(&mut self) -> PResult<BTreeMap<String, String>> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.parse_string_map();
        }
        let _tag = self.mapping_start()?;
        self.with_depth(|this| {
            let mut map = BTreeMap::new();
            while !this.at_mapping_end()? {
                let key = this.string_raw()?.to_owned();
                let value = this.string_raw()?.to_owned();
                map.insert(key, value);
            }
            Ok(map)
        })
    }

    fn parse_string_seq(&mut self) -> PResult<Vec<String>> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.parse_string_seq();
        }
        let _tag = self.sequence_start()?;
        self.with_depth(|this| {
            let mut seq = Vec::new();
            while !this.at_sequence_end()? {
                seq.push(this.string_raw()?.to_owned());
            }
            Ok(seq)
        })
    }

    fn with_depth<T>(&mut self, f: impl FnOnce(&mut Self) -> PResult<T>) -> PResult<T> {
        if self.depth >= MAX_DEPTH {
            return Err(syntax("nesting exceeds the supported depth"));
        }
        self.depth += 1;
        let result = f(self);
        self.depth -= 1;
        result
    }

    fn parse_dependency(&mut self) -> PResult<Dependency> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.parse_dependency();
        }
        let _tag = self.mapping_start()?;
        self.with_depth(|this| {
            let mut specifier = None;
            let mut version = None;
            while !this.at_mapping_end()? {
                let key = this.string_raw()?.to_owned();
                match key.as_str() {
                    "specifier" => {
                        if specifier.is_some() {
                            return Err(syntax("duplicate field `specifier`"));
                        }
                        specifier = Some(this.string_raw()?.to_owned());
                    }
                    "version" => {
                        if version.is_some() {
                            return Err(syntax("duplicate field `version`"));
                        }
                        version = Some(this.string_raw()?.to_owned());
                    }
                    _ => this.skip_node()?,
                }
            }
            Ok(Dependency {
                specifier: specifier.ok_or_else(|| syntax("missing field `specifier`"))?,
                version: version.ok_or_else(|| syntax("missing field `version`"))?,
            })
        })
    }

    fn parse_root_dependency(&mut self) -> PResult<RootDependency> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.parse_root_dependency();
        }
        match self.peek_event() {
            Some(Event::Scalar(..)) | Some(Event::Alias(_)) => {
                Ok(RootDependency::Version(self.string_raw()?.to_owned()))
            }
            Some(Event::MappingStart(_)) => Ok(RootDependency::Full(self.parse_dependency()?)),
            _ => Err(syntax("invalid root dependency entry")),
        }
    }

    fn parse_dependencies_meta(&mut self) -> PResult<Map<String, DependenciesMeta>> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.parse_dependencies_meta();
        }
        let _tag = self.mapping_start()?;
        self.with_depth(|this| {
            let mut map = BTreeMap::new();
            while !this.at_mapping_end()? {
                let key = this.string_raw()?.to_owned();
                if let Some(mut alias) = this.try_alias()? {
                    let meta = alias.parse_dependencies_meta_entry()?;
                    map.insert(key, meta);
                    continue;
                }
                let meta = this.parse_dependencies_meta_entry_inner()?;
                map.insert(key, meta);
            }
            Ok(map)
        })
    }

    fn parse_dependencies_meta_entry(&mut self) -> PResult<DependenciesMeta> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.parse_dependencies_meta_entry();
        }
        self.parse_dependencies_meta_entry_inner()
    }

    fn parse_dependencies_meta_entry_inner(&mut self) -> PResult<DependenciesMeta> {
        if self.mapping_start_or_empty()? {
            return Ok(DependenciesMeta {
                injected: None,
                node: None,
                patch: None,
            });
        }
        self.with_depth(|this| {
            let mut injected: Option<Option<bool>> = None;
            let mut node: Option<Option<String>> = None;
            let mut patch: Option<Option<String>> = None;
            while !this.at_mapping_end()? {
                let key = this.string_raw()?.to_owned();
                match key.as_str() {
                    "injected" => set_opt(&mut injected, this.opt_bool()?, "injected")?,
                    "node" => set_opt(&mut node, this.opt_string()?, "node")?,
                    "patch" => set_opt(&mut patch, this.opt_string()?, "patch")?,
                    _ => this.skip_node()?,
                }
            }
            Ok(DependenciesMeta {
                injected: injected.flatten(),
                node: node.flatten(),
                patch: patch.flatten(),
            })
        })
    }

    fn parse_resolution(&mut self) -> PResult<PackageResolution> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.parse_resolution();
        }
        if self.mapping_start_or_empty()? {
            return Ok(PackageResolution {
                type_field: None,
                integrity: None,
                tarball: None,
                directory: None,
                repo: None,
                commit: None,
                other: Map::new(),
            });
        }
        self.with_depth(|this| {
            let mut type_field: Option<Option<String>> = None;
            let mut integrity: Option<Option<String>> = None;
            let mut tarball: Option<Option<String>> = None;
            let mut directory: Option<Option<String>> = None;
            let mut repo: Option<Option<String>> = None;
            let mut commit: Option<Option<String>> = None;
            let mut other = Map::new();
            while !this.at_mapping_end()? {
                let key = this.string_raw()?.to_owned();
                match key.as_str() {
                    "type" => set_opt(&mut type_field, this.opt_string()?, "type")?,
                    "integrity" => set_opt(&mut integrity, this.opt_string()?, "integrity")?,
                    "tarball" => set_opt(&mut tarball, this.opt_string()?, "tarball")?,
                    "directory" => set_opt(&mut directory, this.opt_string()?, "directory")?,
                    "repo" => set_opt(&mut repo, this.opt_string()?, "repo")?,
                    "commit" => set_opt(&mut commit, this.opt_string()?, "commit")?,
                    _ => {
                        let value = this.parse_value()?;
                        other.insert(key, value);
                    }
                }
            }
            Ok(PackageResolution {
                type_field: type_field.flatten(),
                integrity: integrity.flatten(),
                tarball: tarball.flatten(),
                directory: directory.flatten(),
                repo: repo.flatten(),
                commit: commit.flatten(),
                other,
            })
        })
    }

    fn parse_snapshot_v7(&mut self) -> PResult<PackageSnapshotV7> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.parse_snapshot_v7();
        }
        if self.mapping_start_or_empty()? {
            return Ok(PackageSnapshotV7 {
                optional: false,
                dependencies: None,
                optional_dependencies: None,
                transitive_peer_dependencies: None,
            });
        }
        self.with_depth(|this| {
            let mut v7 = V7Builder::default();
            while !this.at_mapping_end()? {
                let key = this.string_raw()?.to_owned();
                match key.as_str() {
                    "optional" => {
                        if v7.optional.is_some() {
                            return Err(syntax("duplicate field `optional`"));
                        }
                        v7.optional = Some(this.bool_value()?);
                    }
                    "dependencies" => set_opt(
                        &mut v7.dependencies,
                        if this.is_next_null()? {
                            None
                        } else {
                            Some(this.parse_string_map()?)
                        },
                        "dependencies",
                    )?,
                    "optionalDependencies" => set_opt(
                        &mut v7.optional_dependencies,
                        if this.is_next_null()? {
                            None
                        } else {
                            Some(this.parse_string_map()?)
                        },
                        "optionalDependencies",
                    )?,
                    "transitivePeerDependencies" => set_opt(
                        &mut v7.transitive_peer_dependencies,
                        if this.is_next_null()? {
                            None
                        } else {
                            Some(this.parse_string_seq()?)
                        },
                        "transitivePeerDependencies",
                    )?,
                    _ => this.skip_node()?,
                }
            }
            Ok(v7.build())
        })
    }

    fn parse_package_snapshot(&mut self) -> PResult<PackageSnapshot> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.parse_package_snapshot();
        }
        if self.mapping_start_or_empty()? {
            return Err(syntax("missing field `resolution`"));
        }
        self.with_depth(|this| {
            let mut resolution: Option<PackageResolution> = None;
            let mut id: Option<Option<String>> = None;
            let mut name: Option<Option<String>> = None;
            let mut version: Option<Option<String>> = None;
            let mut patched: Option<Option<bool>> = None;
            let mut v7 = V7Builder::default();
            let mut other = Map::new();
            while !this.at_mapping_end()? {
                let key = this.string_raw()?.to_owned();
                match key.as_str() {
                    "resolution" => {
                        set_once(&mut resolution, this.parse_resolution()?, "resolution")?
                    }
                    "id" => set_opt(&mut id, this.opt_string()?, "id")?,
                    "name" => set_opt(&mut name, this.opt_string()?, "name")?,
                    "version" => set_opt(&mut version, this.opt_string()?, "version")?,
                    "patched" => set_opt(&mut patched, this.opt_bool()?, "patched")?,
                    "optional" => {
                        if v7.optional.is_some() {
                            return Err(syntax("duplicate field `optional`"));
                        }
                        v7.optional = Some(this.bool_value()?);
                    }
                    "dependencies" => set_opt(
                        &mut v7.dependencies,
                        if this.is_next_null()? {
                            None
                        } else {
                            Some(this.parse_string_map()?)
                        },
                        "dependencies",
                    )?,
                    "optionalDependencies" => set_opt(
                        &mut v7.optional_dependencies,
                        if this.is_next_null()? {
                            None
                        } else {
                            Some(this.parse_string_map()?)
                        },
                        "optionalDependencies",
                    )?,
                    "transitivePeerDependencies" => set_opt(
                        &mut v7.transitive_peer_dependencies,
                        if this.is_next_null()? {
                            None
                        } else {
                            Some(this.parse_string_seq()?)
                        },
                        "transitivePeerDependencies",
                    )?,
                    _ => {
                        let value = this.parse_value()?;
                        other.insert(key, value);
                    }
                }
            }
            Ok(PackageSnapshot {
                resolution: resolution.ok_or_else(|| syntax("missing field `resolution`"))?,
                id: id.flatten(),
                name: name.flatten(),
                version: version.flatten(),
                snapshot: v7.build(),
                patched: patched.flatten(),
                other,
            })
        })
    }

    fn parse_patched_dependencies(&mut self) -> PResult<Map<String, PatchFile>> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.parse_patched_dependencies();
        }
        let _tag = self.mapping_start()?;
        self.with_depth(|this| {
            let mut map = BTreeMap::new();
            while !this.at_mapping_end()? {
                let key = this.string_raw()?.to_owned();
                let patch = this.parse_patch_file()?;
                map.insert(key, patch);
            }
            Ok(map)
        })
    }

    fn parse_patch_file(&mut self) -> PResult<PatchFile> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.parse_patch_file();
        }
        match self.peek_event() {
            Some(Event::Scalar(..)) => Ok(PatchFile::Hash(self.string_raw()?.to_owned())),
            Some(Event::MappingStart(_)) => {
                let _tag = self.mapping_start()?;
                self.with_depth(|this| {
                    let mut path = None;
                    let mut hash = None;
                    while !this.at_mapping_end()? {
                        let key = this.string_raw()?.to_owned();
                        match key.as_str() {
                            "path" => {
                                if path.is_some() {
                                    return Err(syntax("duplicate field `path`"));
                                }
                                path = Some(this.string_raw()?.to_owned());
                            }
                            "hash" => {
                                if hash.is_some() {
                                    return Err(syntax("duplicate field `hash`"));
                                }
                                hash = Some(this.string_raw()?.to_owned());
                            }
                            _ => this.skip_node()?,
                        }
                    }
                    Ok(PatchFile::PathAndHash {
                        path: path.ok_or_else(|| syntax("missing field `path`"))?,
                        hash: hash.ok_or_else(|| syntax("missing field `hash`"))?,
                    })
                })
            }
            _ => Err(syntax("invalid patched dependency entry")),
        }
    }

    fn parse_catalogs(&mut self) -> PResult<Map<String, Map<String, Dependency>>> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.parse_catalogs();
        }
        let _tag = self.mapping_start()?;
        self.with_depth(|this| {
            let mut map = BTreeMap::new();
            while !this.at_mapping_end()? {
                let key = this.string_raw()?.to_owned();
                let catalog = this.parse_catalog_map()?;
                map.insert(key, catalog);
            }
            Ok(map)
        })
    }

    fn parse_catalog_map(&mut self) -> PResult<Map<String, Dependency>> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.parse_catalog_map();
        }
        if self.mapping_start_or_empty()? {
            return Ok(BTreeMap::new());
        }
        self.with_depth(|this| {
            let mut map = BTreeMap::new();
            while !this.at_mapping_end()? {
                let key = this.string_raw()?.to_owned();
                let dep = this.parse_dependency()?;
                map.insert(key, dep);
            }
            Ok(map)
        })
    }

    fn parse_settings(&mut self) -> PResult<LockfileSettings> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.parse_settings();
        }
        let _tag = self.mapping_start()?;
        self.with_depth(|this| {
            let mut auto_install_peers: Option<Option<bool>> = None;
            let mut exclude_links_from_lockfile: Option<Option<bool>> = None;
            let mut inject_workspace_packages: Option<Option<bool>> = None;
            let mut dedupe_peers: Option<Option<bool>> = None;
            let mut peers_suffix_max_length: Option<Option<u32>> = None;
            let mut other = Map::new();
            while !this.at_mapping_end()? {
                let key = this.string_raw()?.to_owned();
                match key.as_str() {
                    "autoInstallPeers" => set_opt(
                        &mut auto_install_peers,
                        this.opt_bool()?,
                        "autoInstallPeers",
                    )?,
                    "excludeLinksFromLockfile" => set_opt(
                        &mut exclude_links_from_lockfile,
                        this.opt_bool()?,
                        "excludeLinksFromLockfile",
                    )?,
                    "injectWorkspacePackages" => set_opt(
                        &mut inject_workspace_packages,
                        this.opt_bool()?,
                        "injectWorkspacePackages",
                    )?,
                    "dedupePeers" => set_opt(&mut dedupe_peers, this.opt_bool()?, "dedupePeers")?,
                    "peersSuffixMaxLength" => set_opt(
                        &mut peers_suffix_max_length,
                        this.opt_u32()?,
                        "peersSuffixMaxLength",
                    )?,
                    _ => {
                        let value = this.parse_value()?;
                        other.insert(key, value);
                    }
                }
            }
            Ok(LockfileSettings {
                auto_install_peers: auto_install_peers.flatten(),
                exclude_links_from_lockfile: exclude_links_from_lockfile.flatten(),
                inject_workspace_packages: inject_workspace_packages.flatten(),
                dedupe_peers: dedupe_peers.flatten(),
                peers_suffix_max_length: peers_suffix_max_length.flatten(),
                other,
            })
        })
    }

    fn parse_project_snapshot(&mut self) -> PResult<ProjectSnapshot> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.parse_project_snapshot();
        }
        if self.mapping_start_or_empty()? {
            return Ok(ProjectSnapshot::empty(false));
        }
        self.with_depth(|this| {
            let mut specifiers = DepField::Absent;
            let mut dependencies = DepField::Absent;
            let mut optional_dependencies = DepField::Absent;
            let mut dev_dependencies = DepField::Absent;
            let mut dependencies_meta: Option<Option<Map<String, DependenciesMeta>>> = None;
            let mut publish_directory: Option<Option<String>> = None;

            while !this.at_mapping_end()? {
                let key = this.string_raw()?.to_owned();
                match key.as_str() {
                    "specifiers" => {
                        if !matches!(specifiers, DepField::Absent) {
                            return Err(syntax("duplicate field `specifiers`"));
                        }
                        specifiers = this.read_dep_field(false)?;
                    }
                    "dependencies" => {
                        if !matches!(dependencies, DepField::Absent) {
                            return Err(syntax("duplicate field `dependencies`"));
                        }
                        dependencies = this.read_dep_field(true)?;
                    }
                    "optionalDependencies" => {
                        if !matches!(optional_dependencies, DepField::Absent) {
                            return Err(syntax("duplicate field `optionalDependencies`"));
                        }
                        optional_dependencies = this.read_dep_field(true)?;
                    }
                    "devDependencies" => {
                        if !matches!(dev_dependencies, DepField::Absent) {
                            return Err(syntax("duplicate field `devDependencies`"));
                        }
                        dev_dependencies = this.read_dep_field(true)?;
                    }
                    "dependenciesMeta" => set_opt(
                        &mut dependencies_meta,
                        if this.is_next_null()? {
                            None
                        } else {
                            Some(this.parse_dependencies_meta()?)
                        },
                        "dependenciesMeta",
                    )?,
                    "publishDirectory" => set_opt(
                        &mut publish_directory,
                        this.opt_string()?,
                        "publishDirectory",
                    )?,
                    _ => this.skip_node()?,
                }
            }

            let field_all_scalar = |field: &DepField| match field {
                DepField::Absent | DepField::Null => true,
                DepField::Map(entries) => entries
                    .iter()
                    .all(|(_, dep)| matches!(dep, RawDep::Scalar(_))),
                DepField::Other => false,
            };
            let field_all_structured = |field: &DepField| match field {
                DepField::Absent | DepField::Null => true,
                DepField::Map(entries) => entries
                    .iter()
                    .all(|(_, dep)| matches!(dep, RawDep::Structured(_))),
                DepField::Other => false,
            };
            let can_prev6 = field_all_scalar(&specifiers)
                && field_all_scalar(&dependencies)
                && field_all_scalar(&optional_dependencies)
                && field_all_scalar(&dev_dependencies);
            let can_v6 = field_all_structured(&dependencies)
                && field_all_structured(&optional_dependencies)
                && field_all_structured(&dev_dependencies);

            let into_strings = |field: DepField| -> Option<Map<String, String>> {
                match field {
                    DepField::Absent | DepField::Null | DepField::Other => None,
                    DepField::Map(entries) => Some(
                        entries
                            .into_iter()
                            .filter_map(|(key, dep)| match dep {
                                RawDep::Scalar(value) => Some((key, value)),
                                _ => None,
                            })
                            .collect(),
                    ),
                }
            };
            let into_structured = |field: DepField| -> PResult<Option<Map<String, Dependency>>> {
                match field {
                    DepField::Absent | DepField::Null | DepField::Other => Ok(None),
                    DepField::Map(entries) => {
                        let mut map = Map::new();
                        for (key, dep) in entries {
                            if let RawDep::Structured(dep) = dep
                                && map.insert(key, dep).is_some()
                            {
                                return Err(syntax("duplicate importer dependency key"));
                            }
                        }
                        Ok(Some(map))
                    }
                }
            };

            let dependencies_info = if can_prev6 {
                DependencyInfo::PreV6 {
                    specifiers: into_strings(specifiers),
                    dependencies: into_strings(dependencies),
                    optional_dependencies: into_strings(optional_dependencies),
                    dev_dependencies: into_strings(dev_dependencies),
                }
            } else if can_v6 {
                DependencyInfo::V6 {
                    dependencies: into_structured(dependencies)?,
                    optional_dependencies: into_structured(optional_dependencies)?,
                    dev_dependencies: into_structured(dev_dependencies)?,
                }
            } else {
                return Err(syntax("invalid importer dependency sections"));
            };
            Ok(ProjectSnapshot {
                dependencies: dependencies_info,
                dependencies_meta: dependencies_meta.flatten(),
                publish_directory: publish_directory.flatten(),
            })
        })
    }

    fn read_dep_field(&mut self, parse_structured: bool) -> PResult<DepField> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.read_dep_field(parse_structured);
        }
        match self.peek_event() {
            Some(Event::Scalar(..)) => {
                let (value, style, tag) = self.scalar()?;
                if style == ScalarStyle::Plain
                    && is_yaml_null(value)
                    && matches!(tag, TagKind::None | TagKind::Null)
                {
                    return Ok(DepField::Null);
                }
                Err(syntax("expected a mapping"))
            }
            Some(Event::MappingStart(_)) => {
                let _tag = self.mapping_start()?;
                self.with_depth(|this| {
                    let mut entries = Vec::new();
                    while !this.at_mapping_end()? {
                        let key = this.string_raw()?.to_owned();
                        let dep = match this.peek_event() {
                            Some(Event::Scalar(..)) => {
                                RawDep::Scalar(this.string_raw()?.to_owned())
                            }
                            Some(Event::Alias(_)) => {
                                let mut alias = this
                                    .try_alias()?
                                    .ok_or_else(|| syntax("expected alias event"))?;
                                match alias.peek_event() {
                                    Some(Event::Scalar(..)) => {
                                        RawDep::Scalar(alias.string_raw()?.to_owned())
                                    }
                                    Some(Event::MappingStart(_)) if parse_structured => {
                                        RawDep::Structured(alias.parse_dependency()?)
                                    }
                                    _ => {
                                        alias.skip_node()?;
                                        RawDep::Invalid
                                    }
                                }
                            }
                            Some(Event::MappingStart(_)) if parse_structured => {
                                RawDep::Structured(this.parse_dependency()?)
                            }
                            Some(Event::MappingStart(_)) => {
                                this.skip_node()?;
                                RawDep::Invalid
                            }
                            Some(_) => {
                                this.skip_node()?;
                                RawDep::Invalid
                            }
                            None => return Err(syntax("unexpected end of document")),
                        };
                        entries.push((key, dep));
                    }
                    Ok(DepField::Map(entries))
                })
            }
            Some(_) => {
                self.skip_node()?;
                Ok(DepField::Other)
            }
            None => Err(syntax("unexpected end of document")),
        }
    }

    fn parse_importers(&mut self) -> PResult<BTreeMap<String, ProjectSnapshot>> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.parse_importers();
        }
        if self.mapping_start_or_empty()? {
            return Ok(BTreeMap::new());
        }
        self.with_depth(|this| {
            let mut map = BTreeMap::new();
            while !this.at_mapping_end()? {
                let key = this.string_raw()?.to_owned();
                let importer = this.parse_project_snapshot()?;
                map.insert(key, importer);
            }
            Ok(map)
        })
    }

    fn parse_packages(&mut self) -> PResult<Packages> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.parse_packages();
        }
        if self.mapping_start_or_empty()? {
            return Ok(BTreeMap::new());
        }
        self.with_depth(|this| {
            let mut map = BTreeMap::new();
            while !this.at_mapping_end()? {
                let key = this.string_raw()?.to_owned();
                let package = this.parse_package_snapshot()?;
                map.insert(key, package);
            }
            Ok(map)
        })
    }

    fn parse_snapshots(&mut self) -> PResult<Snapshots> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.parse_snapshots();
        }
        if self.mapping_start_or_empty()? {
            return Ok(BTreeMap::new());
        }
        self.with_depth(|this| {
            let mut map = BTreeMap::new();
            while !this.at_mapping_end()? {
                let key = this.string_raw()?.to_owned();
                let snapshot = this.parse_snapshot_v7()?;
                map.insert(key, snapshot);
            }
            Ok(map)
        })
    }

    fn parse_root_dependency_map(&mut self) -> PResult<Map<String, RootDependency>> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.parse_root_dependency_map();
        }
        let _tag = self.mapping_start()?;
        self.with_depth(|this| {
            let mut map = BTreeMap::new();
            while !this.at_mapping_end()? {
                let key = this.string_raw()?.to_owned();
                let value = this.parse_root_dependency()?;
                map.insert(key, value);
            }
            Ok(map)
        })
    }

    fn parse_lockfile_version(&mut self) -> PResult<LockfileVersion> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.parse_lockfile_version();
        }
        let (value, style, _tag) = self.scalar()?;
        match style {
            ScalarStyle::Plain => match value.parse::<f32>() {
                Ok(num) => Ok(LockfileVersion::from(num)),
                Err(_) => Ok(LockfileVersion::from(value.to_owned())),
            },
            _ => Ok(LockfileVersion {
                version: value.to_owned(),
                format: VersionFormat::String,
            }),
        }
    }

    fn parse_value(&mut self) -> PResult<Value> {
        self.parse_value_depth(0, false)
    }

    fn parse_tagged_value(&mut self) -> PResult<Value> {
        self.parse_value_depth(0, true)
    }

    fn parse_value_depth(&mut self, depth: usize, allow_tagged: bool) -> PResult<Value> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.parse_value_depth(depth + 1, allow_tagged);
        }
        if depth >= MAX_DEPTH {
            return Err(syntax("nesting exceeds the supported depth"));
        }
        let Some(event) = self.peek_event() else {
            return Err(syntax("unexpected end of document"));
        };
        match event {
            Event::Scalar(value, style, tag) => {
                let value = value.as_ref();
                let style = *style;
                let tag_idx = *tag;
                let raw_tag = if tag_idx == scanner::NO_TAG {
                    None
                } else {
                    self.doc.tags.get(tag_idx as usize).copied()
                };
                let tag_kind = classify_tag(raw_tag);
                self.pos += 1;
                scalar_to_value(value, style, tag_kind, raw_tag, allow_tagged)
            }
            Event::SequenceStart(tag) => {
                let tag_idx = *tag;
                let raw_tag = if tag_idx == scanner::NO_TAG {
                    None
                } else {
                    self.doc.tags.get(tag_idx as usize).copied()
                };
                let _tag = self.sequence_start()?;
                let mut seq = Vec::new();
                while !self.at_sequence_end()? {
                    seq.push(self.parse_value_depth(depth + 1, allow_tagged)?);
                }
                let value = Value::Sequence(seq);
                wrap_value_tag(value, raw_tag, allow_tagged)
            }
            Event::MappingStart(tag) => {
                let tag_idx = *tag;
                let raw_tag = if tag_idx == scanner::NO_TAG {
                    None
                } else {
                    self.doc.tags.get(tag_idx as usize).copied()
                };
                let _tag = self.mapping_start()?;
                let mut mapping = Mapping::new();
                while !self.at_mapping_end()? {
                    let key = self.parse_value_depth(depth + 1, allow_tagged)?;
                    let value = self.parse_value_depth(depth + 1, allow_tagged)?;
                    if mapping.contains_key(&key) {
                        return Err(syntax("duplicate mapping key in YAML value"));
                    }
                    mapping.insert(key, value);
                }
                let value = Value::Mapping(mapping);
                wrap_value_tag(value, raw_tag, allow_tagged)
            }
            Event::Alias(_) => unreachable!(),
            Event::SequenceEnd | Event::MappingEnd => {
                Err(syntax("unexpected container end in YAML value"))
            }
        }
    }
}

fn wrap_value_tag(value: Value, raw_tag: Option<&str>, allow_tagged: bool) -> PResult<Value> {
    let kind = classify_tag(raw_tag);
    match kind {
        TagKind::None | TagKind::Map | TagKind::Seq => Ok(value),
        TagKind::Str | TagKind::Int | TagKind::Float | TagKind::Bool | TagKind::Null => Ok(value),
        TagKind::Custom => {
            if !allow_tagged {
                return Err(syntax("custom tags are not supported in legacy lockfiles"));
            }
            let raw = raw_tag.ok_or_else(|| syntax("missing custom tag"))?;
            Ok(Value::Tagged(Box::new(TaggedValue {
                tag: Tag::new(raw),
                value,
            })))
        }
    }
}

fn scalar_to_value(
    value: &str,
    style: ScalarStyle,
    tag: TagKind,
    raw_tag: Option<&str>,
    allow_tagged: bool,
) -> PResult<Value> {
    match tag {
        TagKind::Custom => {
            if !allow_tagged {
                return Err(syntax("custom tags are not supported in legacy lockfiles"));
            }
            let raw = raw_tag.ok_or_else(|| syntax("missing custom tag"))?;
            let inner = scalar_to_value(value, style, TagKind::None, None, allow_tagged)?;
            Ok(Value::Tagged(Box::new(TaggedValue {
                tag: Tag::new(raw),
                value: inner,
            })))
        }
        TagKind::Bool => {
            let bool_value = parse_bool(value).ok_or_else(|| syntax("expected a boolean"))?;
            Ok(Value::Bool(bool_value))
        }
        TagKind::Int => {
            let number = number_from_scalar(value).ok_or_else(|| syntax("expected an integer"))?;
            Ok(Value::Number(number))
        }
        TagKind::Float => {
            let float = parse_f64(value).ok_or_else(|| syntax("expected a float"))?;
            Ok(Value::Number(Number::from(float)))
        }
        TagKind::Null => {
            if !is_yaml_null(value) {
                return Err(syntax("expected null"));
            }
            Ok(Value::Null)
        }
        TagKind::Str | TagKind::Map | TagKind::Seq => Ok(Value::String(value.to_owned())),
        TagKind::None => {
            if style != ScalarStyle::Plain {
                return Ok(Value::String(value.to_owned()));
            }
            if is_yaml_null(value) {
                return Ok(Value::Null);
            }
            if let Some(bool_value) = parse_bool(value) {
                return Ok(Value::Bool(bool_value));
            }
            if let Some(number) = number_from_scalar(value) {
                return Ok(Value::Number(number));
            }
            if integer_overflows_64(value) {
                return Err(syntax("integer out of range"));
            }
            if !digits_but_not_number(value)
                && let Some(float) = parse_f64(value)
            {
                return Ok(Value::Number(Number::from(float)));
            }
            Ok(Value::String(value.to_owned()))
        }
    }
}

fn set_once<T>(slot: &mut Option<T>, value: T, name: &str) -> PResult<()> {
    if slot.replace(value).is_some() {
        return Err(syntax(format!("duplicate field `{name}`")));
    }
    Ok(())
}

fn set_opt<T>(slot: &mut Option<Option<T>>, value: Option<T>, name: &str) -> PResult<()> {
    if slot.replace(value).is_some() {
        return Err(syntax(format!("duplicate field `{name}`")));
    }
    Ok(())
}

#[derive(Default)]
struct V7Builder {
    optional: Option<bool>,
    dependencies: Option<Option<Map<String, String>>>,
    optional_dependencies: Option<Option<Map<String, String>>>,
    transitive_peer_dependencies: Option<Option<Vec<String>>>,
}

impl V7Builder {
    fn build(self) -> PackageSnapshotV7 {
        PackageSnapshotV7 {
            optional: self.optional.unwrap_or_default(),
            dependencies: self.dependencies.flatten(),
            optional_dependencies: self.optional_dependencies.flatten(),
            transitive_peer_dependencies: self.transitive_peer_dependencies.flatten(),
        }
    }
}

const PARALLEL_PARSE_MIN_BYTES: usize = 64 * 1024;
const CHUNKED_FRAGMENT_MIN_BYTES: usize = 256 * 1024;

enum RootField {
    LockfileVersion(LockfileVersion),
    Settings(Option<LockfileSettings>),
    Catalogs(Option<Map<String, Map<String, Dependency>>>),
    PnpmfileChecksum(Option<String>),
    NeverBuiltDependencies(Option<Vec<String>>),
    OnlyBuiltDependencies(Option<Vec<String>>),
    IgnoredOptionalDependencies(Option<Vec<String>>),
    Overrides(Option<Map<String, String>>),
    PackageExtensionsChecksum(Option<String>),
    PatchedDependencies(Option<Map<String, PatchFile>>),
    Specifiers(Option<Map<String, String>>),
    Dependencies(Option<Map<String, RootDependency>>),
    OptionalDependencies(Option<Map<String, RootDependency>>),
    DevDependencies(Option<Map<String, RootDependency>>),
    DependenciesMeta(Option<Map<String, DependenciesMeta>>),
    Importers(BTreeMap<String, ProjectSnapshot>),
    Packages(Option<Packages>),
    Snapshots(Option<Snapshots>),
    Time(Option<Map<String, String>>),
    Unknown,
}

#[derive(Default)]
struct LockfileBuilder {
    lockfile_version: Option<LockfileVersion>,
    settings: Option<Option<LockfileSettings>>,
    catalogs: Option<Option<Map<String, Map<String, Dependency>>>>,
    pnpmfile_checksum: Option<Option<String>>,
    never_built_dependencies: Option<Option<Vec<String>>>,
    only_built_dependencies: Option<Option<Vec<String>>>,
    ignored_optional_dependencies: Option<Option<Vec<String>>>,
    overrides: Option<Option<Map<String, String>>>,
    package_extensions_checksum: Option<Option<String>>,
    patched_dependencies: Option<Option<Map<String, PatchFile>>>,
    specifiers: Option<Option<Map<String, String>>>,
    dependencies: Option<Option<Map<String, RootDependency>>>,
    optional_dependencies: Option<Option<Map<String, RootDependency>>>,
    dev_dependencies: Option<Option<Map<String, RootDependency>>>,
    root_dependencies_meta: Option<Option<Map<String, DependenciesMeta>>>,
    importers: Option<BTreeMap<String, ProjectSnapshot>>,
    packages: Option<Option<Packages>>,
    snapshots: Option<Option<Snapshots>>,
    time: Option<Option<Map<String, String>>>,
}

impl LockfileBuilder {
    fn apply(&mut self, field: RootField) -> PResult<()> {
        match field {
            RootField::LockfileVersion(value) => {
                set_once(&mut self.lockfile_version, value, "lockfileVersion")?
            }
            RootField::Settings(value) => set_opt(&mut self.settings, value, "settings")?,
            RootField::Catalogs(value) => set_opt(&mut self.catalogs, value, "catalogs")?,
            RootField::PnpmfileChecksum(value) => {
                set_opt(&mut self.pnpmfile_checksum, value, "pnpmfileChecksum")?
            }
            RootField::NeverBuiltDependencies(value) => set_opt(
                &mut self.never_built_dependencies,
                value,
                "neverBuiltDependencies",
            )?,
            RootField::OnlyBuiltDependencies(value) => set_opt(
                &mut self.only_built_dependencies,
                value,
                "onlyBuiltDependencies",
            )?,
            RootField::IgnoredOptionalDependencies(value) => set_opt(
                &mut self.ignored_optional_dependencies,
                value,
                "ignoredOptionalDependencies",
            )?,
            RootField::Overrides(value) => set_opt(&mut self.overrides, value, "overrides")?,
            RootField::PackageExtensionsChecksum(value) => set_opt(
                &mut self.package_extensions_checksum,
                value,
                "packageExtensionsChecksum",
            )?,
            RootField::PatchedDependencies(value) => {
                set_opt(&mut self.patched_dependencies, value, "patchedDependencies")?
            }
            RootField::Specifiers(value) => set_opt(&mut self.specifiers, value, "specifiers")?,
            RootField::Dependencies(value) => {
                set_opt(&mut self.dependencies, value, "dependencies")?
            }
            RootField::OptionalDependencies(value) => set_opt(
                &mut self.optional_dependencies,
                value,
                "optionalDependencies",
            )?,
            RootField::DevDependencies(value) => {
                set_opt(&mut self.dev_dependencies, value, "devDependencies")?
            }
            RootField::DependenciesMeta(value) => {
                set_opt(&mut self.root_dependencies_meta, value, "dependenciesMeta")?
            }
            RootField::Importers(value) => {
                if self.importers.is_some() {
                    return Err(syntax("duplicate field `importers`"));
                }
                self.importers = Some(value);
            }
            RootField::Packages(value) => set_opt(&mut self.packages, value, "packages")?,
            RootField::Snapshots(value) => set_opt(&mut self.snapshots, value, "snapshots")?,
            RootField::Time(value) => set_opt(&mut self.time, value, "time")?,
            RootField::Unknown => {}
        }
        Ok(())
    }

    fn finish(self, leading_documents: Vec<Value>) -> PResult<PnpmLockfile> {
        let lockfile_version = self
            .lockfile_version
            .ok_or_else(|| syntax("missing field `lockfileVersion`"))?;
        let mut lockfile = PnpmLockfile {
            lockfile_version,
            cached_version: Default::default(),
            leading_documents,
            settings: self.settings.flatten(),
            catalogs: self.catalogs.flatten(),
            pnpmfile_checksum: self.pnpmfile_checksum.flatten(),
            never_built_dependencies: self.never_built_dependencies.flatten(),
            only_built_dependencies: self.only_built_dependencies.flatten(),
            ignored_optional_dependencies: self.ignored_optional_dependencies.flatten(),
            overrides: self.overrides.flatten(),
            package_extensions_checksum: self.package_extensions_checksum.flatten(),
            patched_dependencies: self.patched_dependencies.flatten(),
            specifiers: self.specifiers.flatten(),
            dependencies: self.dependencies.flatten(),
            optional_dependencies: self.optional_dependencies.flatten(),
            dev_dependencies: self.dev_dependencies.flatten(),
            root_dependencies_meta: self.root_dependencies_meta.flatten(),
            importers: self.importers.unwrap_or_default(),
            packages: self.packages.flatten(),
            snapshots: self.snapshots.flatten(),
            dependency_index: HashMap::default(),
            time: self.time.flatten(),
            format: Format::Suffixed,
        };
        lockfile.normalize_single_project_lockfile()?;
        lockfile.cached_version = lockfile.compute_version();
        lockfile.build_dependency_index();
        Ok(lockfile)
    }
}

fn decode_value_doc(doc: &Document<'_>) -> PResult<Value> {
    if doc.events.is_empty() {
        return Ok(Value::Null);
    }
    let mut reader = Reader::new(doc);
    let value = reader.parse_tagged_value()?;
    if !reader.at_end() {
        return Err(syntax("trailing content in leading document"));
    }
    Ok(value)
}

fn decode_fields_from_reader(reader: &mut Reader<'_, '_>) -> PResult<Vec<RootField>> {
    if let Some(mut alias) = reader.try_alias()? {
        return decode_fields_from_reader(&mut alias);
    }
    let _tag = reader.mapping_start()?;
    reader.with_depth(|this| {
        let mut fields = Vec::new();
        while !this.at_mapping_end()? {
            let key = this.string_raw()?.to_owned();
            fields.push(this.parse_root_entry(&key)?);
        }
        Ok(fields)
    })
}

fn decode_fields_from_text(text: &str) -> PResult<Vec<RootField>> {
    let docs = scanner::parse_documents(text).map_err(syntax)?;
    if docs.len() != 1 || docs[0].events.is_empty() {
        return Err(syntax("invalid top-level lockfile fragment"));
    }
    let mut reader = Reader::new(&docs[0]);
    let fields = decode_fields_from_reader(&mut reader)?;
    if !reader.at_end() {
        return Err(syntax("trailing content in lockfile fragment"));
    }
    Ok(fields)
}

fn parse_chunk_field(text: &str) -> PResult<RootField> {
    let mut fields = decode_fields_from_text(text)?;
    if fields.len() != 1 {
        return Err(syntax("expected one field in lockfile chunk"));
    }
    Ok(fields.remove(0))
}

fn merge_chunk_fields(left: RootField, right: RootField) -> PResult<RootField> {
    match (left, right) {
        (RootField::Importers(mut left), RootField::Importers(right)) => {
            left.extend(right);
            Ok(RootField::Importers(left))
        }
        (RootField::Packages(Some(mut left)), RootField::Packages(Some(right))) => {
            left.extend(right);
            Ok(RootField::Packages(Some(left)))
        }
        (RootField::Packages(None), RootField::Packages(Some(right))) => {
            Ok(RootField::Packages(Some(right)))
        }
        (RootField::Packages(Some(left)), RootField::Packages(None)) => {
            Ok(RootField::Packages(Some(left)))
        }
        (RootField::Snapshots(Some(mut left)), RootField::Snapshots(Some(right))) => {
            left.extend(right);
            Ok(RootField::Snapshots(Some(left)))
        }
        (RootField::Snapshots(None), RootField::Snapshots(Some(right))) => {
            Ok(RootField::Snapshots(Some(right)))
        }
        (RootField::Snapshots(Some(left)), RootField::Snapshots(None)) => {
            Ok(RootField::Snapshots(Some(left)))
        }
        _ => Err(syntax("mismatched lockfile chunks")),
    }
}

fn parse_fragment_fields(fragment: &str) -> PResult<Vec<RootField>> {
    if fragment.len() >= CHUNKED_FRAGMENT_MIN_BYTES
        && let Some(chunks) =
            scanner::split_section_chunks(fragment, rayon::current_num_threads().max(2))
    {
        use rayon::prelude::*;
        let parsed = chunks
            .par_iter()
            .map(|chunk| parse_chunk_field(chunk))
            .collect::<PResult<Vec<_>>>();
        let mut iter = parsed?.into_iter();
        let mut merged = iter
            .next()
            .ok_or_else(|| syntax("missing lockfile chunk"))?;
        for field in iter {
            merged = merge_chunk_fields(merged, field)?;
        }
        return Ok(vec![merged]);
    }
    decode_fields_from_text(fragment)
}

fn parse_parallel_document(
    fragments: Vec<&str>,
    leading_documents: Vec<Value>,
) -> PResult<PnpmLockfile> {
    use rayon::prelude::*;
    let parsed = fragments
        .into_par_iter()
        .map(parse_fragment_fields)
        .collect::<PResult<Vec<Vec<RootField>>>>()?;
    let mut builder = LockfileBuilder::default();
    for fields in parsed {
        for field in fields {
            builder.apply(field)?;
        }
    }
    builder.finish(leading_documents)
}

fn parallel_fragments(text: &str) -> Option<Vec<&str>> {
    if text.len() < PARALLEL_PARSE_MIN_BYTES || text.contains('&') || text.contains('!') {
        return None;
    }
    scanner::split_top_level_fragments(text)
}

pub(super) fn parse(bytes: &[u8]) -> Result<PnpmLockfile, Error> {
    let text = std::str::from_utf8(bytes).map_err(|error| syntax(error.to_string()))?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut leading_documents = Vec::new();
    let mut pos = 0usize;
    let mut parallel_checked = false;
    loop {
        if pos >= text.len() {
            if leading_documents.is_empty() {
                return Err(syntax("missing field `lockfileVersion`"));
            }
            return Err(syntax("missing field `lockfileVersion`"));
        }
        if !parallel_checked {
            parallel_checked = true;
            if let Some(fragments) = parallel_fragments(&text[pos..]) {
                return parse_parallel_document(fragments, leading_documents);
            }
        }
        let Some((doc, next_pos)) = scanner::parse_document_at(text, pos).map_err(syntax)? else {
            return Err(syntax("missing field `lockfileVersion`"));
        };
        let has_more = scanner::has_remaining_document(text, next_pos);
        if !has_more {
            if doc.events.is_empty() {
                return Err(syntax("missing field `lockfileVersion`"));
            }
            let mut reader = Reader::new(&doc);
            let fields = decode_fields_from_reader(&mut reader)?;
            if !reader.at_end() {
                return Err(syntax("trailing content in pnpm lockfile document"));
            }
            let mut builder = LockfileBuilder::default();
            for field in fields {
                builder.apply(field)?;
            }
            return builder.finish(leading_documents);
        }
        leading_documents.push(decode_value_doc(&doc)?);
        pos = next_pos;
    }
}

impl<'ctx, 'a: 'ctx> Reader<'ctx, 'a> {
    fn parse_root_entry(&mut self, key: &str) -> PResult<RootField> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.parse_root_entry(key);
        }
        match key {
            "lockfileVersion" => Ok(RootField::LockfileVersion(self.parse_lockfile_version()?)),
            "settings" => Ok(RootField::Settings(if self.is_next_null()? {
                None
            } else {
                Some(self.parse_settings()?)
            })),
            "catalogs" => Ok(RootField::Catalogs(if self.is_next_null()? {
                None
            } else {
                Some(self.parse_catalogs()?)
            })),
            "pnpmfileChecksum" => Ok(RootField::PnpmfileChecksum(self.opt_string()?)),
            "neverBuiltDependencies" => {
                Ok(RootField::NeverBuiltDependencies(if self.is_next_null()? {
                    None
                } else {
                    Some(self.parse_string_seq()?)
                }))
            }
            "onlyBuiltDependencies" => {
                Ok(RootField::OnlyBuiltDependencies(if self.is_next_null()? {
                    None
                } else {
                    Some(self.parse_string_seq()?)
                }))
            }
            "ignoredOptionalDependencies" => Ok(RootField::IgnoredOptionalDependencies(
                if self.is_next_null()? {
                    None
                } else {
                    Some(self.parse_string_seq()?)
                },
            )),
            "overrides" => Ok(RootField::Overrides(self.parse_opt_string_map()?)),
            "packageExtensionsChecksum" => {
                Ok(RootField::PackageExtensionsChecksum(self.opt_string()?))
            }
            "patchedDependencies" => Ok(RootField::PatchedDependencies(if self.is_next_null()? {
                None
            } else {
                Some(self.parse_patched_dependencies()?)
            })),
            "specifiers" => Ok(RootField::Specifiers(self.parse_opt_string_map()?)),
            "dependencies" => Ok(RootField::Dependencies(self.parse_opt_root_dep_map()?)),
            "optionalDependencies" => Ok(RootField::OptionalDependencies(
                self.parse_opt_root_dep_map()?,
            )),
            "devDependencies" => Ok(RootField::DevDependencies(self.parse_opt_root_dep_map()?)),
            "dependenciesMeta" => Ok(RootField::DependenciesMeta(if self.is_next_null()? {
                None
            } else {
                Some(self.parse_dependencies_meta()?)
            })),
            "importers" => {
                if self.is_next_empty_scalar()? {
                    return Ok(RootField::Importers(BTreeMap::new()));
                }
                if self.is_next_null()? {
                    return Err(syntax("expected a mapping for `importers`"));
                }
                Ok(RootField::Importers(self.parse_importers()?))
            }
            "packages" => Ok(RootField::Packages(if self.is_next_null()? {
                None
            } else {
                Some(self.parse_packages()?)
            })),
            "snapshots" => Ok(RootField::Snapshots(if self.is_next_null()? {
                None
            } else {
                Some(self.parse_snapshots()?)
            })),
            "time" => Ok(RootField::Time(self.parse_opt_string_map()?)),
            _ => {
                self.skip_node()?;
                Ok(RootField::Unknown)
            }
        }
    }

    fn parse_opt_string_map(&mut self) -> PResult<Option<Map<String, String>>> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.parse_opt_string_map();
        }
        if let Some(Event::Scalar(value, style, tag)) = self.peek_event()
            && *style == ScalarStyle::Plain
            && is_yaml_null(value.as_ref())
            && matches!(self.tag_kind(*tag), TagKind::None | TagKind::Null)
        {
            self.pos += 1;
            return Ok(None);
        }
        Ok(Some(self.parse_string_map()?))
    }

    fn parse_opt_root_dep_map(&mut self) -> PResult<Option<Map<String, RootDependency>>> {
        if let Some(mut alias) = self.try_alias()? {
            return alias.parse_opt_root_dep_map();
        }
        if let Some(Event::Scalar(value, style, tag)) = self.peek_event()
            && *style == ScalarStyle::Plain
            && is_yaml_null(value.as_ref())
            && matches!(self.tag_kind(*tag), TagKind::None | TagKind::Null)
        {
            self.pos += 1;
            return Ok(None);
        }
        Ok(Some(self.parse_root_dependency_map()?))
    }

    fn is_next_null(&mut self) -> PResult<bool> {
        if let Some(Event::Alias(target)) = self.peek_event() {
            let target = *target;
            self.bump_alias_count()?;
            if self.depth + 1 >= MAX_DEPTH {
                return Err(syntax("alias expansion limit exceeded"));
            }
            let mut probe = Reader {
                doc: self.doc,
                pos: target,
                jumpcount: Rc::clone(&self.jumpcount),
                depth: self.depth + 1,
            };
            if probe.is_next_null()? {
                self.pos += 1;
                return Ok(true);
            }
            return Ok(false);
        }
        let Some(Event::Scalar(value, style, tag)) = self.peek_event() else {
            return Ok(false);
        };
        if *style != ScalarStyle::Plain {
            return Ok(false);
        }
        let tag_kind = self.tag_kind(*tag);
        if matches!(tag_kind, TagKind::None | TagKind::Null) && is_yaml_null(value.as_ref()) {
            self.pos += 1;
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use proptest::prelude::*;
    use serde_yaml_ng::Value;

    use super::*;
    use crate::Lockfile;

    fn parse(yaml: &str) -> PnpmLockfile {
        PnpmLockfile::from_bytes(yaml.as_bytes()).expect("lockfile parses")
    }

    #[test]
    fn parses_v9_lockfile_structure() {
        let yaml = r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false
  dedupePeers: true
  peersSuffixMaxLength: 64
  futureSetting: {enabled: true}

catalogs:
  default:
    react:
      specifier: ^19.0.0
      version: 19.0.0

overrides:
  semver: 7.5.3

patchedDependencies:
  is-even@1.0.0:
    hash: abcdef123456
    path: patches/is-even@1.0.0.patch
  is-odd: legacyhashonly

importers:
  .:
    dependencies:
      express:
        specifier: 4.18.2
        version: 4.18.2
    devDependencies:
      turbo:
        specifier: canary
        version: 2.0.0
  apps/empty: {}
  apps/meta:
    dependencies:
      ui:
        specifier: workspace:*
        version: link:../../packages/ui
    dependenciesMeta:
      ui:
        injected: true
    publishDirectory: dist

packages:
  express@4.18.2:
    resolution: {integrity: sha512-aaa}
    engines: {node: '>= 0.10.0'}
    deprecated: use something else
    cpu: [x64, arm64]
  turbo@2.0.0:
    resolution: {integrity: sha512-bbb}
    version: 2.0.0-canary.1
    name: turbo
    optional: true

snapshots:
  express@4.18.2:
    dependencies:
      body-parser: 1.20.1
    transitivePeerDependencies:
      - supports-color
  turbo@2.0.0:
    optional: true
"#;
        let lockfile = parse(yaml);
        assert_eq!(lockfile.lockfile_version.version, "9.0");
        assert_eq!(
            lockfile.cached_version,
            super::super::SupportedLockfileVersion::V7AndV9
        );
        assert!(lockfile.format == Format::Suffixed);
        assert_eq!(lockfile.leading_documents.len(), 0);
        let settings = lockfile.settings.as_ref().unwrap();
        assert_eq!(settings.auto_install_peers, Some(true));
        assert_eq!(settings.dedupe_peers, Some(true));
        assert_eq!(settings.peers_suffix_max_length, Some(64));
        assert_eq!(
            settings.other.get("futureSetting"),
            Some(&Value::Mapping(
                [("enabled".into(), Value::Bool(true))]
                    .into_iter()
                    .collect()
            ))
        );
        assert_eq!(
            lockfile.catalogs.as_ref().unwrap()["default"]["react"].specifier,
            "^19.0.0"
        );
        assert_eq!(lockfile.overrides.as_ref().unwrap()["semver"], "7.5.3");
        assert_eq!(lockfile.patch_keys(), vec!["is-even@1.0.0", "is-odd"]);
        assert_eq!(
            lockfile.patches().unwrap(),
            vec![turbopath::RelativeUnixPathBuf::new("patches/is-even@1.0.0.patch").unwrap()]
        );
        assert_eq!(
            lockfile.resolve_package(".", "express", "4.18.2").unwrap(),
            Some(crate::Package {
                key: "express@4.18.2".into(),
                version: "4.18.2".into()
            })
        );
        assert_eq!(
            lockfile
                .resolve_package("apps/meta", "ui", "workspace:*")
                .unwrap(),
            None
        );
        let meta = lockfile.importers.get("apps/meta").unwrap();
        assert_eq!(meta.publish_directory.as_deref(), Some("dist"));
        assert_eq!(
            meta.dependencies_meta.as_ref().unwrap()["ui"].injected,
            Some(true)
        );
        let snapshots = lockfile.snapshots.as_ref().unwrap();
        assert_eq!(
            snapshots["express@4.18.2"].dependencies.as_ref().unwrap()["body-parser"],
            "1.20.1"
        );
        assert_eq!(
            snapshots["express@4.18.2"]
                .transitive_peer_dependencies
                .as_deref(),
            Some(&["supports-color".to_string()][..])
        );
        assert!(snapshots["turbo@2.0.0"].optional);
        assert_eq!(lockfile.dependency_index.len(), 2);
        let encoded = lockfile.encode().unwrap();
        let reparsed = PnpmLockfile::from_bytes(&encoded).unwrap();
        assert_eq!(reparsed.importers, lockfile.importers);
        assert_eq!(reparsed.packages, lockfile.packages);
        assert_eq!(reparsed.snapshots, lockfile.snapshots);
    }

    #[test]
    fn parses_v5_and_v6_importers() {
        let v5 = parse(
            "lockfileVersion: 5.4\nimporters:\n  .:\n    specifiers:\n      lodash: ^4.17.21\n    \
             dependencies:\n      lodash: 4.17.21\npackages:\n  /lodash/4.17.21:\n    resolution: \
             {integrity: sha512-ccc}\n",
        );
        assert_eq!(
            v5.cached_version,
            super::super::SupportedLockfileVersion::V5
        );
        let root = v5.importers.get(".").unwrap();
        match &root.dependencies {
            DependencyInfo::PreV6 {
                specifiers,
                dependencies,
                ..
            } => {
                assert_eq!(specifiers.as_ref().unwrap()["lodash"], "^4.17.21");
                assert_eq!(dependencies.as_ref().unwrap()["lodash"], "4.17.21");
            }
            _ => panic!("expected PreV6 importer shape"),
        }
        assert_eq!(
            v5.resolve_package(".", "lodash", "^4.17.21").unwrap(),
            Some(crate::Package {
                key: "/lodash/4.17.21".into(),
                version: "4.17.21".into()
            })
        );

        let v6 = parse(
            "lockfileVersion: '6.0'\nimporters:\n  .:\n    dependencies:\n      chalk:\n        \
             specifier: ^5.0.0\n        version: 5.3.0\npackages:\n  /chalk@5.3.0:\n    \
             resolution: {integrity: sha512-ddd}\n",
        );
        assert_eq!(
            v6.cached_version,
            super::super::SupportedLockfileVersion::V6
        );
        match &v6.importers.get(".").unwrap().dependencies {
            DependencyInfo::V6 { dependencies, .. } => {
                assert_eq!(dependencies.as_ref().unwrap()["chalk"].specifier, "^5.0.0");
            }
            _ => panic!("expected V6 importer shape"),
        }
        assert_eq!(
            v6.resolve_package(".", "chalk", "^5.0.0").unwrap(),
            Some(crate::Package {
                key: "/chalk@5.3.0".into(),
                version: "5.3.0".into()
            })
        );

        let mixed = parse(
            "lockfileVersion: 5.4\nimporters:\n  .:\n    specifiers:\n      foo: ^1\n    \
             dependencies:\n      foo:\n        specifier: ^1\n        version: 1.0.0\n",
        );
        match &mixed.importers.get(".").unwrap().dependencies {
            DependencyInfo::V6 { dependencies, .. } => {
                assert_eq!(dependencies.as_ref().unwrap()["foo"].version, "1.0.0");
            }
            _ => panic!("structured sections select the V6 shape"),
        }
    }

    #[test]
    fn normalizes_single_project_lockfiles() {
        let v5 = parse(
            "lockfileVersion: 5.4\nspecifiers:\n  is-odd: ^3.0.1\ndependencies:\n  is-odd: \
             3.0.1\npackages:\n  /is-odd/3.0.1:\n    resolution: {integrity: sha512-a}\n",
        );
        assert_eq!(v5.importers.keys().collect::<Vec<_>>(), vec!["."]);
        assert!(v5.specifiers.is_none());
        match &v5.importers["."].dependencies {
            DependencyInfo::PreV6 {
                specifiers,
                dependencies,
                ..
            } => {
                assert_eq!(specifiers.as_ref().unwrap()["is-odd"], "^3.0.1");
                assert_eq!(dependencies.as_ref().unwrap()["is-odd"], "3.0.1");
            }
            _ => panic!("expected PreV6 normalized importer"),
        }

        let v6 = parse(
            "lockfileVersion: '6.0'\ndependencies:\n  is-odd:\n    specifier: 3.0.1\n    version: \
             3.0.1\npackages:\n  /is-odd@3.0.1:\n    resolution: {integrity: sha512-a}\n",
        );
        match &v6.importers["."].dependencies {
            DependencyInfo::V6 { dependencies, .. } => {
                assert_eq!(dependencies.as_ref().unwrap()["is-odd"].version, "3.0.1");
            }
            _ => panic!("expected V6 normalized importer"),
        }

        let alongside = parse(
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\nspecifiers:\n  foo: \
             ^1.0.0\ndependencies:\n  foo: 1.0.0\n",
        );
        assert_eq!(alongside.importers.len(), 1);
        assert_eq!(alongside.specifiers.as_ref().unwrap()["foo"], "^1.0.0");
        assert_eq!(alongside.dependencies.as_ref().unwrap().len(), 1);

        let err =
            PnpmLockfile::from_bytes(b"lockfileVersion: '6.0'\ndependencies:\n  is-odd: 3.0.1\n")
                .unwrap_err();
        assert!(err.to_string().contains("`dependencies.is-odd`"), "{err}");
    }

    #[test]
    fn parses_environment_documents_and_aliases() {
        let yaml = "---\nlead: &a [one, two]\ncopy: *a\nquoted: 'quoted\n  ---\n  text'\nblock: \
                    |\n  text\n  ---\n---\nlockfileVersion: '9.0'\nimporters:\n  .: \
                    {}\npackages:\n  a@1.0.0:\n    resolution: &r {integrity: sha512-a}\n  \
                    b@1.0.0:\n    resolution: *r\n";
        let lockfile = parse(yaml);
        assert_eq!(lockfile.leading_documents.len(), 1);
        assert_eq!(
            lockfile.leading_documents[0]["copy"],
            Value::Sequence(vec![
                Value::String("one".into()),
                Value::String("two".into())
            ])
        );
        assert_eq!(
            lockfile.leading_documents[0]["quoted"],
            Value::String("quoted --- text".into())
        );
        assert_eq!(
            lockfile.leading_documents[0]["block"],
            Value::String("text\n---\n".into())
        );
        let packages = lockfile.packages.as_ref().unwrap();
        assert_eq!(
            packages["a@1.0.0"].resolution,
            packages["b@1.0.0"].resolution
        );
        let encoded = String::from_utf8(lockfile.encode().unwrap()).unwrap();
        assert!(encoded.contains("copy:\n- one\n- two"));
    }

    #[test]
    fn resolves_aliases_for_structured_fields() {
        let yaml = "lockfileVersion: '9.0'\nunknown:\n  p: &p\n    foo@1.0.0:\n      resolution: \
                    {integrity: sha512-a}\n  sn: &sn\n    foo@1.0.0: {}\n  im: &im\n    .:\n      \
                    dependencies:\n        foo:\n          specifier: 1.0.0\n          version: \
                    1.0.0\n  o: &o {foo: 1.2.3}\nimporters: *im\npackages: *p\nsnapshots: \
                    *sn\noverrides: *o\n";
        let lockfile = parse(yaml);
        assert_eq!(
            lockfile.resolve_package(".", "foo", "1.0.0").unwrap(),
            Some(crate::Package {
                key: "foo@1.0.0".into(),
                version: "1.0.0".into()
            })
        );
        assert_eq!(lockfile.overrides.as_ref().unwrap()["foo"], "1.2.3");
        assert!(
            lockfile
                .snapshots
                .as_ref()
                .unwrap()
                .contains_key("foo@1.0.0")
        );
    }

    #[test]
    fn preserves_unknown_fields_and_scalar_types() {
        let lockfile = parse(
            r#"lockfileVersion: '9.0'
someFutureRootField:
  nested: [1, two, false]
importers:
  .:
    someFutureImporterField: hello
packages:
  a@1.0.0:
    resolution: {integrity: sha512-a, futureResolutionField: x}
    someInt: 42
    someFloat: 1.5
    someBool: true
    someNull: ~
    leadingZeros: 0123
    hex: 0x2A
    someList: [1, 2.5, x]
    futureCustomField:
      deeply:
        nested: true
"#,
        );
        let package = &lockfile.packages.as_ref().unwrap()["a@1.0.0"];
        assert_eq!(
            package.resolution.other.get("futureResolutionField"),
            Some(&Value::String("x".into()))
        );
        assert_eq!(package.other["someInt"], Value::Number(42.into()));
        assert_eq!(package.other["someFloat"], Value::Number(1.5.into()));
        assert_eq!(package.other["someBool"], Value::Bool(true));
        assert_eq!(package.other["someNull"], Value::Null);
        assert_eq!(package.other["leadingZeros"], Value::String("0123".into()));
        assert_eq!(package.other["hex"], Value::Number(42.into()));
        assert_eq!(
            package.other["someList"],
            Value::Sequence(vec![
                Value::Number(1.into()),
                Value::Number(2.5.into()),
                Value::String("x".into())
            ])
        );
        assert_eq!(
            package.other["futureCustomField"]["deeply"]["nested"],
            Value::Bool(true)
        );
    }

    #[test]
    fn parses_block_scalars_with_yaml_folding() {
        let yaml = r#"lockfileVersion: '9.0'
importers:
  .: {}
packages:
  a@1.0.0:
    resolution: {integrity: sha512-a}
    folded: >-
      This package is deprecated. Use
      something else instead.

      Second paragraph here.
  b@1.0.0:
    resolution: {integrity: sha512-b}
    literal: |
      line one
      line two

      after a blank
        more indented kept verbatim
  c@1.0.0:
    resolution: {integrity: sha512-c}
    keep: |+
      kept

  d@1.0.0:
    resolution: {integrity: sha512-d}
    leading: |

      text
  e@1.0.0:
    resolution: {integrity: sha512-e}
    more_indented: >
      line
        indented
      normal
"#;
        let lockfile = parse(yaml);
        let packages = lockfile.packages.as_ref().unwrap();
        assert_eq!(
            packages["a@1.0.0"].other["folded"],
            Value::String(
                "This package is deprecated. Use something else instead.\nSecond paragraph here."
                    .into()
            )
        );
        assert_eq!(
            packages["b@1.0.0"].other["literal"],
            Value::String(
                "line one\nline two\n\nafter a blank\n  more indented kept verbatim\n".into()
            )
        );
        assert_eq!(
            packages["c@1.0.0"].other["keep"],
            Value::String("kept\n\n".into())
        );
        assert_eq!(
            packages["d@1.0.0"].other["leading"],
            Value::String("\ntext\n".into())
        );
        assert_eq!(
            packages["e@1.0.0"].other["more_indented"],
            Value::String("line\n  indented\nnormal\n".into())
        );
    }

    #[test]
    fn parses_explicit_keys_comments_and_scalar_forms() {
        let yaml = r#"# generated lockfile
lockfileVersion: '9.0' # version
importers:
  .: {} # root
  apps/web:
    dependencies:
      '@scope/pkg':
        specifier: '>=1.0.0'
        version: 1.0.0
    future: hello
overrides:
  ? some-really-long-override-name
  : 7.5.3
  quoted: "line\nnext\tA"
  single: 'it''s quoted'
  plain: one
    two

    three
settings:
  flow: {
    a: 1, # comment
    b: [x, y,]
  }
  nested:
    - - a
      - b
    - c: 1
      d:
        - e
packages:
  '@scope/pkg@1.0.0':
    resolution: {integrity: sha512-a, tarball: 'https://example.com/x, y.tgz'}
snapshots:
  '@scope/pkg@1.0.0': {}
  ? 'long-key@1.0.0(peer-a@2.0.0)'
  : dependencies:
      dep-a: 1.0.0
      dep-b: 2.0.0
"#;
        let lockfile = parse(yaml);
        let overrides = lockfile.overrides.as_ref().unwrap();
        assert_eq!(overrides["some-really-long-override-name"], "7.5.3");
        assert_eq!(overrides["quoted"], "line\nnext\tA");
        assert_eq!(overrides["single"], "it's quoted");
        assert_eq!(overrides["plain"], "one two\nthree");
        let settings = lockfile.settings.as_ref().unwrap();
        assert_eq!(
            settings.other["nested"],
            Value::Sequence(vec![
                Value::Sequence(vec![Value::String("a".into()), Value::String("b".into()),]),
                Value::Mapping(
                    [
                        ("c".into(), Value::Number(1.into())),
                        ("d".into(), Value::Sequence(vec![Value::String("e".into())])),
                    ]
                    .into_iter()
                    .collect()
                ),
            ])
        );
        assert_eq!(
            lockfile
                .resolve_package("apps/web", "@scope/pkg", ">=1.0.0")
                .unwrap(),
            Some(crate::Package {
                key: "@scope/pkg@1.0.0".into(),
                version: "1.0.0".into()
            })
        );
        assert!(
            lockfile.importers["apps/web"]
                .dependencies
                .all_dependency_names()
                .any(|name| name == "@scope/pkg")
        );
        assert_eq!(
            lockfile.snapshots.as_ref().unwrap()["long-key@1.0.0(peer-a@2.0.0)"]
                .dependencies
                .as_ref()
                .unwrap()["dep-a"],
            "1.0.0"
        );

        let crlf = yaml.replace('\n', "\r\n");
        assert_eq!(parse(&crlf), lockfile);

        let leading_unknown = parse(
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\nsettings:\n  x: {a: [1, {b: two}], c: \
             false}\n  y: {\n    a: 1,\n    b: [two,\n        three],\n  }\n  z: [one\n     two, \
             three]\n  o: {a: , b: [true, ~, 0x10]}\n",
        );
        let settings = leading_unknown.settings.as_ref().unwrap();
        assert_eq!(
            settings.other["x"],
            Value::Mapping(
                [
                    (
                        "a".into(),
                        Value::Sequence(vec![
                            Value::Number(1.into()),
                            Value::Mapping(
                                [("b".into(), Value::String("two".into()))]
                                    .into_iter()
                                    .collect()
                            ),
                        ])
                    ),
                    ("c".into(), Value::Bool(false)),
                ]
                .into_iter()
                .collect()
            )
        );
        assert_eq!(
            settings.other["y"],
            Value::Mapping(
                [
                    ("a".into(), Value::Number(1.into())),
                    (
                        "b".into(),
                        Value::Sequence(vec![
                            Value::String("two".into()),
                            Value::String("three".into()),
                        ])
                    ),
                ]
                .into_iter()
                .collect()
            )
        );
        assert_eq!(
            settings.other["z"],
            Value::Sequence(vec![
                Value::String("one two".into()),
                Value::String("three".into())
            ])
        );
        assert_eq!(settings.other["o"]["a"], Value::Null);
        assert_eq!(settings.other["o"]["b"][2], Value::Number(16.into()));
    }

    #[test]
    fn handles_duplicate_keys_and_errors() {
        let duplicate_map = parse(
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\npackages:\n  a@1.0.0:\n    resolution: \
             {integrity: sha512-a}\n  a@1.0.0:\n    resolution: {integrity: sha512-b}\n",
        );
        assert_eq!(
            duplicate_map.packages.as_ref().unwrap()["a@1.0.0"]
                .resolution
                .integrity
                .as_deref(),
            Some("sha512-b")
        );
        assert!(
            PnpmLockfile::from_bytes(
                b"lockfileVersion: '9.0'\nlockfileVersion: '9.0'\nimporters:\n  .: {}\n"
            )
            .is_err()
        );
        assert!(PnpmLockfile::from_bytes(b"lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      a:\n        specifier: 1\n        version: 1\n      a:\n        specifier: 2\n        version: 2\n").is_err());
        assert!(
            PnpmLockfile::from_bytes(
                b"lockfileVersion: '9.0'\nimporters:\n  .: {}\nsettings:\n  x: {a: 1, a: 2}\n"
            )
            .is_err()
        );
        assert!(
            PnpmLockfile::from_bytes(
                b"lockfileVersion: '9.0'\nimporters:\n  .: {}\noverrides:\n  foo: ~\n"
            )
            .is_ok()
        );
        assert!(
            PnpmLockfile::from_bytes(b"lockfileVersion: '9.0'\nimporters:\n  .: {}\nx: a: b\n")
                .is_err()
        );
    }

    #[test]
    fn preserves_utf8_bom_in_legacy_lockfiles() {
        let yaml = b"\xef\xbb\xbflockfileVersion: '9.0'\nimporters: {}\n";
        let lockfile = PnpmLockfile::from_bytes(yaml).expect("BOM-prefixed lockfile parses");
        assert!(lockfile.importers.is_empty());
    }

    #[test]
    fn accepts_flow_collections_in_block_positions() {
        let yaml = r#"lockfileVersion: '9.0'
importers: {}
packages:
  a@1.0.0:
    resolution: {integrity: sha512-a}
    future:
      - {enabled: true}
    separate:
      {enabled: true}
"#;
        let lockfile = parse(yaml);
        let package = &lockfile.packages.as_ref().unwrap()["a@1.0.0"];
        assert_eq!(package.other["future"][0]["enabled"], Value::Bool(true));
        assert_eq!(package.other["separate"]["enabled"], Value::Bool(true));

        let root_flow = parse("{lockfileVersion: '9.0', importers: {}}");
        assert!(root_flow.importers.is_empty());
    }

    #[test]
    fn preserves_blank_lines_beside_more_indented_folded_content() {
        let yaml = r#"lockfileVersion: '9.0'
importers: {}
packages:
  a@1.0.0:
    resolution: {integrity: sha512-a}
    deprecated: >
      first
       code

      last
    leading_blank: >
      first

       code
"#;
        let lockfile = parse(yaml);
        let package = &lockfile.packages.as_ref().unwrap()["a@1.0.0"];
        assert_eq!(
            package.other["deprecated"],
            Value::String("first\n code\n\nlast\n".into())
        );
        assert_eq!(
            package.other["leading_blank"],
            Value::String("first\n\n code\n".into())
        );
    }

    #[test]
    fn rejects_deep_property_only_continuations() {
        let mut yaml = String::from(
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\nsettings:\n  futureSetting: &a0\n",
        );
        for index in 1..600 {
            yaml.push_str(&" ".repeat(2 + index));
            yaml.push_str(&format!("&a{index}\n"));
        }
        let result = std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(move || PnpmLockfile::from_bytes(yaml.as_bytes()))
            .unwrap()
            .join()
            .unwrap();
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("nesting exceeds"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn many_leading_documents_do_not_rescan_remaining_stream() {
        let mut yaml = String::new();
        for _ in 0..150_000 {
            yaml.push_str("--- x\n");
        }
        for _ in 0..4096 {
            yaml.push_str("# ");
            yaml.push_str(&"c".repeat(60));
            yaml.push('\n');
        }
        yaml.push_str("---\nlockfileVersion: '9.0'\nimporters:\n  .: {}\n");
        let started = std::time::Instant::now();
        let lockfile = parse(&yaml);
        assert_eq!(lockfile.leading_documents.len(), 150_000);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "leading document parsing took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn rejects_deep_nesting_without_overflowing_small_stack() {
        let yaml = format!(
            "lockfileVersion: '9.0'\nimporters:\n  .: {{}}\nsettings:\n  futureSetting: {}{}\n",
            "[".repeat(50_000),
            "]".repeat(50_000)
        );
        let result = std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(move || PnpmLockfile::from_bytes(yaml.as_bytes()).map(|_| ()))
            .unwrap()
            .join()
            .unwrap();
        assert!(result.is_err());
    }

    #[test]
    fn parses_parallel_and_chunked_large_lockfiles() {
        let mut yaml = String::from(
            "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      dep-0:\n        \
             specifier: 1.0.0\n        version: 1.0.0\npackages:\n",
        );
        for i in 0..8000 {
            yaml.push_str(&format!(
                "  dep-{i}@1.0.0:\n    resolution: {{integrity: sha512-{i}}}\n"
            ));
        }
        yaml.push_str("  dep-0@1.0.0:\n    resolution: {integrity: sha512-last}\n");
        yaml.push_str("snapshots:\n");
        for i in 0..8000 {
            yaml.push_str(&format!(
                "  dep-{i}@1.0.0:\n    dependencies:\n      other-{i}: 1.0.0\n"
            ));
        }
        assert!(yaml.len() > CHUNKED_FRAGMENT_MIN_BYTES);
        let duplicate = parse(&yaml);
        assert_eq!(duplicate.packages.as_ref().unwrap().len(), 8000);
        assert_eq!(duplicate.snapshots.as_ref().unwrap().len(), 8000);
        assert_eq!(
            duplicate
                .resolve_package(".", "dep-0", "1.0.0")
                .unwrap()
                .unwrap()
                .key,
            "dep-0@1.0.0"
        );
        assert_eq!(
            duplicate.packages.as_ref().unwrap()["dep-0@1.0.0"]
                .resolution
                .integrity
                .as_deref(),
            Some("sha512-last")
        );
    }

    #[test]
    fn parses_repo_lockfile_with_environment_document() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("pnpm-lock.yaml");
        let bytes = std::fs::read(path).expect("repo lockfile readable");
        let lockfile = PnpmLockfile::from_bytes(&bytes).expect("repo lockfile parses");
        assert_eq!(lockfile.leading_documents.len(), 1);
        assert!(lockfile.importers.contains_key("."));
        let encoded = lockfile.encode().unwrap();
        let reparsed = PnpmLockfile::from_bytes(&encoded).unwrap();
        assert_eq!(reparsed.importers, lockfile.importers);
    }

    #[test]
    fn malformed_double_quoted_hex_escapes_are_rejected() {
        for escape in [
            "\\x0\u{00e9}",
            "\\u000\u{00e9}",
            "\\U0000000\u{00e9}",
            "\\u12g4",
            "\\x0",
            "\\u123",
            "\\U1234567",
        ] {
            let yaml = format!(
                "lockfileVersion: '9.0'\nimporters:\n  .: {{}}\nsettings:\n  future: \
                 \"{escape}\"\n"
            );
            let result = std::panic::catch_unwind(|| PnpmLockfile::from_bytes(yaml.as_bytes()));
            assert!(result.is_ok(), "panicked for malformed escape {escape:?}");
            assert!(
                result.unwrap().is_err(),
                "accepted malformed escape {escape:?}"
            );
        }
    }

    #[test]
    fn alias_expansion_limit_is_shared_across_the_document() {
        let mut yaml =
            String::from("lockfileVersion: '9.0'\nimporters:\n  .: {}\nsettings:\n  a0: &a0 [1]\n");
        for level in 1..=8 {
            yaml.push_str(&format!("  a{level}: &a{level} ["));
            for child in 0..4 {
                if child > 0 {
                    yaml.push(',');
                }
                yaml.push_str(&format!("*a{}", level - 1));
            }
            yaml.push_str("]\n");
        }
        let err = PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap_err();
        assert!(
            err.to_string().contains("alias expansion limit exceeded"),
            "{err}"
        );
    }

    #[test]
    fn long_flow_lines_with_many_quoted_scalars_parse() {
        let mut values = String::new();
        for index in 0..10_000 {
            if index > 0 {
                values.push(',');
            }
            values.push_str(&format!("\"v{index}\""));
        }
        let yaml = format!(
            "---\nvalues: [{values}]\n---\nlockfileVersion: '9.0'\nimporters:\n  .: {{}}\n"
        );
        let lockfile = parse(&yaml);
        assert_eq!(lockfile.leading_documents.len(), 1);
        let Value::Sequence(values) = &lockfile.leading_documents[0]["values"] else {
            panic!("expected a sequence");
        };
        assert_eq!(values.len(), 10_000);
    }

    fn arb_package_name() -> impl Strategy<Value = String> {
        "[a-z][a-z0-9-]{0,8}".prop_map(String::from)
    }

    fn arb_version() -> impl Strategy<Value = String> {
        (0u8..20, 0u8..20).prop_map(|(major, minor)| format!("{major}.{minor}.0"))
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 48, ..ProptestConfig::default() })]

        #[test]
        fn generated_lockfiles_parse_and_round_trip(
            version_index in 0usize..3,
            importer_name in "[a-z][a-z0-9/]{0,10}",
            dep_name in arb_package_name(),
            dep_version in arb_version(),
            extra_names in prop::collection::vec(arb_package_name(), 0..4),
            crlf in any::<bool>(),
        ) {
            let version = match version_index {
                0 => "5.4",
                1 => "'6.0'",
                _ => "'9.0'",
            };
            let key = match version_index {
                0 => format!("/{dep_name}/{dep_version}"),
                1 => format!("/{dep_name}@{dep_version}"),
                _ => format!("{dep_name}@{dep_version}"),
            };
            let importer = if importer_name == "." { "root".to_string() } else { importer_name.clone() };
            let mut yaml = format!("lockfileVersion: {version}\nimporters:\n  {importer}:\n");
            if version_index == 0 {
                yaml.push_str(&format!(
                    "    specifiers:\n      {dep_name}: ^{dep_version}\n    dependencies:\n      {dep_name}: {dep_version}\n"
                ));
            } else {
                yaml.push_str(&format!(
                    "    dependencies:\n      {dep_name}:\n        specifier: ^{dep_version}\n        version: {dep_version}\n"
                ));
            }
            yaml.push_str("packages:\n");
            yaml.push_str(&format!(
                "  '{key}':\n    resolution: {{integrity: sha512-test}}\n"
            ));
            for (index, extra) in extra_names.iter().enumerate() {
                let extra_key = if version_index == 0 {
                    format!("/{extra}/{index}.0.0")
                } else {
                    format!("/{extra}@{index}.0.0")
                };
                yaml.push_str(&format!(
                    "  '{extra_key}':\n    resolution: {{integrity: sha512-{index}}}\n"
                ));
            }
            if version_index == 2 {
                yaml.push_str(&format!("snapshots:\n  '{key}': {{}}\n"));
            }
            if crlf {
                yaml = yaml.replace('\n', "\r\n");
            }
            let lockfile = PnpmLockfile::from_bytes(yaml.as_bytes()).expect("generated lockfile parses");
            prop_assert_eq!(lockfile.importers.len(), 1);
            let expected_key = if version_index == 2 {
                key.trim_start_matches('/').to_string()
            } else {
                key.clone()
            };
            let resolved = lockfile
                .resolve_package(&importer, &dep_name, &format!("^{dep_version}"))
                .expect("resolution succeeds");
            if version_index == 0 || version_index == 1 {
                prop_assert_eq!(resolved.map(|package| package.key), Some(key));
            } else {
                prop_assert_eq!(resolved.map(|package| package.key), Some(expected_key));
            }
            let encoded = lockfile.encode().expect("encode succeeds");
            let reparsed = PnpmLockfile::from_bytes(&encoded).expect("round trip parses");
            prop_assert_eq!(reparsed.importers, lockfile.importers);
            prop_assert_eq!(reparsed.packages, lockfile.packages);
            prop_assert_eq!(reparsed.snapshots, lockfile.snapshots);
        }

        #[test]
        fn arbitrary_yaml_input_does_not_panic(bytes in prop::collection::vec(any::<u8>(), 0..512)) {
            let _ = PnpmLockfile::from_bytes(&bytes);
        }
    }
}
