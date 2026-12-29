#![allow(clippy::unwrap_used)]

use std::collections::{BTreeMap, BTreeSet};

use jsonc_parser::{
    CollectOptions, ParseOptions, Scanner, ast::Value, common::Ranged as _, parse_to_ast,
    parse_to_value, tokens::Token,
};

use crate::{Edit, PathSegment, apply_edits};

const DEFAULT_CASES: usize = 32;
const EXTENDED_CASES: usize = 512;
const MAX_CASES: usize = 4096;
const KEYS: [&str; 6] = ["tasks", "build", "cache", "globalEnv", "ui", "pipeline"];
const STRINGS: [&str; 5] = ["build", "dist/**", "hello \"world\"", "line\nbreak", "日本"];

#[derive(Clone, Debug, PartialEq, Eq)]
enum Step {
    Key(String),
    Index(i64),
}

impl Step {
    fn key(&self) -> Option<&str> {
        match self {
            Step::Key(key) => Some(key),
            Step::Index(_) => None,
        }
    }
}

#[derive(Clone, Debug)]
struct Comment {
    raw: String,
}

#[derive(Clone, Debug)]
struct Field {
    key: String,
    value: Node,
    leading: Option<Comment>,
    trailing: Option<Comment>,
}

#[derive(Clone, Debug)]
enum NodeKind {
    Null,
    Bool(bool),
    Number(i64),
    String(String),
    Array(Vec<Node>),
    Object(Vec<Field>),
}

#[derive(Clone, Debug)]
struct Node {
    id: Option<u64>,
    stable: bool,
    kind: NodeKind,
}

impl Node {
    fn new(id: Option<u64>, stable: bool, kind: NodeKind) -> Self {
        Self { id, stable, kind }
    }

    fn object(fields: Vec<Field>) -> Self {
        Self::new(None, false, NodeKind::Object(fields))
    }
}

#[derive(Clone, Debug)]
enum Indent {
    Spaces(usize),
    Tab,
}

impl Indent {
    fn unit(&self) -> String {
        match self {
            Indent::Spaces(width) => " ".repeat(*width),
            Indent::Tab => "\t".to_owned(),
        }
    }
}

#[derive(Clone, Debug)]
struct Style {
    eol: &'static str,
    indent: Indent,
    trailing_comma: bool,
    colon_gap: &'static str,
    inline_arrays: bool,
}

impl Style {
    fn indent_for(&self, depth: usize) -> String {
        self.indent.unit().repeat(depth)
    }
}

#[derive(Clone, Debug)]
enum EditSpec {
    Set { path: Vec<Step>, value: Node },
    Delete { path: Vec<Step> },
    Rename { path: Vec<Step>, to: String },
}

impl EditSpec {
    fn to_edit(&self) -> Edit {
        match self {
            EditSpec::Set { path, value } => Edit::Set {
                path: path.iter().map(step_to_segment).collect(),
                value_json: Some(serialize_node(value)),
            },
            EditSpec::Delete { path } => Edit::Delete {
                path: path.iter().map(step_to_segment).collect(),
            },
            EditSpec::Rename { path, to } => Edit::Rename {
                path: path.iter().map(step_to_segment).collect(),
                to: Some(to.clone()),
            },
        }
    }

    fn repeated_is_idempotent(&self) -> bool {
        match self {
            EditSpec::Set { path, .. } => !matches!(path.last(), Some(Step::Index(-1))),
            EditSpec::Delete { .. } => false,
            EditSpec::Rename { path, to } => {
                path.last().and_then(Step::key).is_some_and(|key| key == to)
            }
        }
    }
}

fn step_to_segment(step: &Step) -> PathSegment {
    match step {
        Step::Key(key) => PathSegment::Key(key.clone()),
        Step::Index(index) => PathSegment::Index(*index),
    }
}

#[derive(Clone, Debug)]
struct Case {
    root: Node,
    style: Style,
    edits: Vec<EditSpec>,
}

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9E37_79B9_7F4A_7C15))
    }

    fn next_u64(&mut self) -> u64 {
        let mut z = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        self.0 = z;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, upper: usize) -> usize {
        (self.next_u64() % upper as u64) as usize
    }

    fn coin(&mut self) -> bool {
        self.next_u64() & 1 == 1
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = self.below(i + 1);
            items.swap(i, j);
        }
    }
}

fn gen_style(rng: &mut Rng) -> Style {
    let eol = if rng.below(100) < 70 { "\n" } else { "\r\n" };
    let indent = match rng.below(10) {
        0..=3 => Indent::Spaces(2),
        4..=6 => Indent::Spaces(4),
        _ => Indent::Tab,
    };
    let colon_gap = match rng.below(10) {
        0..=6 => ": ",
        7..=8 => " : ",
        _ => ":  ",
    };
    Style {
        eol,
        indent,
        trailing_comma: rng.coin(),
        colon_gap,
        inline_arrays: rng.coin(),
    }
}

fn gen_comment(rng: &mut Rng, kind: &str, id: u64) -> Comment {
    if rng.coin() {
        Comment {
            raw: format!("/* {kind} {id} */"),
        }
    } else {
        Comment {
            raw: format!("// {kind} {id}"),
        }
    }
}

fn gen_scalar(rng: &mut Rng) -> NodeKind {
    match rng.below(6) {
        0 => NodeKind::Null,
        1 => NodeKind::Bool(rng.coin()),
        2 => NodeKind::Number((rng.below(101) as i64) - 20),
        3..=5 => NodeKind::String(STRINGS[rng.below(STRINGS.len())].to_owned()),
        _ => unreachable!(),
    }
}

