//! TypeScript emitter for the `turbo.json` JSON Schema.
//!
//! The emitter walks the schema built from the `turborepo-turbo-json` types and
//! writes the TypeScript declarations in `@turbo/types`. A few published shapes
//! are not expressible in the generated JSON Schema yet and are listed here as
//! explicit policy until the schema carries them.

use std::fmt::Write;

use schemars::schema::{InstanceType, RootSchema, Schema, SchemaObject, SingleOrVec};

/// Schema definitions that the emitter resolves inline instead of declaring.
const INLINED_DEFINITIONS: &[&str] = &[
    "Array_of_String",
    "BuiltinRegistry",
    "StructuredInput",
    "TaskInput",
];

/// Schema definitions that back primitive TypeScript types.
const PRIMITIVE_DEFINITIONS: &[(&str, &str)] = &[
    ("String", "string"),
    ("Boolean", "boolean"),
    ("uint64", "number"),
];

/// The shared base interface keys.
const BASE_SCHEMA_PROPERTIES: &[&str] = &["$schema", "tasks"];

/// Keys that belong only to workspace `turbo.json` files.
const WORKSPACE_SCHEMA_PROPERTIES: &[&str] = &["extends", "tags", "boundaries"];

/// Fields where the published types allow an explicit `null`.
const NULLABLE_FIELDS: &[(&str, &str)] = &[
    ("RootSchema", "globalPassThroughEnv"),
    ("GlobalConfig", "passThroughEnv"),
    ("Pipeline", "passThroughEnv"),
];

/// Interfaces that are not exported from `config-v2.ts`.
const NON_EXPORTED_INTERFACES: &[&str] = &["TagRules"];

pub fn generate_typescript(schema: &RootSchema) -> String {
    let mut output = String::new();
    let emitter = Emitter { schema };

    emitter.emit_aliases(&mut output);
    emitter.emit_schema_interfaces(&mut output);
    emitter.emit_definition_interfaces(&mut output);
    emitter.emit_structured_input_interfaces(&mut output);
    emitter.emit_guards(&mut output);

    output
}

/// Render one schema value as its non-null TypeScript type.
pub(crate) fn render_schema_type(schema: &RootSchema, value: &Schema) -> String {
    Emitter { schema }.render_non_null(value).0
}

struct Emitter<'a> {
    schema: &'a RootSchema,
}

enum DefinitionKind {
    Skip,
    StructuredInput,
    Alias,
    Interface,
}

impl<'a> Emitter<'a> {
    fn definitions(&self) -> &schemars::Map<String, Schema> {
        &self.schema.definitions
    }

    fn root_object(&self) -> &SchemaObject {
        &self.schema.schema
    }

    fn root_properties(&self) -> &schemars::Map<String, Schema> {
        &self
            .root_object()
            .object
            .as_deref()
            .unwrap_or_else(|| panic!("root schema is not an object"))
            .properties
    }

    fn classify(&self, name: &str, schema: &Schema) -> DefinitionKind {
        if PRIMITIVE_DEFINITIONS.iter().any(|(key, _)| *key == name)
            || INLINED_DEFINITIONS.contains(&name)
        {
            return DefinitionKind::Skip;
        }
        if name == "StructuredInput" {
            return DefinitionKind::StructuredInput;
        }
        let Schema::Object(object) = schema else {
            return DefinitionKind::Skip;
        };
        if object.reference.is_some() || object.enum_values.is_some() {
            return DefinitionKind::Alias;
        }
        if let Some(subschemas) = &object.subschemas
            && (subschemas.any_of.is_some() || subschemas.one_of.is_some())
        {
            return DefinitionKind::Alias;
        }
        if let Some(validation) = &object.object {
            if !validation.properties.is_empty() {
                return DefinitionKind::Interface;
            }
            if validation.additional_properties.is_some() {
                return DefinitionKind::Alias;
            }
        }
        if object.instance_type.is_some() {
            return DefinitionKind::Alias;
        }
        DefinitionKind::Skip
    }

