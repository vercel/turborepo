mod edit;
mod format;
#[cfg(test)]
mod preservation_tests;

pub use edit::{Edit, EditError, PathSegment, apply_edits};
use jsonc_parser::{errors::ParseError, parse_to_ast};
use thiserror::Error;

#[derive(Error, Debug)]
pub enum RewriteError {
    #[error("The JSON document failed to parse. {0}")]
    ParseError(#[from] ParseError),
    #[error("The JSON document contains no root object.")]
    NoRoot,
    #[error("The JSON document root must be a JSON object.")]
    RootIsNotObject,
    #[error("The JSON document failed to parse. Single-quoted strings are not valid JSON.")]
    SingleQuotedString,
    #[error("Failed to serialize a JSON value. {0}")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Edit(#[from] EditError),
}
/**
 * When generating replacement content it's one of two things.
 */
enum GenerateType {
    Object,
    Member,
}

/**
 * Range stores the primitive AST token details required for document
 * mutation.
 */
struct Range {
    pub start: usize,
    pub end: usize,
    pub replacement_char: String,
}

/**
 * Given a JSONC document, an object traversal path, and a _pre-serialized_
 * JSON value `set_path` will return a minimally-mutated JSONC document with
 * the path specified set to the JSON value.
 *
 * - If the path exists, it will clobber the existing contents.
 * - If the path does not exist, it will synthesize object members and
 *   objects to ensure it does exist.
 *
 * In the event that the key appears multiple times in the document the last
 * instance of the key will be updated and earlier instances will be
 * disregarded.
 */
pub fn set_path(
    json_document_string: &str,
    path: &[&str],
    json_value: &str,
) -> Result<String, RewriteError> {
    let root = get_root(json_document_string)?;

    let current_path = &mut vec![];
    let (closest_path, closest_node) = get_closest_node(&root, path, current_path);

    let (property_count, range): (usize, jsonc_parser::common::Range) = match closest_node {
        jsonc_parser::ast::Value::Object(literal) => (literal.properties.len(), literal.range),
        jsonc_parser::ast::Value::StringLit(literal) => (0, literal.range),
        jsonc_parser::ast::Value::NumberLit(literal) => (0, literal.range),
        jsonc_parser::ast::Value::BooleanLit(literal) => (0, literal.range),
        jsonc_parser::ast::Value::Array(literal) => (0, literal.range),
        jsonc_parser::ast::Value::NullKeyword(literal) => (0, literal.range),
    };
    let is_closest_node_obj = matches!(closest_node, jsonc_parser::ast::Value::Object(_));

    assert!(
        path.len() >= closest_path.len(),
        "closest path should never be greater than requested path"
    );
    let missing_path_elements = path.len() - closest_path.len();
    let generate_type: GenerateType = match missing_path_elements {
        0 => GenerateType::Object,
        _ if is_closest_node_obj => GenerateType::Member,
        _ => GenerateType::Object,
    };

    let (start, end, separator) = match generate_type {
        GenerateType::Object => {
            let start = range.start;
            let end = range.end;
            let separator = "";
            (start, end, separator)
        }
        GenerateType::Member => {
            let start = range.start + 1;
            let end = range.start + 1;
            let separator = if property_count > 0 { "," } else { "" };
            (start, end, separator)
        }
    };

    let missing_path_segments = &path[closest_path.len()..];
    let computed_object = match (generate_type, missing_path_segments) {
        (_, []) => json_value.to_owned(),
        (GenerateType::Object, _) => generate_object(missing_path_segments, json_value),
        (GenerateType::Member, [key, remainder @ ..]) => {
            generate_member(key, remainder, json_value, separator)
        }
    };

    let mut output: String = json_document_string.to_owned();
    output.replace_range(start..end, &computed_object);

    Ok(output)
}

/**
 * get_root returns the document root, or information on the error
 * encountered with the input json_document_string.
 */
fn get_root(json_document_string: &str) -> Result<jsonc_parser::ast::Value<'_>, RewriteError> {
    let parse_result_result = parse_to_ast(
        json_document_string,
        &Default::default(),
        &Default::default(),
    );

    match parse_result_result {
        Ok(parse_result) => match parse_result.value {
            Some(root) => Ok(root),
            None => Err(RewriteError::NoRoot),
        },
        Err(parse_error) => Err(RewriteError::ParseError(parse_error)),
    }
}

/**
 * get_closest_node traverses the JSON document via recursive tail calls to
 * find the last node that exists with in this JSON key path.
 */
fn get_closest_node<'a>(
    current_node: &'a jsonc_parser::ast::Value<'a>,
    target_path: &[&str],
    current_path: &'a mut Vec<&'a str>,
) -> (&'a Vec<&'a str>, &'a jsonc_parser::ast::Value<'a>) {
    if target_path.is_empty() {
        return (current_path, current_node);
    }

    match current_node {
        jsonc_parser::ast::Value::Object(obj) => {
            let object_property = obj.properties.iter().rev().find(|property| {
                let current_property_name = property.name.as_str();
                target_path[0] == current_property_name
            });

            match object_property {
                Some(property) => {
                    let next_current_node = &property.value;
                    let next_property_name = property.name.as_str();
                    let next_current_path = &mut *current_path;
                    next_current_path.push(next_property_name);
                    let next_target_path = &target_path[1..];

                    get_closest_node(next_current_node, next_target_path, next_current_path)
                }
                None => (current_path, current_node),
            }
        }
        _ => (current_path, current_node),
    }
}

