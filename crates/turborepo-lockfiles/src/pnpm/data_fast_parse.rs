use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
};

use saphyr_parser::{Event, Parser, ScalarStyle, StrInput};
use serde_yaml_ng::{Mapping, Number, Value};

#[path = "data_scanner.rs"]
mod scanner;

use super::{
    DependenciesMeta, Dependency, DependencyInfo, LockfileSettings, Map, PackageResolution,
    PackageSnapshot, PackageSnapshotV7, Packages, PatchFile, PnpmLockfile, ProjectSnapshot,
    Snapshots,
};
use crate::pnpm::LockfileVersion;

struct Unsupported;

impl Unsupported {
    #[track_caller]
    fn here() -> Self {
        if tracing::enabled!(tracing::Level::DEBUG) {
            let loc = std::panic::Location::caller();
            tracing::debug!(
                "pnpm fast parse unsupported at {}:{}",
                loc.file(),
                loc.line()
            );
        }
        Unsupported
    }
}

type FResult<T> = Result<T, Unsupported>;

pub(super) fn parse(bytes: &[u8]) -> Option<PnpmLockfile> {
    let text = std::str::from_utf8(bytes).ok()?;
    if (text.starts_with("---\n") || text.starts_with("---\r\n"))
        && let Some((leading, main)) = text.match_indices("\n---").find_map(|(offset, _)| {
            let rest = &text[offset + 4..];
            let main = rest
                .strip_prefix('\n')
                .or_else(|| rest.strip_prefix("\r\n"))?;
            Some((&text[..offset + 1], main))
        })
    {
        let leading = serde_yaml_ng::from_str(leading).ok()?;
        let mut lockfile = parse_with_scanner(main)?;
        lockfile.leading_documents.push(leading);
        return Some(lockfile);
    }
    parse_with_scanner(text).or_else(|| parse_with_saphyr(text))
}

fn parse_with_scanner(text: &str) -> Option<PnpmLockfile> {
    if text.len() >= PARALLEL_PARSE_MIN_BYTES
        && let Some(lockfile) = parse_fragments_parallel(text)
    {
        return Some(lockfile);
    }
    let mut events = Events {
        source: Source::Lines(scanner::LineScanner::new(text)),
        peeked: None,
    };
    parse_lockfile(&mut events).ok()
}

const PARALLEL_PARSE_MIN_BYTES: usize = 64 * 1024;

fn split_top_level(text: &str) -> Option<Vec<&str>> {
    let bytes = text.as_bytes();
    let mut starts = Vec::new();
    let mut pos = 0;
    while pos < bytes.len() {
        match bytes[pos] {
            b' ' | b'\n' | b'\r' | b'#' => {}
            c if c.is_ascii_alphanumeric() || c == b'_' => starts.push(pos),
            _ => return None,
        }
        pos = match memchr::memchr(b'\n', &bytes[pos..]) {
            Some(i) => pos + i + 1,
            None => bytes.len(),
        };
    }
    if starts.len() < 2 {
        return None;
    }
    let mut fragments = Vec::with_capacity(starts.len());
    let mut begin = 0;
    for &start in &starts[1..] {
        fragments.push(&text[begin..start]);
        begin = start;
    }
    fragments.push(&text[begin..]);
    Some(fragments)
}

fn parse_fragments_parallel(text: &str) -> Option<PnpmLockfile> {
    use rayon::prelude::*;

    let fragments = split_top_level(text)?;
    let parsed = fragments
        .into_par_iter()
        .map(parse_fragment)
        .collect::<FResult<Vec<_>>>()
        .ok()?;

    let mut fields = TopLevelFields::default();
    for fragment_fields in parsed {
        fields.merge(fragment_fields).ok()?;
    }
    fields.into_lockfile().ok()
}

const CHUNKED_FRAGMENT_MIN_BYTES: usize = 256 * 1024;

fn parse_fragment(fragment: &str) -> FResult<TopLevelFields> {
    if fragment.len() >= CHUNKED_FRAGMENT_MIN_BYTES
        && let Some(fields) = parse_fragment_chunked(fragment, rayon::current_num_threads().max(2))
    {
        return Ok(fields);
    }
    let mut events = Events {
        source: Source::Lines(scanner::LineScanner::new(fragment)),
        peeked: None,
    };
    let mut fields = TopLevelFields::default();
    parse_root_mapping(&mut events, &mut fields)?;
    Ok(fields)
}

fn child_entry_starts(fragment: &str) -> Option<Vec<usize>> {
    let bytes = fragment.as_bytes();
    let mut starts = Vec::new();
    let mut pos = memchr::memchr(b'\n', bytes)? + 1;
    while pos < bytes.len() {
        let line_start = pos;
        pos = match memchr::memchr(b'\n', &bytes[pos..]) {
            Some(i) => pos + i + 1,
            None => bytes.len(),
        };
        match bytes[line_start] {
            b'\n' | b'\r' | b'#' => continue,
            b' ' => {}
            _ => return None,
        }
        if line_start + 1 >= bytes.len() {
            continue;
        }
        match bytes[line_start + 1] {
            b' ' => {}
            _ => return None,
        }
        let Some(&third) = bytes.get(line_start + 2) else {
            continue;
        };
        match third {
            b'\n' | b'\r' => continue,
            b' ' if starts.is_empty() => return None,
            b' ' => continue,
            b'?' if bytes.get(line_start + 3) == Some(&b' ') => starts.push(line_start),
            b':' if starts.is_empty() => return None,
            b':' => continue,
            c if c.is_ascii_alphanumeric()
                || matches!(c, b'_' | b'\'' | b'"' | b'@' | b'.' | b'/') =>
            {
                starts.push(line_start)
            }
            _ => return None,
        }
    }
    Some(starts)
}

fn parse_fragment_chunked(fragment: &str, chunk_count: usize) -> Option<TopLevelFields> {
    use rayon::prelude::*;

    let header_end = memchr::memchr(b'\n', fragment.as_bytes())? + 1;
    let header = &fragment[..header_end];
    if !matches!(header.trim_end(), "importers:" | "packages:" | "snapshots:") {
        return None;
    }
    let starts = child_entry_starts(fragment)?;
    if starts.len() < chunk_count * 2 {
        return None;
    }
    let target_bytes = fragment.len() / chunk_count;

    let mut chunk_bounds = vec![starts[0]];
    let mut chunk_begin = starts[0];
    for &start in &starts[1..] {
        if start - chunk_begin >= target_bytes {
            chunk_bounds.push(start);
            chunk_begin = start;
        }
    }
    chunk_bounds.push(fragment.len());

    let parsed = chunk_bounds
        .windows(2)
        .map(|w| (w[0], w[1]))
        .collect::<Vec<_>>()
        .into_par_iter()
        .map(|(begin, end)| {
            let doc = format!("{header}{}", &fragment[begin..end]);
            let mut events = Events {
                source: Source::Lines(scanner::LineScanner::new(&doc)),
                peeked: None,
            };
            let mut fields = TopLevelFields::default();
            parse_root_mapping(&mut events, &mut fields).map(|()| fields)
        })
        .collect::<FResult<Vec<_>>>()
        .ok()?;

    let mut merged = TopLevelFields::default();
    for chunk_fields in parsed {
        merged.union(chunk_fields).ok()?;
    }
    Some(merged)
}

fn parse_with_saphyr(text: &str) -> Option<PnpmLockfile> {
    let mut events = Events {
        source: Source::Saphyr(Box::new(Parser::new_from_str(text))),
        peeked: None,
    };
    parse_lockfile(&mut events).ok()
}

enum Source<'a> {
    Saphyr(Box<Parser<'a, StrInput<'a>>>),
    Lines(scanner::LineScanner<'a>),
}

struct Events<'a> {
    source: Source<'a>,
    peeked: Option<Event<'a>>,
}

impl<'a> Events<'a> {
    fn next(&mut self) -> FResult<Event<'a>> {
        if let Some(ev) = self.peeked.take() {
            return Ok(ev);
        }
        match &mut self.source {
            Source::Saphyr(parser) => match parser.next() {
                Some(Ok((ev, _span))) => Ok(ev),
                Some(Err(_)) | None => Err(Unsupported::here()),
            },
            Source::Lines(scanner) => scanner.next_event(),
        }
    }

    fn peek(&mut self) -> FResult<&Event<'a>> {
        if self.peeked.is_none() {
            self.peeked = Some(self.next()?);
        }
        self.peeked.as_ref().ok_or(Unsupported)
    }

    fn scalar_borrowed(&mut self) -> FResult<(Cow<'a, str>, ScalarStyle)> {
        match self.next()? {
            Event::Scalar(value, style, anchor_id, tag) => {
                if anchor_id != 0 || tag.is_some() {
                    return Err(Unsupported::here());
                }
                Ok((value, style))
            }
            _ => Err(Unsupported::here()),
        }
    }

    fn scalar(&mut self) -> FResult<(String, ScalarStyle)> {
        let (value, style) = self.scalar_borrowed()?;
        Ok((value.into_owned(), style))
    }

    fn string_borrowed(&mut self) -> FResult<Cow<'a, str>> {
        let (value, style) = self.scalar_borrowed()?;
        if style == ScalarStyle::Plain && is_yaml_null(&value) {
            return Err(Unsupported::here());
        }
        Ok(value)
    }

    fn string(&mut self) -> FResult<String> {
        Ok(self.string_borrowed()?.into_owned())
    }

    fn mapping_start(&mut self) -> FResult<()> {
        match self.next()? {
            Event::MappingStart(anchor_id, tag) if anchor_id == 0 && tag.is_none() => Ok(()),
            _ => Err(Unsupported::here()),
        }
    }

    fn at_mapping_end(&mut self) -> FResult<bool> {
        if matches!(self.peek()?, Event::MappingEnd) {
            self.next()?;
            return Ok(true);
        }
        Ok(false)
    }

    fn skip_node(&mut self) -> FResult<()> {
        let mut depth = 0usize;
        loop {
            match self.next()? {
                Event::Scalar(_, _, anchor_id, _) => {
                    if anchor_id != 0 {
                        return Err(Unsupported::here());
                    }
                    if depth == 0 {
                        return Ok(());
                    }
                }
                Event::SequenceStart(anchor_id, _) | Event::MappingStart(anchor_id, _) => {
                    if anchor_id != 0 {
                        return Err(Unsupported::here());
                    }
                    depth += 1;
                }
                Event::SequenceEnd | Event::MappingEnd => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(());
                    }
                }
                Event::Alias(_) => return Err(Unsupported::here()),
                _ => return Err(Unsupported::here()),
            }
        }
    }
}

fn is_yaml_null(scalar: &str) -> bool {
    matches!(scalar, "" | "null" | "Null" | "NULL" | "~")
}

fn parse_bool_scalar(value: &str, style: ScalarStyle) -> FResult<bool> {
    if style != ScalarStyle::Plain {
        return Err(Unsupported::here());
    }
    match value {
        "true" | "True" | "TRUE" => Ok(true),
        "false" | "False" | "FALSE" => Ok(false),
        _ => Err(Unsupported::here()),
    }
}