    fn emit_aliases(&self, output: &mut String) {
        for (name, schema) in self.definitions() {
            if !matches!(self.classify(name, schema), DefinitionKind::Alias) {
                continue;
            }
            let ty = self.render_schema(schema);
            if let Some(description) = schema_description(schema) {
                emit_doc(output, "", description);
            }
            emit_type_alias(output, name, &ty);
        }
    }

    fn emit_schema_interfaces(&self, output: &mut String) {
        let properties = self.root_properties();

        let _ = writeln!(output, "export interface BaseSchema {{");
        for name in BASE_SCHEMA_PROPERTIES {
            let schema = properties
                .get(*name)
                .unwrap_or_else(|| panic!("root schema is missing {name}"));
            if *name == "tasks" {
                emit_doc(output, "  ", schema_description(schema).unwrap_or_default());
                let _ = writeln!(output, "  tasks: {{");
                if let Some(description) = self
                    .definitions()
                    .get("Pipeline")
                    .and_then(schema_description)
                {
                    emit_doc(output, "    ", description);
                }
                let _ = writeln!(output, "    [script: string]: Pipeline;");
                let _ = writeln!(output, "  }};");
            } else {
                emit_property(output, "BaseSchema", name, schema, true, self);
            }
        }
        let _ = writeln!(output, "}}\n");

        emit_doc(
            output,
            "",
            "A `turbo.json` file in a package in the monorepo (not the root)",
        );
        let _ = writeln!(
            output,
            "export interface WorkspaceSchema extends BaseSchema {{"
        );
        for name in WORKSPACE_SCHEMA_PROPERTIES {
            let schema = properties
                .get(*name)
                .unwrap_or_else(|| panic!("root schema is missing {name}"));
            emit_property(
                output,
                "WorkspaceSchema",
                name,
                schema,
                *name != "extends",
                self,
            );
        }
        let _ = writeln!(output, "}}\n");

        let _ = writeln!(output, "export interface RootSchema extends BaseSchema {{");
        for (name, schema) in properties {
            if matches!(name.as_str(), "$schema" | "tasks" | "extends") {
                continue;
            }
            emit_property(output, "RootSchema", name, schema, true, self);
        }
        let _ = writeln!(output, "}}\n");
    }

    fn emit_definition_interfaces(&self, output: &mut String) {
        for (name, schema) in self.definitions() {
            if !matches!(self.classify(name, schema), DefinitionKind::Interface) {
                continue;
            }
            let Schema::Object(object) = schema else {
                continue;
            };
            let Some(validation) = object.object.as_deref() else {
                continue;
            };
            if name == "BoundariesConfig" {
                if let Some(description) = schema_description(schema) {
                    emit_doc(output, "", description);
                }
                emit_interface(
                    output,
                    name,
                    None,
                    !NON_EXPORTED_INTERFACES.contains(&name.as_str()),
                    validation,
                    &["tags"],
                    self,
                );
                let _ = writeln!(
                    output,
                    "export interface RootBoundariesConfig extends BoundariesConfig {{"
                );
                if let Some(tags) = validation.properties.get("tags") {
                    emit_property(output, "RootBoundariesConfig", "tags", tags, true, self);
                }
                let _ = writeln!(output, "}}\n");
                continue;
            }
            if let Some(description) = schema_description(schema) {
                emit_doc(output, "", description);
            }
            emit_interface(
                output,
                name,
                None,
                !NON_EXPORTED_INTERFACES.contains(&name.as_str()),
                validation,
                &[],
                self,
            );
        }
    }

