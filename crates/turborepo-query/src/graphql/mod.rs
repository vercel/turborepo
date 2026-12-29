pub(crate) mod parser;
pub(crate) mod resolve;
pub(crate) mod schema;

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};

use parser::{AstValue, Fragment, Pos, Selection, SelectionSet};

use crate::QueryRun;

pub(crate) const MAX_TRAVERSAL_DEPTH: usize = 128;

#[derive(Clone, Debug)]
pub(crate) enum InputValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    Enum(String),
    List(Vec<InputValue>),
    Object(Vec<(String, InputValue)>),
}

impl InputValue {
    pub(crate) fn from_json(value: &serde_json::Value) -> Self {
        match value {
            serde_json::Value::Null => InputValue::Null,
            serde_json::Value::Bool(b) => InputValue::Bool(*b),
            serde_json::Value::Number(number) => {
                if let Some(int) = number.as_i64() {
                    InputValue::Int(int)
                } else {
                    InputValue::Float(number.as_f64().unwrap_or(0.0))
                }
            }
            serde_json::Value::String(s) => InputValue::String(s.clone()),
            serde_json::Value::Array(items) => {
                InputValue::List(items.iter().map(InputValue::from_json).collect())
            }
            serde_json::Value::Object(map) => InputValue::Object(
                map.iter()
                    .map(|(key, value)| (key.clone(), InputValue::from_json(value)))
                    .collect(),
            ),
        }
    }

    pub(crate) fn as_str(&self) -> Option<&str> {
        match self {
            InputValue::String(s) => Some(s),
            _ => None,
        }
    }

    pub(crate) fn as_enum(&self) -> Option<&str> {
        match self {
            InputValue::String(s) | InputValue::Enum(s) => Some(s),
            _ => None,
        }
    }

    pub(crate) fn as_bool(&self) -> Option<bool> {
        match self {
            InputValue::Bool(value) => Some(*value),
            _ => None,
        }
    }

    pub(crate) fn as_i64(&self) -> Option<i64> {
        match self {
            InputValue::Int(value) => Some(*value),
            _ => None,
        }
    }

    pub(crate) fn as_object(&self) -> Option<&[(String, InputValue)]> {
        match self {
            InputValue::Object(fields) => Some(fields),
            _ => None,
        }
    }

    pub(crate) fn get(&self, key: &str) -> Option<&InputValue> {
        self.as_object()?
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }

    pub(crate) fn estimated_size(&self) -> usize {
        match self {
            InputValue::Null | InputValue::Bool(_) | InputValue::Int(_) | InputValue::Float(_) => 8,
            InputValue::String(value) | InputValue::Enum(value) => value.len().saturating_add(16),
            InputValue::List(items) => items
                .iter()
                .fold(16, |size, item| size.saturating_add(item.estimated_size())),
            InputValue::Object(fields) => fields.iter().fold(16, |size, (key, value)| {
                size.saturating_add(key.len())
                    .saturating_add(value.estimated_size())
            }),
        }
    }