fn plain_scalar_to_value(value: String) -> FResult<Value> {
    if is_yaml_null(&value) {
        return Ok(Value::Null);
    }
    match value.as_str() {
        "true" | "True" | "TRUE" => return Ok(Value::Bool(true)),
        "false" | "False" | "FALSE" => return Ok(Value::Bool(false)),
        _ => {}
    }
    let bytes = value.as_bytes();
    let first = bytes[0];

    // Exotic prefixes serde parses as numbers: bail instead of matching its
    // radix handling.
    if value.starts_with('+')
        || value.starts_with("0x")
        || value.starts_with("0o")
        || value.starts_with("0b")
        || value.starts_with("-0x")
        || value.starts_with("-0o")
        || value.starts_with("-0b")
    {
        return Err(Unsupported::here());
    }
    if matches!(
        value.as_str(),
        ".inf" | ".Inf" | ".INF" | "-.inf" | "-.Inf" | "-.INF" | ".nan" | ".NaN" | ".NAN"
    ) {
        return Err(Unsupported::here());
    }

    let digits = if first == b'-' { &bytes[1..] } else { bytes };
    let all_digits = !digits.is_empty() && digits.iter().all(|b| b.is_ascii_digit());
    // YAML 1.2: leading zeros make it a string, not a number.
    let leading_zero_string = digits.len() > 1 && digits[0] == b'0';

    if all_digits && !leading_zero_string {
        if first == b'-' {
            if let Ok(int) = value.parse::<i64>() {
                return Ok(Value::Number(Number::from(int)));
            }
        } else if let Ok(int) = value.parse::<u64>() {
            return Ok(Value::Number(Number::from(int)));
        }
        // Out of 64-bit range: serde falls through to i128/u128 handling.
        return Err(Unsupported::here());
    }

    if !(all_digits && leading_zero_string)
        && let Ok(float) = value.parse::<f64>()
        && float.is_finite()
    {
        return Ok(Value::Number(Number::from(float)));
    }

    Ok(Value::String(value))
}

const MAX_VALUE_DEPTH: usize = 64;

fn parse_value(events: &mut Events, depth: usize) -> FResult<Value> {
    match events.next()? {
        Event::Scalar(value, style, anchor_id, tag) => {
            if anchor_id != 0 || tag.is_some() {
                return Err(Unsupported::here());
            }
            match style {
                ScalarStyle::Plain => plain_scalar_to_value(value.into_owned()),
                // Quoted and block scalars are always strings under serde's
                // untagged typing.
                _ => Ok(Value::String(value.into_owned())),
            }
        }
        Event::SequenceStart(anchor_id, tag) => {
            if anchor_id != 0 || tag.is_some() || depth >= MAX_VALUE_DEPTH {
                return Err(Unsupported::here());
            }
            let mut seq = Vec::new();
            while !matches!(events.peek()?, Event::SequenceEnd) {
                seq.push(parse_value(events, depth + 1)?);
            }
            events.next()?;
            Ok(Value::Sequence(seq))
        }
        Event::MappingStart(anchor_id, tag) => {
            if anchor_id != 0 || tag.is_some() || depth >= MAX_VALUE_DEPTH {
                return Err(Unsupported::here());
            }
            let mut mapping = Mapping::new();
            loop {
                if matches!(events.peek()?, Event::MappingEnd) {
                    events.next()?;
                    break;
                }
                let key = parse_value(events, depth + 1)?;
                let value = parse_value(events, depth + 1)?;
                // serde_yaml_ng errors on duplicate mapping keys when
                // deserializing a Value; mirror by falling back.
                if mapping.insert(key, value).is_some() {
                    return Err(Unsupported::here());
                }
            }
            Ok(Value::Mapping(mapping))
        }
        _ => Err(Unsupported::here()),
    }
}

fn parse_string_map(events: &mut Events) -> FResult<BTreeMap<String, String>> {
    events.mapping_start()?;
    let mut map = BTreeMap::new();
    while !events.at_mapping_end()? {
        let key = events.string()?;
        let value = events.string()?;
        if map.insert(key, value).is_some() {
            return Err(Unsupported::here());
        }
    }
    Ok(map)
}

fn parse_string_seq(events: &mut Events) -> FResult<Vec<String>> {
    match events.next()? {
        Event::SequenceStart(anchor_id, tag) if anchor_id == 0 && tag.is_none() => {}
        _ => return Err(Unsupported::here()),
    }
    let mut seq = Vec::new();
    while !matches!(events.peek()?, Event::SequenceEnd) {
        seq.push(events.string()?);
    }
    events.next()?;
    Ok(seq)
}

enum DepSection {
    Strings(BTreeMap<String, String>),
    Structured(BTreeMap<String, Dependency>),
    Empty,
}

fn parse_dep_section(events: &mut Events) -> FResult<DepSection> {
    events.mapping_start()?;
    if events.at_mapping_end()? {
        return Ok(DepSection::Empty);
    }
    let first_key = events.string()?;
    match events.peek()? {
        Event::Scalar(..) => {
            let mut map = BTreeMap::new();
            map.insert(first_key, events.string()?);
            while !events.at_mapping_end()? {
                let key = events.string()?;
                if map.insert(key, events.string()?).is_some() {
                    return Err(Unsupported::here());
                }
            }
            Ok(DepSection::Strings(map))
        }
        Event::MappingStart(..) => {
            let mut map = BTreeMap::new();
            map.insert(first_key, parse_dependency(events)?);
            while !events.at_mapping_end()? {
                let key = events.string()?;
                if map.insert(key, parse_dependency(events)?).is_some() {
                    return Err(Unsupported::here());
                }
            }
            Ok(DepSection::Structured(map))
        }
        _ => Err(Unsupported::here()),
    }
}

fn parse_dependency(events: &mut Events) -> FResult<Dependency> {
    events.mapping_start()?;
    let mut specifier = None;
    let mut version = None;
    while !events.at_mapping_end()? {
        let key = events.string_borrowed()?;
        match key.as_ref() {
            "specifier" => set_once(&mut specifier, events.string()?)?,
            "version" => set_once(&mut version, events.string()?)?,
            _ => events.skip_node()?,
        }
    }
    Ok(Dependency {
        specifier: specifier.ok_or_else(Unsupported::here)?,
        version: version.ok_or_else(Unsupported::here)?,
    })
}

fn set_once<T>(slot: &mut Option<T>, value: T) -> FResult<()> {
    // serde rejects duplicate struct fields.
    if slot.replace(value).is_some() {
        return Err(Unsupported::here());
    }
    Ok(())
}

fn parse_project_snapshot(events: &mut Events) -> FResult<ProjectSnapshot> {
    events.mapping_start()?;
    let mut specifiers = None;
    let mut dependencies = None;
    let mut optional_dependencies = None;
    let mut dev_dependencies = None;
    let mut dependencies_meta = None;
    let mut publish_directory = None;

    while !events.at_mapping_end()? {
        let key = events.string_borrowed()?;
        match key.as_ref() {
            "specifiers" => set_once(&mut specifiers, parse_string_map(events)?)?,
            "dependencies" => set_once(&mut dependencies, parse_dep_section(events)?)?,
            "optionalDependencies" => {
                set_once(&mut optional_dependencies, parse_dep_section(events)?)?
            }
            "devDependencies" => set_once(&mut dev_dependencies, parse_dep_section(events)?)?,
            "dependenciesMeta" => {
                set_once(&mut dependencies_meta, parse_dependencies_meta(events)?)?
            }
            "publishDirectory" => set_once(&mut publish_directory, events.string()?)?,
            _ => events.skip_node()?,
        }
    }

    // Mirror serde's untagged resolution order for DependencyInfo: PreV6 is
    // declared first, so it wins whenever every present section deserializes
    // as plain strings (including when all are absent or empty). A single
    // structured section forces V6; a conflict (structured + strings) fails
    // both variants under serde, so fall back.
    let any_structured = [&dependencies, &optional_dependencies, &dev_dependencies]
        .into_iter()
        .flatten()
        .any(|s| matches!(s, DepSection::Structured(_)));
    let any_strings = [&dependencies, &optional_dependencies, &dev_dependencies]
        .into_iter()
        .flatten()
        .any(|s| matches!(s, DepSection::Strings(_)));
    if any_structured && any_strings {
        return Err(Unsupported::here());
    }
    if any_structured && specifiers.is_some() {
        return Err(Unsupported::here());
    }

    let dependencies_info = if any_structured {
        DependencyInfo::V6 {
            dependencies: dependencies.map(into_structured).transpose()?,
            optional_dependencies: optional_dependencies.map(into_structured).transpose()?,
            dev_dependencies: dev_dependencies.map(into_structured).transpose()?,
        }
    } else {
        DependencyInfo::PreV6 {
            specifiers,
            dependencies: dependencies.map(into_strings).transpose()?,
            optional_dependencies: optional_dependencies.map(into_strings).transpose()?,
            dev_dependencies: dev_dependencies.map(into_strings).transpose()?,
        }
    };

    Ok(ProjectSnapshot {
        dependencies: dependencies_info,
        dependencies_meta,
        publish_directory,
    })
}

fn into_strings(section: DepSection) -> FResult<BTreeMap<String, String>> {
    match section {
        DepSection::Strings(map) => Ok(map),
        DepSection::Empty => Ok(BTreeMap::new()),
        DepSection::Structured(_) => Err(Unsupported::here()),
    }
}

fn into_structured(section: DepSection) -> FResult<BTreeMap<String, Dependency>> {
    match section {
        DepSection::Structured(map) => Ok(map),
        DepSection::Empty => Ok(BTreeMap::new()),
        DepSection::Strings(_) => Err(Unsupported::here()),
    }
}

fn parse_dependencies_meta(events: &mut Events) -> FResult<Map<String, DependenciesMeta>> {
    events.mapping_start()?;
    let mut map = BTreeMap::new();
    while !events.at_mapping_end()? {
        let key = events.string()?;
        events.mapping_start()?;
        let mut injected = None;
        let mut node = None;
        let mut patch = None;
        while !events.at_mapping_end()? {
            let field = events.string_borrowed()?;
            match field.as_ref() {
                "injected" => {
                    let (value, style) = events.scalar()?;
                    set_once(&mut injected, parse_bool_scalar(&value, style)?)?;
                }
                "node" => set_once(&mut node, events.string()?)?,
                "patch" => set_once(&mut patch, events.string()?)?,
                _ => events.skip_node()?,
            }
        }
        if map
            .insert(
                key,
                DependenciesMeta {
                    injected,
                    node,
                    patch,
                },
            )
            .is_some()
        {
            return Err(Unsupported::here());
        }
    }
    Ok(map)
}

fn parse_resolution(events: &mut Events) -> FResult<PackageResolution> {
    events.mapping_start()?;
    let mut type_field = None;
    let mut integrity = None;
    let mut tarball = None;
    let mut directory = None;
    let mut repo = None;
    let mut commit = None;
    let mut other = Map::new();
    while !events.at_mapping_end()? {
        let key = events.string_borrowed()?;
        match key.as_ref() {
            "type" => set_once(&mut type_field, events.string()?)?,
            "integrity" => set_once(&mut integrity, events.string()?)?,
            "tarball" => set_once(&mut tarball, events.string()?)?,
            "directory" => set_once(&mut directory, events.string()?)?,
            "repo" => set_once(&mut repo, events.string()?)?,
            "commit" => set_once(&mut commit, events.string()?)?,
            _ => {
                let value = parse_value(events, 0)?;
                if other.insert(key.into_owned(), value).is_some() {
                    return Err(Unsupported::here());
                }
            }
        }
    }
    Ok(PackageResolution {
        type_field,
        integrity,
        tarball,
        directory,
        repo,
        commit,
        other,
    })
}

struct SnapshotV7Fields {
    optional: Option<bool>,
    dependencies: Option<Map<String, String>>,
    optional_dependencies: Option<Map<String, String>>,
    transitive_peer_dependencies: Option<Vec<String>>,
}

impl SnapshotV7Fields {
    fn new() -> Self {
        Self {
            optional: None,
            dependencies: None,
            optional_dependencies: None,
            transitive_peer_dependencies: None,
        }
    }