/**
 * Given path segments, generate a JSON object.
 */
fn generate_object(path_segments: &[&str], value: &str) -> String {
    let mut output = String::new();
    let length = path_segments.len();

    for path in path_segments {
        output.push('{');
        output.push('\"');
        output.push_str(path);
        output.push('\"');
        output.push(':');
    }
    output.push_str(value);
    for _ in 0..length {
        output.push('}');
    }

    output
}

/**
 * Given path segments, generate a JSON object member with an optional
 * trailing separator.
 */
fn generate_member(key: &str, remainder: &[&str], value: &str, separator: &str) -> String {
    let object = generate_object(remainder, value);
    format!("\"{key}\":{object}{separator}")
}

/**
 * Given a JSONC document and an object traversal path, `unset_path` will
 * return a minimally-mutated JSONC document with all occurrences of the
 * specified path removed.
 */
pub fn unset_path(
    json_document_string: &str,
    path: &[&str],
    match_case_sensitive: bool,
) -> Result<Option<String>, RewriteError> {
    let root = get_root(json_document_string)?;

    let path_ranges = find_all_paths(&root, path, match_case_sensitive);

    if path_ranges.is_empty() {
        return Ok(None);
    }

    let mut output: String = json_document_string.to_owned();

    let mut last_start_position = None;

    path_ranges.iter().rev().for_each(|range| {
        let end = match last_start_position {
            Some(last_start_position) => {
                if range.end > last_start_position {
                    last_start_position
                } else {
                    range.end
                }
            }
            None => range.end,
        };

        let is_overlapping = end != range.end;
        let replacement_char = if is_overlapping {
            ""
        } else {
            &range.replacement_char
        };

        output.replace_range(range.start..end, replacement_char);
        last_start_position = Some(range.start);
    });

    Ok(Some(output))
}

/**
 * find_all_paths returns the list of ranges which define the specified
 * token.
 */
