use std::{
    collections::{HashMap, HashSet},
    sync::OnceLock,
};

use super::{
    ExecError,
    parser::{AstValue, Field, Operation, Pos, Selection, SelectionSet},
};

static SCHEMA_JSON: &str = include_str!("../schema.graphql.json");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Object,
    Scalar,
    InputObject,
    Enum,
    Union,
    Interface,
}

impl Kind {
    fn parse(kind: &str) -> Self {
        match kind {
            "OBJECT" => Kind::Object,
            "SCALAR" => Kind::Scalar,
            "INPUT_OBJECT" => Kind::InputObject,
            "ENUM" => Kind::Enum,
            "UNION" => Kind::Union,
            "INTERFACE" => Kind::Interface,
            _ => Kind::Scalar,
        }
    }

    pub(crate) fn is_output_object(self) -> bool {
        matches!(self, Kind::Object | Kind::Union | Kind::Interface)
    }
}

pub(crate) struct FieldMeta {
    pub args: HashMap<String, ArgMeta>,
    pub named_type: String,
    pub non_null: bool,
}

pub(crate) struct ArgMeta {
    pub named_type: String,
}

pub(crate) struct TypeMeta {
    pub kind: Kind,
    pub fields: HashMap<String, FieldMeta>,
    pub input_fields: HashMap<String, ArgMeta>,
    pub enum_values: HashSet<String>,
    pub possible_types: Vec<String>,
}

pub(crate) struct SchemaData {
    pub json: serde_json::Value,
    pub types: HashMap<String, TypeMeta>,
    pub root_type: String,
}

static SCHEMA: OnceLock<SchemaData> = OnceLock::new();