    fn emit_structured_input_interfaces(&self, output: &mut String) {
        let Some(schema) = self.definitions().get("StructuredInput") else {
            return;
        };
        let Schema::Object(object) = schema else {
            return;
        };
        let Some(validation) = object.object.as_deref() else {
            return;
        };
        let property = |name: &str| {
            validation
                .properties
                .get(name)
                .unwrap_or_else(|| panic!("StructuredInput is missing {name}"))
        };

        for (name, mode) in [("StartupInput", "startup"), ("JitInput", "jit")] {
            let _ = writeln!(output, "export interface {name} {{");
            let _ = writeln!(output, "  mode: \"{mode}\";");
            emit_property(output, name, "globs", property("globs"), true, self);
            emit_property(
                output,
                name,
                "withDefaults",
                property("withDefaults"),
                true,
                self,
            );
            let _ = writeln!(output, "}}\n");
        }

        let _ = writeln!(output, "export interface DependencyOutputsInput {{");
        let _ = writeln!(output, "  mode: \"dependencyOutputs\";");
        emit_property(
            output,
            "DependencyOutputsInput",
            "from",
            property("from"),
            true,
            self,
        );
        emit_property(
            output,
            "DependencyOutputsInput",
            "globs",
            property("globs"),
            true,
            self,
        );
        let _ = writeln!(output, "}}\n");
    }

    fn emit_guards(&self, output: &mut String) {
        output
            .push_str("export const isRootSchemaV2 = (schema: Schema): schema is RootSchema =>\n");
        output.push_str("  !(\"extends\" in schema);\n\n");
        output.push_str("export const isWorkspaceSchemaV2 = (\n");
        output.push_str("  schema: Schema\n");
        output.push_str("): schema is WorkspaceSchema => !isRootSchemaV2(schema);\n\n");
        output.push_str("export type Schema = RootSchema | WorkspaceSchema;\n");
    }

    fn render_field_type(
        &self,
        interface: &str,
        property: &str,
        schema: &Schema,
        optional: bool,
    ) -> String {
        if interface == "RootSchema" && property == "boundaries" {
            return "RootBoundariesConfig".to_string();
        }
        let (base, nullable) = self.render_non_null(schema);
        if optional
            && nullable
            && NULLABLE_FIELDS
                .iter()
                .any(|(name, field)| *name == interface && *field == property)
        {
            format!("null | {base}")
        } else {
            base
        }
    }

    fn render_non_null(&self, schema: &Schema) -> (String, bool) {
        let Schema::Object(object) = schema else {
            return (self.render_schema(schema), false);
        };
        if let Some(subschemas) = &object.subschemas
            && let Some(any_of) = &subschemas.any_of
        {
            let (nulls, others): (Vec<_>, Vec<_>) =
                any_of.iter().partition(|schema| is_null_schema(schema));
            if !nulls.is_empty() {
                let rendered = others
                    .iter()
                    .map(|schema| self.render_schema(schema))
                    .collect::<Vec<_>>()
                    .join(" | ");
                return (rendered, true);
            }
        }
        if let Some(instance_type) = &object.instance_type {
            let types: Vec<InstanceType> = match instance_type {
                SingleOrVec::Single(ty) => vec![**ty],
                SingleOrVec::Vec(types) => types.clone(),
            };
            if types.contains(&InstanceType::Null) {
                let mut remaining: Vec<InstanceType> = types
                    .into_iter()
                    .filter(|ty| *ty != InstanceType::Null)
                    .collect();
                if remaining.len() == 1 {
                    let mut object = object.clone();
                    object.instance_type = Some(SingleOrVec::Single(Box::new(remaining.remove(0))));
                    return (self.render_schema_object(&object), true);
                }
                let rendered = remaining
                    .into_iter()
                    .map(|ty| self.render_instance_type(ty, object))
                    .collect::<Vec<_>>()
                    .join(" | ");
                return (rendered, true);
            }
        }
        (self.render_schema(schema), false)
    }

