use std::{
    collections::{HashMap, HashSet},
    fmt,
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use super::{
    Args, ExecError, InputValue, Lookahead, LookaheadMemo, MAX_TRAVERSAL_DEPTH, PathSeg,
    eval_ast_value_with_budget,
    parser::{AstValue, Fragment, Pos, Selection},
    schema::{self, SchemaData},
};
use crate::{
    Array, ChangedTasks, Diagnostic, PackageChangeReason, PackagePredicate, RepositoryQuery,
    TaskChangeReason, TaskSelection,
    external_package::ExternalPackage,
    file::{File, ImportType, TraceResult},
    package::Package,
    package_graph::{DependencyKindGraphQL, Edge, PackageGraph},
    task::{Environment, RepositoryTask, TaskFieldValuePair, TaskFields, TaskPredicate},
};

type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub(crate) enum ResolveError {
    Query(crate::Error),
    Message(String),
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ResolveError::Query(error) => error.fmt(f),
            ResolveError::Message(message) => f.write_str(message),
        }
    }
}

impl From<crate::Error> for ResolveError {
    fn from(error: crate::Error) -> Self {
        ResolveError::Query(error)
    }
}

impl From<String> for ResolveError {
    fn from(message: String) -> Self {
        ResolveError::Message(message)
    }
}

#[derive(Clone)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    Json(serde_json::Value),
    List(Vec<Value>),
    Object(Obj),
}

impl Value {
    fn opt_string(value: Option<String>) -> Self {
        match value {
            Some(value) => Value::String(value),
            None => Value::Null,
        }
    }
}

#[derive(Clone)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum Obj {
    Query(RepositoryQuery),
    Package(Package),
    Task(RepositoryTask),
    File(File),
    PackageGraph(PackageGraph),
    ExternalPackage(ExternalPackage),
    TaskSelection(TaskSelection),
    ChangedTasks(ChangedTasks),
    ChangedPackage {
        package: Package,
        reason: Box<Value>,
    },
    ChangedTask {
        task: RepositoryTask,
        reason: Box<Value>,
    },
    Array {
        typename: &'static str,
        items: Vec<Value>,
    },
    Static(StaticObj),
    Intro {
        typename: &'static str,
        json: serde_json::Value,
    },
}

#[derive(Clone)]
pub(crate) struct StaticObj {
    pub typename: &'static str,
    pub fields: Vec<(&'static str, Value)>,
}

impl StaticObj {
    fn get(&self, name: &str) -> Option<&Value> {
        self.fields
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value)
    }
}

impl Obj {
    pub(crate) fn typename(&self) -> &'static str {
        match self {
            Obj::Query(_) => "RepositoryQuery",
            Obj::Package(_) => "Package",
            Obj::Task(_) => "RepositoryTask",
            Obj::File(_) => "File",
            Obj::PackageGraph(_) => "PackageGraph",
            Obj::ExternalPackage(_) => "ExternalPackage",
            Obj::TaskSelection(_) => "TaskSelection",
            Obj::ChangedTasks(_) => "ChangedTasks",
            Obj::ChangedPackage { .. } => "ChangedPackage",
            Obj::ChangedTask { .. } => "ChangedTask",
            Obj::Array { typename, .. } => typename,
            Obj::Static(obj) => obj.typename,
            Obj::Intro { typename, .. } => typename,
        }
    }

    async fn resolve_field(
        &self,
        field: &str,
        args: &Args,
        lookahead: &Lookahead<'_>,
    ) -> Result<Value, ResolveError> {
        match self {
            Obj::Query(query) => resolve_query_field(query, field, args).await,
            Obj::Package(package) => resolve_package_field(package, field, args).await,
            Obj::Task(task) => resolve_task_field(task, field, args).await,
            Obj::File(file) => resolve_file_field(file, field, args, lookahead).await,
            Obj::PackageGraph(graph) => match field {
                "nodes" => Ok(packages_value(&graph.nodes().await?)),
                "edges" => Ok(edges_value(&graph.edges().await)),
                _ => Err(unknown_field(self.typename(), field)),
            },
            Obj::ExternalPackage(package) => match field {
                "name" => Ok(Value::String(package.human_name())),
                "internalDependents" => Ok(packages_value(&package.internal_dependents().await?)),
                _ => Err(unknown_field(self.typename(), field)),
            },
            Obj::TaskSelection(selection) => match field {
                "items" => Ok(Value::List(
                    selection
                        .items
                        .iter()
                        .cloned()
                        .map(|task| Value::Object(Obj::Task(task)))
                        .collect(),
                )),
                "length" => Ok(Value::Int(selection.length as i64)),
                "withDependencies" => {
                    let filter = opt_task_predicate(args, "filter")?;
                    Ok(tasks_value(&selection.with_dependencies(filter)?))
                }
                "pathsTo" => {
                    let filter = req_task_predicate(args, "filter")?;
                    Ok(tasks_value(&selection.paths_to(filter)?))
                }
                _ => Err(unknown_field(self.typename(), field)),
            },
            Obj::ChangedTasks(changed) => match field {
                "items" => {
                    let items = changed
                        .items
                        .iter()
                        .map(|item| {
                            Value::Object(Obj::ChangedTask {
                                task: item.task.clone(),
                                reason: Box::new(task_change_reason_value(&item.reason)),
                            })
                        })
                        .collect();
                    Ok(Value::List(items))
                }
                "length" => Ok(Value::Int(changed.length as i64)),
                "withDependencies" => {
                    let filter = opt_task_predicate(args, "filter")?;
                    Ok(tasks_value(&changed.with_dependencies(filter)?))
                }
                _ => Err(unknown_field(self.typename(), field)),
            },
            Obj::ChangedPackage { package, reason } => match field {
                "reason" => Ok((**reason).clone()),
                _ => resolve_package_field(package, field, args).await,
            },
            Obj::ChangedTask { task, reason } => match field {
                "reason" => Ok((**reason).clone()),
                _ => resolve_task_field(task, field, args).await,
            },
            Obj::Array { items, .. } => match field {
                "items" => Ok(Value::List(items.clone())),
                "length" => Ok(Value::Int(items.len() as i64)),
                _ => Err(unknown_field(self.typename(), field)),
            },
            Obj::Static(obj) => obj
                .get(field)
                .cloned()
                .ok_or_else(|| unknown_field(obj.typename, field)),
            Obj::Intro { typename, json } => {
                let completed = if *typename == "__Type" {
                    json.get("name")
                        .and_then(serde_json::Value::as_str)
                        .and_then(|name| schema::find_type_json(schema::schema_data(), name))
                } else {
                    None
                };
                let json = completed.as_ref().unwrap_or(json);
                let raw = json.get(field).cloned().unwrap_or(serde_json::Value::Null);
                let child = intro_child_typename(typename, field);
                Ok(intro_value(&raw, child))
            }
        }
    }
}

fn unknown_field(typename: &str, field: &str) -> ResolveError {
    ResolveError::Message(format!("Unknown field \"{field}\" on type \"{typename}\"."))
}

const MAX_EXECUTION_WORK: usize = 250_000;
const MAX_RESPONSE_KEY_BYTES: usize = 8 * 1024 * 1024;
const MAX_ARGUMENT_BYTES: usize = 8 * 1024 * 1024;
const MAX_COMPLETION_DEPTH: usize = 32;

pub(crate) struct ExecCtx {
    pub fragments: HashMap<String, Fragment>,
    pub variables: HashMap<String, InputValue>,
    pub variable_sizes: HashMap<String, usize>,
    pub data: &'static SchemaData,
    errors: Mutex<Vec<ExecError>>,
    lookahead_memo: LookaheadMemo,
    work_budget: AtomicUsize,
    response_key_budget: AtomicUsize,
    argument_budget: AtomicUsize,
    abort: AtomicBool,
}

