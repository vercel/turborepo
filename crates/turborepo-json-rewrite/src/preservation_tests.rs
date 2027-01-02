#![allow(clippy::unwrap_used)]

use std::collections::{BTreeMap, BTreeSet};

use jsonc_parser::{
    CollectOptions, ParseOptions, Scanner, ast::Value, common::Ranged as _, parse_to_ast,
    parse_to_value, tokens::Token,
};
use proptest::prelude::*;

use crate::{Edit, PathSegment, apply_edits, set_path, unset_path};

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

#[derive(Clone, Copy, Debug)]
enum PlanKind {
    SetExisting,
    SetNew,
    SetAppend,
    Delete,
    Rename,
}

#[derive(Clone, Debug)]
struct EditPlan {
    kind: PlanKind,
    path_selector: usize,
    key_selector: usize,
    extra_depth: bool,
    append_back: bool,
    rename_same: bool,
    value: Node,
}

#[derive(Clone, Debug)]
struct Case {
    root: Node,
    style: Style,
    plans: Vec<EditPlan>,
}

fn step_to_segment(step: &Step) -> PathSegment {
    match step {
        Step::Key(key) => PathSegment::Key(key.clone()),
        Step::Index(index) => PathSegment::Index(*index),
    }
}

fn scalar_strategy() -> impl Strategy<Value = NodeKind> {
    prop_oneof![
        Just(NodeKind::Null),
        any::<bool>().prop_map(NodeKind::Bool),
        (-20i64..=80).prop_map(NodeKind::Number),
        prop::sample::select(STRINGS.to_vec()).prop_map(|value| NodeKind::String(value.to_owned())),
    ]
}

fn comment_strategy() -> impl Strategy<Value = Comment> {
    (any::<bool>(), 0usize..1000).prop_map(|(block, id)| Comment {
        raw: if block {
            format!("/* note {id} */")
        } else {
            format!("// note {id}")
        },
    })
}

fn plain_node_strategy(depth: usize) -> BoxedStrategy<Node> {
    if depth >= 2 {
        scalar_strategy()
            .prop_map(|kind| Node::new(None, false, kind))
            .boxed()
    } else {
        prop_oneof![
            3 => scalar_strategy().prop_map(|kind| Node::new(None, false, kind)),
            1 => prop::collection::vec(plain_node_strategy(depth + 1), 0..=3)
                .prop_map(|items| Node::new(None, false, NodeKind::Array(items))),
            1 => plain_fields_strategy(depth + 1, 0, 2)
                .prop_map(|fields| Node::new(None, false, NodeKind::Object(fields))),
        ]
        .boxed()
    }
}

fn plain_fields_strategy(depth: usize, min: usize, max: usize) -> BoxedStrategy<Vec<Field>> {
    prop::sample::subsequence(KEYS.to_vec(), min..=max)
        .prop_flat_map(move |keys| {
            let count = keys.len();
            prop::collection::vec(plain_node_strategy(depth), count)
                .prop_map(move |values| {
                    keys.iter()
                        .zip(values)
                        .map(|(key, value)| Field {
                            key: (*key).to_owned(),
                            value,
                            leading: None,
                            trailing: None,
                        })
                        .collect()
                })
                .boxed()
        })
        .boxed()
}

fn document_node_strategy(depth: usize) -> BoxedStrategy<Node> {
    if depth >= 3 {
        scalar_strategy()
            .prop_map(|kind| Node::new(None, true, kind))
            .boxed()
    } else {
        prop_oneof![
            3 => scalar_strategy().prop_map(|kind| Node::new(None, true, kind)),
            1 => prop::collection::vec(document_node_strategy(depth + 1), 0..=3)
                .prop_map(|items| Node::new(None, true, NodeKind::Array(items))),
            1 => document_fields_strategy(depth + 1, 0, 2)
                .prop_map(|fields| Node::new(None, true, NodeKind::Object(fields))),
        ]
        .boxed()
    }
}