    fn render_schema(&self, schema: &Schema) -> String {
        match schema {
            Schema::Bool(true) => "unknown".to_string(),
            Schema::Bool(false) => "never".to_string(),
            Schema::Object(object) => self.render_schema_object(object),
        }
    }

    fn render_schema_object(&self, object: &SchemaObject) -> String {
        if let Some(reference) = &object.reference {
            return self.render_reference(reference);
        }
        if let Some(values) = &object.enum_values {
            return render_literals(values);
        }
        if let Some(subschemas) = &object.subschemas {
            if let Some(one_of) = &subschemas.one_of {
                if let Some(literals) = one_of
                    .iter()
                    .map(single_enum_literal)
                    .collect::<Option<Vec<_>>>()
                {
                    return literals.join(" | ");
                }
                return one_of
                    .iter()
                    .map(|schema| self.render_schema(schema))
                    .collect::<Vec<_>>()
                    .join(" | ");
            }
            if let Some(any_of) = &subschemas.any_of {
                return any_of
                    .iter()
                    .map(|schema| self.render_schema(schema))
                    .collect::<Vec<_>>()
                    .join(" | ");
            }
            if let Some(all_of) = &subschemas.all_of {
                if all_of.len() == 1 {
                    return self.render_schema(&all_of[0]);
                }
                return all_of
                    .iter()
                    .map(|schema| self.render_schema(schema))
                    .collect::<Vec<_>>()
                    .join(" & ");
            }
        }
        if let Some(instance_type) = &object.instance_type {
            return match instance_type {
                SingleOrVec::Single(ty) => self.render_instance_type(**ty, object),
                SingleOrVec::Vec(types) => {
                    if types.len() == 1 {
                        self.render_instance_type(types[0], object)
                    } else {
                        types
                            .iter()
                            .map(|ty| self.render_instance_type(*ty, object))
                            .collect::<Vec<_>>()
                            .join(" | ")
                    }
                }
            };
        }
        "unknown".to_string()
    }

    fn render_instance_type(&self, ty: InstanceType, object: &SchemaObject) -> String {
        match ty {
            InstanceType::Null => "null".to_string(),
            InstanceType::Boolean => "boolean".to_string(),
            InstanceType::String => "string".to_string(),
            InstanceType::Number | InstanceType::Integer => "number".to_string(),
            InstanceType::Array => {
                let items = object
                    .array
                    .as_ref()
                    .and_then(|array| array.items.as_ref())
                    .unwrap_or_else(|| panic!("array schema without items: {object:?}"));
                match items {
                    SingleOrVec::Single(item) => {
                        format!("Array<{}>", self.render_schema(item))
                    }
                    SingleOrVec::Vec(items) => {
                        let rendered = items
                            .iter()
                            .map(|item| self.render_schema(item))
                            .collect::<Vec<_>>()
                            .join(", ");
                        format!("[{rendered}]")
                    }
                }
            }
            InstanceType::Object => self.render_map(object),
        }
    }

    fn render_map(&self, object: &SchemaObject) -> String {
        let validation = object
            .object
            .as_ref()
            .unwrap_or_else(|| panic!("object schema without object validation: {object:?}"));
        let value = validation
            .additional_properties
            .as_ref()
            .unwrap_or_else(|| panic!("object schema without properties: {object:?}"));
        let value = self.render_schema(value);
        match &validation.property_names {
            Some(key) => {
                let key = self.render_schema(key);
                if key == "string" {
                    format!("Record<string, {value}>")
                } else {
                    format!("Partial<Record<{key}, {value}>>")
                }
            }
            None => format!("Record<string, {value}>"),
        }
    }

    fn render_reference(&self, reference: &str) -> String {
        let name = reference
            .rsplit('/')
            .next()
            .unwrap_or_else(|| panic!("invalid reference: {reference}"));
        self.render_named_type(name)
    }