impl ExecCtx {
    pub(crate) fn new(
        fragments: HashMap<String, Fragment>,
        variables: HashMap<String, InputValue>,
        data: &'static SchemaData,
    ) -> Self {
        Self::with_budgets(
            fragments,
            variables,
            data,
            MAX_EXECUTION_WORK,
            MAX_RESPONSE_KEY_BYTES,
            MAX_ARGUMENT_BYTES,
        )
    }

    fn with_budgets(
        fragments: HashMap<String, Fragment>,
        variables: HashMap<String, InputValue>,
        data: &'static SchemaData,
        work_budget: usize,
        response_key_budget: usize,
        argument_budget: usize,
    ) -> Self {
        let variable_sizes = variables
            .iter()
            .map(|(name, value)| (name.clone(), value.estimated_size()))
            .collect();
        Self {
            fragments,
            variables,
            variable_sizes,
            data,
            errors: Mutex::new(Vec::new()),
            lookahead_memo: Mutex::new(HashMap::new()),
            work_budget: AtomicUsize::new(work_budget),
            response_key_budget: AtomicUsize::new(response_key_budget),
            argument_budget: AtomicUsize::new(argument_budget),
            abort: AtomicBool::new(false),
        }
    }

    pub(crate) fn push_error(&self, error: ExecError) {
        self.errors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(error);
    }

    pub(crate) fn take_errors(&self) -> Vec<ExecError> {
        std::mem::take(
            &mut *self
                .errors
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }

    pub(crate) fn charge_work(&self, units: usize) -> Result<(), ExecError> {
        if self
            .work_budget
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
                remaining.checked_sub(units)
            })
            .is_err()
        {
            self.abort.store(true, Ordering::Relaxed);
            return Err(ExecError {
                message: "Query exceeded the maximum execution budget.".to_string(),
                locations: Vec::new(),
                path: Vec::new(),
            });
        }
        Ok(())
    }

    pub(crate) fn charge_response_key(&self, bytes: usize) -> Result<(), ExecError> {
        if self
            .response_key_budget
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
                remaining.checked_sub(bytes)
            })
            .is_err()
        {
            self.abort.store(true, Ordering::Relaxed);
            return Err(ExecError {
                message: "Query exceeded the maximum execution budget.".to_string(),
                locations: Vec::new(),
                path: Vec::new(),
            });
        }
        Ok(())
    }

    pub(crate) fn charge_argument_bytes(&self, bytes: usize) -> Result<(), ExecError> {
        if self
            .argument_budget
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
                remaining.checked_sub(bytes)
            })
            .is_err()
        {
            self.abort.store(true, Ordering::Relaxed);
            return Err(ExecError {
                message: "Query exceeded the maximum execution budget.".to_string(),
                locations: Vec::new(),
                path: Vec::new(),
            });
        }
        Ok(())
    }

    pub(crate) fn abort_on_error(&self) -> bool {
        self.abort.load(Ordering::Relaxed)
    }

    fn mark_abort(&self) {
        self.abort.store(true, Ordering::Relaxed);
    }
}

struct CollectedField {
    response_key: Arc<str>,
    name: String,
    pos: Pos,
    args: Vec<(String, AstValue)>,
    selections: Vec<Selection>,
}

fn eval_args(args: &[(String, AstValue)], ctx: &ExecCtx, pos: Pos) -> Result<Args, ExecError> {
    let mut entries = Vec::with_capacity(args.len());
    for (name, value) in args {
        let value =
            eval_ast_value_with_budget(value, &ctx.variables, &ctx.variable_sizes, pos, |bytes| {
                ctx.charge_argument_bytes(bytes)
            })?;
        entries.push((name.clone(), value));
    }
    Ok(Args::new(entries))
}