    pub(crate) fn into_json(self) -> serde_json::Value {
        match self {
            InputValue::Null => serde_json::Value::Null,
            InputValue::Bool(value) => serde_json::Value::Bool(value),
            InputValue::Int(value) => serde_json::Value::Number(value.into()),
            InputValue::Float(value) => serde_json::Number::from_f64(value)
                .map(serde_json::Value::Number)
                .unwrap_or(serde_json::Value::Null),
            InputValue::String(value) | InputValue::Enum(value) => serde_json::Value::String(value),
            InputValue::List(items) => {
                serde_json::Value::Array(items.into_iter().map(InputValue::into_json).collect())
            }
            InputValue::Object(fields) => {
                let mut map = serde_json::Map::new();
                for (key, value) in fields {
                    map.insert(key, value.into_json());
                }
                serde_json::Value::Object(map)
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Args {
    entries: Vec<(String, InputValue)>,
}

impl Args {
    pub(crate) fn new(entries: Vec<(String, InputValue)>) -> Self {
        Self { entries }
    }

    pub(crate) fn get(&self, name: &str) -> Option<&InputValue> {
        self.entries
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    }

    pub(crate) fn opt_string(&self, name: &str) -> Result<Option<String>, String> {
        match self.get(name) {
            None | Some(InputValue::Null) => Ok(None),
            Some(value) => value
                .as_str()
                .map(|s| Some(s.to_string()))
                .ok_or_else(|| format!("argument \"{name}\" must be a String")),
        }
    }

    pub(crate) fn req_string(&self, name: &str) -> Result<String, String> {
        self.opt_string(name)?
            .ok_or_else(|| format!("argument \"{name}\" is required"))
    }

    pub(crate) fn opt_bool(&self, name: &str) -> Result<Option<bool>, String> {
        match self.get(name) {
            None | Some(InputValue::Null) => Ok(None),
            Some(value) => value
                .as_bool()
                .map(Some)
                .ok_or_else(|| format!("argument \"{name}\" must be a Boolean")),
        }
    }

    pub(crate) fn opt_usize(&self, name: &str) -> Result<Option<usize>, String> {
        match self.get(name) {
            None | Some(InputValue::Null) => Ok(None),
            Some(value) => value
                .as_i64()
                .and_then(|n| usize::try_from(n).ok())
                .map(Some)
                .ok_or_else(|| format!("argument \"{name}\" must be a non-negative integer")),
        }
    }

    pub(crate) fn opt_string_list(&self, name: &str) -> Result<Option<Vec<String>>, String> {
        match self.get(name) {
            None | Some(InputValue::Null) => Ok(None),
            Some(InputValue::String(s)) => Ok(Some(vec![s.clone()])),
            Some(InputValue::List(items)) => items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| format!("argument \"{name}\" must be a list of strings"))
                })
                .collect::<Result<Vec<_>, _>>()
                .map(Some),
            Some(_) => Err(format!("argument \"{name}\" must be a list of strings")),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum PathSeg {
    Field(Arc<str>),
    Index(usize),
}

#[derive(Clone, Debug)]
pub(crate) struct ExecError {
    pub message: String,
    pub locations: Vec<Pos>,
    pub path: Vec<PathSeg>,
}

impl ExecError {
    pub(crate) fn new(message: impl Into<String>, pos: Pos) -> Self {
        Self {
            message: message.into(),
            locations: vec![pos],
            path: Vec::new(),
        }
    }

    pub(crate) fn to_json(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        map.insert(
            "message".to_string(),
            serde_json::Value::String(self.message.clone()),
        );
        if !self.locations.is_empty() {
            let locations = self
                .locations
                .iter()
                .map(|pos| {
                    let mut location = serde_json::Map::new();
                    location.insert("line".to_string(), pos.line.into());
                    location.insert("column".to_string(), pos.column.into());
                    serde_json::Value::Object(location)
                })
                .collect();
            map.insert("locations".to_string(), serde_json::Value::Array(locations));
        }
        if !self.path.is_empty() {
            let path = self
                .path
                .iter()
                .map(|segment| match segment {
                    PathSeg::Field(name) => serde_json::Value::String(name.to_string()),
                    PathSeg::Index(index) => serde_json::Value::Number((*index as u64).into()),
                })
                .collect();
            map.insert("path".to_string(), serde_json::Value::Array(path));
        }
        serde_json::Value::Object(map)
    }
}

pub(crate) fn eval_ast_value(
    value: &AstValue,
    variables: &HashMap<String, InputValue>,
    pos: Pos,
) -> Result<InputValue, ExecError> {
    let variable_sizes = HashMap::new();
    let mut charge = |_bytes: usize| Ok(());
    eval_ast_value_inner(value, variables, &variable_sizes, pos, &mut charge)
}

pub(crate) fn eval_ast_value_with_budget(
    value: &AstValue,
    variables: &HashMap<String, InputValue>,
    variable_sizes: &HashMap<String, usize>,
    pos: Pos,
    mut charge: impl FnMut(usize) -> Result<(), ExecError>,
) -> Result<InputValue, ExecError> {
    eval_ast_value_inner(value, variables, variable_sizes, pos, &mut charge)
}

fn eval_ast_value_inner(
    value: &AstValue,
    variables: &HashMap<String, InputValue>,
    variable_sizes: &HashMap<String, usize>,
    pos: Pos,
    charge: &mut impl FnMut(usize) -> Result<(), ExecError>,
) -> Result<InputValue, ExecError> {
    Ok(match value {
        AstValue::Null => InputValue::Null,
        AstValue::Bool(value) => InputValue::Bool(*value),
        AstValue::Int(value) => InputValue::Int(*value),
        AstValue::Float(value) => InputValue::Float(*value),
        AstValue::String(value) => {
            charge(value.len())?;
            InputValue::String(value.clone())
        }
        AstValue::Enum(value) => {
            charge(value.len())?;
            InputValue::Enum(value.clone())
        }
        AstValue::List(items) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(eval_ast_value_inner(
                    item,
                    variables,
                    variable_sizes,
                    pos,
                    charge,
                )?);
            }
            InputValue::List(values)
        }
        AstValue::Object(fields) => {
            let mut values = Vec::with_capacity(fields.len());
            for (key, value) in fields {
                charge(key.len())?;
                values.push((
                    key.clone(),
                    eval_ast_value_inner(value, variables, variable_sizes, pos, charge)?,
                ));
            }
            InputValue::Object(values)
        }
        AstValue::Variable(name) => {
            let value = variables.get(name).ok_or_else(|| {
                ExecError::new(format!("Variable \"${name}\" is not defined."), pos)
            })?;
            charge(variable_sizes.get(name).copied().unwrap_or(0))?;
            value.clone()
        }
    })
}

pub(crate) type LookaheadMemo = Mutex<HashMap<(String, Vec<String>), bool>>;

pub(crate) struct Lookahead<'a> {
    pub fragments: &'a HashMap<String, Fragment>,
    pub selections: &'a [Selection],
    pub memo: &'a LookaheadMemo,
}

impl Lookahead<'_> {
    pub(crate) fn has_field(&self, name: &str) -> bool {
        self.has_path(&[name])
    }