fn find_all_paths<'a>(
    current_node: &'a jsonc_parser::ast::Value<'a>,
    target_path: &[&str],
    match_case_sensitive: bool,
) -> Vec<Range> {
    let mut ranges: Vec<Range> = vec![];

    if target_path.is_empty() {
        return ranges;
    }

    if let jsonc_parser::ast::Value::Object(obj) = current_node {
        let mut properties_iterator = obj.properties.iter().peekable();

        let mut previous_property: Option<&jsonc_parser::ast::ObjectProp<'_>> = None;
        while let Some(property) = properties_iterator.next() {
            let current_property_name = property.name.as_str();

            let should_rewrite = if match_case_sensitive {
                target_path[0] == current_property_name
            } else {
                target_path[0].eq_ignore_ascii_case(current_property_name)
            };

            if should_rewrite {
                if target_path.len() == 1 {
                    let next_property = properties_iterator.peek();

                    let start = if let Some(previous_property) = previous_property {
                        previous_property.range.end
                    } else {
                        property.range.start
                    };

                    let end = if let Some(next_property) = next_property {
                        next_property.range.start
                    } else {
                        property.range.end
                    };

                    let replacement_char = if previous_property.is_none() || next_property.is_none()
                    {
                        ""
                    } else {
                        ","
                    };

                    ranges.push(Range {
                        start,
                        end,
                        replacement_char: replacement_char.to_owned(),
                    });
                } else {
                    let next_current_node = &property.value;
                    let next_target_path = &target_path[1..];

                    let mut children_ranges =
                        find_all_paths(next_current_node, next_target_path, match_case_sensitive);
                    ranges.append(&mut children_ranges);
                }
            }
            previous_property = Some(property);
        }
    }

    ranges
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod test {
    use pretty_assertions::assert_str_eq;

    use crate::{RewriteError, set_path, unset_path};

    macro_rules! set_tests {
        ($($name:ident: $value:expr,)*) => {
        $(
            #[test]
            fn $name() {
                let (json_document_string, expected) = $value;
                assert_str_eq!(expected, set_path(json_document_string, &["parent", "child"], "\"Junior\"").unwrap());
            }
        )*
        }
    }

    macro_rules! unset_tests {
        ($($name:ident: $value:expr,)*) => {
        $(
            #[test]
            fn $name() {
                let (json_document_string, path, expected) = $value;
                let output_option = unset_path(json_document_string, path, false).unwrap();
                assert_eq!(output_option.as_deref(), expected);
            }
        )*
        }
    }

    set_tests! {
        empty_object: (
            "{}",
            "{\"parent\":{\"child\":\"Junior\"}}"
        ),
        populated_object: (
            "{ \"other\": \"thing\" }",
            "{\"parent\":{\"child\":\"Junior\"}, \"other\": \"thing\" }"
        ),
        trailing_comma: (
            "{ \"trailing\": \"comma\", }",
            "{\"parent\":{\"child\":\"Junior\"}, \"trailing\": \"comma\", }"
        ),
        existing_primitive: (
            "{ \"parent\": \"thing\" }",
            "{ \"parent\": {\"child\":\"Junior\"} }"
        ),
        existing_empty_object: (
            "{ \"parent\": {} }",
            "{ \"parent\": {\"child\":\"Junior\"} }"
        ),
        existing_matching_object: (
            "{ \"parent\": { \"child\": \"Jerry\" } }",
            "{ \"parent\": { \"child\": \"Junior\" } }"
        ),
        existing_bonus_child: (
            "{ \"parent\": { \"child\": { \"grandchild\": \"Morty\" } } }",
            "{ \"parent\": { \"child\": \"Junior\" } }"
        ),
        existing_sibling: (
            "{ \"parent\": { \"sibling\": \"Jerry\" } }",
            "{ \"parent\": {\"child\":\"Junior\", \"sibling\": \"Jerry\" } }"
        ),
    }

    unset_tests! {
        nonexistent_path: (
            r#"{ "before": {}, "tags": { "id": "one" }, "tags": { "id": "two" }, "after": {} }"#,
            &["tags", "id", "nope"],
            None
        ),
        leaf_node: (
            r#"{ "before": {}, "tags": { "id": "one" }, "tags": { "id": "two" }, "after": {} }"#,
            &["tags", "id"],
            Some("{ \"before\": {}, \"tags\": {  }, \"tags\": {  }, \"after\": {} }")
        ),
        adjacent_nodes: (
            r#"{ "before": {}, "tags": { "id": "one" }, "tags": { "id": "two" }, "after": {} }"#,
            &["tags"],
            Some("{ \"before\": {},\"after\": {} }")
        ),
        adjacent_nodes_trailing_comma: (
            r#"{ "before": {}, "tags": { "id": "one" }, "tags": { "id": "two" }, }"#,
            &["tags"],
            Some("{ \"before\": {}, }")
        ),
        parent_node: (
            r#"{ "before": {}, "tags": { "id": "one" }, "middle": {}, "tags": { "id": "two" }, "after": {} }"#,
            &["tags"],
            Some("{ \"before\": {},\"middle\": {},\"after\": {} }")
        ),
        empty_path: (
            r#"{ "before": {}, "tags": { "id": "one" }, "tags": { "id": "two" }, "after": {} }"#,
            &[],
            None
        ),
    }

    #[test]
    fn unset_path_respects_case_sensitivity() {
        let doc = r#"{ "apiurl": "https://cache.example", "teamId": "t1", "TEAMID": "t2" }"#;

        let sensitive = unset_path(doc, &["teamId"], true).unwrap().unwrap();
        let jsonc_parser::JsonValue::Object(sensitive_obj) =
            jsonc_parser::parse_to_value(&sensitive, &Default::default())
                .unwrap()
                .unwrap()
        else {
            panic!("expected root object: {sensitive}");
        };
        assert_eq!(
            sensitive_obj.get("apiurl"),
            Some(&jsonc_parser::JsonValue::String(
                "https://cache.example".into()
            ))
        );
        assert!(sensitive_obj.get("teamId").is_none());
        assert_eq!(
            sensitive_obj.get("TEAMID"),
            Some(&jsonc_parser::JsonValue::String("t2".into()))
        );

        let insensitive = unset_path(doc, &["teamid"], false).unwrap().unwrap();
        let jsonc_parser::JsonValue::Object(insensitive_obj) =
            jsonc_parser::parse_to_value(&insensitive, &Default::default())
                .unwrap()
                .unwrap()
        else {
            panic!("expected root object: {insensitive}");
        };
        assert_eq!(
            insensitive_obj.get("apiurl"),
            Some(&jsonc_parser::JsonValue::String(
                "https://cache.example".into()
            ))
        );
        assert!(insensitive_obj.get("teamId").is_none());
        assert!(insensitive_obj.get("TEAMID").is_none());
    }

    #[test]
    fn set_and_unset_path_reject_malformed_or_empty_documents() {
        for empty in ["", "   ", "// only a comment", "/* only a comment */"] {
            assert!(
                matches!(
                    set_path(empty, &["teamId"], "\"t1\""),
                    Err(RewriteError::NoRoot)
                ),
                "expected NoRoot for set_path({empty:?})"
            );
            assert!(
                matches!(
                    unset_path(empty, &["teamId"], false),
                    Err(RewriteError::NoRoot)
                ),
                "expected NoRoot for unset_path({empty:?})"
            );
        }

        for broken in ["{", "{ \"teamId\": ", "{ \"tasks\": [ }", "{\"a\" 1}"] {
            assert!(
                matches!(
                    set_path(broken, &["teamId"], "\"t1\""),
                    Err(RewriteError::ParseError(_))
                ),
                "expected ParseError for set_path({broken:?})"
            );
            assert!(
                matches!(
                    unset_path(broken, &["teamId"], false),
                    Err(RewriteError::ParseError(_))
                ),
                "expected ParseError for unset_path({broken:?})"
            );
        }
    }
}