fn directives_pass(
    directives: &[super::parser::Directive],
    ctx: &ExecCtx,
) -> Result<bool, ExecError> {
    for directive in directives {
        match directive.name.as_str() {
            "include" => {
                let condition = directive
                    .args
                    .iter()
                    .find(|(name, _)| name == "if")
                    .ok_or_else(|| {
                        ExecError::new(
                            "Directive \"@include\" requires argument \"if\".",
                            directive.pos,
                        )
                    })?;
                let value = eval_ast_value_with_budget(
                    &condition.1,
                    &ctx.variables,
                    &ctx.variable_sizes,
                    directive.pos,
                    |bytes| ctx.charge_argument_bytes(bytes),
                )?;
                match value.as_bool() {
                    Some(true) => {}
                    Some(false) => return Ok(false),
                    None => {
                        return Err(ExecError::new(
                            "Argument \"if\" for @include must be a Boolean.",
                            directive.pos,
                        ));
                    }
                }
            }
            "skip" => {
                let condition = directive
                    .args
                    .iter()
                    .find(|(name, _)| name == "if")
                    .ok_or_else(|| {
                        ExecError::new(
                            "Directive \"@skip\" requires argument \"if\".",
                            directive.pos,
                        )
                    })?;
                let value = eval_ast_value_with_budget(
                    &condition.1,
                    &ctx.variables,
                    &ctx.variable_sizes,
                    directive.pos,
                    |bytes| ctx.charge_argument_bytes(bytes),
                )?;
                match value.as_bool() {
                    Some(true) => return Ok(false),
                    Some(false) => {}
                    None => {
                        return Err(ExecError::new(
                            "Argument \"if\" for @skip must be a Boolean.",
                            directive.pos,
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(true)
}

fn keyed_values_equal(left: &[(String, AstValue)], right: &[(String, AstValue)]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut left_by_name: HashMap<&str, Vec<&AstValue>> = HashMap::with_capacity(left.len());
    let mut right_by_name: HashMap<&str, Vec<&AstValue>> = HashMap::with_capacity(right.len());
    for (name, value) in left {
        left_by_name.entry(name.as_str()).or_default().push(value);
    }
    for (name, value) in right {
        right_by_name.entry(name.as_str()).or_default().push(value);
    }
    if left_by_name.len() != right_by_name.len() {
        return false;
    }
    left_by_name.iter().all(|(name, left_values)| {
        let Some(right_values) = right_by_name.get(name) else {
            return false;
        };
        left_values.len() == right_values.len()
            && left_values
                .iter()
                .zip(right_values.iter())
                .all(|(left, right)| same_value(left, right))
    })
}

fn same_value(left: &AstValue, right: &AstValue) -> bool {
    match (left, right) {
        (AstValue::Null, AstValue::Null) => true,
        (AstValue::Bool(left), AstValue::Bool(right)) => left == right,
        (AstValue::Int(left), AstValue::Int(right)) => left == right,
        (AstValue::Float(left), AstValue::Float(right)) => left == right,
        (AstValue::String(left), AstValue::String(right)) => left == right,
        (AstValue::Enum(left), AstValue::Enum(right)) => left == right,
        (AstValue::Variable(left), AstValue::Variable(right)) => left == right,
        (AstValue::List(left), AstValue::List(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right.iter())
                    .all(|(left, right)| same_value(left, right))
        }
        (AstValue::Object(left), AstValue::Object(right)) => keyed_values_equal(left, right),
        _ => false,
    }
}

fn same_args(left: &[(String, AstValue)], right: &[(String, AstValue)]) -> bool {
    keyed_values_equal(left, right)
}

fn collect_fields(
    typename: &str,
    selections: &[Selection],
    ctx: &ExecCtx,
    out: &mut Vec<CollectedField>,
    visited_fragments: &mut HashSet<String>,
    depth: usize,
) -> Result<(), ExecError> {
    let mut field_index = HashMap::new();
    collect_fields_inner(
        typename,
        selections,
        ctx,
        out,
        &mut field_index,
        visited_fragments,
        depth,
    )
}

fn collect_fields_inner(
    typename: &str,
    selections: &[Selection],
    ctx: &ExecCtx,
    out: &mut Vec<CollectedField>,
    field_index: &mut HashMap<Arc<str>, usize>,
    visited_fragments: &mut HashSet<String>,
    depth: usize,
) -> Result<(), ExecError> {
    if depth > MAX_TRAVERSAL_DEPTH {
        ctx.mark_abort();
        return Err(ExecError::new(
            "Query is too deeply nested.",
            Pos { line: 1, column: 1 },
        ));
    }
    for selection in selections {
        match selection {
            Selection::Field(field) => {
                if !directives_pass(&field.directives, ctx)? {
                    continue;
                }
                ctx.charge_work(1)?;
                let response_key_len = field.alias.as_deref().map_or(field.name.len(), str::len);
                ctx.charge_response_key(response_key_len)?;
                let response_key: Arc<str> =
                    Arc::from(field.alias.as_deref().unwrap_or(field.name.as_str()));
                if let Some(&existing_index) = field_index.get(&response_key) {
                    let existing = &mut out[existing_index];
                    if existing.name != field.name || !same_args(&existing.args, &field.args) {
                        let reason = if existing.name != field.name {
                            format!(
                                "Fields \"{}\" conflict because \"{}\" and \"{}\" are different \
                                 fields.",
                                response_key.as_ref(),
                                existing.name,
                                field.name
                            )
                        } else {
                            format!(
                                "Fields \"{}\" conflict because they have differing arguments.",
                                response_key.as_ref()
                            )
                        };
                        return Err(ExecError::new(
                            format!(
                                "{reason} Use different aliases on the fields to fetch both if \
                                 this was intentional."
                            ),
                            field.pos,
                        ));
                    }
                    existing
                        .selections
                        .extend(field.selection_set.iter().cloned());
                } else {
                    let index = out.len();
                    field_index.insert(response_key.clone(), index);
                    out.push(CollectedField {
                        response_key,
                        name: field.name.clone(),
                        pos: field.pos,
                        args: field.args.clone(),
                        selections: field.selection_set.clone(),
                    });
                }
            }
            Selection::FragmentSpread {
                name,
                directives,
                pos,
            } => {
                if !directives_pass(directives, ctx)? {
                    continue;
                }
                if !visited_fragments.insert(name.clone()) {
                    continue;
                }
                let fragment = ctx
                    .fragments
                    .get(name)
                    .ok_or_else(|| ExecError::new(format!("Unknown fragment \"{name}\"."), *pos))?;
                if !directives_pass(&fragment.directives, ctx)? {
                    continue;
                }
                if !schema::type_condition_applies(ctx.data, &fragment.type_condition, typename) {
                    continue;
                }
                collect_fields_inner(
                    typename,
                    &fragment.selection_set,
                    ctx,
                    out,
                    field_index,
                    visited_fragments,
                    depth + 1,
                )?;
            }
            Selection::InlineFragment(fragment) => {
                if !directives_pass(&fragment.directives, ctx)? {
                    continue;
                }
                if let Some(condition) = &fragment.type_condition
                    && !schema::type_condition_applies(ctx.data, condition, typename)
                {
                    continue;
                }
                collect_fields_inner(
                    typename,
                    &fragment.selection_set,
                    ctx,
                    out,
                    field_index,
                    visited_fragments,
                    depth + 1,
                )?;
            }
        }
    }
    Ok(())
}

pub(crate) fn execute_selection_set<'a>(
    obj: Obj,
    selections: Vec<Selection>,
    ctx: &'a ExecCtx,
    path: Vec<PathSeg>,
    depth: usize,
) -> BoxFut<'a, Result<serde_json::Value, ExecError>> {
    Box::pin(async move {
        if depth > MAX_COMPLETION_DEPTH {
            ctx.mark_abort();
            return Err(ExecError::new(
                "Query is too deeply nested.",
                Pos { line: 1, column: 1 },
            ));
        }
        ctx.charge_work(1)?;
        let typename = obj.typename();
        let mut collected = Vec::new();
        let mut visited_fragments = HashSet::new();
        collect_fields(
            typename,
            &selections,
            ctx,
            &mut collected,
            &mut visited_fragments,
            0,
        )?;
        let mut map = serde_json::Map::new();
        for field in collected {
            ctx.charge_work(1)?;
            let mut field_path = path.clone();
            field_path.push(PathSeg::Field(field.response_key.clone()));
            if field.name == "__typename" {
                map.insert(
                    field.response_key.to_string(),
                    serde_json::Value::String(typename.to_string()),
                );
                continue;
            }
            let args = match eval_args(&field.args, ctx, field.pos) {
                Ok(args) => args,
                Err(error) => {
                    if ctx.abort_on_error()
                        || schema::field_non_null(ctx.data, typename, &field.name)
                    {
                        return Err(error);
                    }
                    ctx.push_error(error);
                    map.insert(field.response_key.to_string(), serde_json::Value::Null);
                    continue;
                }
            };
            let result: Result<Value, ResolveError> =
                if typename == ctx.data.root_type && field.name == "__schema" {
                    Ok(Value::Object(Obj::Intro {
                        typename: "__Schema",
                        json: ctx.data.json.clone(),
                    }))
                } else if typename == ctx.data.root_type && field.name == "__type" {
                    match args.req_string("name") {
                        Ok(name) => Ok(schema::find_type_json(ctx.data, &name)
                            .map(|json| {
                                Value::Object(Obj::Intro {
                                    typename: "__Type",
                                    json,
                                })
                            })
                            .unwrap_or(Value::Null)),
                        Err(message) => Err(ResolveError::Message(message)),
                    }
                } else {
                    let lookahead = Lookahead {
                        fragments: &ctx.fragments,
                        selections: &field.selections,
                        memo: &ctx.lookahead_memo,
                    };
                    obj.resolve_field(&field.name, &args, &lookahead).await
                };
            match result {
                Ok(value) => {
                    match complete_value(
                        value,
                        field.selections,
                        ctx,
                        field_path.clone(),
                        depth + 1,
                    )
                    .await
                    {
                        Ok(completed) => {
                            map.insert(field.response_key.to_string(), completed);
                        }
                        Err(error) => {
                            if ctx.abort_on_error()
                                || schema::field_non_null(ctx.data, typename, &field.name)
                            {
                                return Err(error);
                            }
                            ctx.push_error(error);
                            map.insert(field.response_key.to_string(), serde_json::Value::Null);
                        }
                    }
                }
                Err(error) => {
                    let exec_error = ExecError {
                        message: error.to_string(),
                        locations: vec![field.pos],
                        path: field_path,
                    };
                    if ctx.abort_on_error()
                        || schema::field_non_null(ctx.data, typename, &field.name)
                    {
                        return Err(exec_error);
                    }
                    ctx.push_error(exec_error);
                    map.insert(field.response_key.to_string(), serde_json::Value::Null);
                }
            }
        }
        Ok(serde_json::Value::Object(map))
    })
}

fn complete_value<'a>(
    value: Value,
    selections: Vec<Selection>,
    ctx: &'a ExecCtx,
    path: Vec<PathSeg>,
    depth: usize,
) -> BoxFut<'a, Result<serde_json::Value, ExecError>> {
    Box::pin(async move {
        if depth > MAX_COMPLETION_DEPTH {
            ctx.mark_abort();
            return Err(ExecError::new(
                "Query is too deeply nested.",
                Pos { line: 1, column: 1 },
            ));
        }
        ctx.charge_work(1)?;
        match value {
            Value::Null => Ok(serde_json::Value::Null),
            Value::Bool(value) => Ok(serde_json::Value::Bool(value)),
            Value::Int(value) => Ok(serde_json::Value::Number(value.into())),
            Value::Float(value) => Ok(serde_json::Number::from_f64(value)
                .map(serde_json::Value::Number)
                .unwrap_or(serde_json::Value::Null)),
            Value::String(value) => Ok(serde_json::Value::String(value)),
            Value::Json(value) => Ok(value),
            Value::Object(obj) => {
                if selections.is_empty() {
                    return Err(ExecError {
                        message: format!(
                            "Field of type \"{}\" must have a selection of subfields.",
                            obj.typename()
                        ),
                        locations: Vec::new(),
                        path,
                    });
                }
                execute_selection_set(obj, selections, ctx, path, depth).await
            }
            Value::List(items) => {
                let mut out = Vec::with_capacity(items.len());
                for (index, item) in items.into_iter().enumerate() {
                    let mut child_path = path.clone();
                    child_path.push(PathSeg::Index(index));
                    out.push(
                        complete_value(item, selections.clone(), ctx, child_path, depth).await?,
                    );
                }
                Ok(serde_json::Value::Array(out))
            }
        }
    })
}

fn intro_child_typename(parent: &'static str, field: &str) -> &'static str {
    match (parent, field) {
        ("__Schema", "types")
        | ("__Schema", "queryType")
        | ("__Schema", "mutationType")
        | ("__Schema", "subscriptionType") => "__Type",
        ("__Schema", "directives") => "__Directive",
        ("__Type", "fields") => "__Field",
        ("__Type", "inputFields") => "__InputValue",
        ("__Type", "interfaces") | ("__Type", "possibleTypes") | ("__Type", "ofType") => "__Type",
        ("__Type", "enumValues") => "__EnumValue",
        ("__Field", "args") => "__InputValue",
        ("__Field", "type") => "__Type",
        ("__InputValue", "type") => "__Type",
        ("__Directive", "args") => "__InputValue",
        _ => "__Type",
    }
}

fn intro_value(raw: &serde_json::Value, child_typename: &'static str) -> Value {
    match raw {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(value) => Value::Bool(*value),
        serde_json::Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                Value::Int(int)
            } else {
                Value::Float(number.as_f64().unwrap_or(0.0))
            }
        }
        serde_json::Value::String(value) => Value::String(value.clone()),
        serde_json::Value::Array(items) => Value::List(
            items
                .iter()
                .map(|item| match item {
                    serde_json::Value::Object(_) => Value::Object(Obj::Intro {
                        typename: child_typename,
                        json: item.clone(),
                    }),
                    other => intro_value(other, child_typename),
                })
                .collect(),
        ),
        serde_json::Value::Object(_) => Value::Object(Obj::Intro {
            typename: child_typename,
            json: raw.clone(),
        }),
    }
}

fn static_obj(typename: &'static str, fields: Vec<(&'static str, Value)>) -> Value {
    Value::Object(Obj::Static(StaticObj { typename, fields }))
}

fn packages_value(packages: &Array<Package>) -> Value {
    Value::Object(Obj::Array {
        typename: "Packages",
        items: packages
            .iter()
            .map(|package| Value::Object(Obj::Package(package.clone())))
            .collect(),
    })
}

fn tasks_value(tasks: &[RepositoryTask]) -> Value {
    Value::Object(Obj::Array {
        typename: "RepositoryTasks",
        items: tasks
            .iter()
            .map(|task| Value::Object(Obj::Task(task.clone())))
            .collect(),
    })
}

fn external_packages_value(packages: &Array<ExternalPackage>) -> Value {
    Value::Object(Obj::Array {
        typename: "ExternalPackages",
        items: packages
            .iter()
            .map(|package| Value::Object(Obj::ExternalPackage(package.clone())))
            .collect(),
    })
}

fn diagnostics_value(diagnostics: &Array<Diagnostic>) -> Value {
    Value::Object(Obj::Array {
        typename: "Diagnostics",
        items: diagnostics.iter().map(diagnostic_value).collect(),
    })
}

fn diagnostic_value(diagnostic: &Diagnostic) -> Value {
    static_obj(
        "Diagnostic",
        vec![
            ("message", Value::String(diagnostic.message.clone())),
            ("reason", Value::opt_string(diagnostic.reason.clone())),
            ("path", Value::opt_string(diagnostic.path.clone())),
            ("import", Value::opt_string(diagnostic.import.clone())),
            (
                "start",
                diagnostic
                    .start
                    .map(|value| Value::Int(value as i64))
                    .unwrap_or(Value::Null),
            ),
            (
                "end",
                diagnostic
                    .end
                    .map(|value| Value::Int(value as i64))
                    .unwrap_or(Value::Null),
            ),
        ],
    )
}

fn environment_value(environment: &Environment) -> Value {
    static_obj(
        "Environment",
        vec![
            (
                "env",
                Value::List(
                    environment
                        .env
                        .iter()
                        .map(|value| Value::String(value.clone()))
                        .collect(),
                ),
            ),
            (
                "passThroughEnv",
                Value::List(
                    environment
                        .pass_through_env
                        .iter()
                        .map(|value| Value::String(value.clone()))
                        .collect(),
                ),
            ),
        ],
    )
}

fn edges_value(edges: &Array<Edge>) -> Value {
    Value::Object(Obj::Array {
        typename: "Edges",
        items: edges
            .iter()
            .map(|edge| {
                static_obj(
                    "Edge",
                    vec![
                        ("source", Value::String(edge.source.clone())),
                        ("target", Value::String(edge.target.clone())),
                        (
                            "kind",
                            static_obj(
                                "DependencyKindGraphQL",
                                vec![("kind", Value::String(edge.kind.kind.clone()))],
                            ),
                        ),
                    ],
                )
            })
            .collect(),
    })
}

fn trace_result_value(result: TraceResult) -> Value {
    let files = Value::Object(Obj::Array {
        typename: "Files",
        items: result
            .files
            .iter()
            .map(|file| Value::Object(Obj::File(file.clone())))
            .collect(),
    });
    let errors = diagnostics_value(&result.errors);
    static_obj("TraceResult", vec![("files", files), ("errors", errors)])
}

fn package_change_reason_value(reason: &PackageChangeReason) -> Value {
    match reason {
        PackageChangeReason::GlobalDepsChanged(value) => static_obj(
            "GlobalDepsChanged",
            vec![("filePath", Value::String(value.file_path.clone()))],
        ),
        PackageChangeReason::DefaultGlobalFileChanged(value) => static_obj(
            "DefaultGlobalFileChanged",
            vec![("filePath", Value::String(value.file_path.clone()))],
        ),
        PackageChangeReason::LockfileChangeDetectionFailed(value) => static_obj(
            "LockfileChangeDetectionFailed",
            vec![("empty", Value::Bool(value.empty))],
        ),
        PackageChangeReason::LockfileChangedWithoutDetails(value) => static_obj(
            "LockfileChangedWithoutDetails",
            vec![("empty", Value::Bool(value.empty))],
        ),
        PackageChangeReason::RootInternalDepChanged(value) => static_obj(
            "RootInternalDepChanged",
            vec![(
                "rootInternalDep",
                Value::String(value.root_internal_dep.clone()),
            )],
        ),
        PackageChangeReason::NonPackageFileChanged(value) => static_obj(
            "NonPackageFileChanged",
            vec![("file", Value::String(value.file.clone()))],
        ),
        PackageChangeReason::GitRefNotFound(value) => static_obj(
            "GitRefNotFound",
            vec![
                ("fromRef", Value::opt_string(value.from_ref.clone())),
                ("toRef", Value::opt_string(value.to_ref.clone())),
            ],
        ),
        PackageChangeReason::ScmError(value) => static_obj(
            "ScmError",
            vec![("error", Value::String(value.error.clone()))],
        ),
        PackageChangeReason::AllPackagesChanged(value) => static_obj(
            "AllPackagesChanged",
            vec![("empty", Value::Bool(value.empty))],
        ),
        PackageChangeReason::IncludedByFilter(value) => static_obj(
            "IncludedByFilter",
            vec![(
                "filters",
                Value::List(
                    value
                        .filters
                        .iter()
                        .map(|item| Value::String(item.clone()))
                        .collect(),
                ),
            )],
        ),
        PackageChangeReason::RootTask(value) => static_obj(
            "RootTask",
            vec![("taskName", Value::String(value.task_name.clone()))],
        ),
        PackageChangeReason::ConservativeRootLockfileChanged(value) => static_obj(
            "ConservativeRootLockfileChanged",
            vec![("empty", Value::Bool(value.empty))],
        ),
        PackageChangeReason::LockfileChanged(value) => static_obj(
            "LockfileChanged",
            vec![
                ("empty", Value::Bool(value.empty)),
                ("removed", external_packages_value(&value.removed)),
                ("added", external_packages_value(&value.added)),
            ],
        ),
        PackageChangeReason::DependencyChanged(value) => static_obj(
            "DependencyChanged",
            vec![(
                "dependencyName",
                Value::String(value.dependency_name.clone()),
            )],
        ),
        PackageChangeReason::DependentChanged(value) => static_obj(
            "DependentChanged",
            vec![("dependentName", Value::String(value.dependent_name.clone()))],
        ),
        PackageChangeReason::FileChanged(value) => static_obj(
            "FileChanged",
            vec![("filePath", Value::String(value.file_path.clone()))],
        ),
        PackageChangeReason::InFilteredDirectory(value) => static_obj(
            "InFilteredDirectory",
            vec![("directoryPath", Value::String(value.directory_path.clone()))],
        ),
    }
}

fn task_change_reason_value(reason: &TaskChangeReason) -> Value {
    match reason {
        TaskChangeReason::TaskFileChanged(value) => static_obj(
            "TaskFileChanged",
            vec![("filePath", Value::String(value.file_path.clone()))],
        ),
        TaskChangeReason::TaskDependencyTaskChanged(value) => static_obj(
            "TaskDependencyTaskChanged",
            vec![
                ("taskName", Value::String(value.task_name.clone())),
                ("packageName", Value::String(value.package_name.clone())),
            ],
        ),
        TaskChangeReason::TaskPackageDependencyChanged(value) => static_obj(
            "TaskPackageDependencyChanged",
            vec![("packageName", Value::String(value.package_name.clone()))],
        ),
        TaskChangeReason::TaskGlobalFileChanged(value) => static_obj(
            "TaskGlobalFileChanged",
            vec![("filePath", Value::String(value.file_path.clone()))],
        ),
        TaskChangeReason::TaskGlobalDepsChanged(value) => static_obj(
            "TaskGlobalDepsChanged",
            vec![("filePath", Value::String(value.file_path.clone()))],
        ),
        TaskChangeReason::TaskAllChanged(value) => static_obj(
            "TaskAllChanged",
            vec![("description", Value::String(value.description.clone()))],
        ),
    }
}

async fn resolve_query_field(
    query: &RepositoryQuery,
    field: &str,
    args: &Args,
) -> Result<Value, ResolveError> {
    match field {
        "affectedPackages" => {
            let base = args.opt_string("base")?;
            let head = args.opt_string("head")?;
            let filter = opt_package_predicate(args, "filter")?;
            let packages = query.affected_packages(base, head, filter).await?;
            let items = packages
                .iter()
                .map(|changed| {
                    Value::Object(Obj::ChangedPackage {
                        package: changed.package.clone(),
                        reason: Box::new(package_change_reason_value(&changed.reason)),
                    })
                })
                .collect();
            Ok(Value::Object(Obj::Array {
                typename: "ChangedPackages",
                items,
            }))
        }
        "tasks" => {
            let filter = opt_task_predicate(args, "filter")?;
            let selection = query.tasks(filter).await?;
            Ok(Value::Object(Obj::TaskSelection(selection)))
        }
        "affectedTasks" => {
            let base = args.opt_string("base")?;
            let head = args.opt_string("head")?;
            let tasks = args.opt_string_list("tasks")?;
            let filter = opt_package_predicate(args, "filter")?;
            let task_filter = opt_task_predicate(args, "taskFilter")?;
            let changed = query
                .affected_tasks(base, head, tasks, filter, task_filter)
                .await?;
            Ok(Value::Object(Obj::ChangedTasks(changed)))
        }
        "globalEnvironment" => {
            let environment = query.global_environment().await;
            Ok(environment_value(&environment))
        }
        "package" => {
            let name = args.req_string("name")?;
            let package = query.package(name).await?;
            Ok(Value::Object(Obj::Package(package)))
        }
        "version" => Ok(Value::String(query.version().await.to_string())),
        "boundaries" => {
            let diagnostics = query.boundaries().await?;
            Ok(diagnostics_value(&diagnostics))
        }
        "packageGraph" => {
            let center = args.opt_string("center")?;
            let filter = opt_package_predicate(args, "filter")?;
            let graph = query.package_graph(center, filter).await;
            Ok(Value::Object(Obj::PackageGraph(graph)))
        }
        "file" => {
            let path = args.req_string("path")?;
            let file = query.file(path).await?;
            Ok(Value::Object(Obj::File(file)))
        }
        "packages" => {
            let filter = opt_package_predicate(args, "filter")?;
            let packages = query.packages(filter).await?;
            Ok(packages_value(&packages))
        }
        "externalDependencies" => {
            let packages = query.external_dependencies().await?;
            Ok(external_packages_value(&packages))
        }
        _ => Err(unknown_field("RepositoryQuery", field)),
    }
}

async fn resolve_package_field(
    package: &Package,
    field: &str,
    args: &Args,
) -> Result<Value, ResolveError> {
    match field {
        "name" => Ok(Value::String(package.get_name().to_string())),
        "tags" => Ok(Value::List(
            package.get_tags().into_iter().map(Value::String).collect(),
        )),
        "path" => Ok(Value::String(package.path_string()?)),
        "directDependents" => Ok(packages_value(&package.direct_dependents().await?)),
        "directDependencies" => Ok(packages_value(&package.direct_dependencies().await?)),
        "allDependents" => Ok(packages_value(&package.all_dependents().await?)),
        "allDependencies" => Ok(packages_value(&package.all_dependencies().await?)),
        "indirectDependents" => Ok(packages_value(&package.indirect_dependents().await?)),
        "indirectDependencies" => Ok(packages_value(&package.indirect_dependencies().await?)),
        "tasks" => {
            let filter = opt_task_predicate(args, "filter")?;
            let tasks = package.tasks(filter).await;
            Ok(tasks_value(&tasks))
        }
        _ => Err(unknown_field("Package", field)),
    }
}

async fn resolve_task_field(
    task: &RepositoryTask,
    field: &str,
    args: &Args,
) -> Result<Value, ResolveError> {
    match field {
        "name" => Ok(Value::String(task.name.clone())),
        "package" => Ok(Value::Object(Obj::Package(task.package.clone()))),
        "fullName" => Ok(Value::String(task.full_name_string())),
        "tags" => Ok(Value::List(
            task.get_tags().into_iter().map(Value::String).collect(),
        )),
        "script" => Ok(Value::opt_string(task.script().await)),
        "command" => Ok(Value::opt_string(task.command().await)),
        "logFile" => Ok(Value::opt_string(task.log_file().await)),
        "hash" => Ok(Value::opt_string(task.hash().await?)),
        "hashReason" => Ok(Value::opt_string(task.hash_reason().await?)),
        "environment" => {
            let environment = task.environment().await;
            Ok(environment_value(&environment))
        }
        "experimentalCI" => {
            let config = task.experimental_ci().await?;
            Ok(match config {
                Some(value) => Value::Json(value),
                None => Value::Null,
            })
        }
        "directDependents" => {
            let filter = opt_task_predicate(args, "filter")?;
            Ok(tasks_value(&task.direct_dependents(filter).await?))
        }
        "directDependencies" => {
            let filter = opt_task_predicate(args, "filter")?;
            Ok(tasks_value(&task.direct_dependencies(filter).await?))
        }
        "indirectDependents" => {
            let filter = opt_task_predicate(args, "filter")?;
            Ok(tasks_value(&task.indirect_dependents(filter).await?))
        }
        "indirectDependencies" => {
            let filter = opt_task_predicate(args, "filter")?;
            Ok(tasks_value(&task.indirect_dependencies(filter).await?))
        }
        "allDependents" => {
            let filter = opt_task_predicate(args, "filter")?;
            Ok(tasks_value(&task.all_dependents(filter).await?))
        }
        "allDependencies" => {
            let filter = opt_task_predicate(args, "filter")?;
            Ok(tasks_value(&task.all_dependencies(filter).await?))
        }
        _ => Err(unknown_field("RepositoryTask", field)),
    }
}

async fn resolve_file_field(
    file: &File,
    field: &str,
    args: &Args,
    lookahead: &Lookahead<'_>,
) -> Result<Value, ResolveError> {
    match field {
        "contents" => Ok(Value::String(file.contents().await?)),
        "path" => Ok(Value::String(file.path().await?)),
        "absolutePath" => Ok(Value::String(file.absolute_path().await?)),
        "dependencies" => {
            let depth = args.opt_usize("depth")?;
            let ts_config = args.opt_string("tsConfig")?;
            let import_type = opt_import_type(args, "importType")?;
            let emit_errors = args.opt_bool("emitErrors")?;
            let result = file
                .dependencies(lookahead, depth, ts_config, import_type, emit_errors)
                .await?;
            Ok(trace_result_value(result))
        }
        "dependents" => {
            let ts_config = args.opt_string("tsConfig")?;
            let import_type = opt_import_type(args, "importType")?;
            let result = file.dependents(lookahead, ts_config, import_type).await?;
            Ok(trace_result_value(result))
        }
        "ast" => Ok(match file.ast().await {
            Some(value) => Value::Json(value),
            None => Value::Null,
        }),
        _ => Err(unknown_field("File", field)),
    }
}

fn opt_import_type(args: &Args, name: &str) -> Result<Option<ImportType>, ResolveError> {
    match args.get(name) {
        None | Some(InputValue::Null) => Ok(None),
        Some(value) => match value.as_enum() {
            Some("ALL") => Ok(Some(ImportType::All)),
            Some("TYPES") => Ok(Some(ImportType::Types)),
            Some("VALUES") => Ok(Some(ImportType::Values)),
            _ => Err(ResolveError::Message(format!(
                "argument \"{name}\" must be one of ALL, TYPES, VALUES"
            ))),
        },
    }
}

fn parse_package_fields(value: &InputValue) -> Result<crate::PackageFields, String> {
    match value.as_enum() {
        Some("NAME") => Ok(crate::PackageFields::Name),
        Some("TASK_NAME") => Ok(crate::PackageFields::TaskName),
        Some("TAG") => Ok(crate::PackageFields::Tag),
        Some("DIRECT_DEPENDENCY_COUNT") => Ok(crate::PackageFields::DirectDependencyCount),
        Some("DIRECT_DEPENDENT_COUNT") => Ok(crate::PackageFields::DirectDependentCount),
        Some("INDIRECT_DEPENDENT_COUNT") => Ok(crate::PackageFields::IndirectDependentCount),
        Some("INDIRECT_DEPENDENCY_COUNT") => Ok(crate::PackageFields::IndirectDependencyCount),
        Some("ALL_DEPENDENT_COUNT") => Ok(crate::PackageFields::AllDependentCount),
        Some("ALL_DEPENDENCY_COUNT") => Ok(crate::PackageFields::AllDependencyCount),
        other => Err(format!("invalid package field {other:?}")),
    }
}

fn parse_field_value_pair(value: &InputValue) -> Result<crate::FieldValuePair, String> {
    let field = value
        .get("field")
        .ok_or_else(|| "FieldValuePair requires field".to_string())?;
    let field = parse_package_fields(field)?;
    let any = value
        .get("value")
        .ok_or_else(|| "FieldValuePair requires value".to_string())?;
    Ok(crate::FieldValuePair {
        field,
        value: any.clone().into_json(),
    })
}

fn parse_package_predicate(value: &InputValue) -> Result<PackagePredicate, String> {
    let InputValue::Object(fields) = value else {
        return Err("PackagePredicate must be an object".to_string());
    };
    for (key, _) in fields {
        if !matches!(
            key.as_str(),
            "and" | "or" | "equal" | "notEqual" | "greaterThan" | "lessThan" | "not" | "has"
        ) {
            return Err(format!(
                "Unknown field \"{key}\" on type \"PackagePredicate\"."
            ));
        }
    }
    let parse_many = |key: &str| -> Result<Option<Vec<PackagePredicate>>, String> {
        match value.get(key) {
            None | Some(InputValue::Null) => Ok(None),
            Some(InputValue::List(items)) => items
                .iter()
                .map(parse_package_predicate)
                .collect::<Result<Vec<_>, _>>()
                .map(Some),
            Some(item) => parse_package_predicate(item).map(|predicate| Some(vec![predicate])),
        }
    };
    let parse_pair = |key: &str| -> Result<Option<crate::FieldValuePair>, String> {
        match value.get(key) {
            None | Some(InputValue::Null) => Ok(None),
            Some(item) => parse_field_value_pair(item).map(Some),
        }
    };
    let not = match value.get("not") {
        None | Some(InputValue::Null) => None,
        Some(item) => Some(Box::new(parse_package_predicate(item)?)),
    };
    Ok(PackagePredicate {
        and: parse_many("and")?,
        or: parse_many("or")?,
        equal: parse_pair("equal")?,
        not_equal: parse_pair("notEqual")?,
        greater_than: parse_pair("greaterThan")?,
        less_than: parse_pair("lessThan")?,
        not,
        has: parse_pair("has")?,
    })
}

fn opt_package_predicate(
    args: &Args,
    name: &str,
) -> Result<Option<PackagePredicate>, ResolveError> {
    match args.get(name) {
        None | Some(InputValue::Null) => Ok(None),
        Some(value) => parse_package_predicate(value)
            .map(Some)
            .map_err(|message| ResolveError::Message(format!("argument \"{name}\": {message}"))),
    }
}

fn parse_task_fields(value: &InputValue) -> Result<TaskFields, String> {
    match value.as_enum() {
        Some("NAME") => Ok(TaskFields::Name),
        Some("FULL_NAME") => Ok(TaskFields::FullName),
        Some("COMMAND") => Ok(TaskFields::Command),
        Some("TAG") => Ok(TaskFields::Tag),
        Some("EXPERIMENTAL_CI") => Ok(TaskFields::ExperimentalCi),
        other => Err(format!("invalid task field {other:?}")),
    }
}

fn parse_task_field_value_pair(value: &InputValue) -> Result<TaskFieldValuePair, String> {
    let field = value
        .get("field")
        .ok_or_else(|| "TaskFieldValuePair requires field".to_string())?;
    let field = parse_task_fields(field)?;
    let any = match value.get("value") {
        None | Some(InputValue::Null) => None,
        Some(value) => Some(value.clone().into_json()),
    };
    Ok(TaskFieldValuePair { field, value: any })
}

fn parse_task_predicate(value: &InputValue) -> Result<TaskPredicate, String> {
    let InputValue::Object(fields) = value else {
        return Err("TaskPredicate must be an object".to_string());
    };
    for (key, _) in fields {
        if !matches!(
            key.as_str(),
            "and" | "or" | "equal" | "notEqual" | "not" | "has"
        ) {
            return Err(format!(
                "Unknown field \"{key}\" on type \"TaskPredicate\"."
            ));
        }
    }
    let parse_many = |key: &str| -> Result<Option<Vec<TaskPredicate>>, String> {
        match value.get(key) {
            None | Some(InputValue::Null) => Ok(None),
            Some(InputValue::List(items)) => items
                .iter()
                .map(parse_task_predicate)
                .collect::<Result<Vec<_>, _>>()
                .map(Some),
            Some(item) => parse_task_predicate(item).map(|predicate| Some(vec![predicate])),
        }
    };
    let parse_pair = |key: &str| -> Result<Option<TaskFieldValuePair>, String> {
        match value.get(key) {
            None | Some(InputValue::Null) => Ok(None),
            Some(item) => parse_task_field_value_pair(item).map(Some),
        }
    };
    let not = match value.get("not") {
        None | Some(InputValue::Null) => None,
        Some(item) => Some(Box::new(parse_task_predicate(item)?)),
    };
    Ok(TaskPredicate {
        and: parse_many("and")?,
        or: parse_many("or")?,
        equal: parse_pair("equal")?,
        not_equal: parse_pair("notEqual")?,
        not,
        has: parse_pair("has")?,
    })
}

fn opt_task_predicate(args: &Args, name: &str) -> Result<Option<TaskPredicate>, ResolveError> {
    match args.get(name) {
        None | Some(InputValue::Null) => Ok(None),
        Some(value) => parse_task_predicate(value)
            .map(Some)
            .map_err(|message| ResolveError::Message(format!("argument \"{name}\": {message}"))),
    }
}

fn req_task_predicate(args: &Args, name: &str) -> Result<TaskPredicate, ResolveError> {
    opt_task_predicate(args, name)?
        .ok_or_else(|| ResolveError::Message(format!("argument \"{name}\" is required")))
}

#[allow(dead_code)]
fn _assert_types(_: Option<&DependencyKindGraphQL>) {}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use super::{
        Args, ExecCtx, Lookahead, MAX_ARGUMENT_BYTES, MAX_EXECUTION_WORK, MAX_RESPONSE_KEY_BYTES,
        MAX_TRAVERSAL_DEPTH, Obj, Value, collect_fields, eval_args, execute_selection_set,
        parse_package_predicate, parse_task_predicate,
    };
    use crate::graphql::{
        InputValue, LookaheadMemo,
        parser::{Selection, parse},
        schema::schema_data,
    };

    fn selections(
        query: &str,
    ) -> (
        Vec<Selection>,
        HashMap<String, crate::graphql::parser::Fragment>,
    ) {
        let doc = parse(query).unwrap();
        let fragments = doc
            .fragments
            .iter()
            .map(|fragment| (fragment.name.clone(), fragment.clone()))
            .collect();
        (doc.operations[0].selection_set.clone(), fragments)
    }

    #[test]
    fn collect_fields_deduplicates_repeated_and_cyclic_fragments() {
        let (selection_set, fragments) = selections(
            r#"
            query { ...A }
            fragment A on Package { ...B ...B ...A }
            fragment B on Package { name }
            "#,
        );
        let ctx = ExecCtx::new(fragments, HashMap::new(), schema_data());
        let mut collected = Vec::new();
        let mut visited = HashSet::new();
        collect_fields(
            "Package",
            &selection_set,
            &ctx,
            &mut collected,
            &mut visited,
            0,
        )
        .unwrap();
        let names: Vec<&str> = collected.iter().map(|field| field.name.as_str()).collect();
        assert_eq!(names, vec!["name"]);
    }

    #[test]
    fn collect_fields_rejects_conflicting_arguments() {
        let (selection_set, fragments) = selections(
            r#"
            query {
              package(name: "my-app") { name }
              package(name: "util") { name }
            }
            "#,
        );
        let ctx = ExecCtx::new(fragments, HashMap::new(), schema_data());
        let mut collected = Vec::new();
        let mut visited = HashSet::new();
        let error = collect_fields(
            "RepositoryQuery",
            &selection_set,
            &ctx,
            &mut collected,
            &mut visited,
            0,
        )
        .unwrap_err();
        assert!(error.message.contains("conflict"), "{}", error.message);
    }

    #[test]
    fn coerces_singleton_predicate_lists() {
        let package = InputValue::from_json(&serde_json::json!({
            "or": { "equal": { "field": "NAME", "value": "my-app" } }
        }));
        let predicate = parse_package_predicate(&package).unwrap();
        assert_eq!(predicate.or.unwrap().len(), 1);

        let task = InputValue::from_json(&serde_json::json!({
            "or": { "equal": { "field": "NAME", "value": "build" } }
        }));
        let predicate = parse_task_predicate(&task).unwrap();
        assert_eq!(predicate.or.unwrap().len(), 1);
    }

    #[test]
    fn rejects_unknown_predicate_keys() {
        let package = InputValue::from_json(&serde_json::json!({
            "eqaul": { "field": "NAME", "value": "my-app" }
        }));
        assert_eq!(
            parse_package_predicate(&package)
                .err()
                .expect("expected error"),
            "Unknown field \"eqaul\" on type \"PackagePredicate\"."
        );

        let package_list = InputValue::from_json(&serde_json::json!({
            "or": [{ "eqaul": { "field": "NAME", "value": "my-app" } }]
        }));
        assert!(
            parse_package_predicate(&package_list)
                .err()
                .expect("expected error")
                .contains("Unknown field \"eqaul\"")
        );

        let task = InputValue::from_json(&serde_json::json!({
            "eqaul": { "field": "NAME", "value": "build" }
        }));
        assert_eq!(
            parse_task_predicate(&task).err().expect("expected error"),
            "Unknown field \"eqaul\" on type \"TaskPredicate\"."
        );
    }

    #[test]
    fn collect_fields_compares_wide_object_arguments() {
        let object = (0..300)
            .map(|index| format!("key{index}: {index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let query = format!(
            r#"
            query {{
              packages(filter: {{ equal: {{ field: NAME, value: {{ {object} }} }} }}) {{ length }}
              packages(filter: {{ equal: {{ field: NAME, value: {{ {object} }} }} }}) {{ length }}
            }}
            "#
        );
        let (selection_set, fragments) = selections(&query);
        let ctx = ExecCtx::new(fragments, HashMap::new(), schema_data());
        let mut collected = Vec::new();
        let mut visited = HashSet::new();
        collect_fields(
            "RepositoryQuery",
            &selection_set,
            &ctx,
            &mut collected,
            &mut visited,
            0,
        )
        .unwrap();
        assert_eq!(collected.len(), 1);

        let changed = format!("{object}, extra: 1");
        let query = format!(
            r#"
            query {{
              packages(filter: {{ equal: {{ field: NAME, value: {{ {object} }} }} }}) {{ length }}
              packages(filter: {{ equal: {{ field: NAME, value: {{ {changed} }} }} }}) {{ length }}
            }}
            "#
        );
        let (selection_set, fragments) = selections(&query);
        let ctx = ExecCtx::new(fragments, HashMap::new(), schema_data());
        let mut collected = Vec::new();
        let mut visited = HashSet::new();
        let error = collect_fields(
            "RepositoryQuery",
            &selection_set,
            &ctx,
            &mut collected,
            &mut visited,
            0,
        )
        .unwrap_err();
        assert!(error.message.contains("conflict"), "{}", error.message);
    }

    #[tokio::test]
    async fn execution_budget_bounds_aliased_introspection_expansion() {
        let doc = parse(
            r#"
            query { ...T0 }
            fragment T0 on __Type {
              a: inputFields { ...I0 }
              b: inputFields { ...I0 }
            }
            fragment I0 on __InputValue { type { ...T1 } }
            fragment T1 on __Type {
              a: inputFields { ...I1 }
              b: inputFields { ...I1 }
            }
            fragment I1 on __InputValue { type { ...T2 } }
            fragment T2 on __Type {
              a: inputFields { ...I2 }
              b: inputFields { ...I2 }
            }
            fragment I2 on __InputValue { type { ...T3 } }
            fragment T3 on __Type { name }
            "#,
        )
        .unwrap();
        let fragments = doc
            .fragments
            .iter()
            .map(|fragment| (fragment.name.clone(), fragment.clone()))
            .collect();
        let ctx = ExecCtx::with_budgets(
            fragments,
            HashMap::new(),
            schema_data(),
            200,
            MAX_RESPONSE_KEY_BYTES,
            MAX_ARGUMENT_BYTES,
        );
        let obj = Obj::Intro {
            typename: "__Type",
            json: crate::graphql::schema::find_type_json(schema_data(), "PackagePredicate")
                .expect("PackagePredicate exists in schema"),
        };
        let error = execute_selection_set(
            obj,
            doc.operations[0].selection_set.clone(),
            &ctx,
            Vec::new(),
            0,
        )
        .await
        .unwrap_err();
        assert!(
            error.message.contains("maximum execution budget"),
            "{}",
            error.message
        );
    }

    #[tokio::test]
    async fn execution_budget_bounds_large_alias_fragment_expansion() {
        let alias = "a".repeat(64);
        let doc = parse(&format!(
            r#"
            query {{ ...T0 }}
            fragment T0 on __Type {{
              a: inputFields {{ ...I0 }}
              b: inputFields {{ ...I0 }}
            }}
            fragment I0 on __InputValue {{ type {{ ...T1 }} }}
            fragment T1 on __Type {{
              a: inputFields {{ ...I1 }}
              b: inputFields {{ ...I1 }}
            }}
            fragment I1 on __InputValue {{ type {{ ...Leaf }} }}
            fragment Leaf on __Type {{ {alias}: name }}
            "#
        ))
        .unwrap();
        let fragments = doc
            .fragments
            .iter()
            .map(|fragment| (fragment.name.clone(), fragment.clone()))
            .collect();
        let ctx = ExecCtx::with_budgets(
            fragments,
            HashMap::new(),
            schema_data(),
            MAX_EXECUTION_WORK,
            100,
            MAX_ARGUMENT_BYTES,
        );
        let obj = Obj::Intro {
            typename: "__Type",
            json: crate::graphql::schema::find_type_json(schema_data(), "PackagePredicate")
                .expect("PackagePredicate exists in schema"),
        };
        let error = execute_selection_set(
            obj,
            doc.operations[0].selection_set.clone(),
            &ctx,
            Vec::new(),
            0,
        )
        .await
        .unwrap_err();
        assert!(
            error.message.contains("maximum execution budget"),
            "{}",
            error.message
        );
        assert!(ctx.abort_on_error());
    }

    #[test]
    fn collect_fields_indexes_wide_alias_set() {
        let mut query = String::from("query {");
        for index in 0..2000 {
            query.push_str(&format!(" a{index}: version"));
        }
        query.push_str(" }");
        let doc = parse(&query).unwrap();
        let fragments = HashMap::new();
        let ctx = ExecCtx::new(fragments, HashMap::new(), schema_data());
        let mut collected = Vec::new();
        let mut visited = HashSet::new();
        collect_fields(
            "RepositoryQuery",
            &doc.operations[0].selection_set,
            &ctx,
            &mut collected,
            &mut visited,
            0,
        )
        .unwrap();
        assert_eq!(collected.len(), 2000);
    }

    #[tokio::test]
    async fn execution_depth_bounds_deep_object_completion() {
        let levels = MAX_TRAVERSAL_DEPTH + 10;
        let mut query = String::from("query { ...F0 }\n");
        for level in 0..levels {
            query.push_str(&format!(
                "fragment F{level} on __Type {{ inputFields {{ ...G{level} }} }}\n"
            ));
            if level + 1 < levels {
                query.push_str(&format!(
                    "fragment G{level} on __InputValue {{ type {{ ...F{} }} }}\n",
                    level + 1
                ));
            } else {
                query.push_str(&format!(
                    "fragment G{level} on __InputValue {{ __typename }}\n"
                ));
            }
        }
        let doc = parse(&query).unwrap();
        let fragments = doc
            .fragments
            .iter()
            .map(|fragment| (fragment.name.clone(), fragment.clone()))
            .collect();
        let ctx = ExecCtx::new(fragments, HashMap::new(), schema_data());
        let obj = Obj::Intro {
            typename: "__Type",
            json: crate::graphql::schema::find_type_json(schema_data(), "PackagePredicate")
                .expect("PackagePredicate exists in schema"),
        };
        let error = execute_selection_set(
            obj,
            doc.operations[0].selection_set.clone(),
            &ctx,
            Vec::new(),
            0,
        )
        .await
        .unwrap_err();
        assert!(
            error.message.contains("too deeply nested"),
            "{}",
            error.message
        );
    }

    #[test]
    fn eval_args_charges_variable_expansion_bytes() {
        let doc = parse("{ field(arg: [$big, $big]) }").unwrap();
        let Selection::Field(field) = &doc.operations[0].selection_set[0] else {
            panic!("expected field");
        };
        let mut variables = HashMap::new();
        variables.insert("big".to_string(), InputValue::String("a".repeat(64)));
        let ctx = ExecCtx::with_budgets(HashMap::new(), variables, schema_data(), 1000, 1000, 50);
        let error = eval_args(&field.args, &ctx, field.pos).unwrap_err();
        assert!(
            error.message.contains("maximum execution budget"),
            "{}",
            error.message
        );
        assert!(ctx.abort_on_error());
    }

    #[tokio::test]
    async fn introspection_type_reference_resolves_complete_type() {
        let json = serde_json::json!({ "name": "RepositoryQuery" });
        let obj = Obj::Intro {
            typename: "__Type",
            json,
        };
        let fragments = HashMap::new();
        let memo = LookaheadMemo::default();
        let lookahead = Lookahead {
            fragments: &fragments,
            selections: &[],
            memo: &memo,
        };
        let kind = match obj
            .resolve_field("kind", &Args::default(), &lookahead)
            .await
        {
            Ok(kind) => kind,
            Err(error) => panic!("{error}"),
        };
        assert!(matches!(kind, Value::String(kind) if kind == "OBJECT"));
        let fields = match obj
            .resolve_field("fields", &Args::default(), &lookahead)
            .await
        {
            Ok(fields) => fields,
            Err(error) => panic!("{error}"),
        };
        assert!(matches!(fields, Value::List(items) if !items.is_empty()));
    }
}