    fn render_named_type(&self, name: &str) -> String {
        if let Some((_, primitive)) = PRIMITIVE_DEFINITIONS.iter().find(|(key, _)| *key == name) {
            return (*primitive).to_string();
        }
        if name == "StructuredInput" {
            return "StartupInput | JitInput | DependencyOutputsInput".to_string();
        }
        if name == "TaskInput" || name == "Array_of_String" || name == "BuiltinRegistry" {
            let schema = self
                .definitions()
                .get(name)
                .unwrap_or_else(|| panic!("missing definition {name}"));
            return self.render_schema(schema);
        }
        name.to_string()
    }
}

fn emit_interface(
    output: &mut String,
    name: &str,
    extends: Option<&str>,
    export: bool,
    validation: &schemars::schema::ObjectValidation,
    skip: &[&str],
    emitter: &Emitter<'_>,
) {
    if export {
        let _ = write!(output, "export ");
    }
    match extends {
        Some(base) => {
            let _ = writeln!(output, "interface {name} extends {base} {{");
        }
        None => {
            let _ = writeln!(output, "interface {name} {{");
        }
    }
    for (property, schema) in &validation.properties {
        if skip.contains(&property.as_str()) {
            continue;
        }
        let optional = !validation.required.contains(property);
        emit_property(output, name, property, schema, optional, emitter);
    }
    let _ = writeln!(output, "}}\n");
}

fn emit_property(
    output: &mut String,
    interface: &str,
    property: &str,
    schema: &Schema,
    optional: bool,
    emitter: &Emitter<'_>,
) {
    let description = if interface == "WorkspaceSchema" && property == "boundaries" {
        emitter
            .definitions()
            .get("BoundariesConfig")
            .and_then(schema_description)
    } else {
        schema_description(schema)
    };
    if let Some(description) = description {
        emit_doc(output, "  ", description);
    }
    let ty = emitter.render_field_type(interface, property, schema, optional);
    let optional = if optional { "?" } else { "" };
    let _ = writeln!(output, "  {property}{optional}: {ty};");
}

fn emit_type_alias(output: &mut String, name: &str, ty: &str) {
    let declaration = format!("export type {name} = {ty};");
    if declaration.len() <= 80 || !ty.contains(" | ") {
        let _ = writeln!(output, "{declaration}\n");
        return;
    }
    let variants: Vec<&str> = ty.split(" | ").collect();
    let _ = writeln!(output, "export type {name} =");
    for (index, variant) in variants.iter().enumerate() {
        if index == variants.len() - 1 {
            let _ = writeln!(output, "  | {variant};");
        } else {
            let _ = writeln!(output, "  | {variant}");
        }
    }
    let _ = writeln!(output);
}

fn emit_doc(output: &mut String, indent: &str, description: &str) {
    let description = description.trim();
    if description.is_empty() {
        return;
    }
    if !description.contains('\n') && indent.len() + description.len() + 7 <= 100 {
        let _ = writeln!(output, "{indent}/** {description} */");
        return;
    }
    let _ = writeln!(output, "{indent}/**");
    for line in description.lines() {
        if line.trim().is_empty() {
            let _ = writeln!(output, "{indent} *");
        } else {
            let _ = writeln!(output, "{indent} * {}", line.trim_end());
        }
    }
    let _ = writeln!(output, "{indent} */");
}

fn schema_description(schema: &Schema) -> Option<&str> {
    match schema {
        Schema::Object(object) => object
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.description.as_deref()),
        Schema::Bool(_) => None,
    }
}

fn is_null_schema(schema: &Schema) -> bool {
    match schema {
        Schema::Object(object) => {
            object.reference.is_none()
                && matches!(
                    &object.instance_type,
                    Some(SingleOrVec::Single(ty)) if **ty == InstanceType::Null
                )
        }
        Schema::Bool(_) => false,
    }
}

fn single_enum_literal(schema: &Schema) -> Option<String> {
    let Schema::Object(object) = schema else {
        return None;
    };
    let values = object.enum_values.as_ref()?;
    (values.len() == 1).then(|| values[0].to_string())
}