    pub(crate) fn has_path(&self, path: &[&str]) -> bool {
        selection_has_path(self.selections, path, self.fragments, self.memo)
    }
}

fn lookahead_memo_get(memo: &LookaheadMemo, key: &(String, Vec<String>)) -> Option<bool> {
    memo.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(key)
        .copied()
}

fn lookahead_memo_insert(memo: &LookaheadMemo, key: (String, Vec<String>), value: bool) {
    memo.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(key, value);
}

fn selection_has_path(
    selections: &[Selection],
    path: &[&str],
    fragments: &HashMap<String, Fragment>,
    memo: &LookaheadMemo,
) -> bool {
    let mut in_progress = HashSet::new();
    selection_has_path_inner(selections, path, fragments, memo, &mut in_progress, 0)
}

fn selection_has_path_inner(
    selections: &[Selection],
    path: &[&str],
    fragments: &HashMap<String, Fragment>,
    memo: &LookaheadMemo,
    in_progress: &mut HashSet<(String, Vec<String>)>,
    depth: usize,
) -> bool {
    if depth > MAX_TRAVERSAL_DEPTH {
        return false;
    }
    let Some((first, rest)) = path.split_first() else {
        return true;
    };
    for selection in selections {
        match selection {
            Selection::Field(field) if field.name == *first => {
                if rest.is_empty()
                    || selection_has_path_inner(
                        &field.selection_set,
                        rest,
                        fragments,
                        memo,
                        in_progress,
                        depth + 1,
                    )
                {
                    return true;
                }
            }
            Selection::InlineFragment(fragment) => {
                if selection_has_path_inner(
                    &fragment.selection_set,
                    path,
                    fragments,
                    memo,
                    in_progress,
                    depth + 1,
                ) {
                    return true;
                }
            }
            Selection::FragmentSpread { name, .. } => {
                let key = (
                    name.clone(),
                    path.iter().map(|segment| (*segment).to_string()).collect(),
                );
                if in_progress.contains(&key) {
                    continue;
                }
                if let Some(result) = lookahead_memo_get(memo, &key) {
                    if result {
                        return true;
                    }
                    continue;
                }
                in_progress.insert(key.clone());
                let result = fragments.get(name).is_some_and(|fragment| {
                    selection_has_path_inner(
                        &fragment.selection_set,
                        path,
                        fragments,
                        memo,
                        in_progress,
                        depth + 1,
                    )
                });
                in_progress.remove(&key);
                lookahead_memo_insert(memo, key, result);
                if result {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn prepare_variables(
    operation: &parser::Operation,
    variables: Option<serde_json::Value>,
) -> Result<HashMap<String, InputValue>, ExecError> {
    let mut variable_values: HashMap<String, InputValue> = match variables {
        None | Some(serde_json::Value::Null) => HashMap::new(),
        Some(serde_json::Value::Object(map)) => map
            .iter()
            .map(|(key, value)| (key.clone(), InputValue::from_json(value)))
            .collect(),
        Some(_) => {
            return Err(ExecError {
                message: "Variables must be a JSON object.".to_string(),
                locations: Vec::new(),
                path: Vec::new(),
            });
        }
    };
    for def in &operation.variable_defs {
        if variable_values.contains_key(&def.name) {
            continue;
        }
        if let Some(default) = &def.default {
            let value = eval_ast_value(default, &HashMap::new(), def.pos)?;
            variable_values.insert(def.name.clone(), value);
        } else if def.type_ref.non_null {
            return Err(ExecError {
                message: format!(
                    "Variable \"${}\" of required type \"{}\" was not provided.",
                    def.name, def.type_ref.display
                ),
                locations: vec![def.pos],
                path: Vec::new(),
            });
        } else {
            variable_values.insert(def.name.clone(), InputValue::Null);
        }
    }
    Ok(variable_values)
}

pub(crate) async fn execute(
    run: Arc<dyn QueryRun>,
    query: &str,
    variables: Option<serde_json::Value>,
    operation_name: Option<&str>,
) -> serde_json::Value {
    let doc = match parser::parse(query) {
        Ok(doc) => doc,
        Err(error) => {
            return error_response(vec![ExecError {
                message: error.to_string(),
                locations: vec![error.pos],
                path: Vec::new(),
            }]);
        }
    };
    let data = schema::schema_data();
    let validation_errors = schema::validate(&doc, data);
    if !validation_errors.is_empty() {
        return error_response(validation_errors);
    }
    let operation = match operation_name {
        Some(name) => doc
            .operations
            .iter()
            .find(|operation| operation.name.as_deref() == Some(name)),
        None if doc.operations.len() == 1 => Some(&doc.operations[0]),
        None => doc
            .operations
            .iter()
            .find(|operation| operation.name.is_none()),
    };
    let Some(operation) = operation else {
        let message = match operation_name {
            Some(name) => format!("Unknown operation named \"{name}\"."),
            None => {
                "Must provide operation name if query contains multiple operations.".to_string()
            }
        };
        return error_response(vec![ExecError {
            message,
            locations: Vec::new(),
            path: Vec::new(),
        }]);
    };

    let variable_values = match prepare_variables(operation, variables) {
        Ok(values) => values,
        Err(error) => return error_response(vec![error]),
    };

    let fragments: HashMap<String, Fragment> = doc
        .fragments
        .iter()
        .map(|fragment| (fragment.name.clone(), fragment.clone()))
        .collect();
    let ctx = resolve::ExecCtx::new(fragments, variable_values, data);
    let root = resolve::Obj::Query(crate::RepositoryQuery::new(run));
    let data_value = match resolve::execute_selection_set(
        root,
        operation.selection_set.clone(),
        &ctx,
        Vec::new(),
        0,
    )
    .await
    {
        Ok(value) => value,
        Err(error) => {
            ctx.push_error(error);
            serde_json::Value::Null
        }
    };
    let mut response = serde_json::Map::new();
    response.insert("data".to_string(), data_value);
    let errors = ctx.take_errors();
    if !errors.is_empty() {
        response.insert(
            "errors".to_string(),
            serde_json::Value::Array(errors.iter().map(ExecError::to_json).collect()),
        );
    }
    serde_json::Value::Object(response)
}

fn error_response(errors: Vec<ExecError>) -> serde_json::Value {
    let mut response = serde_json::Map::new();
    response.insert("data".to_string(), serde_json::Value::Null);
    response.insert(
        "errors".to_string(),
        serde_json::Value::Array(errors.iter().map(ExecError::to_json).collect()),
    );
    serde_json::Value::Object(response)
}

#[allow(dead_code)]
fn _assert_selection_set_used(_: &SelectionSet) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coerces_singleton_string_to_list_argument() {
        let args = Args::new(vec![(
            "tasks".to_string(),
            InputValue::String("build".to_string()),
        )]);
        assert_eq!(
            args.opt_string_list("tasks").unwrap(),
            Some(vec!["build".to_string()])
        );
    }

    #[test]
    fn omitted_nullable_variables_default_to_null() {
        let doc = parser::parse(
            r#"query($filter: PackagePredicate) { packages(filter: $filter) { length } }"#,
        )
        .unwrap();
        let variables = prepare_variables(&doc.operations[0], None).unwrap();
        assert!(matches!(variables.get("filter"), Some(InputValue::Null)));
    }

    #[test]
    fn omitted_required_variables_are_rejected() {
        let doc =
            parser::parse(r#"query($name: String!) { package(name: $name) { name } }"#).unwrap();
        let error = prepare_variables(&doc.operations[0], None).unwrap_err();
        assert!(
            error.message.contains("required type \"String!\""),
            "{}",
            error.message
        );
    }

    #[test]
    fn lookahead_handles_cyclic_fragments() {
        let doc =
            parser::parse(r#"query { ...A } fragment A on RepositoryQuery { ...A }"#).unwrap();
        let fragments = doc
            .fragments
            .iter()
            .map(|fragment| (fragment.name.clone(), fragment.clone()))
            .collect();
        let memo = LookaheadMemo::default();
        let lookahead = Lookahead {
            fragments: &fragments,
            selections: &doc.operations[0].selection_set,
            memo: &memo,
        };
        assert!(!lookahead.has_field("name"));
    }

    #[test]
    fn lookahead_memoizes_shared_fragments_across_field_descent() {
        let mut query = String::from("query { ...F }\nfragment F on X {");
        for index in 0..40 {
            query.push_str(&format!(" files{index}: files {{ ...G }}"));
        }
        query.push_str(" }\nfragment G on X {");
        for index in 0..40 {
            query.push_str(&format!(" items{index}: items {{ ...H }}"));
        }
        query.push_str(" }\nfragment H on X {");
        for index in 0..40 {
            query.push_str(&format!(" path{index}"));
        }
        query.push_str(" }");
        let doc = parser::parse(&query).unwrap();
        let fragments = doc
            .fragments
            .iter()
            .map(|fragment| (fragment.name.clone(), fragment.clone()))
            .collect();
        let memo = LookaheadMemo::default();
        let lookahead = Lookahead {
            fragments: &fragments,
            selections: &doc.operations[0].selection_set,
            memo: &memo,
        };
        assert!(!lookahead.has_path(&["files", "items", "ast"]));
        let memo = memo.lock().unwrap();
        let expected: Vec<String> = ["G", "H"].into_iter().map(String::from).collect();
        assert!(memo.keys().any(|(name, path)| {
            expected.contains(name) && matches!(path.join(",").as_str(), "items,ast" | "ast")
        }));
    }
}