fn document_fields_strategy(depth: usize, min: usize, max: usize) -> BoxedStrategy<Vec<Field>> {
    prop::sample::subsequence(KEYS.to_vec(), min..=max)
        .prop_flat_map(move |keys| {
            let count = keys.len();
            prop::collection::vec(
                (
                    document_node_strategy(depth),
                    prop::option::of(comment_strategy()),
                    prop::option::of(comment_strategy()),
                ),
                count,
            )
            .prop_map(move |contents| {
                keys.iter()
                    .zip(contents)
                    .map(|(key, (value, leading, trailing))| Field {
                        key: (*key).to_owned(),
                        value,
                        leading,
                        trailing,
                    })
                    .collect()
            })
            .boxed()
        })
        .boxed()
}

fn style_strategy() -> impl Strategy<Value = Style> {
    (
        prop_oneof![Just("\n"), Just("\r\n")],
        prop::sample::select(vec![Indent::Spaces(2), Indent::Spaces(4), Indent::Tab]),
        any::<bool>(),
        prop_oneof![Just(": "), Just(" : "), Just(":  ")],
        any::<bool>(),
    )
        .prop_map(
            |(eol, indent, trailing_comma, colon_gap, inline_arrays)| Style {
                eol,
                indent,
                trailing_comma,
                colon_gap,
                inline_arrays,
            },
        )
}

fn plan_kind_strategy() -> impl Strategy<Value = PlanKind> {
    prop_oneof![
        4 => Just(PlanKind::SetExisting),
        4 => Just(PlanKind::SetNew),
        2 => Just(PlanKind::SetAppend),
        4 => Just(PlanKind::Delete),
        3 => Just(PlanKind::Rename),
    ]
}

fn edit_plan_strategy() -> impl Strategy<Value = EditPlan> {
    (
        plan_kind_strategy(),
        0usize..64,
        0usize..64,
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        plain_node_strategy(1),
    )
        .prop_map(
            |(kind, path_selector, key_selector, extra_depth, append_back, rename_same, value)| {
                EditPlan {
                    kind,
                    path_selector,
                    key_selector,
                    extra_depth,
                    append_back,
                    rename_same,
                    value,
                }
            },
        )
}

fn case_strategy() -> impl Strategy<Value = Case> {
    (
        style_strategy(),
        document_fields_strategy(1, 1, 3),
        prop::collection::vec(edit_plan_strategy(), 1..=4),
    )
        .prop_map(|(style, fields, plans)| {
            let mut root = Node::new(None, true, NodeKind::Object(fields));
            let mut next_id = 1;
            assign_ids(&mut root, &mut next_id);
            Case { root, style, plans }
        })
}