fn gen_value(rng: &mut Rng, depth: usize, next_id: &mut u64) -> Node {
    let id = Some(*next_id);
    *next_id += 1;
    if depth >= 2 || rng.below(100) < 55 {
        return Node::new(id, true, gen_scalar(rng));
    }
    match rng.below(100) {
        0..=54 => Node::new(id, true, gen_scalar(rng)),
        55..=79 => {
            let count = rng.below(4);
            let items = (0..count)
                .map(|_| gen_value(rng, depth + 1, next_id))
                .collect();
            Node::new(id, true, NodeKind::Array(items))
        }
        _ => {
            let count = rng.below(3);
            let mut keys = KEYS.to_vec();
            rng.shuffle(&mut keys);
            keys.truncate(count);
            let fields = keys
                .into_iter()
                .map(|key| {
                    let value = gen_value(rng, depth + 1, next_id);
                    let value_id = value.id.unwrap();
                    let leading = (rng.below(100) < 30).then(|| gen_comment(rng, "lead", value_id));
                    let trailing =
                        (rng.below(100) < 25).then(|| gen_comment(rng, "tail", value_id));
                    Field {
                        key: key.to_owned(),
                        value,
                        leading,
                        trailing,
                    }
                })
                .collect();
            Node::new(id, true, NodeKind::Object(fields))
        }
    }
}

fn gen_document(rng: &mut Rng, next_id: &mut u64) -> Node {
    let id = Some(*next_id);
    *next_id += 1;
    let count = 1 + rng.below(3);
    let mut keys = KEYS.to_vec();
    rng.shuffle(&mut keys);
    keys.truncate(count);
    let fields = keys
        .into_iter()
        .map(|key| {
            let value = gen_value(rng, 1, next_id);
            let value_id = value.id.unwrap();
            let leading = (rng.below(100) < 35).then(|| gen_comment(rng, "lead", value_id));
            let trailing = (rng.below(100) < 30).then(|| gen_comment(rng, "tail", value_id));
            Field {
                key: key.to_owned(),
                value,
                leading,
                trailing,
            }
        })
        .collect();
    Node::new(id, true, NodeKind::Object(fields))
}

fn render_document(case: &Case) -> String {
    render_node(&case.root, &case.style, 0)
}

fn render_node(node: &Node, style: &Style, depth: usize) -> String {
    match &node.kind {
        NodeKind::Null => "null".to_owned(),
        NodeKind::Bool(value) => value.to_string(),
        NodeKind::Number(value) => value.to_string(),
        NodeKind::String(value) => serde_json::to_string(value).unwrap(),
        NodeKind::Array(items) => render_array(items, style, depth),
        NodeKind::Object(fields) => render_object(fields, style, depth),
    }
}

fn render_array(items: &[Node], style: &Style, depth: usize) -> String {
    if items.is_empty() {
        return "[]".to_owned();
    }
    let all_scalars = items.iter().all(|item| {
        matches!(
            item.kind,
            NodeKind::Null | NodeKind::Bool(_) | NodeKind::Number(_) | NodeKind::String(_)
        )
    });
    if style.inline_arrays && all_scalars {
        let mut out = String::from("[");
        for (index, item) in items.iter().enumerate() {
            if index > 0 {
                out.push_str(", ");
            }
            out.push_str(&render_node(item, style, depth + 1));
        }
        if style.trailing_comma {
            out.push(',');
        }
        out.push(']');
        return out;
    }
    let indent = style.indent_for(depth);
    let child_indent = style.indent_for(depth + 1);
    let mut out = String::from("[");
    out.push_str(style.eol);
    for (index, item) in items.iter().enumerate() {
        out.push_str(&child_indent);
        out.push_str(&render_node(item, style, depth + 1));
        if index + 1 < items.len() || style.trailing_comma {
            out.push(',');
        }
        out.push_str(style.eol);
    }
    out.push_str(&indent);
    out.push(']');
    out
}

fn render_object(fields: &[Field], style: &Style, depth: usize) -> String {
    if fields.is_empty() {
        return "{}".to_owned();
    }
    let indent = style.indent_for(depth);
    let child_indent = style.indent_for(depth + 1);
    let mut out = String::from("{");
    out.push_str(style.eol);
    for (index, field) in fields.iter().enumerate() {
        if let Some(comment) = &field.leading {
            out.push_str(&child_indent);
            out.push_str(&comment.raw);
            out.push_str(style.eol);
        }
        out.push_str(&child_indent);
        out.push_str(&serde_json::to_string(&field.key).unwrap());
        out.push_str(style.colon_gap);
        out.push_str(&render_node(&field.value, style, depth + 1));
        if index + 1 < fields.len() || style.trailing_comma {
            out.push(',');
        }
        if let Some(comment) = &field.trailing {
            out.push(' ');
            out.push_str(&comment.raw);
        }
        out.push_str(style.eol);
    }
    out.push_str(&indent);
    out.push('}');
    out
}