pub(crate) fn schema_data() -> &'static SchemaData {
    SCHEMA.get_or_init(|| {
        let json: serde_json::Value = match serde_json::from_str(SCHEMA_JSON) {
            Ok(json) => json,
            Err(error) => panic!("bundled GraphQL schema is valid JSON: {error}"),
        };
        let mut types = HashMap::new();
        if let Some(list) = json.get("types").and_then(|v| v.as_array()) {
            for ty in list {
                let Some(name) = ty.get("name").and_then(|v| v.as_str()) else {
                    continue;
                };
                let kind = Kind::parse(ty.get("kind").and_then(|v| v.as_str()).unwrap_or(""));
                let mut fields = HashMap::new();
                if let Some(field_list) = ty.get("fields").and_then(|v| v.as_array()) {
                    for field in field_list {
                        let Some(field_name) = field.get("name").and_then(|v| v.as_str()) else {
                            continue;
                        };
                        let (named_type, non_null) = resolve_type_ref(&field["type"]);
                        let mut args = HashMap::new();
                        if let Some(arg_list) = field.get("args").and_then(|v| v.as_array()) {
                            for arg in arg_list {
                                if let Some(arg_name) = arg.get("name").and_then(|v| v.as_str()) {
                                    let (named_type, _) = resolve_type_ref(&arg["type"]);
                                    args.insert(arg_name.to_string(), ArgMeta { named_type });
                                }
                            }
                        }
                        fields.insert(
                            field_name.to_string(),
                            FieldMeta {
                                args,
                                named_type,
                                non_null,
                            },
                        );
                    }
                }
                let mut input_fields = HashMap::new();
                if let Some(input_list) = ty.get("inputFields").and_then(|v| v.as_array()) {
                    for field in input_list {
                        if let Some(field_name) = field.get("name").and_then(|v| v.as_str()) {
                            let (named_type, _) = resolve_type_ref(&field["type"]);
                            input_fields.insert(field_name.to_string(), ArgMeta { named_type });
                        }
                    }
                }
                let mut enum_values = HashSet::new();
                if let Some(values) = ty.get("enumValues").and_then(|v| v.as_array()) {
                    for value in values {
                        if let Some(value_name) = value.get("name").and_then(|v| v.as_str()) {
                            enum_values.insert(value_name.to_string());
                        }
                    }
                }
                let possible_types = ty
                    .get("possibleTypes")
                    .and_then(|v| v.as_array())
                    .map(|values| {
                        values
                            .iter()
                            .filter_map(|value| value.get("name").and_then(|v| v.as_str()))
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                types.insert(
                    name.to_string(),
                    TypeMeta {
                        kind,
                        fields,
                        input_fields,
                        enum_values,
                        possible_types,
                    },
                );
            }
        }
        let root_type = json["queryType"]["name"]
            .as_str()
            .unwrap_or("RepositoryQuery")
            .to_string();
        SchemaData {
            json,
            types,
            root_type,
        }
    })
}

fn resolve_type_ref(ty: &serde_json::Value) -> (String, bool) {
    let non_null = ty.get("kind").and_then(|v| v.as_str()) == Some("NON_NULL");
    let mut current = ty;
    loop {
        if let Some(name) = current.get("name").and_then(|v| v.as_str()) {
            return (name.to_string(), non_null);
        }
        match current.get("ofType") {
            Some(next) if !next.is_null() => current = next,
            _ => return (String::new(), non_null),
        }
    }
}

pub(crate) fn field_non_null(data: &SchemaData, typename: &str, field: &str) -> bool {
    data.types
        .get(typename)
        .and_then(|ty| ty.fields.get(field))
        .is_some_and(|field| field.non_null)
}

pub(crate) fn type_condition_applies(data: &SchemaData, condition: &str, typename: &str) -> bool {
    if condition == typename {
        return true;
    }
    match data.types.get(condition) {
        Some(ty) => ty.kind == Kind::Union && ty.possible_types.iter().any(|name| name == typename),
        None => false,
    }
}

fn types_overlap(data: &SchemaData, left: &str, right: &str) -> bool {
    if left == right {
        return true;
    }
    let possible = |name: &str| -> Option<HashSet<String>> {
        let ty = data.types.get(name)?;
        match ty.kind {
            Kind::Object => Some(HashSet::from([name.to_string()])),
            Kind::Union | Kind::Interface => Some(ty.possible_types.iter().cloned().collect()),
            _ => None,
        }
    };
    let Some(left) = possible(left) else {
        return false;
    };
    let Some(right) = possible(right) else {
        return false;
    };
    left.iter().any(|name| right.contains(name))
}

pub(crate) fn find_type_json(data: &SchemaData, name: &str) -> Option<serde_json::Value> {
    data.json
        .get("types")
        .and_then(|v| v.as_array())
        .and_then(|types| {
            types
                .iter()
                .find(|ty| ty.get("name").and_then(|v| v.as_str()) == Some(name))
        })
        .cloned()
}

pub(crate) fn validate(doc: &super::parser::Document, data: &SchemaData) -> Vec<ExecError> {
    let fragments: HashMap<&str, &super::parser::Fragment> = doc
        .fragments
        .iter()
        .map(|fragment| (fragment.name.as_str(), fragment))
        .collect();
    let mut validator = Validator {
        data,
        fragments,
        errors: Vec::new(),
        validated_fragments: HashSet::new(),
        invalid_fragments: HashSet::new(),
        active_fragments: Vec::new(),
    };
    let mut fragment_heights = HashMap::new();
    for operation in &doc.operations {
        if operation.operation_type != super::parser::OperationType::Query {
            validator.error(
                operation.pos,
                "Schema is not configured for mutations or subscriptions.".to_string(),
            );
            continue;
        }
        for def in &operation.variable_defs {
            if !data.types.contains_key(&def.type_ref.named_type) {
                validator.error(
                    def.pos,
                    format!("Unknown type \"{}\".", def.type_ref.named_type),
                );
            }
        }
        let mut active_fragments = HashSet::new();
        let height = selection_set_height(
            &operation.selection_set,
            &validator.fragments,
            &mut fragment_heights,
            &mut active_fragments,
            0,
        );
        if height > super::MAX_TRAVERSAL_DEPTH {
            validator.error(operation.pos, "Query is too deeply nested.".to_string());
            return validator.errors;
        }
        validator.validate_selection_set(&data.root_type, &operation.selection_set, 0);
    }
    validator.errors
}

fn selection_set_height(
    selection_set: &SelectionSet,
    fragments: &HashMap<&str, &super::parser::Fragment>,
    fragment_heights: &mut HashMap<String, usize>,
    active_fragments: &mut HashSet<String>,
    depth: usize,
) -> usize {
    if depth > super::MAX_TRAVERSAL_DEPTH {
        return super::MAX_TRAVERSAL_DEPTH + 1;
    }
    let mut height = 0;
    for selection in selection_set {
        let selection_height = match selection {
            Selection::Field(field) => {
                if field.selection_set.is_empty() {
                    0
                } else {
                    1 + selection_set_height(
                        &field.selection_set,
                        fragments,
                        fragment_heights,
                        active_fragments,
                        depth + 1,
                    )
                }
            }
            Selection::InlineFragment(fragment) => {
                1 + selection_set_height(
                    &fragment.selection_set,
                    fragments,
                    fragment_heights,
                    active_fragments,
                    depth + 1,
                )
            }
            Selection::FragmentSpread { name, .. } => {
                if active_fragments.contains(name.as_str()) {
                    0
                } else if let Some(&fragment_height) = fragment_heights.get(name.as_str()) {
                    1 + fragment_height
                } else if let Some(fragment) = fragments.get(name.as_str()) {
                    active_fragments.insert(name.clone());
                    let fragment_height = selection_set_height(
                        &fragment.selection_set,
                        fragments,
                        fragment_heights,
                        active_fragments,
                        depth + 1,
                    );
                    active_fragments.remove(name.as_str());
                    let fragment_height = fragment_height.min(super::MAX_TRAVERSAL_DEPTH + 1);
                    fragment_heights.insert(name.clone(), fragment_height);
                    1 + fragment_height
                } else {
                    0
                }
            }
        };
        height = height.max(selection_height);
        if height > super::MAX_TRAVERSAL_DEPTH {
            return height;
        }
    }
    height
}

struct Validator<'a> {
    data: &'a SchemaData,
    fragments: HashMap<&'a str, &'a super::parser::Fragment>,
    errors: Vec<ExecError>,
    validated_fragments: HashSet<String>,
    invalid_fragments: HashSet<String>,
    active_fragments: Vec<String>,
}