    fn consume(&mut self, key: &str, events: &mut Events) -> FResult<bool> {
        match key {
            "optional" => {
                let (value, style) = events.scalar()?;
                set_once(&mut self.optional, parse_bool_scalar(&value, style)?)?;
            }
            "dependencies" => set_once(&mut self.dependencies, parse_string_map(events)?)?,
            "optionalDependencies" => {
                set_once(&mut self.optional_dependencies, parse_string_map(events)?)?
            }
            "transitivePeerDependencies" => set_once(
                &mut self.transitive_peer_dependencies,
                parse_string_seq(events)?,
            )?,
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn build(self) -> PackageSnapshotV7 {
        PackageSnapshotV7 {
            optional: self.optional.unwrap_or_default(),
            dependencies: self.dependencies,
            optional_dependencies: self.optional_dependencies,
            transitive_peer_dependencies: self.transitive_peer_dependencies,
        }
    }
}

fn parse_package_snapshot(events: &mut Events) -> FResult<PackageSnapshot> {
    events.mapping_start()?;
    let mut resolution = None;
    let mut id = None;
    let mut name = None;
    let mut version = None;
    let mut patched = None;
    let mut v7 = SnapshotV7Fields::new();
    let mut other = Map::new();

    while !events.at_mapping_end()? {
        let key = events.string_borrowed()?;
        match key.as_ref() {
            "resolution" => set_once(&mut resolution, parse_resolution(events)?)?,
            "id" => set_once(&mut id, events.string()?)?,
            "name" => set_once(&mut name, events.string()?)?,
            "version" => set_once(&mut version, events.string()?)?,
            "patched" => {
                let (value, style) = events.scalar()?;
                set_once(&mut patched, parse_bool_scalar(&value, style)?)?;
            }
            _ => {
                if !v7.consume(&key, events)? {
                    let value = parse_value(events, 0)?;
                    if other.insert(key.into_owned(), value).is_some() {
                        return Err(Unsupported::here());
                    }
                }
            }
        }
    }

    Ok(PackageSnapshot {
        resolution: resolution.ok_or_else(Unsupported::here)?,
        id,
        name,
        version,
        snapshot: v7.build(),
        patched,
        other,
    })
}

fn parse_snapshot_v7(events: &mut Events) -> FResult<PackageSnapshotV7> {
    events.mapping_start()?;
    let mut v7 = SnapshotV7Fields::new();
    while !events.at_mapping_end()? {
        let key = events.string()?;
        if !v7.consume(&key, events)? {
            events.skip_node()?;
        }
    }
    Ok(v7.build())
}

fn parse_packages(events: &mut Events) -> FResult<Packages> {
    events.mapping_start()?;
    let mut map = BTreeMap::new();
    while !events.at_mapping_end()? {
        let key = events.string()?;
        if map.insert(key, parse_package_snapshot(events)?).is_some() {
            return Err(Unsupported::here());
        }
    }
    Ok(map)
}

fn parse_snapshots(events: &mut Events) -> FResult<Snapshots> {
    events.mapping_start()?;
    let mut map = BTreeMap::new();
    while !events.at_mapping_end()? {
        let key = events.string()?;
        if map.insert(key, parse_snapshot_v7(events)?).is_some() {
            return Err(Unsupported::here());
        }
    }
    Ok(map)
}

fn parse_importers(events: &mut Events) -> FResult<BTreeMap<String, ProjectSnapshot>> {
    events.mapping_start()?;
    let mut map = BTreeMap::new();
    while !events.at_mapping_end()? {
        let key = events.string()?;
        if map.insert(key, parse_project_snapshot(events)?).is_some() {
            return Err(Unsupported::here());
        }
    }
    Ok(map)
}

fn parse_patched_dependencies(events: &mut Events) -> FResult<Map<String, PatchFile>> {
    events.mapping_start()?;
    let mut map = BTreeMap::new();
    while !events.at_mapping_end()? {
        let key = events.string()?;
        let patch = match events.peek()? {
            Event::Scalar(..) => PatchFile::Hash(events.string()?),
            Event::MappingStart(..) => {
                events.mapping_start()?;
                let mut path = None;
                let mut hash = None;
                while !events.at_mapping_end()? {
                    let field = events.string_borrowed()?;
                    match field.as_ref() {
                        "path" => set_once(&mut path, events.string()?)?,
                        "hash" => set_once(&mut hash, events.string()?)?,
                        _ => events.skip_node()?,
                    }
                }
                PatchFile::PathAndHash {
                    path: path.ok_or_else(Unsupported::here)?,
                    hash: hash.ok_or_else(Unsupported::here)?,
                }
            }
            _ => return Err(Unsupported::here()),
        };
        if map.insert(key, patch).is_some() {
            return Err(Unsupported::here());
        }
    }
    Ok(map)
}

fn parse_catalogs(events: &mut Events) -> FResult<Map<String, Map<String, Dependency>>> {
    events.mapping_start()?;
    let mut map = BTreeMap::new();
    while !events.at_mapping_end()? {
        let key = events.string()?;
        events.mapping_start()?;
        let mut catalog = BTreeMap::new();
        while !events.at_mapping_end()? {
            let name = events.string()?;
            if catalog.insert(name, parse_dependency(events)?).is_some() {
                return Err(Unsupported::here());
            }
        }
        if map.insert(key, catalog).is_some() {
            return Err(Unsupported::here());
        }
    }
    Ok(map)
}

fn parse_settings(events: &mut Events) -> FResult<LockfileSettings> {
    events.mapping_start()?;
    let mut auto_install_peers = None;
    let mut exclude_links_from_lockfile = None;
    let mut inject_workspace_packages = None;
    let mut dedupe_peers = None;
    let mut peers_suffix_max_length = None;
    let mut other = Map::new();
    while !events.at_mapping_end()? {
        let key = events.string_borrowed()?;
        match key.as_ref() {
            "autoInstallPeers" => {
                let (value, style) = events.scalar()?;
                set_once(&mut auto_install_peers, parse_bool_scalar(&value, style)?)?;
            }
            "excludeLinksFromLockfile" => {
                let (value, style) = events.scalar()?;
                set_once(
                    &mut exclude_links_from_lockfile,
                    parse_bool_scalar(&value, style)?,
                )?;
            }
            "injectWorkspacePackages" => {
                let (value, style) = events.scalar()?;
                set_once(
                    &mut inject_workspace_packages,
                    parse_bool_scalar(&value, style)?,
                )?;
            }
            "dedupePeers" => {
                let (value, style) = events.scalar()?;
                set_once(&mut dedupe_peers, parse_bool_scalar(&value, style)?)?;
            }
            "peersSuffixMaxLength" => {
                let (value, style) = events.scalar()?;
                if style != ScalarStyle::Plain {
                    return Err(Unsupported::here());
                }
                set_once(
                    &mut peers_suffix_max_length,
                    value.parse::<u32>().map_err(|_| Unsupported::here())?,
                )?;
            }
            _ => {
                let value = parse_value(events, 0)?;
                if other.insert(key.into_owned(), value).is_some() {
                    return Err(Unsupported::here());
                }
            }
        }
    }
    Ok(LockfileSettings {
        auto_install_peers,
        exclude_links_from_lockfile,
        inject_workspace_packages,
        dedupe_peers,
        peers_suffix_max_length,
        other,
    })
}

fn parse_lockfile_version(events: &mut Events) -> FResult<LockfileVersion> {
    let (value, style) = events.scalar()?;
    match style {
        // Mirror serde's untagged StringOrNum: a plain scalar deserializes
        // as f32 when possible (`5.4` → Float format via f32::to_string).
        ScalarStyle::Plain => match value.parse::<f32>() {
            Ok(num) => Ok(LockfileVersion::from(num)),
            Err(_) => Ok(LockfileVersion::from(value)),
        },
        ScalarStyle::SingleQuoted | ScalarStyle::DoubleQuoted => Ok(LockfileVersion::from(value)),
        _ => Err(Unsupported::here()),
    }
}

#[derive(Default)]
struct TopLevelFields {
    lockfile_version: Option<LockfileVersion>,
    settings: Option<LockfileSettings>,
    catalogs: Option<Map<String, Map<String, Dependency>>>,
    pnpmfile_checksum: Option<String>,
    never_built_dependencies: Option<Vec<String>>,
    only_built_dependencies: Option<Vec<String>>,
    ignored_optional_dependencies: Option<Vec<String>>,
    overrides: Option<Map<String, String>>,
    package_extensions_checksum: Option<String>,
    patched_dependencies: Option<Map<String, PatchFile>>,
    importers: Option<BTreeMap<String, ProjectSnapshot>>,
    packages: Option<Packages>,
    snapshots: Option<Snapshots>,
    time: Option<Map<String, String>>,
}

impl TopLevelFields {
    fn consume(&mut self, key: &str, events: &mut Events) -> FResult<()> {
        match key {
            "lockfileVersion" => {
                set_once(&mut self.lockfile_version, parse_lockfile_version(events)?)?
            }
            "settings" => set_once(&mut self.settings, parse_settings(events)?)?,
            "catalogs" => set_once(&mut self.catalogs, parse_catalogs(events)?)?,
            "pnpmfileChecksum" => set_once(&mut self.pnpmfile_checksum, events.string()?)?,
            "neverBuiltDependencies" => set_once(
                &mut self.never_built_dependencies,
                parse_string_seq(events)?,
            )?,
            "onlyBuiltDependencies" => {
                set_once(&mut self.only_built_dependencies, parse_string_seq(events)?)?
            }
            "ignoredOptionalDependencies" => set_once(
                &mut self.ignored_optional_dependencies,
                parse_string_seq(events)?,
            )?,
            "overrides" => set_once(&mut self.overrides, parse_string_map(events)?)?,
            "packageExtensionsChecksum" => {
                set_once(&mut self.package_extensions_checksum, events.string()?)?
            }
            "patchedDependencies" => set_once(
                &mut self.patched_dependencies,
                parse_patched_dependencies(events)?,
            )?,
            "importers" => set_once(&mut self.importers, parse_importers(events)?)?,
            "packages" => set_once(&mut self.packages, parse_packages(events)?)?,
            "snapshots" => set_once(&mut self.snapshots, parse_snapshots(events)?)?,
            "time" => set_once(&mut self.time, parse_string_map(events)?)?,
            "specifiers"
            | "dependencies"
            | "optionalDependencies"
            | "devDependencies"
            | "dependenciesMeta" => return Err(Unsupported::here()),
            _ => events.skip_node()?,
        }
        Ok(())
    }

    fn merge(&mut self, other: TopLevelFields) -> FResult<()> {
        fn fold<T>(slot: &mut Option<T>, value: Option<T>) -> FResult<()> {
            match value {
                Some(value) => set_once(slot, value),
                None => Ok(()),
            }
        }
        fold(&mut self.lockfile_version, other.lockfile_version)?;
        fold(&mut self.settings, other.settings)?;
        fold(&mut self.catalogs, other.catalogs)?;
        fold(&mut self.pnpmfile_checksum, other.pnpmfile_checksum)?;
        fold(
            &mut self.never_built_dependencies,
            other.never_built_dependencies,
        )?;
        fold(
            &mut self.only_built_dependencies,
            other.only_built_dependencies,
        )?;
        fold(
            &mut self.ignored_optional_dependencies,
            other.ignored_optional_dependencies,
        )?;
        fold(&mut self.overrides, other.overrides)?;
        fold(
            &mut self.package_extensions_checksum,
            other.package_extensions_checksum,
        )?;
        fold(&mut self.patched_dependencies, other.patched_dependencies)?;
        fold(&mut self.importers, other.importers)?;
        fold(&mut self.packages, other.packages)?;
        fold(&mut self.snapshots, other.snapshots)?;
        fold(&mut self.time, other.time)?;
        Ok(())
    }

    fn union(&mut self, other: TopLevelFields) -> FResult<()> {
        fn union_map<V>(
            slot: &mut Option<BTreeMap<String, V>>,
            value: Option<BTreeMap<String, V>>,
        ) -> FResult<()> {
            let Some(value) = value else {
                return Ok(());
            };
            match slot {
                None => *slot = Some(value),
                Some(existing) => {
                    for (key, entry) in value {
                        if existing.insert(key, entry).is_some() {
                            return Err(Unsupported::here());
                        }
                    }
                }
            }
            Ok(())
        }
        let mut other = other;
        union_map(&mut self.importers, other.importers.take())?;
        union_map(&mut self.packages, other.packages.take())?;
        union_map(&mut self.snapshots, other.snapshots.take())?;
        self.merge(other)
    }

    fn into_lockfile(self) -> FResult<PnpmLockfile> {
        Ok(PnpmLockfile {
            lockfile_version: self.lockfile_version.ok_or_else(Unsupported::here)?,
            cached_version: Default::default(),
            leading_documents: Vec::new(),
            settings: self.settings,
            catalogs: self.catalogs,
            pnpmfile_checksum: self.pnpmfile_checksum,
            never_built_dependencies: self.never_built_dependencies,
            only_built_dependencies: self.only_built_dependencies,
            ignored_optional_dependencies: self.ignored_optional_dependencies,
            overrides: self.overrides,
            package_extensions_checksum: self.package_extensions_checksum,
            patched_dependencies: self.patched_dependencies,
            specifiers: None,
            dependencies: None,
            optional_dependencies: None,
            dev_dependencies: None,
            root_dependencies_meta: None,
            importers: self.importers.ok_or_else(Unsupported::here)?,
            packages: self.packages,
            snapshots: self.snapshots,
            dependency_index: HashMap::default(),
            time: self.time,
            format: super::Format::Suffixed,
        })
    }
}

fn parse_root_mapping(events: &mut Events, fields: &mut TopLevelFields) -> FResult<()> {
    match events.next()? {
        Event::StreamStart => {}
        _ => return Err(Unsupported::here()),
    }
    match events.next()? {
        Event::DocumentStart(_) => {}
        _ => return Err(Unsupported::here()),
    }

    events.mapping_start()?;

    while !events.at_mapping_end()? {
        let key = events.string()?;
        fields.consume(&key, events)?;
    }

    match events.next()? {
        Event::DocumentEnd => {}
        _ => return Err(Unsupported::here()),
    }
    match events.next()? {
        Event::StreamEnd => {}
        _ => return Err(Unsupported::here()),
    }
    Ok(())
}

fn parse_lockfile(events: &mut Events) -> FResult<PnpmLockfile> {
    let mut fields = TopLevelFields::default();
    parse_root_mapping(events, &mut fields)?;
    fields.into_lockfile()
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use pretty_assertions::assert_eq;

    use super::*;
    use crate::differential::{self, Rng};

    fn assert_fast_matches_serde(yaml: &str) {
        let mut fast = parse(yaml.as_bytes()).expect("fast path must accept this input");
        fast.cached_version = fast.compute_version();
        fast.build_dependency_index();
        let serde = PnpmLockfile::from_bytes_via_serde(yaml.as_bytes())
            .expect("serde path must accept this input");
        assert_eq!(fast, serde);

        assert_eq!(
            String::from_utf8(crate::Lockfile::encode(&fast).expect("fast encodes")).ok(),
            String::from_utf8(crate::Lockfile::encode(&serde).expect("serde encodes")).ok(),
        );

        if let Some(mut scanned) = parse_with_scanner(yaml) {
            scanned.cached_version = scanned.compute_version();
            scanned.build_dependency_index();
            assert_eq!(scanned, serde, "scanner tier must agree with serde");
        }

        if let Some(mut split) = parse_fragments_parallel(yaml) {
            split.cached_version = split.compute_version();
            split.build_dependency_index();
            assert_eq!(split, serde, "parallel split must agree with serde");
        }
    }

    fn assert_scanner_matches_serde(yaml: &str) {
        assert!(
            parse_with_scanner(yaml).is_some(),
            "structural scanner must accept this input"
        );
        assert_fast_matches_serde(yaml);
        let crlf = yaml.replace("\r\n", "\n").replace('\n', "\r\n");
        assert!(parse_with_scanner(&crlf).is_some());
        assert_fast_matches_serde(&crlf);
        assert_eq!(parse(yaml.as_bytes()), parse(crlf.as_bytes()));
    }

    fn assert_falls_back(yaml: &str) {
        assert!(
            parse(yaml.as_bytes()).is_none(),
            "input should be outside the fast-path subset"
        );
        assert!(
            parse_fragments_parallel(yaml).is_none(),
            "parallel split must reject inputs outside the fast-path subset"
        );
    }

    #[test]
    fn test_v9_lockfile_differential() {
        assert_scanner_matches_serde(
            r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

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
    hasBin: true
    deprecated: use something else
    cpu: [x64, arm64]
    peerDependencies:
      react: '>=16'
    peerDependenciesMeta:
      react:
        optional: true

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
"#,
        );
    }

    #[test]
    fn test_v5_lockfile_differential() {
        assert_scanner_matches_serde(
            r#"lockfileVersion: 5.4

importers:

  .:
    specifiers:
      lodash: ^4.17.21
    dependencies:
      lodash: 4.17.21

packages:

  /lodash/4.17.21:
    resolution: {integrity: sha512-ccc}
    dev: false
"#,
        );
    }

    #[test]
    fn test_v6_lockfile_differential() {
        assert_scanner_matches_serde(
            r#"lockfileVersion: '6.0'

importers:

  .:
    dependencies:
      chalk:
        specifier: ^5.0.0
        version: 5.3.0

packages:

  /chalk@5.3.0:
    resolution: {integrity: sha512-ddd}
    engines: {node: ^12.17.0 || ^14.13 || >=16.0.0}
    dev: false
"#,
        );
    }

    #[test]
    fn test_time_and_checksums_differential() {
        assert_scanner_matches_serde(
            r#"lockfileVersion: '9.0'
pnpmfileChecksum: abc123
packageExtensionsChecksum: def456
neverBuiltDependencies:
  - fsevents
onlyBuiltDependencies:
  - esbuild
importers:
  .: {}
time:
  /lodash/4.17.21: '2021-02-20T15:42:16.891Z'
"#,
        );
    }

    #[test]
    fn test_unknown_fields_are_ignored_like_serde() {
        assert_fast_matches_serde(
            r#"lockfileVersion: '9.0'
someFutureRootField:
  nested: [1, two, false]
importers:
  .:
    someFutureImporterField: hello
packages:
  a@1.0.0:
    resolution: {integrity: sha512-a, futureResolutionField: x}
    futureCustomField:
      deeply:
        nested: true
"#,
        );
    }

    #[test]
    fn test_deeply_nested_passthrough_values_fall_back() {
        let mut yaml = String::from(
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\nsettings:\n  futureSetting:\n",
        );
        for level in 0..=MAX_VALUE_DEPTH {
            yaml.push_str(&format!("{}k{level}:\n", " ".repeat(4 + level * 2)));
        }
        yaml.push_str(&format!(
            "{}leaf: x\n",
            " ".repeat(4 + (MAX_VALUE_DEPTH + 1) * 2)
        ));
        assert_falls_back(&yaml);
        assert_eq!(
            PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap(),
            PnpmLockfile::from_bytes_via_serde(yaml.as_bytes()).unwrap(),
        );
    }

    #[test]
    fn test_deep_passthrough_nesting_is_bounded_on_small_stack() {
        const DEPTH: usize = 50_000;
        let yaml = format!(
            "lockfileVersion: '9.0'\nimporters:\n  .: {{}}\nsettings:\n  futureSetting: {}{}\n",
            "[".repeat(DEPTH),
            "]".repeat(DEPTH),
        );
        assert_falls_back(&yaml);
        let result = std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(move || PnpmLockfile::from_bytes(yaml.as_bytes()).map(|_| ()))
            .unwrap()
            .join()
            .unwrap();
        assert!(
            result.is_err(),
            "serde should reject nesting past its limit"
        );
    }

    #[test]
    fn test_scalar_typing_in_other_fields() {
        assert_fast_matches_serde(
            r#"lockfileVersion: '9.0'
importers:
  .: {}
packages:
  a@1.0.0:
    resolution: {integrity: sha512-a}
    someInt: 42
    someNegative: -7
    someFloat: 1.5
    someBool: true
    someNull: ~
    leadingZeros: 0123
    quotedNumber: '42'
    someList: [1, 2.5, x]
"#,
        );
    }

    #[test]
    fn test_block_scalars_differential() {
        assert_fast_matches_serde(
            r#"lockfileVersion: '9.0'
importers:
  .: {}
packages:
  a@1.0.0:
    resolution: {integrity: sha512-a}
    deprecated: >-
      This package has been deprecated in favor of something-else.
      Please migrate at your earliest convenience.
  b@1.0.0:
    resolution: {integrity: sha512-b}
    deprecated: |
      literal block
      keeps newlines
  c@1.0.0:
    resolution: {integrity: sha512-c}
    deprecated: |+
      keep trailing

  d@1.0.0:
    resolution: {integrity: sha512-d}
    deprecated: >
      folded with trailing newline
"#,
        );
    }

    #[test]
    fn test_explicit_keys_differential() {
        assert_scanner_matches_serde(
            r#"lockfileVersion: '9.0'

importers:

  .: {}

overrides:
  ? some-really-long-override-name
  : 7.5.3

snapshots:

  ? 'long-key@1.0.0(peer-a@2.0.0)(peer-b@3.0.0)'
  : dependencies:
      dep-a: 1.0.0
      dep-b: 2.0.0(dep-a@1.0.0)

  short@1.0.0:
    dependencies:
      ? another-long-name-in-a-nested-mapping
      : 1.0.0
"#,
        );
    }

    #[test]
    fn test_explicit_key_without_value_line_falls_back() {
        assert_falls_back("lockfileVersion: '9.0'\nimporters:\n  .: {}\noverrides:\n  ? orphan\n");
        assert_falls_back(
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\noverrides:\n  ? orphan\n  other: 1.0.0\n",
        );
        assert_falls_back(
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\noverrides:\n  ? orphan\n      : 1.0.0\n",
        );
    }

    #[test]
    fn test_chunked_split_handles_explicit_keys() {
        let mut yaml =
            String::from("lockfileVersion: '9.0'\n\nimporters:\n\n  .: {}\n\nsnapshots:\n\n");
        let explicit = |name: &str| {
            format!("  ? '{name}@1.0.0(peer@2.0.0)'\n  : dependencies:\n      dep: 1.0.0\n\n")
        };
        yaml.push_str(&explicit("first-explicit"));
        for i in 0..12000 {
            yaml.push_str(&format!(
                "  pkg{i}@1.0.0:\n    dependencies:\n      dep{i}: 1.0.0\n\n"
            ));
            if i == 6000 {
                yaml.push_str(&explicit("middle-explicit"));
            }
        }
        yaml.push_str(&explicit("last-explicit"));
        assert!(
            yaml.len() >= 2 * CHUNKED_FRAGMENT_MIN_BYTES,
            "input must be large enough to exercise the chunked path"
        );
        assert_scanner_matches_serde(&yaml);
    }

    #[test]
    fn test_chunked_split_rejects_content_before_first_entry() {
        let mut yaml = String::from(
            "lockfileVersion: '9.0'\n\nimporters:\n\n  .: {}\n\nsnapshots:\n    stray: 1.0.0\n",
        );
        for i in 0..12000 {
            yaml.push_str(&format!(
                "  pkg{i}@1.0.0:\n    dependencies:\n      dep{i}: 1.0.0\n\n"
            ));
        }
        assert!(yaml.len() >= 2 * CHUNKED_FRAGMENT_MIN_BYTES);
        assert_falls_back(&yaml);
    }

    #[test]
    fn test_two_document_stream_matches_serde() {
        let main = "lockfileVersion: '9.0'\nimporters:\n  .: {}\n";
        for leading in [
            "leading: doc\n---suffix: not-a-marker\n",
            "leading: |\n  text\n  ---\n",
            "leading: |+\n  text\n\n",
            "leading: >\n  folded\n  text\n",
            "leading: 'quoted\n  ---\n  text'\n",
            "leading: &a [one, two]\ncopy: *a\n",
            "leading: null\n...\n",
        ] {
            let yaml = format!("---\n{leading}---\n{main}");
            assert_fast_matches_serde(&yaml);
            assert_fast_matches_serde(&yaml.replace('\n', "\r\n"));
        }
    }

    #[test]
    fn test_unsupported_document_framing_falls_back() {
        let main = "lockfileVersion: '9.0'\nimporters:\n  .: {}\n";
        for yaml in [
            format!("---\nfirst: doc\n---\nsecond: doc\n---\n{main}"),
            format!("---\nleading: doc\n--- # comment\n{main}"),
            format!("\u{feff}---\nleading: doc\n---\n{main}"),
            format!("leading: doc\n---\n{main}"),
            format!("---\nleading: doc\n---\n{main}extra: &a value\ncopy: *a\n"),
        ] {
            assert_falls_back(&yaml);
            let fast = PnpmLockfile::from_bytes(yaml.as_bytes()).map_err(|e| e.to_string());
            let serde =
                PnpmLockfile::from_bytes_via_serde(yaml.as_bytes()).map_err(|e| e.to_string());
            assert_eq!(fast, serde);
        }
    }

    #[test]
    fn test_malformed_leading_document_is_not_accepted() {
        for leading in [
            "leading: [unclosed\n",
            "leading: 'unclosed\n",
            "leading: \"unclosed\n",
            "leading: *undefined\n",
            "leading: one\nleading: two\n",
        ] {
            let yaml =
                format!("---\n{leading}---\nlockfileVersion: '9.0'\nimporters:\n  .: {{}}\n");
            assert_falls_back(&yaml);
            assert!(PnpmLockfile::from_bytes(yaml.as_bytes()).is_err());
        }
    }

    #[test]
    fn test_directive_framing_uses_serde() {
        let yaml =
            "---\nleading: doc\n---\n%YAML 1.2\n---\nlockfileVersion: '9.0'\nimporters:\n  .: {}\n";
        assert_falls_back(yaml);
        assert_eq!(
            PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap(),
            PnpmLockfile::from_bytes_via_serde(yaml.as_bytes()).unwrap()
        );
    }

    #[test]
    fn test_anchors_fall_back() {
        assert_falls_back("lockfileVersion: '9.0'\nimporters:\n  .: {}\nx: &a hello\ny: *a\n");
    }

    #[test]
    fn test_duplicate_keys_fall_back() {
        assert_falls_back("lockfileVersion: '9.0'\nimporters:\n  .: {}\n  .: {}\n");
    }

    #[test]
    fn test_hex_int_falls_back() {
        assert_falls_back(
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\npackages:\n  a@1.0.0:\n    resolution: \
             {integrity: sha512-a}\n    weird: 0x2A\n",
        );
    }

    #[test]
    fn test_null_in_string_position_falls_back() {
        assert_falls_back("lockfileVersion: '9.0'\nimporters:\n  .: {}\noverrides:\n  foo: ~\n");
    }

    #[test]
    fn test_missing_importers_falls_back() {
        assert_falls_back("lockfileVersion: '9.0'\n");
    }

    #[test]
    fn test_scanner_rejects_what_saphyr_rejects() {
        assert!(
            parse_with_scanner("lockfileVersion: '9.0'\nimporters:\n  .: {}\nx: a: b\n").is_none()
        );
        assert!(
            parse_with_scanner("lockfileVersion: '9.0'\nimporters:\n  .: {}\nx: a:\n").is_none()
        );
    }

    #[test]
    fn test_scanner_empty_flow_and_null_values() {
        assert_scanner_matches_serde("lockfileVersion: '9.0'\nimporters:\n  .: {}\n");
    }

    #[test]
    fn test_scanner_folded_scalars_differential() {
        assert_scanner_matches_serde(
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\npackages:\n  a@1.0.0:\n    resolution: {integrity: sha512-a}\n    deprecated: >-\n      This package is deprecated. Use\n      something else instead.\n\n      Second paragraph here.\n  b@1.0.0:\n    resolution: {integrity: sha512-b}\n    deprecated: >\n      trailing newline kept\n",
        );
    }

    #[test]
    fn test_scanner_literal_scalars_differential() {
        assert_scanner_matches_serde(
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\npackages:\n  a@1.0.0:\n    resolution: \
             {integrity: sha512-a}\n    deprecated: |-\n      line one\n      line two\n\n      \
             after a blank\n        more indented kept verbatim\n  b@1.0.0:\n    resolution: \
             {integrity: sha512-b}\n    deprecated: |\n      clipped keeps one newline\n",
        );
        assert_scanner_matches_serde(
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\npackages:\n  a@1.0.0:\n    resolution: \
             {integrity: sha512-a}\n    deprecated: |-\n      last line\n\n  b@1.0.0:\n    \
             resolution: {integrity: sha512-b}\n    deprecated: >-\n      folded last\n\n    \
             engines: {node: '>=10'}\n",
        );
        assert!(
            parse_with_scanner(
                "lockfileVersion: '9.0'\nimporters:\n  .: {}\npackages:\n  a@1.0.0:\n    \
                 resolution: {integrity: sha512-a}\n    deprecated: |+\n      kept\n\n"
            )
            .is_none()
        );
    }

    #[test]
    fn test_scanner_sequence_forms_differential() {
        assert_scanner_matches_serde(
            "lockfileVersion: '9.0'\nneverBuiltDependencies:\n- \
             fsevents\nonlyBuiltDependencies:\n  - esbuild\nimporters:\n  .: {}\npackages:\n  \
             a@1.0.0:\n    resolution: {integrity: sha512-a}\n    os: [darwin, linux]\n    cpu: \
             [x64]\n",
        );
    }

    #[test]
    fn test_scanner_empty_scalars_fall_back() {
        for yaml in [
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\nsomeFutureRootField:\n  - \n",
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\nsomeFutureRootField:\n  ? \n  : value\n",
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\nsomeFutureRootField:\n  ? key\n  : \n",
        ] {
            assert!(parse_with_scanner(yaml).is_none());
            assert_fast_matches_serde(yaml);
        }
    }

    #[test]
    fn test_scanner_quoting_differential() {
        assert_scanner_matches_serde(
            "lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      '@scope/pkg':\n        specifier: '>=1.0.0'\n        version: 1.0.0\npackages:\n  '@scope/pkg@1.0.0':\n    resolution: {integrity: sha512-a, tarball: 'https://example.com/x, y.tgz'}\n    weird: 'it''s quoted'\n    dquote: \"plain dq\"\n",
        );
    }

    #[test]
    fn test_scanner_comment_and_crlf_handling() {
        assert_scanner_matches_serde("lockfileVersion: '9.0'\n# a comment\nimporters:\n  .: {}\n");
        let inline_comment = "lockfileVersion: '9.0'\nimporters:\n  .: {}\nx: y # trailing\n";
        assert!(parse_with_scanner(inline_comment).is_none());
        assert_fast_matches_serde(inline_comment);
        let crlf = "lockfileVersion: '9.0'\r\nimporters:\r\n  .: {}\r\n";
        assert_scanner_matches_serde(crlf);

        assert_scanner_matches_serde("lockfileVersion: '9.0'\r\nimporters:\n  .: {}");
        for yaml in [
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\r",
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\r\r\n",
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\nx: 'a\rb'\n",
            "lockfileVersion: '9.0'\nimporters:\n  .: {}\nx: |-\n  a\rb\n",
        ] {
            assert!(parse_with_scanner(yaml).is_none());
        }
    }

    #[test]
    fn test_repo_own_multi_document_lockfile_uses_fast_path() {
        let manifest_dir = env!("CARGO_MANIFEST_DIR");
        let lockfile_path = std::path::Path::new(manifest_dir)
            .join("../..")
            .join("pnpm-lock.yaml");
        let bytes = std::fs::read(&lockfile_path).expect("repo lockfile readable");
        assert!(
            parse(&bytes).is_some(),
            "pnpm environment documents must not disable the main lockfile fast path"
        );
        let parsed = PnpmLockfile::from_bytes(&bytes).expect("repo lockfile parses");
        let serde = PnpmLockfile::from_bytes_via_serde(&bytes).expect("serde path parses");
        assert_eq!(parsed, serde);
    }

    fn synthetic_large_lockfile() -> String {
        let mut yaml =
            String::from("lockfileVersion: '9.0'\n\nsettings:\n  autoInstallPeers: true\n");
        yaml.push_str("\nimporters:\n\n  .:\n    dependencies:\n      dep-0:\n        specifier: 1.0.0\n        version: 1.0.0\n");
        for i in 0..6000 {
            yaml.push_str(&format!(
                "\n  packages/pkg-{i}:\n    dependencies:\n      dep-{i}:\n        specifier: \
                 ^{i}.0.0\n        version: {i}.4.2\n"
            ));
        }
        yaml.push_str("\npackages:\n");
        for i in 0..6000 {
            yaml.push_str(&format!(
                "\n  dep-{i}@{i}.4.2:\n    resolution: {{integrity: sha512-abc{i}}}\n"
            ));
        }
        yaml.push_str("\nsnapshots:\n");
        for i in 0..6000 {
            yaml.push_str(&format!(
                "\n  dep-{i}@{i}.4.2:\n    dependencies:\n      other-{i}: {i}.0.0\n"
            ));
        }
        yaml
    }

    #[test]
    fn test_parallel_split_large_lockfile_differential() {
        let yaml = synthetic_large_lockfile();
        assert!(yaml.len() >= PARALLEL_PARSE_MIN_BYTES);
        assert!(
            parse_fragments_parallel(&yaml).is_some(),
            "parallel splitter must accept a mainline large lockfile"
        );
        assert_scanner_matches_serde(&yaml);

        let fragments = split_top_level(&yaml).expect("splittable");
        let packages = fragments
            .iter()
            .find(|f| f.starts_with("packages:"))
            .expect("packages fragment");
        assert!(packages.len() >= CHUNKED_FRAGMENT_MIN_BYTES);
    }

    #[test]
    fn test_split_top_level_fragments() {
        let yaml = "a: 1\n# comment\nb:\n  x: y\n\nc: 2\n";
        let fragments = split_top_level(yaml).expect("splittable");
        assert_eq!(
            fragments,
            vec!["a: 1\n# comment\n", "b:\n  x: y\n\n", "c: 2\n"]
        );
        assert_eq!(fragments.concat(), yaml);

        assert_eq!(split_top_level("---\na: 1\nb: 2\n"), None);
        assert_eq!(split_top_level("{a: 1}\nb: 2\n"), None);
        assert_eq!(split_top_level("%YAML 1.2\na: 1\nb: 2\n"), None);
        assert_eq!(split_top_level("a:\n  b: c\n"), None);
    }

    #[test]
    fn test_parallel_split_duplicate_top_level_sections_rejected() {
        let yaml = "lockfileVersion: '9.0'\nimporters:\n  .: {}\npackages:\n  a@1.0.0:\n    \
                    resolution: {integrity: sha512-a}\npackages:\n  b@1.0.0:\n    resolution: \
                    {integrity: sha512-b}\n";
        assert!(parse_fragments_parallel(yaml).is_none());
    }

    #[test]
    fn test_chunked_fragment_matches_sequential() {
        let mut fragment = String::from("packages:\n");
        for i in 0..12 {
            fragment.push_str(&format!(
                "\n  dep-{i}@1.0.{i}:\n    resolution: {{integrity: sha512-abc{i}}}\n"
            ));
        }
        let chunked = parse_fragment_chunked(&fragment, 3).expect("chunkable");
        let Ok(sequential) = parse_fragment(&fragment) else {
            panic!("fragment must parse sequentially");
        };
        assert_eq!(chunked.packages, sequential.packages);
        assert_eq!(
            chunked.packages.as_ref().map(|map| map.len()),
            Some(12),
            "all children accounted for across chunk boundaries"
        );
    }

    #[test]
    fn test_chunked_fragment_duplicate_child_keys_rejected() {
        let mut fragment = String::from("packages:\n");
        for i in 0..12 {
            fragment.push_str(&format!(
                "\n  dep-{i}@1.0.{i}:\n    resolution: {{integrity: sha512-abc{i}}}\n"
            ));
        }
        fragment.push_str("\n  dep-0@1.0.0:\n    resolution: {integrity: sha512-dup}\n");
        assert!(parse_fragment_chunked(&fragment, 3).is_none());
        assert!(parse_fragment(&fragment).is_err());
    }

    #[test]
    fn test_chunking_restricted_to_known_sections() {
        let mut fragment = String::from("time:\n");
        for i in 0..12 {
            fragment.push_str(&format!("  dep-{i}: '2024-01-0{}'\n", i % 9 + 1));
        }
        assert!(parse_fragment_chunked(&fragment, 3).is_none());
    }

    #[test]
    fn test_root_project_fields_with_importers_fall_back() {
        let yaml = "lockfileVersion: '9.0'\nimporters:\n  .: {}\nspecifiers:\n  foo: \
                    ^1.0.0\ndependencies:\n  foo: 1.0.0\n";
        assert!(parse(yaml.as_bytes()).is_none());
        assert_eq!(
            PnpmLockfile::from_bytes(yaml.as_bytes()).unwrap(),
            PnpmLockfile::from_bytes_via_serde(yaml.as_bytes()).unwrap()
        );
    }

    const PNPM_REPLAY: &str = "TURBO_LOCKFILES_REPLAY_PNPM";
    const PNPM_DEFAULT_CASES: usize = 48;
    const PNPM_LONG_CASES: usize = 1024;

    const V_SETTINGS: u16 = 1 << 0;
    const V_CATALOGS: u16 = 1 << 1;
    const V_OVERRIDES: u16 = 1 << 2;
    const V_PATCHED: u16 = 1 << 3;
    const V_TIME: u16 = 1 << 4;
    const V_CHECKSUMS: u16 = 1 << 5;
    const V_SEQUENCES: u16 = 1 << 6;
    const V_COMMENTS: u16 = 1 << 7;
    const V_CRLF: u16 = 1 << 8;
    const V_LEADING_DOC: u16 = 1 << 9;
    const V_REVERSE_ENTRIES: u16 = 1 << 10;
    const V_REORDER_SECTIONS: u16 = 1 << 11;
    const V_EXPLICIT_KEYS: u16 = 1 << 12;
    const V_ROOT_UNKNOWN: u16 = 1 << 13;
    const V_SCALAR_TYPES: u16 = 1 << 14;
    const V_UNKNOWN_IMPORTER_FIELD: u16 = 1 << 15;
    const V_ALL: [u16; 16] = [
        V_SETTINGS,
        V_CATALOGS,
        V_OVERRIDES,
        V_PATCHED,
        V_TIME,
        V_CHECKSUMS,
        V_SEQUENCES,
        V_COMMENTS,
        V_CRLF,
        V_LEADING_DOC,
        V_REVERSE_ENTRIES,
        V_REORDER_SECTIONS,
        V_EXPLICIT_KEYS,
        V_ROOT_UNKNOWN,
        V_SCALAR_TYPES,
        V_UNKNOWN_IMPORTER_FIELD,
    ];

    const IMP_DEPS: u8 = 1 << 0;
    const IMP_OPTIONAL: u8 = 1 << 1;
    const IMP_DEV: u8 = 1 << 2;
    const IMP_META: u8 = 1 << 3;
    const IMP_PUBLISH: u8 = 1 << 4;
    const IMP_ALL: [u8; 5] = [IMP_DEPS, IMP_OPTIONAL, IMP_DEV, IMP_META, IMP_PUBLISH];

    const PKG_ID: u16 = 1 << 0;
    const PKG_NAME: u16 = 1 << 1;
    const PKG_VERSION: u16 = 1 << 2;
    const PKG_PATCHED: u16 = 1 << 3;
    const PKG_V7_OPTIONAL: u16 = 1 << 4;
    const PKG_V7_DEPS: u16 = 1 << 5;
    const PKG_TRANSITIVE: u16 = 1 << 6;
    const PKG_UNKNOWN_TYPES: u16 = 1 << 7;
    const PKG_BLOCK_SCALAR: u16 = 1 << 8;
    const PKG_NESTED_UNKNOWN: u16 = 1 << 9;
    const PKG_RESOLUTION_EXTRA: u16 = 1 << 10;
    const PKG_PLATFORM_SEQ: u16 = 1 << 11;
    const PKG_ALL: [u16; 12] = [
        PKG_ID,
        PKG_NAME,
        PKG_VERSION,
        PKG_PATCHED,
        PKG_V7_OPTIONAL,
        PKG_V7_DEPS,
        PKG_TRANSITIVE,
        PKG_UNKNOWN_TYPES,
        PKG_BLOCK_SCALAR,
        PKG_NESTED_UNKNOWN,
        PKG_RESOLUTION_EXTRA,
        PKG_PLATFORM_SEQ,
    ];

    const SNAP_OPTIONAL: u8 = 1 << 0;
    const SNAP_DEPS: u8 = 1 << 1;
    const SNAP_OPT_DEPS: u8 = 1 << 2;
    const SNAP_TRANSITIVE: u8 = 1 << 3;
    const SNAP_UNKNOWN: u8 = 1 << 4;
    const SNAP_ALL: [u8; 5] = [
        SNAP_OPTIONAL,
        SNAP_DEPS,
        SNAP_OPT_DEPS,
        SNAP_TRANSITIVE,
        SNAP_UNKNOWN,
    ];

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum PnpmVersion {
        V5,
        V6,
        V9,
    }

    impl PnpmVersion {
        fn scalar(self) -> &'static str {
            match self {
                Self::V5 => "5.4",
                Self::V6 => "'6.0'",
                Self::V9 => "'9.0'",
            }
        }

        fn is_v5(self) -> bool {
            matches!(self, Self::V5)
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum PnpmDecline {
        Anchors,
        DuplicateKey,
        HexInt,
        NullInString,
        MissingImporters,
        RootProjectFields,
        UnsupportedFraming,
        ExplicitKeyWithoutValue,
    }

    impl PnpmDecline {
        const ALL: [Self; 8] = [
            Self::Anchors,
            Self::DuplicateKey,
            Self::HexInt,
            Self::NullInString,
            Self::MissingImporters,
            Self::RootProjectFields,
            Self::UnsupportedFraming,
            Self::ExplicitKeyWithoutValue,
        ];
    }

    #[derive(Clone, Debug, PartialEq)]
    struct PnpmImporter {
        path: String,
        sections: u8,
        dep_count: usize,
        variant: u8,
    }

    #[derive(Clone, Debug, PartialEq)]
    struct PnpmPackage {
        key: String,
        variant: u8,
        flags: u16,
    }

    #[derive(Clone, Debug, PartialEq)]
    struct PnpmSnapshot {
        key: String,
        variant: u8,
        flags: u8,
    }

    #[derive(Clone, Debug, PartialEq)]
    struct PnpmCase {
        version: PnpmVersion,
        flags: u16,
        importers: Vec<PnpmImporter>,
        packages: Vec<PnpmPackage>,
        snapshots: Vec<PnpmSnapshot>,
        decline: Option<PnpmDecline>,
    }

    fn quote_key(key: &str) -> String {
        if key.starts_with('@')
            || key.contains(|c: char| {
                !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
            })
        {
            format!("'{key}'")
        } else {
            key.to_string()
        }
    }

    fn dep_entries(importer: &PnpmImporter) -> Vec<(u8, String, String, String)> {
        let mut entries = Vec::new();
        for (bit, prefix) in [(IMP_DEPS, "dep"), (IMP_OPTIONAL, "opt"), (IMP_DEV, "dev")] {
            if importer.sections & bit == 0 {
                continue;
            }
            for index in 0..importer.dep_count {
                entries.push((
                    bit,
                    format!("{prefix}-{}-{index}", importer.variant),
                    format!("^{}.{}.0", importer.variant, index),
                    format!("1.{}.{index}", importer.variant),
                ));
            }
        }
        entries
    }

    fn render_importer(importer: &PnpmImporter, version: PnpmVersion, flags: u16) -> String {
        let entries = dep_entries(importer);
        let has_sections = importer.sections & (IMP_DEPS_MASK) != 0;
        let has_meta = importer.sections & IMP_META != 0;
        let has_publish = importer.sections & IMP_PUBLISH != 0;
        let has_unknown = flags & V_UNKNOWN_IMPORTER_FIELD != 0;
        if !has_sections && !has_meta && !has_publish && !has_unknown {
            return format!("  {}: {{}}\n", quote_key(&importer.path));
        }
        let mut out = format!("  {}:\n", quote_key(&importer.path));
        if version.is_v5() {
            if has_sections {
                if entries.is_empty() {
                    out.push_str("    specifiers: {}\n");
                } else {
                    out.push_str("    specifiers:\n");
                    for (_, name, specifier, _) in &entries {
                        out.push_str(&format!("      {name}: {specifier}\n"));
                    }
                }
            }
            for (bit, section) in [
                (IMP_DEPS, "dependencies"),
                (IMP_OPTIONAL, "optionalDependencies"),
                (IMP_DEV, "devDependencies"),
            ] {
                if importer.sections & bit == 0 {
                    continue;
                }
                let section_entries: Vec<_> =
                    entries.iter().filter(|entry| entry.0 == bit).collect();
                if section_entries.is_empty() {
                    out.push_str(&format!("    {section}: {{}}\n"));
                } else {
                    out.push_str(&format!("    {section}:\n"));
                    for (_, name, _, version) in section_entries {
                        out.push_str(&format!("      {name}: {version}\n"));
                    }
                }
            }
        } else {
            for (bit, section) in [
                (IMP_DEPS, "dependencies"),
                (IMP_OPTIONAL, "optionalDependencies"),
                (IMP_DEV, "devDependencies"),
            ] {
                if importer.sections & bit == 0 {
                    continue;
                }
                let section_entries: Vec<_> =
                    entries.iter().filter(|entry| entry.0 == bit).collect();
                if section_entries.is_empty() {
                    out.push_str(&format!("    {section}: {{}}\n"));
                } else {
                    out.push_str(&format!("    {section}:\n"));
                    for (_, name, specifier, version) in section_entries {
                        out.push_str(&format!(
                            "      {name}:\n        specifier: {specifier}\n        version: \
                             {version}\n"
                        ));
                        if importer.variant % 2 == 1 {
                            out.push_str("        futureDependencyField: ignored\n");
                        }
                    }
                }
            }
        }
        if has_meta {
            let names: Vec<_> = entries.iter().map(|entry| entry.1.clone()).collect();
            if names.is_empty() {
                out.push_str("    dependenciesMeta: {}\n");
            } else {
                out.push_str("    dependenciesMeta:\n");
                for (index, name) in names.iter().enumerate() {
                    out.push_str(&format!("      {name}:\n        injected: true\n"));
                    if (index as u8 + importer.variant).is_multiple_of(2) {
                        out.push_str("        node: node16\n");
                    }
                    if (index as u8 + importer.variant).is_multiple_of(3) {
                        out.push_str("        patch: patches/dep.patch\n");
                    }
                }
            }
        }
        if has_publish {
            out.push_str("    publishDirectory: dist\n");
        }
        if has_unknown {
            out.push_str("    someFutureImporterField: hello\n");
        }
        out
    }

    const IMP_DEPS_MASK: u8 = IMP_DEPS | IMP_OPTIONAL | IMP_DEV;

    fn render_package(package: &PnpmPackage, index: usize) -> String {
        let mut out = format!("  {}:\n", quote_key(&package.key));
        let resolution = match package.variant % 4 {
            1 => format!(
                "{{integrity: sha512-abc{}, tarball: 'https://example.com/pkg-{index}.tgz'}}",
                package.variant
            ),
            2 => format!("{{type: directory, directory: ../pkg-{index}}}"),
            _ => format!("{{integrity: sha512-abc{}}}", package.variant),
        };
        let resolution = if package.flags & PKG_RESOLUTION_EXTRA != 0 {
            format!(
                "{}, futureResolutionField: x}}",
                resolution.trim_end_matches('}')
            )
        } else {
            resolution
        };
        out.push_str(&format!("    resolution: {resolution}\n"));
        if package.flags & PKG_ID != 0 {
            out.push_str(&format!("    id: pkg-id-{}\n", package.variant));
        }
        if package.flags & PKG_NAME != 0 {
            out.push_str(&format!("    name: pkg-{}\n", package.variant));
        }
        if package.flags & PKG_VERSION != 0 {
            out.push_str(&format!("    version: 1.0.{}\n", package.variant));
        }
        if package.flags & PKG_PATCHED != 0 {
            out.push_str("    patched: true\n");
        }
        if package.flags & PKG_V7_OPTIONAL != 0 {
            let optional = if package.variant.is_multiple_of(2) {
                "true"
            } else {
                "false"
            };
            out.push_str(&format!("    optional: {optional}\n"));
        }
        if package.flags & PKG_V7_DEPS != 0 {
            if package.variant.is_multiple_of(2) {
                out.push_str(&format!(
                    "    dependencies:\n      child-{}: 1.0.0\n",
                    package.variant
                ));
            } else {
                out.push_str(&format!(
                    "    optionalDependencies:\n      opt-child-{}: 1.0.0\n",
                    package.variant
                ));
            }
        }
        if package.flags & PKG_TRANSITIVE != 0 {
            out.push_str(&format!(
                "    transitivePeerDependencies:\n      - peer-{}\n",
                package.variant
            ));
        }
        if package.flags & PKG_UNKNOWN_TYPES != 0 {
            out.push_str(
                "    someInt: 42\n    someNegative: -7\n    someFloat: 1.5\n    someBool: \
                 true\n    someNull: ~\n    leadingZeros: 0123\n    quotedNumber: '42'\n    \
                 someList: [1, 2.5, x]\n",
            );
        }
        if package.flags & PKG_BLOCK_SCALAR != 0 {
            if package.variant.is_multiple_of(2) {
                out.push_str("    deprecated: >-\n      folded line one\n      folded line two\n");
            } else {
                out.push_str(
                    "    deprecated: |-\n      literal line one\n      literal line two\n",
                );
            }
        }
        if package.flags & PKG_NESTED_UNKNOWN != 0 {
            out.push_str("    futureCustomField:\n      deeply:\n        nested: true\n");
        }
        if package.flags & PKG_PLATFORM_SEQ != 0 {
            out.push_str("    os: [darwin, linux]\n    cpu:\n      - x64\n");
        }
        out
    }

    fn render_snapshot(snapshot: &PnpmSnapshot) -> String {
        let mut body = String::new();
        if snapshot.flags & SNAP_OPTIONAL != 0 {
            body.push_str("    optional: true\n");
        }
        if snapshot.flags & SNAP_DEPS != 0 {
            body.push_str(&format!(
                "    dependencies:\n      child-{}: 1.0.0\n",
                snapshot.variant
            ));
        }
        if snapshot.flags & SNAP_OPT_DEPS != 0 {
            body.push_str(&format!(
                "    optionalDependencies:\n      opt-child-{}: 1.0.0\n",
                snapshot.variant
            ));
        }
        if snapshot.flags & SNAP_TRANSITIVE != 0 {
            body.push_str(&format!(
                "    transitivePeerDependencies:\n      - peer-{}\n",
                snapshot.variant
            ));
        }
        if snapshot.flags & SNAP_UNKNOWN != 0 {
            body.push_str("    futureSnapshotField: hello\n");
        }
        if body.is_empty() {
            format!("  {}: {{}}\n", quote_key(&snapshot.key))
        } else {
            format!("  {}:\n{body}", quote_key(&snapshot.key))
        }
    }

    impl PnpmCase {
        fn render(&self) -> String {
            let mut sections = Vec::new();
            if self.flags & V_SETTINGS != 0 || self.decline == Some(PnpmDecline::HexInt) {
                let mut section = String::from("settings:\n");
                if self.flags & V_SETTINGS != 0 {
                    section.push_str(
                        "  autoInstallPeers: true\n  excludeLinksFromLockfile: false\n  \
                         injectWorkspacePackages: true\n  dedupePeers: false\n  \
                         peersSuffixMaxLength: 64\n",
                    );
                }
                if self.decline == Some(PnpmDecline::HexInt) {
                    section.push_str("  futureSetting: 0x2A\n");
                } else if self.flags & V_SCALAR_TYPES != 0 {
                    section.push_str("  futureSetting:\n    nested: [1, two, false]\n");
                } else {
                    section.push_str("  futureSetting: value\n");
                }
                sections.push(section);
            }
            if self.flags & V_CATALOGS != 0 {
                sections.push(String::from(
                    "catalogs:\n  default:\n    react:\n      specifier: ^19.0.0\n      version: \
                     19.0.0\n",
                ));
            }
            if self.flags & V_OVERRIDES != 0
                || matches!(
                    self.decline,
                    Some(PnpmDecline::NullInString | PnpmDecline::ExplicitKeyWithoutValue)
                )
            {
                let mut section = String::from("overrides:\n");
                match self.decline {
                    Some(PnpmDecline::NullInString) => section.push_str("  foo: ~\n"),
                    Some(PnpmDecline::ExplicitKeyWithoutValue) => section.push_str("  ? orphan\n"),
                    _ => {
                        if self.flags & V_EXPLICIT_KEYS != 0 {
                            section.push_str("  ? 'some-really-long-override-name'\n  : 7.5.3\n");
                        }
                        section.push_str("  semver: 7.5.3\n");
                    }
                }
                sections.push(section);
            }
            if self.flags & V_PATCHED != 0 {
                sections.push(String::from(
                    "patchedDependencies:\n  is-even@1.0.0:\n    hash: abcdef123456\n    path: \
                     patches/is-even@1.0.0.patch\n  is-odd: legacyhashonly\n",
                ));
            }
            if self.flags & V_CHECKSUMS != 0 {
                sections.push(String::from(
                    "pnpmfileChecksum: abc123\npackageExtensionsChecksum: def456\n",
                ));
            }
            if self.flags & V_SEQUENCES != 0 {
                sections.push(String::from(
                    "neverBuiltDependencies:\n  - fsevents\nonlyBuiltDependencies: \
                     [esbuild]\nignoredOptionalDependencies:\n  - foo\n",
                ));
            }
            if self.flags & V_TIME != 0 {
                sections.push(String::from(
                    "time:\n  /lodash/4.17.21: '2021-02-20T15:42:16.891Z'\n",
                ));
            }
            if self.decline != Some(PnpmDecline::MissingImporters) {
                let mut section = String::from("importers:\n");
                for importer in &self.importers {
                    section.push_str(&render_importer(importer, self.version, self.flags));
                }
                sections.push(section);
            }
            if self.decline == Some(PnpmDecline::RootProjectFields) {
                sections.push(String::from(
                    "specifiers:\n  foo: ^1.0.0\ndependencies:\n  foo: 1.0.0\n",
                ));
            }
            if !self.packages.is_empty() {
                let mut section = String::from("packages:\n");
                if self.flags & V_REVERSE_ENTRIES != 0 {
                    for (index, package) in self.packages.iter().enumerate().rev() {
                        section.push_str(&render_package(package, index));
                    }
                } else {
                    for (index, package) in self.packages.iter().enumerate() {
                        section.push_str(&render_package(package, index));
                    }
                }
                sections.push(section);
            }
            if !self.snapshots.is_empty() {
                let mut section = String::from("snapshots:\n");
                if self.flags & V_REVERSE_ENTRIES != 0 {
                    for snapshot in self.snapshots.iter().rev() {
                        section.push_str(&render_snapshot(snapshot));
                    }
                } else {
                    for snapshot in &self.snapshots {
                        section.push_str(&render_snapshot(snapshot));
                    }
                }
                sections.push(section);
            }
            if self.flags & V_ROOT_UNKNOWN != 0 {
                sections.push(String::from(
                    "someFutureRootField:\n  nested: [1, two, false]\n",
                ));
            }
            if self.decline == Some(PnpmDecline::Anchors) {
                sections.push(String::from("anchored: &a hello\ncopy: *a\n"));
            }
            if self.decline == Some(PnpmDecline::DuplicateKey) {
                sections.push(String::from("lockfileVersion: '9.0'\n"));
            }
            if self.flags & V_REORDER_SECTIONS != 0 {
                sections.reverse();
            }

            let mut out = String::new();
            if self.decline == Some(PnpmDecline::UnsupportedFraming) {
                out.push_str("leading: doc\n---\n");
            } else if self.flags & V_LEADING_DOC != 0 {
                out.push_str("---\nleading: doc\n---\n");
            }
            if self.flags & V_COMMENTS != 0 {
                out.push_str("# generated pnpm lockfile\n");
            }
            out.push_str(&format!("lockfileVersion: {}\n", self.version.scalar()));
            for (index, section) in sections.iter().enumerate() {
                if index > 0 && self.flags & V_COMMENTS != 0 {
                    out.push_str("# next section\n");
                }
                out.push_str(section);
            }
            if self.flags & V_CRLF != 0 {
                out = out.replace('\n', "\r\n");
            }
            out
        }
    }

    fn generate_pnpm_case(rng: &mut Rng, index: usize) -> PnpmCase {
        let version = match index % 3 {
            0 => PnpmVersion::V5,
            1 => PnpmVersion::V6,
            _ => PnpmVersion::V9,
        };
        let mut flags = 0u16;
        if index < V_ALL.len() {
            flags |= V_ALL[index];
        }
        for bit in V_ALL {
            if rng.below(4) == 0 {
                flags |= bit;
            }
        }
        if flags == 0 {
            flags |= V_ALL[rng.below(V_ALL.len())];
        }

        let importer_count = 1 + rng.below(2);
        let mut importers = Vec::with_capacity(importer_count);
        for import_index in 0..importer_count {
            let path = if import_index == 0 {
                ".".to_string()
            } else {
                format!("packages/pkg-{import_index}")
            };
            let mut sections = 0u8;
            if index < IMP_ALL.len() && import_index == 0 {
                sections |= IMP_ALL[index];
            }
            for bit in IMP_ALL {
                if rng.below(3) == 0 {
                    sections |= bit;
                }
            }
            importers.push(PnpmImporter {
                path,
                sections,
                dep_count: rng.below(3),
                variant: rng.below(4) as u8,
            });
        }

        let package_count = rng.below(3);
        let mut packages = Vec::with_capacity(package_count);
        for package_index in 0..package_count {
            let scoped = rng.below(5) == 0;
            let name = if scoped {
                format!("@scope/pkg-{package_index}")
            } else {
                format!("pkg-{package_index}")
            };
            let version_text = format!("1.0.{package_index}");
            let key = match version {
                PnpmVersion::V5 => format!("/{name}/{version_text}"),
                PnpmVersion::V6 => format!("/{name}@{version_text}"),
                PnpmVersion::V9 => format!("{name}@{version_text}"),
            };
            let mut package_flags = 0u16;
            for bit in PKG_ALL {
                if rng.below(3) == 0 {
                    package_flags |= bit;
                }
            }
            packages.push(PnpmPackage {
                key,
                variant: rng.below(4) as u8,
                flags: package_flags,
            });
        }

        let snapshot_count = if version == PnpmVersion::V9 {
            rng.below(3)
        } else {
            0
        };
        let mut snapshots = Vec::with_capacity(snapshot_count);
        for snapshot_index in 0..snapshot_count {
            let mut snapshot_flags = 0u8;
            for bit in SNAP_ALL {
                if rng.below(3) == 0 {
                    snapshot_flags |= bit;
                }
            }
            snapshots.push(PnpmSnapshot {
                key: format!("pkg-snap-{snapshot_index}@1.0.{snapshot_index}"),
                variant: rng.below(4) as u8,
                flags: snapshot_flags,
            });
        }

        PnpmCase {
            version,
            flags,
            importers,
            packages,
            snapshots,
            decline: None,
        }
    }

    fn expected_workspaces(case: &PnpmCase) -> BTreeMap<String, BTreeMap<String, String>> {
        let mut expected = BTreeMap::new();
        for importer in &case.importers {
            let mut deps = BTreeMap::new();
            for (_, name, specifier, _) in dep_entries(importer) {
                deps.insert(name, specifier);
            }
            expected.insert(importer.path.clone(), deps);
        }
        expected
    }

    fn lockfile_map_keys<V>(map: &Option<BTreeMap<String, V>>) -> BTreeSet<String> {
        map.iter().flatten().map(|(key, _)| key.clone()).collect()
    }

    fn check_pnpm_yaml(yaml: &str) -> Result<(), String> {
        let bytes = yaml.as_bytes();
        let fast = PnpmLockfile::from_bytes(bytes)
            .map_err(|error| format!("fast parse error: {error}"))?;
        let serde = PnpmLockfile::from_bytes_via_serde(bytes)
            .map_err(|error| format!("serde parse error: {error}"))?;
        if fast != serde {
            return Err(String::from(
                "fast parse diverged from independent serde parse",
            ));
        }
        let fast_view = crate::view(&fast).map_err(|error| format!("fast view error: {error}"))?;
        let serde_view =
            crate::view(&serde).map_err(|error| format!("serde view error: {error}"))?;
        if fast_view != serde_view {
            return Err(String::from("fast view diverged from serde view"));
        }
        let encoded =
            crate::Lockfile::encode(&fast).map_err(|error| format!("encode error: {error}"))?;
        let reparsed = PnpmLockfile::from_bytes(&encoded)
            .map_err(|error| format!("round-trip parse error: {error}"))?;
        if reparsed != fast {
            return Err(String::from("semantic round trip diverged"));
        }
        let reparsed_view =
            crate::view(&reparsed).map_err(|error| format!("reparsed view error: {error}"))?;
        if reparsed_view != fast_view {
            return Err(String::from("round-trip view diverged"));
        }
        Ok(())
    }

    fn check_pnpm_fallback_yaml(yaml: &str) -> Result<(), String> {
        if parse(yaml.as_bytes()).is_some() {
            return Err(String::from("decline input stayed on the fast path"));
        }
        let bytes = yaml.as_bytes();
        let fallback = PnpmLockfile::from_bytes(bytes);
        let serde = PnpmLockfile::from_bytes_via_serde(bytes);
        match (fallback, serde) {
            (Ok(fallback), Ok(serde)) if fallback == serde => Ok(()),
            (Ok(_), Ok(_)) => Err(String::from("fallback parse diverged from serde")),
            (Err(fallback), Err(serde)) if fallback.to_string() == serde.to_string() => Ok(()),
            (Err(fallback), Err(serde)) => Err(format!(
                "fallback error diverged from serde: {fallback} vs {serde}"
            )),
            (fallback, serde) => Err(format!(
                "fallback result kind diverged from serde: {:?} vs {:?}",
                fallback.map(|_| ()),
                serde.map(|_| ())
            )),
        }
    }

    fn check_pnpm_supported(case: &PnpmCase) -> Result<(), String> {
        let yaml = case.render();
        if parse(yaml.as_bytes()).is_none() {
            return Err(String::from("supported input left the fast path"));
        }
        check_pnpm_yaml(&yaml)?;
        let bytes = yaml.as_bytes();
        let fast = PnpmLockfile::from_bytes(bytes)
            .map_err(|error| format!("fast parse error: {error}"))?;
        let expected_importers: BTreeSet<_> =
            case.importers.iter().map(|i| i.path.clone()).collect();
        let actual_importers: BTreeSet<_> = fast.importers.keys().cloned().collect();
        if actual_importers != expected_importers {
            return Err(format!(
                "importers mismatch: {actual_importers:?} != {expected_importers:?}"
            ));
        }
        let expected_packages: BTreeSet<_> = case.packages.iter().map(|p| p.key.clone()).collect();
        if lockfile_map_keys(&fast.packages) != expected_packages {
            return Err(format!(
                "packages mismatch: {:?} != {expected_packages:?}",
                lockfile_map_keys(&fast.packages)
            ));
        }
        let expected_snapshots: BTreeSet<_> =
            case.snapshots.iter().map(|s| s.key.clone()).collect();
        if lockfile_map_keys(&fast.snapshots) != expected_snapshots {
            return Err(format!(
                "snapshots mismatch: {:?} != {expected_snapshots:?}",
                lockfile_map_keys(&fast.snapshots)
            ));
        }
        let actual_workspaces: BTreeMap<String, BTreeMap<String, String>> = fast
            .test_workspaces()
            .into_iter()
            .map(|(path, deps)| (path, deps.into_iter().collect()))
            .collect();
        if actual_workspaces != expected_workspaces(case) {
            return Err(String::from("workspace dependency expectation diverged"));
        }
        Ok(())
    }

    fn check_pnpm_decline(case: &PnpmCase) -> Result<(), String> {
        let yaml = case.render();
        check_pnpm_fallback_yaml(&yaml)
    }

    fn pnpm_shrinks(case: &PnpmCase) -> Vec<PnpmCase> {
        let mut candidates = Vec::new();
        for bit in V_ALL {
            if case.flags & bit != 0 {
                let mut candidate = case.clone();
                candidate.flags &= !bit;
                candidates.push(candidate);
            }
        }
        if case.importers.len() > 1 {
            let mut candidate = case.clone();
            candidate.importers.pop();
            candidates.push(candidate);
        }
        for package_count in [case.packages.len().saturating_sub(1)] {
            if case.packages.len() > package_count {
                let mut candidate = case.clone();
                candidate.packages.truncate(package_count);
                candidates.push(candidate);
            }
        }
        if !case.snapshots.is_empty() {
            let mut candidate = case.clone();
            candidate.snapshots.pop();
            candidates.push(candidate);
        }
        for index in 0..case.importers.len() {
            for bit in IMP_ALL {
                if case.importers[index].sections & bit != 0 {
                    let mut candidate = case.clone();
                    candidate.importers[index].sections &= !bit;
                    candidates.push(candidate);
                }
            }
            if case.importers[index].dep_count > 0 {
                let mut candidate = case.clone();
                candidate.importers[index].dep_count -= 1;
                candidates.push(candidate);
            }
            if case.importers[index].variant != 0 {
                let mut candidate = case.clone();
                candidate.importers[index].variant = 0;
                candidates.push(candidate);
            }
        }
        for index in 0..case.packages.len() {
            for bit in PKG_ALL {
                if case.packages[index].flags & bit != 0 {
                    let mut candidate = case.clone();
                    candidate.packages[index].flags &= !bit;
                    candidates.push(candidate);
                }
            }
            if case.packages[index].variant != 0 {
                let mut candidate = case.clone();
                candidate.packages[index].variant = 0;
                candidates.push(candidate);
            }
        }
        for index in 0..case.snapshots.len() {
            for bit in SNAP_ALL {
                if case.snapshots[index].flags & bit != 0 {
                    let mut candidate = case.clone();
                    candidate.snapshots[index].flags &= !bit;
                    candidates.push(candidate);
                }
            }
            if case.snapshots[index].variant != 0 {
                let mut candidate = case.clone();
                candidate.snapshots[index].variant = 0;
                candidates.push(candidate);
            }
        }
        candidates
    }

    fn run_pnpm_generated(count: usize, seed: u64, decline: bool, test_filter: &str) {
        let mut rng = Rng::new(seed);
        for index in 0..count {
            let mut case = generate_pnpm_case(&mut rng, index);
            if decline {
                case.decline = Some(PnpmDecline::ALL[index % PnpmDecline::ALL.len()]);
            }
            let check = |candidate: &PnpmCase| {
                if decline {
                    check_pnpm_decline(candidate)
                } else {
                    check_pnpm_supported(candidate)
                }
            };
            if let Err(error) = check(&case) {
                let minimized = differential::shrink(case.clone(), pnpm_shrinks, |candidate| {
                    let input = candidate.render();
                    let declined = parse(input.as_bytes()).is_none();
                    if decline {
                        declined && check_pnpm_decline(candidate).is_err()
                    } else {
                        !declined && check_pnpm_supported(candidate).is_err()
                    }
                });
                let input = minimized.render();
                let detail = check(&minimized).unwrap_err();
                let name = if decline {
                    "pnpm-decline.lock"
                } else {
                    "pnpm-supported.lock"
                };
                let path = differential::save_failure(name, &input);
                panic!(
                    "pnpm generated differential failure (seed {seed}, case \
                     {index})\n{detail}\n--- minimized input ---\n{input}\n--- replay \
                     ---\n{PNPM_REPLAY}={} cargo test -p turborepo-lockfiles \
                     {test_filter}\noriginal error: {error}",
                    path.display()
                );
            }
        }
    }

    #[test]
    fn test_generated_pnpm_supported_differential() {
        if let Some(input) = differential::replay_input(PNPM_REPLAY) {
            if parse(input.as_bytes()).is_some() {
                check_pnpm_yaml(&input).expect("pnpm replay failed");
            } else {
                check_pnpm_fallback_yaml(&input).expect("pnpm decline replay failed");
            }
            return;
        }
        run_pnpm_generated(
            differential::env_count("TURBO_LOCKFILES_DIFF_CASES", PNPM_DEFAULT_CASES),
            0x504E_504D_0000_0001,
            false,
            "test_generated_pnpm_supported_differential",
        );
    }

    #[test]
    fn test_generated_pnpm_decline_differential() {
        if let Some(input) = differential::replay_input(PNPM_REPLAY) {
            if parse(input.as_bytes()).is_some() {
                check_pnpm_yaml(&input).expect("pnpm replay failed");
            } else {
                check_pnpm_fallback_yaml(&input).expect("pnpm decline replay failed");
            }
            return;
        }
        run_pnpm_generated(
            differential::env_count("TURBO_LOCKFILES_DIFF_CASES", PNPM_DEFAULT_CASES),
            0x504E_504D_0000_0002,
            true,
            "test_generated_pnpm_decline_differential",
        );
    }

    #[test]
    #[ignore = "extended lockfile fast-path sweep; run with --ignored"]
    fn test_generated_pnpm_supported_differential_long() {
        run_pnpm_generated(
            differential::env_count("TURBO_LOCKFILES_DIFF_CASES", PNPM_LONG_CASES),
            0x504E_504D_0000_0001,
            false,
            "test_generated_pnpm_supported_differential_long",
        );
    }

    #[test]
    #[ignore = "extended lockfile fast-path sweep; run with --ignored"]
    fn test_generated_pnpm_decline_differential_long() {
        run_pnpm_generated(
            differential::env_count("TURBO_LOCKFILES_DIFF_CASES", PNPM_LONG_CASES),
            0x504E_504D_0000_0002,
            true,
            "test_generated_pnpm_decline_differential_long",
        );
    }
}