fn serialize_node(node: &Node) -> String {
    match &node.kind {
        NodeKind::Null => "null".to_owned(),
        NodeKind::Bool(value) => value.to_string(),
        NodeKind::Number(value) => value.to_string(),
        NodeKind::String(value) => serde_json::to_string(value).unwrap(),
        NodeKind::Array(items) => {
            let parts: Vec<String> = items.iter().map(serialize_node).collect();
            format!("[{}]", parts.join(","))
        }
        NodeKind::Object(fields) => {
            let parts: Vec<String> = fields
                .iter()
                .map(|field| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(&field.key).unwrap(),
                        serialize_node(&field.value)
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
    }
}

struct FieldRef {
    path: Vec<Step>,
    used_keys: Vec<String>,
}

struct ObjectRef {
    path: Vec<Step>,
    used_keys: Vec<String>,
}

struct ArrayRef {
    path: Vec<Step>,
    len: usize,
}

struct ModelIndex {
    existing: Vec<Vec<Step>>,
    fields: Vec<FieldRef>,
    objects: Vec<ObjectRef>,
    arrays: Vec<ArrayRef>,
}

fn index_model(root: &Node) -> ModelIndex {
    let mut index = ModelIndex {
        existing: Vec::new(),
        fields: Vec::new(),
        objects: Vec::new(),
        arrays: Vec::new(),
    };
    index_node(root, &mut Vec::new(), &mut index);
    index
}

fn index_node(node: &Node, path: &mut Vec<Step>, index: &mut ModelIndex) {
    match &node.kind {
        NodeKind::Object(fields) => {
            let used_keys: Vec<String> = fields.iter().map(|field| field.key.clone()).collect();
            index.objects.push(ObjectRef {
                path: path.clone(),
                used_keys: used_keys.clone(),
            });
            for field in fields {
                path.push(Step::Key(field.key.clone()));
                let field_path = path.clone();
                index.existing.push(field_path.clone());
                index.fields.push(FieldRef {
                    path: field_path,
                    used_keys: used_keys.clone(),
                });
                index_node(&field.value, path, index);
                path.pop();
            }
        }
        NodeKind::Array(items) => {
            index.arrays.push(ArrayRef {
                path: path.clone(),
                len: items.len(),
            });
            for (element_index, item) in items.iter().enumerate() {
                path.push(Step::Index(element_index as i64));
                index.existing.push(path.clone());
                index_node(item, path, index);
                path.pop();
            }
        }
        _ => {}
    }
}

fn strip_metadata(node: &mut Node) {
    node.id = None;
    node.stable = false;
    match &mut node.kind {
        NodeKind::Array(items) => {
            for item in items {
                strip_metadata(item);
            }
        }
        NodeKind::Object(fields) => {
            for field in fields {
                field.leading = None;
                field.trailing = None;
                strip_metadata(&mut field.value);
            }
        }
        _ => {}
    }
}

fn gen_edit_value(rng: &mut Rng, next_id: &mut u64) -> Node {
    let mut value = gen_value(rng, 1, next_id);
    strip_metadata(&mut value);
    value
}

fn gen_one_edit(rng: &mut Rng, working: &Node, next_id: &mut u64) -> Option<EditSpec> {
    let index = index_model(working);
    let mut choices: Vec<u8> = Vec::new();
    if !index.existing.is_empty() {
        choices.extend([0, 0, 0, 0, 3, 3, 3, 3]);
    }
    choices.extend([1, 1, 1, 1]);
    if !index.arrays.is_empty() {
        choices.extend([2, 2]);
    }
    if !index.fields.is_empty() {
        choices.extend([4, 4, 4]);
    }
    for _ in 0..8 {
        if choices.is_empty() {
            return None;
        }
        let choice = choices[rng.below(choices.len())];
        let edit = match choice {
            0 => {
                let path = index.existing[rng.below(index.existing.len())].clone();
                let value = gen_edit_value(rng, next_id);
                Some(EditSpec::Set { path, value })
            }
            1 => {
                let object = &index.objects[rng.below(index.objects.len())];
                let missing: Vec<&str> = KEYS
                    .iter()
                    .copied()
                    .filter(|key| !object.used_keys.iter().any(|used| used == key))
                    .collect();
                if missing.is_empty() {
                    None
                } else {
                    let first = missing[rng.below(missing.len())];
                    let mut path = object.path.clone();
                    path.push(Step::Key(first.to_owned()));
                    if rng.below(100) < 20 {
                        let second = KEYS[rng.below(KEYS.len())];
                        if second != first {
                            path.push(Step::Key(second.to_owned()));
                        }
                    }
                    let value = gen_edit_value(rng, next_id);
                    Some(EditSpec::Set { path, value })
                }
            }
            2 => {
                let array = &index.arrays[rng.below(index.arrays.len())];
                let element = if rng.coin() { -1 } else { array.len as i64 };
                let mut path = array.path.clone();
                path.push(Step::Index(element));
                let value = gen_edit_value(rng, next_id);
                Some(EditSpec::Set { path, value })
            }
            3 => {
                let path = index.existing[rng.below(index.existing.len())].clone();
                Some(EditSpec::Delete { path })
            }
            4 => {
                let field = &index.fields[rng.below(index.fields.len())];
                let old = field.path.last().and_then(Step::key).unwrap();
                let available: Vec<&str> = KEYS
                    .iter()
                    .copied()
                    .filter(|key| !field.used_keys.iter().any(|used| used == key))
                    .collect();
                let to = if available.is_empty() || rng.below(10) == 0 {
                    old.to_owned()
                } else {
                    available[rng.below(available.len())].to_owned()
                };
                Some(EditSpec::Rename {
                    path: field.path.clone(),
                    to,
                })
            }
            _ => unreachable!(),
        };
        if let Some(edit) = edit {
            let mut candidate_working = working.clone();
            if apply_edit_to_model(&mut candidate_working, &edit).is_ok() {
                return Some(edit);
            }
        }
        choices.retain(|candidate| *candidate != choice);
    }
    None
}

fn gen_case(seed: u64) -> Case {
    let mut rng = Rng::new(seed ^ 0x4A53_4F4E_435F_5245);
    let style = gen_style(&mut rng);
    let mut next_id = 1;
    let root = gen_document(&mut rng, &mut next_id);
    let mut working = root.clone();
    let wanted = 1 + rng.below(4);
    let mut edits = Vec::new();
    for _ in 0..wanted {
        let Some(edit) = gen_one_edit(&mut rng, &working, &mut next_id) else {
            break;
        };
        if apply_edit_to_model(&mut working, &edit).is_err() {
            break;
        }
        edits.push(edit);
    }
    Case { root, style, edits }
}

fn set_model(node: &mut Node, path: &[Step], value: Node) -> Result<(), String> {
    if path.is_empty() {
        return Err("set path must not be empty".to_owned());
    }
    let (first, rest) = path.split_first().unwrap();
    match (&mut node.kind, first) {
        (NodeKind::Object(fields), Step::Key(key)) => {
            if let Some(index) = fields.iter().position(|field| &field.key == key) {
                if rest.is_empty() {
                    fields[index].value = value;
                } else {
                    set_model(&mut fields[index].value, rest, value)?;
                }
                node.stable = false;
                Ok(())
            } else {
                if rest.iter().any(|step| matches!(step, Step::Index(_))) {
                    return Err("cannot synthesize an array under a missing key".to_owned());
                }
                let mut wrapped = value;
                for step in rest.iter().rev() {
                    let Step::Key(nested) = step else {
                        unreachable!()
                    };
                    wrapped = Node::object(vec![Field {
                        key: nested.clone(),
                        value: wrapped,
                        leading: None,
                        trailing: None,
                    }]);
                }
                let moved = fields.last_mut().and_then(|field| field.trailing.take());
                fields.push(Field {
                    key: key.clone(),
                    value: wrapped,
                    leading: None,
                    trailing: moved,
                });
                node.stable = false;
                Ok(())
            }
        }
        (NodeKind::Array(items), Step::Index(index)) => {
            if rest.is_empty() {
                if *index == -1 || *index == items.len() as i64 {
                    items.push(value);
                    node.stable = false;
                    return Ok(());
                }
                if *index >= 0 && (*index as usize) < items.len() {
                    items[*index as usize] = value;
                    node.stable = false;
                    return Ok(());
                }
                return Err(format!(
                    "cannot set array index {index} with length {}",
                    items.len()
                ));
            }
            if *index >= 0 && (*index as usize) < items.len() {
                set_model(&mut items[*index as usize], rest, value)?;
                node.stable = false;
                Ok(())
            } else {
                Err(format!(
                    "cannot traverse array index {index} with length {}",
                    items.len()
                ))
            }
        }
        (NodeKind::Object(_), Step::Index(_)) => Err("index on object".to_owned()),
        (NodeKind::Array(_), Step::Key(_)) => Err("key on array".to_owned()),
        _ => Err("cannot traverse scalar".to_owned()),
    }
}

fn delete_model(node: &mut Node, path: &[Step]) -> Result<(), String> {
    let (first, rest) = path
        .split_first()
        .ok_or_else(|| "delete path must not be empty".to_owned())?;
    match (&mut node.kind, first) {
        (NodeKind::Object(fields), Step::Key(key)) => {
            let index = fields
                .iter()
                .position(|field| &field.key == key)
                .ok_or_else(|| format!("missing field {key}"))?;
            if rest.is_empty() {
                fields.remove(index);
            } else {
                delete_model(&mut fields[index].value, rest)?;
            }
            node.stable = false;
            Ok(())
        }
        (NodeKind::Array(items), Step::Index(index)) => {
            if *index < 0 || *index as usize >= items.len() {
                return Err(format!("missing array index {index}"));
            }
            let index = *index as usize;
            if rest.is_empty() {
                items.remove(index);
            } else {
                delete_model(&mut items[index], rest)?;
            }
            node.stable = false;
            Ok(())
        }
        (NodeKind::Object(_), Step::Index(_)) => Err("index on object".to_owned()),
        (NodeKind::Array(_), Step::Key(_)) => Err("key on array".to_owned()),
        _ => Err("cannot traverse scalar".to_owned()),
    }
}

fn rename_model(node: &mut Node, path: &[Step], to: &str) -> Result<(), String> {
    let (last, parent_path) = path
        .split_last()
        .ok_or_else(|| "rename path must not be empty".to_owned())?;
    let Step::Key(from) = last else {
        return Err("rename needs a key".to_owned());
    };
    rename_in_parent(node, parent_path, from, to)
}

fn rename_in_parent(
    node: &mut Node,
    parent_path: &[Step],
    from: &str,
    to: &str,
) -> Result<(), String> {
    if parent_path.is_empty() {
        let NodeKind::Object(fields) = &mut node.kind else {
            return Err("rename parent is not an object".to_owned());
        };
        let target = fields
            .iter()
            .enumerate()
            .rev()
            .find(|(_, field)| field.key == from)
            .map(|(index, _)| index)
            .ok_or_else(|| format!("missing field {from}"))?;
        let conflict = fields
            .iter()
            .enumerate()
            .any(|(index, field)| index != target && field.key == to);
        if conflict {
            return Err(format!("rename target {to} already exists"));
        }
        fields[target].key = to.to_owned();
        node.stable = false;
        return Ok(());
    }
    let (first, rest) = parent_path.split_first().unwrap();
    match (&mut node.kind, first) {
        (NodeKind::Object(fields), Step::Key(key)) => {
            let index = fields
                .iter()
                .position(|field| &field.key == key)
                .ok_or_else(|| format!("missing field {key}"))?;
            rename_in_parent(&mut fields[index].value, rest, from, to)?;
            node.stable = false;
            Ok(())
        }
        (NodeKind::Array(items), Step::Index(index)) => {
            if *index < 0 || *index as usize >= items.len() {
                return Err(format!("missing array index {index}"));
            }
            rename_in_parent(&mut items[*index as usize], rest, from, to)?;
            node.stable = false;
            Ok(())
        }
        (NodeKind::Object(_), Step::Index(_)) => Err("index on object".to_owned()),
        (NodeKind::Array(_), Step::Key(_)) => Err("key on array".to_owned()),
        _ => Err("cannot traverse scalar".to_owned()),
    }
}

fn apply_edit_to_model(node: &mut Node, edit: &EditSpec) -> Result<(), String> {
    match edit {
        EditSpec::Set { path, value } => set_model(node, path, value.clone()),
        EditSpec::Delete { path } => delete_model(node, path),
        EditSpec::Rename { path, to } => rename_model(node, path, to),
    }
}

#[derive(Clone, Debug)]
enum Outcome {
    Pass,
    Regression(String),
    Invalid(String),
}

fn parse_options() -> ParseOptions {
    ParseOptions {
        allow_comments: true,
        allow_loose_object_property_names: false,
        allow_trailing_commas: true,
    }
}

fn ast_range(value: &Value<'_>) -> jsonc_parser::common::Range {
    *value.range()
}

fn range_text(text: &str, range: jsonc_parser::common::Range) -> &str {
    &text[range.start..range.end]
}

fn collect_node_ranges(
    model: &Node,
    actual: &Value<'_>,
    ranges: &mut BTreeMap<u64, (usize, usize)>,
) -> Result<(), String> {
    if let Some(id) = model.id {
        let range = ast_range(actual);
        ranges.insert(id, (range.start, range.end));
    }
    match (&model.kind, actual) {
        (NodeKind::Array(items), Value::Array(array)) => {
            if items.len() != array.elements.len() {
                return Err("current array length mismatch".to_owned());
            }
            for (item, element) in items.iter().zip(&array.elements) {
                collect_node_ranges(item, element, ranges)?;
            }
            Ok(())
        }
        (NodeKind::Object(fields), Value::Object(object)) => {
            if fields.len() != object.properties.len() {
                return Err("current object length mismatch".to_owned());
            }
            for (field, property) in fields.iter().zip(&object.properties) {
                if field.key != property.name.as_str() {
                    return Err("current object key mismatch".to_owned());
                }
                collect_node_ranges(&field.value, &property.value, ranges)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn find_ast_value<'a, 'b>(root: &'b Value<'a>, path: &[Step]) -> Option<&'b Value<'a>> {
    let mut current = root;
    for step in path {
        current = match (current, step) {
            (Value::Object(object), Step::Key(key)) => object
                .properties
                .iter()
                .rev()
                .find(|property| property.name.as_str() == key)
                .map(|property| &property.value)?,
            (Value::Array(array), Step::Index(index)) => {
                if *index < 0 {
                    return None;
                }
                array.elements.get(*index as usize)?
            }
            _ => return None,
        };
    }
    Some(current)
}

fn line_format_offset(root: &Value<'_>, edit: &EditSpec) -> Option<usize> {
    let EditSpec::Set { path, .. } = edit else {
        return None;
    };
    let last = path.last()?;
    if find_ast_value(root, path).is_some() {
        if let Step::Index(index) = last
            && *index == -1
        {
            let parent = find_ast_value(root, &path[..path.len() - 1])?;
            let Value::Array(array) = parent else {
                return None;
            };
            return Some(
                array
                    .elements
                    .last()
                    .map(|element| ast_range(element).end)
                    .unwrap_or_else(|| ast_range(parent).start + 1),
            );
        }
        return None;
    }
    let mut prefix: &Value<'_> = root;
    let mut missing_index = 0;
    for (index, step) in path.iter().enumerate() {
        let Some(next) = find_ast_value(prefix, std::slice::from_ref(step)) else {
            missing_index = index;
            break;
        };
        prefix = next;
        if index + 1 == path.len() {
            missing_index = index + 1;
        }
    }
    if missing_index >= path.len() {
        return None;
    }
    match (prefix, &path[missing_index]) {
        (Value::Object(object), Step::Key(_)) => Some(
            object
                .properties
                .last()
                .map(|property| property.range.end)
                .unwrap_or_else(|| object.range.start + 1),
        ),
        (Value::Array(array), Step::Index(_)) => Some(
            array
                .elements
                .last()
                .map(|element| ast_range(element).end)
                .unwrap_or_else(|| array.range.start + 1),
        ),
        _ => None,
    }
}

fn line_bounds(text: &str, offset: usize) -> (usize, usize) {
    let bytes = text.as_bytes();
    let mut start = offset.min(text.len());
    while start > 0 && bytes[start - 1] != b'\n' && bytes[start - 1] != b'\r' {
        start -= 1;
    }
    let mut end = offset.min(text.len());
    while end < bytes.len() && bytes[end] != b'\n' && bytes[end] != b'\r' {
        end += 1;
    }
    (start, end)
}

fn node_is_compound(node: &Node) -> bool {
    matches!(node.kind, NodeKind::Object(_) | NodeKind::Array(_))
}

fn collect_compound_ids(node: &Node, ids: &mut Vec<u64>) {
    if let Some(id) = node.id
        && node_is_compound(node)
    {
        ids.push(id);
    }
    match &node.kind {
        NodeKind::Object(fields) => {
            for field in fields {
                collect_compound_ids(&field.value, ids);
            }
        }
        NodeKind::Array(items) => {
            for item in items {
                collect_compound_ids(item, ids);
            }
        }
        _ => {}
    }
}

fn collect_source_raw(
    model: &Node,
    actual: &Value<'_>,
    text: &str,
    map: &mut BTreeMap<u64, String>,
) -> Result<(), String> {
    if let Some(id) = model.id {
        map.insert(id, range_text(text, ast_range(actual)).to_owned());
    }
    match (&model.kind, actual) {
        (NodeKind::Null, Value::NullKeyword(_))
        | (NodeKind::Bool(_), Value::BooleanLit(_))
        | (NodeKind::Number(_), Value::NumberLit(_))
        | (NodeKind::String(_), Value::StringLit(_)) => Ok(()),
        (NodeKind::Array(items), Value::Array(array)) => {
            if items.len() != array.elements.len() {
                return Err("source array length mismatch".to_owned());
            }
            for (item, element) in items.iter().zip(&array.elements) {
                collect_source_raw(item, element, text, map)?;
            }
            Ok(())
        }
        (NodeKind::Object(fields), Value::Object(object)) => {
            if fields.len() != object.properties.len() {
                return Err("source object length mismatch".to_owned());
            }
            for (field, property) in fields.iter().zip(&object.properties) {
                if field.key != property.name.as_str() {
                    return Err("source object key mismatch".to_owned());
                }
                collect_source_raw(&field.value, &property.value, text, map)?;
            }
            Ok(())
        }
        _ => Err("source value kind mismatch".to_owned()),
    }
}

fn check_node(
    expected: &Node,
    actual: &Value<'_>,
    result_text: &str,
    expected_raw: &BTreeMap<u64, String>,
    relaxed: &BTreeSet<u64>,
    updates: &mut BTreeMap<u64, String>,
) -> Result<(), String> {
    if expected.stable
        && let Some(id) = expected.id
        && let Some(raw) = expected_raw.get(&id)
    {
        let actual_raw = range_text(result_text, ast_range(actual));
        if relaxed.contains(&id) {
            if actual_raw != raw {
                updates.insert(id, actual_raw.to_owned());
            }
        } else if actual_raw != raw {
            return Err(format!(
                "untouched span {id} changed: expected {raw:?}, got {actual_raw:?}"
            ));
        }
    }
    match (&expected.kind, actual) {
        (NodeKind::Null, Value::NullKeyword(_)) => Ok(()),
        (NodeKind::Bool(expected), Value::BooleanLit(actual)) => {
            if expected != &actual.value {
                Err(format!("boolean mismatch: {expected} != {}", actual.value))
            } else {
                Ok(())
            }
        }
        (NodeKind::Number(expected), Value::NumberLit(actual)) => {
            let actual = actual
                .value
                .parse::<i64>()
                .map_err(|error| format!("number parse failed for {:?}: {error}", actual.value))?;
            if expected != &actual {
                Err(format!("number mismatch: {expected} != {actual}"))
            } else {
                Ok(())
            }
        }
        (NodeKind::String(expected), Value::StringLit(actual)) => {
            if expected != actual.value.as_ref() {
                Err(format!(
                    "string mismatch: {expected:?} != {:?}",
                    actual.value
                ))
            } else {
                Ok(())
            }
        }
        (NodeKind::Array(items), Value::Array(array)) => {
            if items.len() != array.elements.len() {
                return Err(format!(
                    "array length mismatch: expected {}, got {}",
                    items.len(),
                    array.elements.len()
                ));
            }
            for (index, (item, element)) in items.iter().zip(&array.elements).enumerate() {
                check_node(item, element, result_text, expected_raw, relaxed, updates)
                    .map_err(|error| format!("array[{index}]: {error}"))?;
            }
            Ok(())
        }
        (NodeKind::Object(fields), Value::Object(object)) => {
            if fields.len() != object.properties.len() {
                return Err(format!(
                    "object property count mismatch: expected {}, got {}",
                    fields.len(),
                    object.properties.len()
                ));
            }
            for (index, (field, property)) in fields.iter().zip(&object.properties).enumerate() {
                if field.key != property.name.as_str() {
                    return Err(format!(
                        "object key order mismatch at {index}: expected {:?}, got {:?}",
                        field.key,
                        property.name.as_str()
                    ));
                }
                check_node(
                    &field.value,
                    &property.value,
                    result_text,
                    expected_raw,
                    relaxed,
                    updates,
                )
                .map_err(|error| format!("{}.{index}: {error}", field.key))?;
            }
            Ok(())
        }
        (expected_kind, actual) => Err(format!(
            "value kind mismatch at {:?}: expected {:?}, got {:?}",
            expected.id, expected_kind, actual
        )),
    }
}

fn collect_expected_comments(node: &Node, comments: &mut Vec<String>) {
    match &node.kind {
        NodeKind::Object(fields) => {
            for field in fields {
                if let Some(comment) = &field.leading {
                    comments.push(comment.raw.clone());
                }
                collect_expected_comments(&field.value, comments);
                if let Some(comment) = &field.trailing {
                    comments.push(comment.raw.clone());
                }
            }
        }
        NodeKind::Array(items) => {
            for item in items {
                collect_expected_comments(item, comments);
            }
        }
        _ => {}
    }
}

fn collect_text_comments(text: &str) -> Result<Vec<String>, String> {
    let mut scanner = Scanner::new(text);
    let mut comments = Vec::new();
    loop {
        match scanner.scan() {
            Ok(Some(Token::CommentLine(_) | Token::CommentBlock(_))) => {
                comments.push(text[scanner.token_start()..scanner.token_end()].to_owned());
            }
            Ok(Some(_)) => {}
            Ok(None) => return Ok(comments),
            Err(error) => return Err(format!("scan failed: {error}")),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum DetectedIndent {
    Tabs,
    Spaces(usize),
}

fn detect_indent(text: &str, eol: &str) -> Option<DetectedIndent> {
    for line in text.split(eol) {
        let whitespace_len = line
            .bytes()
            .take_while(|byte| *byte == b' ' || *byte == b'\t')
            .count();
        if whitespace_len == 0 || whitespace_len == line.len() {
            continue;
        }
        let whitespace = &line[..whitespace_len];
        if whitespace.bytes().all(|byte| byte == b'\t') {
            return Some(DetectedIndent::Tabs);
        }
        if whitespace.bytes().all(|byte| byte == b' ') {
            return Some(DetectedIndent::Spaces(whitespace.len()));
        }
    }
    None
}

fn check_style_invariants(previous: &str, text: &str) -> Result<(), String> {
    let expected_eol = if previous.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    match expected_eol {
        "\n" => {
            if text.contains('\r') {
                return Err("LF document gained a carriage return".to_owned());
            }
        }
        "\r\n" => {
            let bytes = text.as_bytes();
            for (index, byte) in bytes.iter().enumerate() {
                if *byte == b'\n' && (index == 0 || bytes[index - 1] != b'\r') {
                    return Err(format!("CRLF document gained a bare LF at byte {index}"));
                }
            }
        }
        _ => {}
    }
    let Some(expected_indent) = detect_indent(previous, expected_eol) else {
        return Ok(());
    };
    for line in text.split(expected_eol) {
        let whitespace_len = line
            .bytes()
            .take_while(|byte| *byte == b' ' || *byte == b'\t')
            .count();
        if whitespace_len == 0 {
            continue;
        }
        let whitespace = &line[..whitespace_len];
        match expected_indent {
            DetectedIndent::Tabs => {
                if whitespace.bytes().any(|byte| byte != b'\t') {
                    return Err(format!("tab-indented document gained spaces: {line:?}"));
                }
            }
            DetectedIndent::Spaces(width) => {
                if whitespace.len() % width != 0 || whitespace.bytes().any(|byte| byte != b' ') {
                    return Err(format!(
                        "{width}-space document gained different indentation: {line:?}"
                    ));
                }
            }
        }
    }
    Ok(())
}

fn check_document(
    model: &Node,
    previous_text: &str,
    text: &str,
    expected_raw: &mut BTreeMap<u64, String>,
    relaxed: &BTreeSet<u64>,
) -> Result<(), String> {
    let options = parse_options();
    let parsed = parse_to_ast(text, &CollectOptions::default(), &options)
        .map_err(|error| format!("result failed to parse: {error}\n{text}"))?;
    let root = parsed
        .value
        .as_ref()
        .ok_or_else(|| format!("result has no root\n{text}"))?;
    let mut updates = BTreeMap::new();
    check_node(model, root, text, expected_raw, relaxed, &mut updates)?;

    let expected_json = serialize_node(model);
    let expected_value = parse_to_value(&expected_json, &options)
        .map_err(|error| format!("expected value failed to parse: {error}\n{expected_json}"))?;
    let actual_value = parse_to_value(text, &options)
        .map_err(|error| format!("result failed to parse as value: {error}\n{text}"))?;
    if actual_value != expected_value {
        return Err(format!(
            "parsed value mismatch\nexpected: {expected_json}\nresult:\n{text}"
        ));
    }

    let mut expected_comments = Vec::new();
    collect_expected_comments(model, &mut expected_comments);
    let actual_comments = collect_text_comments(text)?;
    if actual_comments != expected_comments {
        return Err(format!(
            "comments changed\nexpected: {expected_comments:?}\nactual: {actual_comments:?}\nresult:\n{text}"
        ));
    }
    check_style_invariants(previous_text, text)?;
    expected_raw.extend(updates);
    Ok(())
}

fn check_case(case: &Case) -> Outcome {
    if case.edits.is_empty() {
        return Outcome::Pass;
    }
    let source = render_document(case);
    let options = parse_options();
    let parsed_source = match parse_to_ast(&source, &CollectOptions::default(), &options) {
        Ok(parsed) => parsed,
        Err(error) => {
            return Outcome::Invalid(format!("generated source failed to parse: {error}"));
        }
    };
    let Some(source_root) = parsed_source.value.as_ref() else {
        return Outcome::Invalid("generated source has no root".to_owned());
    };
    let mut source_raw = BTreeMap::new();
    if let Err(error) = collect_source_raw(&case.root, source_root, &source, &mut source_raw) {
        return Outcome::Invalid(error);
    }
    let mut model = case.root.clone();
    let mut current = source.clone();
    let mut rust_edits = Vec::new();
    for (index, edit_spec) in case.edits.iter().enumerate() {
        let parsed_current = match parse_to_ast(&current, &CollectOptions::default(), &options) {
            Ok(parsed) => parsed,
            Err(error) => {
                return Outcome::Regression(format!(
                    "current document failed to parse before edit {index}: {error}\n{current}"
                ));
            }
        };
        let Some(current_root) = parsed_current.value.as_ref() else {
            return Outcome::Regression(format!(
                "current document has no root before edit {index}\n{current}"
            ));
        };
        let mut relaxed = BTreeSet::new();
        if let Some(offset) = line_format_offset(current_root, edit_spec) {
            let (line_start, line_end) = line_bounds(&current, offset);
            let mut ranges = BTreeMap::new();
            if let Err(error) = collect_node_ranges(&model, current_root, &mut ranges) {
                return Outcome::Invalid(error);
            }
            let mut compound_ids = Vec::new();
            collect_compound_ids(&model, &mut compound_ids);
            for id in compound_ids {
                if let Some(&(start, end)) = ranges.get(&id)
                    && start < line_end
                    && end > line_start
                {
                    relaxed.insert(id);
                }
            }
        }
        if let Err(error) = apply_edit_to_model(&mut model, edit_spec) {
            return Outcome::Invalid(error);
        }
        let edit = edit_spec.to_edit();
        rust_edits.push(edit.clone());
        let next = match apply_edits(&current, std::slice::from_ref(&edit)) {
            Ok(next) => next,
            Err(error) => {
                return Outcome::Regression(format!(
                    "edit {index} failed: {error}\nsource:\n{source}\ncurrent:\n{current}\nedit: {edit:?}"
                ));
            }
        };
        if let Err(error) = check_document(&model, &current, &next, &mut source_raw, &relaxed) {
            return Outcome::Regression(format!(
                "edit {index} broke preservation: {error}\nedit: {edit:?}\nsource:\n{source}"
            ));
        }
        if let Ok(cumulative) = apply_edits(&source, &rust_edits)
            && cumulative != next
        {
            return Outcome::Regression(format!(
                "cumulative edit {index} differed from incremental result\nsource:\n{source}\nedits: {rust_edits:?}\nincremental:\n{next}\ncumulative:\n{cumulative}"
            ));
        }
        if edit_spec.repeated_is_idempotent() {
            let repeated = match apply_edits(&next, std::slice::from_ref(&edit)) {
                Ok(repeated) => repeated,
                Err(error) => {
                    return Outcome::Regression(format!(
                        "repeated edit {index} failed: {error}\nresult:\n{next}\nedit: {edit:?}"
                    ));
                }
            };
            if repeated != next {
                return Outcome::Regression(format!(
                    "repeated edit {index} changed the document\nafter one:\n{next}\nafter two:\n{repeated}\nedit: {edit:?}"
                ));
            }
            let mut doubled = rust_edits.clone();
            doubled.push(edit.clone());
            match apply_edits(&source, &doubled) {
                Ok(result) if result == next => {}
                Ok(result) => {
                    return Outcome::Regression(format!(
                        "repeated edit {index} in a batch differed\nexpected:\n{next}\ngot:\n{result}"
                    ));
                }
                Err(error) => {
                    return Outcome::Regression(format!(
                        "repeated edit {index} in a batch failed: {error}"
                    ));
                }
            }
        }
        current = next;
    }
    Outcome::Pass
}

fn remove_nth_comment(case: &Case, target: usize) -> Option<Case> {
    fn visit(node: &mut Node, seen: &mut usize, target: usize) -> bool {
        match &mut node.kind {
            NodeKind::Object(fields) => {
                for field in fields {
                    if field.leading.is_some() {
                        if *seen == target {
                            field.leading = None;
                            return true;
                        }
                        *seen += 1;
                    }
                    if visit(&mut field.value, seen, target) {
                        return true;
                    }
                    if field.trailing.is_some() {
                        if *seen == target {
                            field.trailing = None;
                            return true;
                        }
                        *seen += 1;
                    }
                }
                false
            }
            NodeKind::Array(items) => {
                for item in items {
                    if visit(item, seen, target) {
                        return true;
                    }
                }
                false
            }
            _ => false,
        }
    }
    let mut candidate = case.clone();
    let mut seen = 0;
    if visit(&mut candidate.root, &mut seen, target) {
        Some(candidate)
    } else {
        None
    }
}

fn remove_nth_node(case: &Case, target: usize) -> Option<Case> {
    fn visit(node: &mut Node, seen: &mut usize, target: usize) -> bool {
        match &mut node.kind {
            NodeKind::Object(fields) => {
                for index in 0..fields.len() {
                    if *seen == target {
                        fields.remove(index);
                        return true;
                    }
                    *seen += 1;
                    if visit(&mut fields[index].value, seen, target) {
                        return true;
                    }
                }
                false
            }
            NodeKind::Array(items) => {
                for index in 0..items.len() {
                    if *seen == target {
                        items.remove(index);
                        return true;
                    }
                    *seen += 1;
                    if visit(&mut items[index], seen, target) {
                        return true;
                    }
                }
                false
            }
            _ => false,
        }
    }
    let mut candidate = case.clone();
    let mut seen = 0;
    if visit(&mut candidate.root, &mut seen, target) {
        Some(candidate)
    } else {
        None
    }
}

fn shrink_case(case: &Case, check: &impl Fn(&Case) -> Outcome) -> (Case, String) {
    let mut best = case.clone();
    let mut message = match check(&best) {
        Outcome::Regression(message) => message,
        _ => panic!("shrink_case called on a passing or invalid case"),
    };
    loop {
        let mut improved = false;
        for edit_index in 0..best.edits.len() {
            let mut candidate = best.clone();
            candidate.edits.remove(edit_index);
            if let Outcome::Regression(candidate_message) = check(&candidate) {
                best = candidate;
                message = candidate_message;
                improved = true;
                break;
            }
        }
        if improved {
            continue;
        }
        let mut comment_total = 0usize;
        fn count_comments(node: &Node, total: &mut usize) {
            match &node.kind {
                NodeKind::Object(fields) => {
                    for field in fields {
                        if field.leading.is_some() {
                            *total += 1;
                        }
                        count_comments(&field.value, total);
                        if field.trailing.is_some() {
                            *total += 1;
                        }
                    }
                }
                NodeKind::Array(items) => {
                    for item in items {
                        count_comments(item, total);
                    }
                }
                _ => {}
            }
        }
        count_comments(&best.root, &mut comment_total);
        for comment_index in 0..comment_total {
            if let Some(candidate) = remove_nth_comment(&best, comment_index)
                && let Outcome::Regression(candidate_message) = check(&candidate)
            {
                best = candidate;
                message = candidate_message;
                improved = true;
                break;
            }
        }
        if improved {
            continue;
        }
        let mut node_total = 0usize;
        fn count_nodes(node: &Node, total: &mut usize) {
            match &node.kind {
                NodeKind::Object(fields) => {
                    for field in fields {
                        *total += 1;
                        count_nodes(&field.value, total);
                    }
                }
                NodeKind::Array(items) => {
                    for item in items {
                        *total += 1;
                        count_nodes(item, total);
                    }
                }
                _ => {}
            }
        }
        count_nodes(&best.root, &mut node_total);
        for node_index in 0..node_total {
            if let Some(candidate) = remove_nth_node(&best, node_index)
                && let Outcome::Regression(candidate_message) = check(&candidate)
            {
                best = candidate;
                message = candidate_message;
                improved = true;
                break;
            }
        }
        if !improved {
            return (best, message);
        }
    }
}

fn run_case(seed: u64, case: Case) {
    match check_case(&case) {
        Outcome::Pass => {}
        Outcome::Invalid(message) => {
            panic!("generated preservation case {seed} is invalid: {message}")
        }
        Outcome::Regression(message) => {
            let (minimized, minimized_message) = shrink_case(&case, &check_case);
            panic!(
                "preservation case failed for seed {seed} (replay with TURBO_JSON_REWRITE_SEED={seed}): \
                 {message}\nminimized: {minimized_message}\nstyle: {:?}\nsource:\n{}\nedits: {:?}",
                minimized.style,
                render_document(&minimized),
                minimized.edits
            );
        }
    }
}

#[allow(clippy::disallowed_methods)]
fn configured_seed() -> Option<u64> {
    std::env::var("TURBO_JSON_REWRITE_SEED")
        .ok()
        .and_then(|value| value.parse().ok())
}

#[allow(clippy::disallowed_methods)]
fn configured_cases(default: usize) -> usize {
    std::env::var("TURBO_JSON_REWRITE_CASES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
        .min(MAX_CASES)
}

fn run_generated_cases(default_cases: usize) {
    let seed = configured_seed();
    let cases = if seed.is_some() {
        1
    } else {
        configured_cases(default_cases)
    };
    for index in 0..cases {
        let case_seed = seed.unwrap_or(index as u64);
        run_case(case_seed, gen_case(case_seed));
    }
}

#[test]
fn generated_jsonc_edits_preserve_values_comments_and_untouched_spans() {
    run_generated_cases(DEFAULT_CASES);
}

#[test]
#[ignore = "extended generated exploration; run with --ignored"]
fn extended_generated_jsonc_rewrite_exploration() {
    run_generated_cases(EXTENDED_CASES);
}