impl Validator<'_> {
    fn error(&mut self, pos: Pos, message: String) {
        self.errors.push(ExecError {
            message,
            locations: vec![pos],
            path: Vec::new(),
        });
    }

    fn validate_selection_set(
        &mut self,
        typename: &str,
        selection_set: &SelectionSet,
        depth: usize,
    ) {
        if depth > super::MAX_TRAVERSAL_DEPTH {
            self.error(
                Pos { line: 1, column: 1 },
                "Query is too deeply nested.".to_string(),
            );
            return;
        }
        let Some(type_meta) = self.data.types.get(typename) else {
            let pos = Pos { line: 1, column: 1 };
            self.error(pos, format!("Unknown type \"{typename}\"."));
            return;
        };
        let kind = type_meta.kind;
        for selection in selection_set {
            match selection {
                Selection::Field(field) => self.validate_field(typename, kind, field, depth),
                Selection::InlineFragment(fragment) => {
                    let condition = fragment.type_condition.as_deref().unwrap_or(typename);
                    if !self.data.types.contains_key(condition) {
                        self.error(fragment.pos, format!("Unknown type \"{condition}\"."));
                        continue;
                    }
                    if !types_overlap(self.data, typename, condition) {
                        self.error(
                            fragment.pos,
                            format!(
                                "Fragment cannot be spread here as objects of type \"{typename}\" \
                                 can never be of type \"{condition}\"."
                            ),
                        );
                        continue;
                    }
                    self.validate_selection_set(condition, &fragment.selection_set, depth + 1);
                }
                Selection::FragmentSpread { name, pos, .. } => {
                    if self.active_fragments.iter().any(|active| active == name) {
                        self.error(
                            *pos,
                            format!("Cannot spread fragment \"{name}\" within itself."),
                        );
                        continue;
                    }
                    let Some(fragment) = self.fragments.get(name.as_str()).copied() else {
                        self.error(*pos, format!("Unknown fragment \"{name}\"."));
                        continue;
                    };
                    if self.invalid_fragments.contains(name.as_str()) {
                        continue;
                    }
                    let condition = fragment.type_condition.as_str();
                    if !self.validated_fragments.contains(name.as_str())
                        && !self.data.types.contains_key(condition)
                    {
                        self.invalid_fragments.insert(name.clone());
                        self.error(fragment.pos, format!("Unknown type \"{condition}\"."));
                        continue;
                    }
                    if !types_overlap(self.data, typename, condition) {
                        self.error(
                            *pos,
                            format!(
                                "Fragment \"{name}\" cannot be spread here as objects of type \
                                 \"{typename}\" can never be of type \"{condition}\"."
                            ),
                        );
                        continue;
                    }
                    if self.validated_fragments.insert(name.clone()) {
                        let condition = fragment.type_condition.clone();
                        let selection_set = fragment.selection_set.clone();
                        self.active_fragments.push(name.clone());
                        self.validate_selection_set(&condition, &selection_set, depth + 1);
                        self.active_fragments.pop();
                    }
                }
            }
        }
    }

    fn validate_field(&mut self, typename: &str, kind: Kind, field: &Field, depth: usize) {
        if field.name == "__typename" {
            return;
        }
        if typename == self.data.root_type {
            if field.name == "__schema" {
                if field.selection_set.is_empty() {
                    self.error(
                        field.pos,
                        "Field \"__schema\" of type \"__Schema!\" must have a selection of \
                         subfields."
                            .to_string(),
                    );
                } else {
                    self.validate_selection_set("__Schema", &field.selection_set, depth + 1);
                }
                return;
            }
            if field.name == "__type" {
                self.validate_field_args(typename, field, &[("name", "String")]);
                if field.selection_set.is_empty() {
                    self.error(
                        field.pos,
                        "Field \"__type\" of type \"__Type\" must have a selection of subfields."
                            .to_string(),
                    );
                } else {
                    self.validate_selection_set("__Type", &field.selection_set, depth + 1);
                }
                return;
            }
        }
        if kind == Kind::Union {
            self.error(
                field.pos,
                format!("Unknown field \"{}\" on type \"{typename}\".", field.name),
            );
            return;
        }
        let Some(field_meta) = self
            .data
            .types
            .get(typename)
            .and_then(|ty| ty.fields.get(&field.name))
        else {
            self.error(
                field.pos,
                format!("Unknown field \"{}\" on type \"{typename}\".", field.name),
            );
            return;
        };
        for (arg_name, arg_value) in &field.args {
            let Some(arg_meta) = field_meta.args.get(arg_name) else {
                self.error(
                    field.pos,
                    format!(
                        "Unknown argument \"{arg_name}\" on field \"{typename}.{}\".",
                        field.name
                    ),
                );
                continue;
            };
            self.validate_value(arg_value, &arg_meta.named_type, field.pos);
        }
        let target_kind = self
            .data
            .types
            .get(&field_meta.named_type)
            .map(|ty| ty.kind);
        match target_kind {
            Some(target) if target.is_output_object() => {
                if field.selection_set.is_empty() {
                    self.error(
                        field.pos,
                        format!(
                            "Field \"{}\" of type \"{}\" must have a selection of subfields.",
                            field.name, field_meta.named_type
                        ),
                    );
                } else {
                    self.validate_selection_set(
                        &field_meta.named_type,
                        &field.selection_set,
                        depth + 1,
                    );
                }
            }
            _ => {
                if !field.selection_set.is_empty() {
                    self.error(
                        field.pos,
                        format!(
                            "Field \"{}\" must not have a selection since type \"{}\" has no \
                             subfields.",
                            field.name, field_meta.named_type
                        ),
                    );
                }
            }
        }
    }

    fn validate_field_args(&mut self, typename: &str, field: &Field, allowed: &[(&str, &str)]) {
        for (arg_name, arg_value) in &field.args {
            match allowed.iter().find(|(name, _)| name == arg_name) {
                Some((_, arg_type)) => self.validate_value(arg_value, arg_type, field.pos),
                None => self.error(
                    field.pos,
                    format!(
                        "Unknown argument \"{arg_name}\" on field \"{typename}.{}\".",
                        field.name
                    ),
                ),
            }
        }
    }

    fn validate_value(&mut self, value: &AstValue, type_name: &str, pos: Pos) {
        if matches!(value, AstValue::Variable(_)) {
            return;
        }
        let Some(meta) = self.data.types.get(type_name) else {
            return;
        };
        match (meta.kind, value) {
            (_, AstValue::List(items)) => {
                for item in items {
                    self.validate_value(item, type_name, pos);
                }
            }
            (Kind::InputObject, AstValue::Object(fields)) => {
                for (name, field_value) in fields {
                    match meta.input_fields.get(name) {
                        Some(field_meta) => {
                            self.validate_value(field_value, &field_meta.named_type, pos);
                        }
                        None => self.error(
                            pos,
                            format!("Unknown field \"{name}\" on type \"{type_name}\"."),
                        ),
                    }
                }
            }
            (Kind::Enum, AstValue::Enum(name)) => {
                if !meta.enum_values.contains(name) {
                    self.error(
                        pos,
                        format!("Unknown value \"{name}\" for enum \"{type_name}\"."),
                    );
                }
            }
            (Kind::Scalar, _) => {}
            _ => {}
        }
    }
}