fn assign_ids(node: &mut Node, next_id: &mut u64) {
    node.id = Some(*next_id);
    *next_id += 1;
    match &mut node.kind {
        NodeKind::Object(fields) => {
            for field in fields {
                assign_ids(&mut field.value, next_id);
            }
        }
        NodeKind::Array(items) => {
            for item in items {
                assign_ids(item, next_id);
            }
        }
        _ => {}
    }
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

fn resolve_plan(plan: &EditPlan, root: &Node) -> EditSpec {
    let index = index_model(root);
    let chosen = match plan.kind {
        PlanKind::SetExisting => {
            if index.existing.is_empty() {
                None
            } else {
                let path = index.existing[plan.path_selector % index.existing.len()].clone();
                Some(EditSpec::Set {
                    path,
                    value: plan.value.clone(),
                })
            }
        }
        PlanKind::SetNew => {
            let candidates: Vec<(&ObjectRef, Vec<&'static str>)> = index
                .objects
                .iter()
                .filter_map(|object| {
                    let missing: Vec<&'static str> = KEYS
                        .iter()
                        .copied()
                        .filter(|key| !object.used_keys.iter().any(|used| used == key))
                        .collect();
                    (!missing.is_empty()).then_some((object, missing))
                })
                .collect();
            if candidates.is_empty() {
                None
            } else {
                let (object, missing) = &candidates[plan.path_selector % candidates.len()];
                let first = missing[plan.key_selector % missing.len()];
                let mut path = object.path.clone();
                path.push(Step::Key(first.to_owned()));
                if plan.extra_depth {
                    let second = KEYS[(plan.key_selector + 1) % KEYS.len()];
                    if second != first {
                        path.push(Step::Key(second.to_owned()));
                    }
                }
                Some(EditSpec::Set {
                    path,
                    value: plan.value.clone(),
                })
            }
        }
        PlanKind::SetAppend => {
            if index.arrays.is_empty() {
                None
            } else {
                let array = &index.arrays[plan.path_selector % index.arrays.len()];
                let element = if plan.append_back {
                    array.len as i64
                } else {
                    -1
                };
                let mut path = array.path.clone();
                path.push(Step::Index(element));
                Some(EditSpec::Set {
                    path,
                    value: plan.value.clone(),
                })
            }
        }
        PlanKind::Delete => {
            if index.existing.is_empty() {
                None
            } else {
                let path = index.existing[plan.path_selector % index.existing.len()].clone();
                Some(EditSpec::Delete { path })
            }
        }
        PlanKind::Rename => {
            if index.fields.is_empty() {
                None
            } else {
                let field = &index.fields[plan.path_selector % index.fields.len()];
                let old = field.path.last().and_then(Step::key).unwrap();
                let available: Vec<&str> = KEYS
                    .iter()
                    .copied()
                    .filter(|key| !field.used_keys.iter().any(|used| used == key))
                    .collect();
                let to = if plan.rename_same || available.is_empty() {
                    old.to_owned()
                } else {
                    available[plan.key_selector % available.len()].to_owned()
                };
                Some(EditSpec::Rename {
                    path: field.path.clone(),
                    to,
                })
            }
        }
    };
    if let Some(edit) = chosen {
        return edit;
    }
    if !index.existing.is_empty() {
        return EditSpec::Set {
            path: index.existing[0].clone(),
            value: plan.value.clone(),
        };
    }
    let object = &index.objects[0];
    let first = KEYS
        .iter()
        .copied()
        .find(|key| !object.used_keys.iter().any(|used| used == key))
        .unwrap();
    EditSpec::Set {
        path: vec![Step::Key(first.to_owned())],
        value: plan.value.clone(),
    }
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
                // `edit.rs` inserts `,"key": value` at `previous.range.end`, before
                // any trailing comment on the previous last property's line, so that
                // trailing comment ends up attached to the newly appended property.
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
    if find_ast_value(root, path).is_some() {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
    if let Some(actual_indent) = detect_indent(text, expected_eol)
        && actual_indent != expected_indent
    {
        return Err(format!(
            "document indentation unit changed from {expected_indent:?} to {actual_indent:?}"
        ));
    }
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
            "comments changed\nexpected: {expected_comments:?}\nactual: \
             {actual_comments:?}\nresult:\n{text}"
        ));
    }
    check_style_invariants(previous_text, text)?;
    expected_raw.extend(updates);
    Ok(())
}

