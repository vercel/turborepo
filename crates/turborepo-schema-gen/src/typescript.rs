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
    use std::collections::{BTreeMap, BTreeSet};

    use serde_json::json;

    const CHECKED_IN_SCHEMA: &str =
        include_str!("../../../packages/turbo-types/schemas/schema.json");
    const CHECKED_IN_TYPESCRIPT: &str =
        include_str!("../../../packages/turbo-types/src/types/config-v2.ts");

    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    struct ParsedInterface {
        extends: Option<String>,
        keys: BTreeSet<String>,
    }

    fn normalize(text: &str) -> String {
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn parse_typescript_interfaces(source: &str) -> BTreeMap<String, ParsedInterface> {
        let mut interfaces = BTreeMap::new();
        let bytes = source.as_bytes();
        let mut index = 0;

        while index < bytes.len() {
            if bytes[index..].starts_with(b"/*") {
                let end = source[index + 2..].find("*/").expect("unclosed comment");
                index += 2 + end + 2;
                continue;
            }
            if bytes[index..].starts_with(b"//") {
                index += source[index..].find('\n').unwrap_or(source.len() - index);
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
                let brace = header.find('{').expect("interface missing opening brace");
                let head = normalize(&header[..brace]);
                let (name, extends) = match head.split_once(" extends ") {
                    Some((name, base)) => (name.to_string(), Some(base.to_string())),
                    None => (head.trim().to_string(), None),
                };
                let body_start = index + source[index..].find('{').unwrap() + 1;
                let mut depth = 1usize;
                let mut body_end = body_start;
                let mut scan = body_start;
                while scan < bytes.len() {
                    if bytes[scan..].starts_with(b"/*") {
                        let end = source[scan + 2..].find("*/").expect("unclosed comment");
                        scan += 2 + end + 2;
                        continue;
                    }
                    if bytes[scan..].starts_with(b"//") {
                        scan += source[scan..].find('\n').unwrap_or(source.len() - scan);
                        continue;
                    }
                    match bytes[scan] {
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
                let keys = parse_interface_keys(&source[body_start..body_end]);
                interfaces.insert(name, ParsedInterface { extends, keys });
                index = body_end + 1;
                continue;
            }
            index += 1;
        }

        interfaces
    }

    fn parse_interface_keys(body: &str) -> BTreeSet<String> {
        let mut keys = BTreeSet::new();
        let bytes = body.as_bytes();
        let mut index = 0;

        while index < bytes.len() {
            if bytes[index..].starts_with(b"/*") {
                let end = body[index + 2..].find("*/").expect("unclosed comment");
                index += 2 + end + 2;
                continue;
            }
            if bytes[index..].starts_with(b"//") {
                index += body[index..].find('\n').unwrap_or(body.len() - index);
                continue;
            }
            if !(bytes[index] as char).is_ascii_alphabetic()
                && bytes[index] != b'$'
                && bytes[index] != b'_'
            {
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
            if index < bytes.len() && bytes[index] == b'?' {
                index += 1;
            }
            while index < bytes.len() && bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            if index >= bytes.len() || bytes[index] != b':' {
                continue;
            }
            keys.insert(name);
            index += 1;
            let mut depth = 0usize;
            while index < bytes.len() {
                if bytes[index..].starts_with(b"/*") {
                    let end = body[index + 2..].find("*/").expect("unclosed comment");
                    index += 2 + end + 2;
                    continue;
                }
                if bytes[index..].starts_with(b"//") {
                    index += body[index..].find('\n').unwrap_or(body.len() - index);
                    continue;
                }
                match bytes[index] {
                    b'{' => depth += 1,
                    b'}' if depth > 0 => depth -= 1,
                    b';' if depth == 0 => break,
                    _ => {}
                }
                index += 1;
            }
            index = (index + 1).min(bytes.len());
        }

        keys
    }

    fn resolved_keys(
        name: &str,
        interfaces: &BTreeMap<String, ParsedInterface>,
    ) -> Result<BTreeSet<String>, String> {
        fn collect(
            name: &str,
            interfaces: &BTreeMap<String, ParsedInterface>,
            visiting: &mut BTreeSet<String>,
        ) -> Result<BTreeSet<String>, String> {
            if !visiting.insert(name.to_string()) {
                return Err(format!("TypeScript interface inheritance cycles at {name}"));
            }
            let interface = interfaces
                .get(name)
                .ok_or_else(|| format!("missing TypeScript interface {name}"))?;
            let mut keys = interface.keys.clone();
            if let Some(base) = &interface.extends {
                keys.extend(collect(base, interfaces, visiting)?);
            }
            visiting.remove(name);
            Ok(keys)
        }

        collect(name, interfaces, &mut BTreeSet::new())
    }

    fn diff_key_sets(
        context: &str,
        expected: &BTreeSet<String>,
        actual: &BTreeSet<String>,
        errors: &mut Vec<String>,
    ) {
        for missing in expected.difference(actual) {
            errors.push(format!("{context}: missing key `{missing}`"));
        }
        for extra in actual.difference(expected) {
            errors.push(format!("{context}: extra key `{extra}`"));
        }
    }

    /// Compare a JSON Schema's object keys against TypeScript interfaces,
    /// preserving exact wire spelling and reporting missing, renamed, or extra
    /// keys and interfaces.
    fn check_typescript_key_conformance(
        schema: &serde_json::Value,
        typescript: &str,
    ) -> Result<(), Vec<String>> {
        let interfaces = parse_typescript_interfaces(typescript);
        let mut errors = Vec::new();

        let schema_root_keys = schema["properties"]
            .as_object()
            .expect("schema must define top-level properties")
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>();

        let root_keys = resolved_keys("RootSchema", &interfaces);
        let workspace_keys = resolved_keys("WorkspaceSchema", &interfaces);
        match (root_keys, workspace_keys) {
            (Ok(root), Ok(workspace)) => {
                if root.contains("extends") {
                    errors.push("RootSchema: extra key `extends`".to_string());
                }
                if schema_root_keys.contains("extends") && !workspace.contains("extends") {
                    errors.push("WorkspaceSchema: missing key `extends`".to_string());
                }
                for root_only in ["futureFlags", "setup"] {
                    if schema_root_keys.contains(root_only) && workspace.contains(root_only) {
                        errors.push(format!(
                            "WorkspaceSchema: extra root-only key `{root_only}`"
                        ));
                    }
                }
                let combined: BTreeSet<String> = root.union(&workspace).cloned().collect();
                diff_key_sets(
                    "RootSchema/WorkspaceSchema",
                    &schema_root_keys,
                    &combined,
                    &mut errors,
                );
            }
            (root, workspace) => {
                if let Err(err) = root {
                    errors.push(err);
                }
                if let Err(err) = workspace {
                    errors.push(err);
                }
            }
        }

        let mut object_definitions = BTreeSet::new();
        if let Some(definitions) = schema.get("definitions").and_then(|d| d.as_object()) {
            for (name, definition) in definitions {
                let Some(properties) = definition.get("properties").and_then(|p| p.as_object())
                else {
                    continue;
                };
                object_definitions.insert(name.clone());
                let schema_keys = properties.keys().cloned().collect::<BTreeSet<_>>();
                match name.as_str() {
                    "BoundariesConfig" => {
                        let expected_workspace: BTreeSet<String> = schema_keys
                            .iter()
                            .filter(|key| key.as_str() != "tags")
                            .cloned()
                            .collect();
                        match resolved_keys("BoundariesConfig", &interfaces) {
                            Ok(actual) => diff_key_sets(
                                "BoundariesConfig",
                                &expected_workspace,
                                &actual,
                                &mut errors,
                            ),
                            Err(err) => errors.push(err),
                        }
                        match resolved_keys("RootBoundariesConfig", &interfaces) {
                            Ok(actual) => diff_key_sets(
                                "RootBoundariesConfig",
                                &schema_keys,
                                &actual,
                                &mut errors,
                            ),
                            Err(err) => errors.push(err),
                        }
                    }
                    "StructuredInput" => {
                        let mut combined = BTreeSet::new();
                        let mut all_present = true;
                        for variant in ["StartupInput", "JitInput", "DependencyOutputsInput"] {
                            match resolved_keys(variant, &interfaces) {
                                Ok(keys) => combined.extend(keys),
                                Err(err) => {
                                    all_present = false;
                                    errors.push(err);
                                }
                            }
                        }
                        if all_present {
                            diff_key_sets("StructuredInput", &schema_keys, &combined, &mut errors);
                        }
                    }
                    _ => match resolved_keys(name, &interfaces) {
                        Ok(actual) => diff_key_sets(name, &schema_keys, &actual, &mut errors),
                        Err(err) => errors.push(err),
                    },
                }
            }
        }

        let mut expected_interfaces = object_definitions;
        expected_interfaces
            .extend(["BaseSchema", "RootSchema", "WorkspaceSchema"].map(str::to_string));
        if expected_interfaces.contains("BoundariesConfig") {
            expected_interfaces.insert("RootBoundariesConfig".to_string());
        }
        if expected_interfaces.remove("StructuredInput") {
            expected_interfaces
                .extend(["StartupInput", "JitInput", "DependencyOutputsInput"].map(str::to_string));
        }
        let actual_interfaces: BTreeSet<String> = interfaces.keys().cloned().collect();
        for missing in expected_interfaces.difference(&actual_interfaces) {
            errors.push(format!("interfaces: missing interface `{missing}`"));
        }
        for extra in actual_interfaces.difference(&expected_interfaces) {
            errors.push(format!("interfaces: extra interface `{extra}`"));
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    #[test]
    fn checked_in_contract_satisfies_typescript_key_conformance() {
        let checked_in_schema: serde_json::Value = serde_json::from_str(CHECKED_IN_SCHEMA).unwrap();
        assert_eq!(
            check_typescript_key_conformance(&checked_in_schema, CHECKED_IN_TYPESCRIPT),
            Ok(()),
            "checked-in schema.json and config-v2.ts must satisfy key conformance"
        );

        let generated_schema = serde_json::to_value(crate::generate_schema()).unwrap();
        assert_eq!(
            check_typescript_key_conformance(&generated_schema, CHECKED_IN_TYPESCRIPT),
            Ok(()),
            "generated schema must match checked-in config-v2.ts keys"
        );
    }

    #[test]
    fn key_conformance_exercises_missing_renamed_and_extra_keys_with_wire_spelling() {
        let fixture_schema = json!({
            "properties": {
                "$schema": { "type": "string" },
                "tasks": { "type": "object" },
                "extends": { "type": "array" },
                "cacheDir": { "type": "string" },
                "boundaries": { "$ref": "#/definitions/BoundariesConfig" },
                "taskOptions": { "$ref": "#/definitions/TaskOptions" }
            },
            "definitions": {
                "TaskOptions": {
                    "properties": {
                        "outputLogs": { "type": "string" }
                    }
                },
                "BoundariesConfig": {
                    "properties": {
                        "implicitDependencies": { "type": "array" },
                        "tags": { "type": "object" }
                    }
                }
            }
        });
        let fixture_ts = r#"
export interface BaseSchema {
  $schema?: string;
  tasks: {
    [script: string]: TaskOptions;
  };
}

export interface WorkspaceSchema extends BaseSchema {
  extends: Array<string>;
  boundaries?: BoundariesConfig;
}

export interface RootSchema extends BaseSchema {
  cacheDir?: string;
  boundaries?: RootBoundariesConfig;
  taskOptions?: TaskOptions;
}

export interface TaskOptions {
  outputLogs?: string;
}

export interface BoundariesConfig {
  implicitDependencies?: Array<string>;
}

export interface RootBoundariesConfig extends BoundariesConfig {
  tags?: Record<string, unknown>;
}
"#;
        assert_eq!(
            check_typescript_key_conformance(&fixture_schema, fixture_ts),
            Ok(())
        );

        let missing_top = fixture_ts.replacen("  cacheDir?: string;\n", "", 1);
        let errs = check_typescript_key_conformance(&fixture_schema, &missing_top).unwrap_err();
        assert!(
            errs.iter().any(|e| e.contains("missing key `cacheDir`")),
            "{errs:?}"
        );

        let missing_nested = fixture_ts.replacen("  outputLogs?: string;\n", "", 1);
        let errs = check_typescript_key_conformance(&fixture_schema, &missing_nested).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("TaskOptions: missing key `outputLogs`")),
            "{errs:?}"
        );

        for (original, renamed, context) in [
            (
                "$schema?: string;",
                "schema?: string;",
                "RootSchema/WorkspaceSchema",
            ),
            (
                "cacheDir?: string;",
                "cache_dir?: string;",
                "RootSchema/WorkspaceSchema",
            ),
            (
                "outputLogs?: string;",
                "output_logs?: string;",
                "TaskOptions",
            ),
        ] {
            let mutated = fixture_ts.replacen(original, renamed, 1);
            assert_ne!(mutated, fixture_ts);
            let errs = check_typescript_key_conformance(&fixture_schema, &mutated).unwrap_err();
            let old_key = original.split(['?', ':']).next().unwrap();
            let new_key = renamed.split(['?', ':']).next().unwrap();
            assert!(
                errs.iter()
                    .any(|e| e.contains(context) && e.contains(&format!("missing key `{old_key}`"))),
                "expected missing `{old_key}` in {errs:?}"
            );
            assert!(
                errs.iter()
                    .any(|e| e.contains(context) && e.contains(&format!("extra key `{new_key}`"))),
                "expected extra `{new_key}` in {errs:?}"
            );
        }

        let extra_top = fixture_ts.replacen(
            "  cacheDir?: string;\n",
            "  cacheDir?: string;\n  unexpectedKey?: boolean;\n",
            1,
        );
        let errs = check_typescript_key_conformance(&fixture_schema, &extra_top).unwrap_err();
        assert!(
            errs.iter().any(|e| e.contains("extra key `unexpectedKey`")),
            "{errs:?}"
        );

        let leaked_tags = fixture_ts.replacen(
            "  implicitDependencies?: Array<string>;\n",
            "  implicitDependencies?: Array<string>;\n  tags?: Record<string, unknown>;\n",
            1,
        );
        let errs = check_typescript_key_conformance(&fixture_schema, &leaked_tags).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("BoundariesConfig: extra key `tags`")),
            "{errs:?}"
        );

        let extra_interface =
            format!("{fixture_ts}\nexport interface ExtraThing {{ a?: string; }}\n");
        let errs = check_typescript_key_conformance(&fixture_schema, &extra_interface).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("extra interface `ExtraThing`")),
            "{errs:?}"
        );

        let mut schema_extra = fixture_schema.clone();
        schema_extra["definitions"]["TaskOptions"]["properties"]
            .as_object_mut()
            .unwrap()
            .insert("newOption".to_string(), json!({ "type": "boolean" }));
        let errs = check_typescript_key_conformance(&schema_extra, fixture_ts).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("TaskOptions: missing key `newOption`")),
            "{errs:?}"
        );

        let mut schema_missing = fixture_schema.clone();
        schema_missing["definitions"]["TaskOptions"]["properties"]
            .as_object_mut()
            .unwrap()
            .remove("outputLogs");
        let errs = check_typescript_key_conformance(&schema_missing, fixture_ts).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("TaskOptions: extra key `outputLogs`")),
            "{errs:?}"
        );

        let mut schema_renamed = fixture_schema.clone();
        let root_props = schema_renamed["properties"].as_object_mut().unwrap();
        let cache_dir = root_props.remove("cacheDir").unwrap();
        root_props.insert("cache_dir".to_string(), cache_dir);
        let errs = check_typescript_key_conformance(&schema_renamed, fixture_ts).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("RootSchema/WorkspaceSchema: missing key `cache_dir`")),
            "{errs:?}"
        );
        assert!(
            errs.iter()
                .any(|e| e.contains("RootSchema/WorkspaceSchema: extra key `cacheDir`")),
            "{errs:?}"
        );

        let missing_interface = fixture_ts.replacen(
            "export interface TaskOptions {\n  outputLogs?: string;\n}\n",
            "",
            1,
        );
        let errs =
            check_typescript_key_conformance(&fixture_schema, &missing_interface).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("missing TypeScript interface TaskOptions")),
            "{errs:?}"
        );
        assert!(
            errs.iter()
                .any(|e| e.contains("interfaces: missing interface `TaskOptions`")),
            "{errs:?}"
        );

        let checked_in_schema: serde_json::Value = serde_json::from_str(CHECKED_IN_SCHEMA).unwrap();

        let renamed_flag = CHECKED_IN_TYPESCRIPT.replacen(
            "  hashFilePermissions?: boolean;",
            "  hash_file_permissions?: boolean;",
            1,
        );
        let errs = check_typescript_key_conformance(&checked_in_schema, &renamed_flag).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("FutureFlags: missing key `hashFilePermissions`")),
            "{errs:?}"
        );
        assert!(
            errs.iter()
                .any(|e| e.contains("FutureFlags: extra key `hash_file_permissions`")),
            "{errs:?}"
        );

        let missing_structured = CHECKED_IN_TYPESCRIPT.replace("  withDefaults?: boolean;\n", "");
        let errs =
            check_typescript_key_conformance(&checked_in_schema, &missing_structured).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("StructuredInput: missing key `withDefaults`")),
            "{errs:?}"
        );

        let leaked_setup = CHECKED_IN_TYPESCRIPT.replacen(
            "  extends: Array<string>;\n",
            "  extends: Array<string>;\n  setup?: SetupPolicy;\n",
            1,
        );
        let errs = check_typescript_key_conformance(&checked_in_schema, &leaked_setup).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("WorkspaceSchema: extra root-only key `setup`")),
            "{errs:?}"
        );
    }
}