#[allow(dead_code)]
fn _assert_operation_used(_: &Operation) {}

#[cfg(test)]
mod tests {
    use super::{schema_data, validate};
    use crate::graphql::parser::parse;

    #[test]
    fn rejects_cyclic_fragments() {
        let doc = parse(
            r#"
            query { package(name: "app") { ...A } }
            fragment A on Package { ...B }
            fragment B on Package { ...A }
            "#,
        )
        .unwrap();
        let errors = validate(&doc, schema_data());
        assert!(
            errors
                .iter()
                .any(|error| error.message.contains("Cannot spread fragment")),
            "{errors:?}"
        );
    }

    #[test]
    fn rejects_unknown_variable_types() {
        let doc = parse(r#"query($name: Strng!) { package(name: $name) { name } }"#).unwrap();
        let errors = validate(&doc, schema_data());
        assert!(
            errors
                .iter()
                .any(|error| error.message.contains("Unknown type \"Strng\"")),
            "{errors:?}"
        );
    }

    #[test]
    fn validates_predicate_objects_inside_input_lists() {
        let doc = parse(
            r#"{ packages(filter: {or: [{eqaul: {field: NAME, value: "my-app"}}]}) { length } }"#,
        )
        .unwrap();
        let errors = validate(&doc, schema_data());
        assert!(
            errors.iter().any(|error| error
                .message
                .contains("Unknown field \"eqaul\" on type \"PackagePredicate\"")),
            "{errors:?}"
        );

        let doc = parse(
            r#"{ tasks(filter: {or: [{eqaul: {field: NAME, value: "build"}}]}) { length } }"#,
        )
        .unwrap();
        let errors = validate(&doc, schema_data());
        assert!(
            errors.iter().any(|error| error
                .message
                .contains("Unknown field \"eqaul\" on type \"TaskPredicate\"")),
            "{errors:?}"
        );
    }

    #[test]
    fn rejects_incompatible_fragment_spreads() {
        let doc = parse(r#"{ ...F } fragment F on Package { name }"#).unwrap();
        let errors = validate(&doc, schema_data());
        assert!(
            errors.iter().any(|error| error
                .message
                .contains("Fragment \"F\" cannot be spread here")),
            "{errors:?}"
        );

        let doc = parse(r#"{ ... on Package { name } }"#).unwrap();
        let errors = validate(&doc, schema_data());
        assert!(
            errors
                .iter()
                .any(|error| error.message.contains("Fragment cannot be spread here")),
            "{errors:?}"
        );
    }

    #[test]
    fn accepts_fragment_spread_on_matching_type() {
        let doc =
            parse(r#"{ package(name: "app") { ...F } } fragment F on Package { name }"#).unwrap();
        assert!(validate(&doc, schema_data()).is_empty());
    }

    #[test]
    fn rejects_deep_fragment_expansion_without_relying_on_fragment_cache() {
        let depth = super::super::MAX_TRAVERSAL_DEPTH + 10;
        let mut query = String::new();
        for index in (0..depth).rev() {
            query.push_str(&format!("query Op{index} {{ ...F{index} }}\n"));
        }
        for index in 0..depth {
            if index + 1 < depth {
                query.push_str(&format!(
                    "fragment F{index} on RepositoryQuery {{ ...F{} }}\n",
                    index + 1
                ));
            } else {
                query.push_str(&format!(
                    "fragment F{index} on RepositoryQuery {{ version }}\n"
                ));
            }
        }
        let doc = parse(&query).unwrap();
        let errors = validate(&doc, schema_data());
        assert!(
            errors
                .iter()
                .any(|error| error.message.contains("too deeply nested")),
            "{errors:?}"
        );
    }

    #[test]
    fn depth_validation_aborts_and_caches_over_limit_shared_fragment() {
        const WIDE_FIELDS: usize = 4_000;
        const OPERATIONS: usize = 4_000;
        let depth = super::super::MAX_TRAVERSAL_DEPTH + 10;
        let mut query = String::new();
        for index in 0..OPERATIONS {
            query.push_str(&format!("query Op{index} {{ ...Over }}\n"));
        }
        query.push_str("fragment Over on RepositoryQuery {");
        for index in 0..WIDE_FIELDS {
            query.push_str(&format!(" f{index}: version"));
        }
        query.push_str(" ...Tail0 }\n");
        for index in 0..depth {
            if index + 1 < depth {
                query.push_str(&format!(
                    "fragment Tail{index} on RepositoryQuery {{ ...Tail{} }}\n",
                    index + 1
                ));
            } else {
                query.push_str(&format!(
                    "fragment Tail{index} on RepositoryQuery {{ version }}\n"
                ));
            }
        }
        let start = std::time::Instant::now();
        let doc = parse(&query).unwrap();
        let errors = validate(&doc, schema_data());
        let elapsed = start.elapsed();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].message.contains("too deeply nested"),
            "{errors:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "depth validation took {elapsed:?}"
        );
    }

    #[test]
    fn caches_unknown_type_fragment_before_cloning_long_type_name() {
        const SPREADS: usize = 30_000;
        let unknown_type = "T".repeat(128 * 1024);
        let mut query = String::from("query {");
        for _ in 0..SPREADS {
            query.push_str(" ...F");
        }
        query.push_str(" }\nfragment F on ");
        query.push_str(&unknown_type);
        query.push_str(" { version }\n");
        let start = std::time::Instant::now();
        let doc = parse(&query).unwrap();
        let errors = validate(&doc, schema_data());
        let elapsed = start.elapsed();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].message.contains("Unknown type"), "{errors:?}");
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "unknown-type validation took {elapsed:?}"
        );
    }
}