fn render_literals(values: &[serde_json::Value]) -> String {
    values
        .iter()
        .map(|value| value.to_string())
        .collect::<Vec<_>>()
        .join(" | ")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    struct ParsedTypes {
        aliases: BTreeMap<String, String>,
        interfaces: BTreeMap<String, ParsedInterface>,
    }

    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    struct ParsedInterface {
        extends: Option<String>,
        fields: BTreeMap<String, ParsedField>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct ParsedField {
        optional: bool,
        ty: String,
        doc: Option<String>,
    }

    fn normalize(text: &str) -> String {
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn normalize_type(text: &str) -> String {
        let compact: String = strip_comments(text)
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect();
        match compact.strip_suffix("[]") {
            Some(inner) => format!("Array<{inner}>"),
            None => compact,
        }
    }

    fn strip_comments(text: &str) -> String {
        let mut result = String::new();
        let bytes = text.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index..].starts_with(b"/*") {
                if let Some(end) = text[index + 2..].find("*/") {
                    index += 2 + end + 2;
                } else {
                    break;
                }
            } else if bytes[index..].starts_with(b"//") {
                if let Some(end) = text[index..].find('\n') {
                    index += end + 1;
                } else {
                    break;
                }
            } else {
                result.push(bytes[index] as char);
                index += 1;
            }
        }
        result
    }

    fn parse_doc(comment: &str) -> String {
        let inner = comment.trim_start_matches("/**").trim_end_matches("*/");
        inner
            .lines()
            .map(|line| line.trim().trim_start_matches('*').trim())
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string()
    }

    fn parse_typescript(source: &str) -> ParsedTypes {
        let mut parsed = ParsedTypes::default();
        let bytes = source.as_bytes();
        let mut index = 0;

        while index < bytes.len() {
            if bytes[index..].starts_with(b"/**") {
                let end = source[index + 3..]
                    .find("*/")
                    .expect("unclosed doc comment");
                index += 3 + end + 2;
                continue;
            }
            if bytes[index..].starts_with(b"/*") {
                let end = source[index + 2..].find("*/").expect("unclosed comment");
                index += 2 + end + 2;
                continue;
            }
            if bytes[index..].starts_with(b"//") {
                index += source[index..].find('\n').unwrap_or(source.len() - index);
                continue;
            }
            if source[index..].starts_with("export type ") {
                let rest = &source[index + "export type ".len()..];
                let name_end = rest.find([' ', '=', '\n']).unwrap();
                let name = rest[..name_end].to_string();
                let equals = source[index..].find('=').unwrap() + index;
                let semicolon = source[equals..].find(';').unwrap() + equals;
                let ty = normalize_type(&source[equals + 1..semicolon]);
                parsed.aliases.insert(name, ty);
                index = semicolon + 1;
                continue;
            }
            let header = if source[index..].starts_with("export interface ") {
                Some(&source[index + "export interface ".len()..])
            } else if source[index..].starts_with("interface ") {
                Some(&source[index + "interface ".len()..])
            } else {
                None
            };
            if let Some(header) = header {
                let brace = header.find('{').unwrap();
                let head = normalize(&header[..brace]);
                let (name, extends) = match head.split_once(" extends ") {
                    Some((name, base)) => (name.to_string(), Some(base.to_string())),
                    None => (head.trim().to_string(), None),
                };
                let body_start = index + (source[index..].find('{').unwrap()) + 1;
                let mut depth = 1usize;
                let mut body_end = body_start;
                let body_bytes = source.as_bytes();
                let mut scan = body_start;
                while scan < body_bytes.len() {
                    match body_bytes[scan] {
                        b'{' => depth += 1,
                        b'}' => {
                            depth -= 1;
                            if depth == 0 {
                                body_end = scan;
                                break;
                            }
                        }
                        _ => {}
                    }
                    scan += 1;
                }
                let body = &source[body_start..body_end];
                let fields = parse_interface_body(body);
                parsed
                    .interfaces
                    .insert(name, ParsedInterface { extends, fields });
                index = body_end + 1;
                continue;
            }
            index += 1;
        }
        parsed
    }

    fn parse_interface_body(body: &str) -> BTreeMap<String, ParsedField> {
        let mut fields = BTreeMap::new();
        let bytes = body.as_bytes();
        let mut index = 0;
        let mut doc: Option<String> = None;
        while index < bytes.len() {
            if bytes[index..].starts_with(b"/**") {
                let end = body[index + 3..].find("*/").expect("unclosed doc comment");
                doc = Some(parse_doc(&body[index..index + 3 + end + 2]));
                index += 3 + end + 2;
                continue;
            }
            if bytes[index..].starts_with(b"/*") {
                let end = body[index + 2..].find("*/").expect("unclosed comment");
                index += 2 + end + 2;
                continue;
            }
            if bytes[index..].starts_with(b"//") {
                index += body[index..].find('\n').unwrap_or(body.len() - index);
                continue;
            }
            if !(bytes[index] as char).is_ascii_alphabetic() && bytes[index] != b'$' {
                index += 1;
                continue;
            }
            let name_start = index;
            while index < bytes.len()
                && ((bytes[index] as char).is_ascii_alphanumeric()
                    || bytes[index] == b'_'
                    || bytes[index] == b'$')
            {
                index += 1;
            }
            let name = body[name_start..index].to_string();
            while index < bytes.len() && bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            let optional = if index < bytes.len() && bytes[index] == b'?' {
                index += 1;
                true
            } else {
                false
            };
            while index < bytes.len() && bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            assert_eq!(bytes[index], b':', "expected colon after field {name}");
            index += 1;
            let type_start = index;
            let mut depth = 0usize;
            while index < bytes.len() {
                match bytes[index] {
                    b'{' => depth += 1,
                    b'}' if depth > 0 => depth -= 1,
                    b';' if depth == 0 => break,
                    _ => {}
                }
                index += 1;
            }
            let ty = normalize_type(&body[type_start..index]);
            fields.insert(
                name,
                ParsedField {
                    optional,
                    ty,
                    doc: doc.clone(),
                },
            );
            doc = None;
            index += 1;
        }
        fields
    }

    fn emitted() -> String {
        generate_typescript(&crate::generate_schema())
    }

    fn checked_in() -> &'static str {
        include_str!("../../../packages/turbo-types/src/types/config-v2.ts")
    }

    fn without_docs(mut parsed: ParsedTypes) -> ParsedTypes {
        for interface in parsed.interfaces.values_mut() {
            for field in interface.fields.values_mut() {
                field.doc = None;
            }
        }
        parsed
    }

    #[test]
    fn artifact_platform_keys_are_restricted_in_schema() {
        let schema = serde_json::to_value(crate::generate_schema()).unwrap();
        let artifacts =
            &schema["definitions"]["AdditionalToolDeclaration"]["properties"]["artifacts"];
        assert_eq!(
            artifacts["propertyNames"]["$ref"],
            "#/definitions/ArtifactPlatform"
        );
        assert_eq!(
            artifacts["additionalProperties"]["$ref"],
            "#/definitions/AdditionalToolArtifact"
        );
        let platforms = schema["definitions"]["ArtifactPlatform"]["enum"]
            .as_array()
            .expect("ArtifactPlatform must be an enum");
        assert!(platforms_include(platforms, "linux-x64-gnu"));
        assert!(!platforms_include(platforms, "linux-x64"));
    }

    fn platforms_include(platforms: &[serde_json::Value], value: &str) -> bool {
        platforms.contains(&serde_json::json!(value))
    }

    #[test]
    fn emitted_typescript_matches_config_v2_shapes() {
        let emitted = parse_typescript(&emitted());
        let checked_in = parse_typescript(checked_in());
        let emitted = without_docs(emitted);
        let checked_in = without_docs(checked_in);
        assert_eq!(
            emitted.aliases, checked_in.aliases,
            "emitted TypeScript aliases differ from config-v2.ts"
        );
        assert_eq!(
            emitted.interfaces.keys().collect::<Vec<_>>(),
            checked_in.interfaces.keys().collect::<Vec<_>>(),
            "emitted TypeScript interface names differ from config-v2.ts"
        );
        for (name, expected) in &checked_in.interfaces {
            let actual = &emitted.interfaces[name];
            assert_eq!(
                actual.extends, expected.extends,
                "{name} extends differs from config-v2.ts"
            );
            assert_eq!(
                actual.fields.keys().collect::<Vec<_>>(),
                expected.fields.keys().collect::<Vec<_>>(),
                "{name} field names differ from config-v2.ts"
            );
            for (field, expected) in &expected.fields {
                let actual = &actual.fields[field];
                assert_eq!(
                    (actual.optional, actual.ty.as_str()),
                    (expected.optional, expected.ty.as_str()),
                    "{name}.{field} type differs from config-v2.ts"
                );
            }
        }
    }

    #[test]
    fn emitted_typescript_carries_config_v2_defaults() {
        let emitted = parse_typescript(&emitted());
        let checked_in = parse_typescript(checked_in());
        for (name, interface) in &checked_in.interfaces {
            for (field, expected) in &interface.fields {
                let Some(doc) = &expected.doc else { continue };
                let default_lines: Vec<_> = doc
                    .lines()
                    .filter(|line| line.trim_start().starts_with("@defaultValue"))
                    .collect();
                if default_lines.is_empty() {
                    continue;
                }
                let actual = emitted
                    .interfaces
                    .get(name)
                    .and_then(|interface| interface.fields.get(field))
                    .and_then(|field| field.doc.as_deref())
                    .unwrap_or_else(|| panic!("emitted output is missing {name}.{field}"));
                let actual = normalize(actual);
                for line in default_lines {
                    assert!(
                        actual.contains(line.trim()),
                        "{name}.{field} is missing default `{line}`"
                    );
                }
            }
        }
    }

    #[test]
    fn emitted_typescript_moves_wording_from_config_v2_into_rust_docs() {
        let emitted = parse_typescript(&emitted());
        let expected = [
            (
                "GlobalConfig",
                "inputs",
                "Replaces `globalDependencies` when `futureFlags.globalConfiguration` is enabled.",
            ),
            (
                "SetupPolicy",
                "tools",
                "Neither provision nor verify the tool, which also skips the toolchain's \
                 dependencies.",
            ),
            (
                "FutureFlags",
                "experimentalPythonWorkspaces",
                "Direct pytest declarations register ownership-scoped `test` tasks;",
            ),
            (
                "Pipeline",
                "outputLogs",
                "\"hash-only\": Show only the hashes of the tasks",
            ),
            (
                "RootSchema",
                "envMode",
                "Filter environment variables to only those that are specified in the `env` and \
                 `globalEnv` keys in `turbo.json`.",
            ),
            (
                "RootSchema",
                "concurrency",
                "- Use `100%` to use all available logical processors.",
            ),
            (
                "WorkspaceSchema",
                "boundaries",
                "Configuration for `turbo boundaries` that is specific to this package",
            ),
        ];
        for (name, field, wording) in expected {
            let doc = emitted
                .interfaces
                .get(name)
                .and_then(|interface| interface.fields.get(field))
                .and_then(|field| field.doc.as_deref())
                .unwrap_or_else(|| panic!("missing {name}.{field}"));
            assert!(
                normalize(doc).contains(wording),
                "{name}.{field} does not carry `{wording}`: {doc}"
            );
        }
    }
}