fn check_case(case: &Case) -> Result<(), String> {
    let source = render_document(case);
    let options = parse_options();
    let parsed_source = parse_to_ast(&source, &CollectOptions::default(), &options)
        .map_err(|error| format!("generated source failed to parse: {error}\n{source}"))?;
    let Some(source_root) = parsed_source.value.as_ref() else {
        return Err(format!("generated source has no root\n{source}"));
    };
    let mut source_raw = BTreeMap::new();
    collect_source_raw(&case.root, source_root, &source, &mut source_raw)?;
    let mut model = case.root.clone();
    let mut current = source.clone();
    let mut rust_edits = Vec::new();
    for (index, plan) in case.plans.iter().enumerate() {
        let edit_spec = resolve_plan(plan, &model);
        let parsed_current =
            parse_to_ast(&current, &CollectOptions::default(), &options).map_err(|error| {
                format!("current document failed to parse before edit {index}: {error}\n{current}")
            })?;
        let Some(current_root) = parsed_current.value.as_ref() else {
            return Err(format!(
                "current document has no root before edit {index}\n{current}"
            ));
        };
        let mut relaxed = BTreeSet::new();
        if let Some(offset) = line_format_offset(current_root, &edit_spec) {
            let (line_start, line_end) = line_bounds(&current, offset);
            let mut ranges = BTreeMap::new();
            collect_node_ranges(&model, current_root, &mut ranges)?;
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
        apply_edit_to_model(&mut model, &edit_spec).map_err(|error| {
            format!("resolved edit {index} was invalid: {error}\nedit: {edit_spec:?}")
        })?;
        let edit = edit_spec.to_edit();
        rust_edits.push(edit.clone());
        let next = apply_edits(&current, std::slice::from_ref(&edit)).map_err(|error| {
            format!(
                "edit {index} failed: {error}\nsource:\n{source}\ncurrent:\n{current}\nedit: \
                 {edit:?}"
            )
        })?;
        if let Err(error) = check_document(&model, &current, &next, &mut source_raw, &relaxed) {
            return Err(format!(
                "edit {index} broke preservation: {error}\nedit: {edit:?}\nsource:\n{source}"
            ));
        }
        let cumulative = apply_edits(&source, &rust_edits).map_err(|error| {
            format!(
                "cumulative edit {index} failed: {error}\nsource:\n{source}\nedits: {rust_edits:?}"
            )
        })?;
        if cumulative != next {
            return Err(format!(
                "cumulative edit {index} differed from incremental \
                 result\nsource:\n{source}\nedits: \
                 {rust_edits:?}\nincremental:\n{next}\ncumulative:\n{cumulative}"
            ));
        }
        if edit_spec.repeated_is_idempotent() {
            let repeated = apply_edits(&next, std::slice::from_ref(&edit)).map_err(|error| {
                format!("repeated edit {index} failed: {error}\nresult:\n{next}\nedit: {edit:?}")
            })?;
            if repeated != next {
                return Err(format!(
                    "repeated edit {index} changed the document\nafter one:\n{next}\nafter \
                     two:\n{repeated}\nedit: {edit:?}"
                ));
            }
            let mut doubled = rust_edits.clone();
            doubled.push(edit.clone());
            match apply_edits(&source, &doubled) {
                Ok(result) if result == next => {}
                Ok(result) => {
                    return Err(format!(
                        "repeated edit {index} in a batch \
                         differed\nexpected:\n{next}\ngot:\n{result}"
                    ));
                }
                Err(error) => {
                    return Err(format!("repeated edit {index} in a batch failed: {error}"));
                }
            }
        }
        current = next;
    }
    Ok(())
}

fn assert_case(case: &Case) -> Result<(), TestCaseError> {
    check_case(case).map_err(|message| {
        let source = render_document(case);
        TestCaseError::fail(format!(
            "{message}\nstyle: {:?}\nsource:\n{source}\nplans: {:?}",
            case.style, case.plans
        ))
    })
}

#[derive(Clone, Debug)]
struct PathEditCase {
    style: Style,
    leading_comment: Option<Comment>,
    trailing_comment: Option<Comment>,
    team_key_variant: &'static str,
    include_team_key: bool,
    include_other_case_team_key: bool,
    nested_target: bool,
    match_case_sensitive: bool,
    new_value: &'static str,
}

fn path_edit_case_strategy() -> impl Strategy<Value = PathEditCase> {
    (
        style_strategy(),
        proptest::option::of(comment_strategy()),
        proptest::option::of(comment_strategy()),
        prop::sample::select(vec!["teamId", "teamid", "TEAMID"]),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        prop::sample::select(vec![
            "\"team_new\"",
            "\"https://cache.example\"",
            "true",
            "42",
        ]),
    )
        .prop_map(
            |(
                style,
                leading_comment,
                trailing_comment,
                team_key_variant,
                include_team_key,
                include_other_case_team_key,
                nested_target,
                match_case_sensitive,
                new_value,
            )| PathEditCase {
                style,
                leading_comment,
                trailing_comment,
                team_key_variant,
                include_team_key,
                include_other_case_team_key,
                nested_target,
                match_case_sensitive,
                new_value,
            },
        )
}

fn render_path_edit_document(case: &PathEditCase) -> String {
    let eol = case.style.eol;
    let indent = case.style.indent_for(1);
    let inner_indent = case.style.indent_for(2);
    let gap = case.style.colon_gap;
    let mut entries = Vec::new();
    entries.push(format!(r#"{indent}"apiurl"{gap}"https://keep.example""#));
    if case.include_team_key {
        entries.push(format!(
            r#"{indent}"{}"{gap}"team_old""#,
            case.team_key_variant
        ));
    }
    if case.include_other_case_team_key {
        entries.push(format!(r#"{indent}"TeamId"{gap}"team_mixed""#));
    }
    if case.nested_target {
        let trailing = if case.style.trailing_comma { "," } else { "" };
        entries.push(format!(
            r#"{indent}"remoteCache"{gap}{{{eol}{inner_indent}"enabled"{gap}true{trailing}{eol}{indent}}}"#
        ));
    }
    entries.push(format!(r#"{indent}"timeout"{gap}30"#));

    let mut doc = String::new();
    if let Some(comment) = &case.leading_comment {
        doc.push_str(&comment.raw);
        doc.push_str(eol);
    }
    doc.push('{');
    doc.push_str(eol);
    for (idx, entry) in entries.iter().enumerate() {
        doc.push_str(entry);
        let is_last = idx + 1 == entries.len();
        if !is_last || case.style.trailing_comma {
            doc.push(',');
        }
        doc.push_str(eol);
    }
    doc.push('}');
    if let Some(comment) = &case.trailing_comment {
        doc.push_str(eol);
        doc.push_str(&comment.raw);
    }
    doc
}

fn check_path_edit_case(case: &PathEditCase) -> Result<(), String> {
    let source = render_path_edit_document(case);
    let options = parse_options();
    let path: &[&str] = if case.nested_target {
        &["remoteCache", "apiUrl"]
    } else {
        &["teamId"]
    };

    let after_set = set_path(&source, path, case.new_value)
        .map_err(|err| format!("set_path failed: {err}\nsource:\n{source}"))?;
    let parsed_after_set = parse_to_value(&after_set, &options)
        .map_err(|err| format!("set_path produced invalid JSONC: {err}\n{after_set}"))?
        .ok_or_else(|| format!("set_path produced empty document\n{after_set}"))?;
    let jsonc_parser::JsonValue::Object(set_obj) = &parsed_after_set else {
        return Err(format!("expected object after set_path\n{after_set}"));
    };
    let expected_val = parse_to_value(case.new_value, &options)
        .map_err(|err| err.to_string())?
        .ok_or_else(|| "empty expected value".to_owned())?;

    if case.nested_target {
        let Some(jsonc_parser::JsonValue::Object(rc)) = set_obj.get("remoteCache") else {
            return Err(format!("missing remoteCache object\n{after_set}"));
        };
        if rc.get("apiUrl") != Some(&expected_val) {
            return Err(format!(
                "nested set_path value mismatch: got {:?}",
                rc.get("apiUrl")
            ));
        }
        if rc.get("enabled") != Some(&jsonc_parser::JsonValue::Boolean(true)) {
            return Err(format!(
                "set_path lost sibling remoteCache.enabled\n{after_set}"
            ));
        }
    } else if set_obj.get("teamId") != Some(&expected_val) {
        return Err(format!(
            "top-level set_path value mismatch: got {:?}",
            set_obj.get("teamId")
        ));
    }
    if set_obj.get("apiurl")
        != Some(&jsonc_parser::JsonValue::String(
            "https://keep.example".into(),
        ))
        || set_obj.get("timeout") != Some(&jsonc_parser::JsonValue::Number("30"))
    {
        return Err(format!("set_path modified untouched siblings\n{after_set}"));
    }
    for comment in case
        .leading_comment
        .iter()
        .chain(case.trailing_comment.iter())
    {
        if !after_set.contains(&comment.raw) {
            return Err(format!(
                "set_path dropped outer comment {}\n{after_set}",
                comment.raw
            ));
        }
    }
    let repeated_set = set_path(&after_set, path, case.new_value)
        .map_err(|err| format!("repeated set_path failed: {err}\n{after_set}"))?;
    if repeated_set != after_set {
        return Err(format!(
            "set_path was not idempotent\nfirst:\n{after_set}\nsecond:\n{repeated_set}"
        ));
    }

    let after_unset = unset_path(&after_set, path, case.match_case_sensitive)
        .map_err(|err| format!("unset_path failed: {err}\n{after_set}"))?
        .ok_or_else(|| format!("unset_path missed path just written by set_path\n{after_set}"))?;
    let parsed_after_unset = parse_to_value(&after_unset, &options)
        .map_err(|err| format!("unset_path produced invalid JSONC: {err}\n{after_unset}"))?
        .ok_or_else(|| format!("unset_path produced empty document\n{after_unset}"))?;
    let jsonc_parser::JsonValue::Object(unset_obj) = &parsed_after_unset else {
        return Err(format!("expected object after unset_path\n{after_unset}"));
    };

    if case.nested_target {
        let Some(jsonc_parser::JsonValue::Object(rc)) = unset_obj.get("remoteCache") else {
            return Err(format!(
                "missing remoteCache object after unset\n{after_unset}"
            ));
        };
        if rc.get("apiUrl").is_some() {
            return Err(format!(
                "unset_path did not remove remoteCache.apiUrl\n{after_unset}"
            ));
        }
        if rc.get("enabled") != Some(&jsonc_parser::JsonValue::Boolean(true)) {
            return Err(format!(
                "unset_path lost sibling remoteCache.enabled\n{after_unset}"
            ));
        }
    } else {
        if unset_obj.get("teamId").is_some() {
            return Err(format!("unset_path did not remove teamId\n{after_unset}"));
        }
        if !case.match_case_sensitive
            && ["teamId", "teamid", "TEAMID", "TeamId"]
                .iter()
                .any(|key| unset_obj.get(key).is_some())
        {
            return Err(format!(
                "case-insensitive unset_path left a teamId variant\n{after_unset}"
            ));
        }
        if case.match_case_sensitive
            && case.include_other_case_team_key
            && unset_obj.get("TeamId")
                != Some(&jsonc_parser::JsonValue::String("team_mixed".into()))
        {
            return Err(format!(
                "case-sensitive unset_path removed different-case sibling\n{after_unset}"
            ));
        }
    }
    if unset_obj.get("apiurl")
        != Some(&jsonc_parser::JsonValue::String(
            "https://keep.example".into(),
        ))
        || unset_obj.get("timeout") != Some(&jsonc_parser::JsonValue::Number("30"))
    {
        return Err(format!(
            "unset_path modified untouched siblings\n{after_unset}"
        ));
    }
    for comment in case
        .leading_comment
        .iter()
        .chain(case.trailing_comment.iter())
    {
        if !after_unset.contains(&comment.raw) {
            return Err(format!(
                "unset_path dropped outer comment {}\n{after_unset}",
                comment.raw
            ));
        }
    }
    let repeated_unset = unset_path(&after_unset, path, case.match_case_sensitive)
        .map_err(|err| format!("repeated unset_path failed: {err}\n{after_unset}"))?;
    if repeated_unset.is_some() {
        return Err(format!(
            "repeated unset_path should return None\n{after_unset}"
        ));
    }

    Ok(())
}

proptest! {
    #[test]
    fn generated_jsonc_edits_preserve_values_comments_and_untouched_spans(case in case_strategy()) {
        assert_case(&case)?;
    }

    #[test]
    fn generated_set_and_unset_path_preserve_values_and_outer_comments(
        case in path_edit_case_strategy()
    ) {
        check_path_edit_case(&case).map_err(TestCaseError::fail)?;
    }
}
