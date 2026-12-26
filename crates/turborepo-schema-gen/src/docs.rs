//! Markdown key table for the turbo.json configuration reference.

use schemars::schema::RootSchema;

pub const BEGIN_MARKER: &str = "<!-- BEGIN GENERATED CONFIGURATION KEYS -->";
pub const END_MARKER: &str = "<!-- END GENERATED CONFIGURATION KEYS -->";

pub fn generate_key_table(schema: &RootSchema) -> String {
    let Some(root) = schema.schema.object.as_ref() else {
        panic!("root schema is not an object");
    };
    let properties = root
        .properties
        .iter()
        .map(|(name, value)| {
            let (description, default) = split_description(value);
            vec![
                format!("`{name}`"),
                format!(
                    "`{}`",
                    escape_cell(&crate::typescript::render_schema_type(schema, value))
                ),
                default
                    .map(|value| format!("`{}`", escape_cell(&value)))
                    .unwrap_or_else(|| "-".to_string()),
                escape_cell(&description),
            ]
        })
        .collect::<Vec<_>>();

    render_table(["Name", "Type", "Default", "Description"], properties)
}

pub fn render_docs_region(table: &str) -> String {
    format!("{BEGIN_MARKER}\n{table}{END_MARKER}")
}

pub fn replace_docs_region(content: &str, region: &str) -> Result<String, String> {
    let start = content
        .find(BEGIN_MARKER)
        .ok_or_else(|| format!("docs page is missing `{BEGIN_MARKER}`"))?;
    let after_start = start + BEGIN_MARKER.len();
    let end = content[after_start..]
        .find(END_MARKER)
        .map(|offset| after_start + offset)
        .ok_or_else(|| format!("docs page is missing `{END_MARKER}`"))?;
    let after_end = end + END_MARKER.len();

    let mut updated = String::with_capacity(content.len() - (after_end - start) + region.len());
    updated.push_str(&content[..start]);
    updated.push_str(region);
    updated.push_str(&content[after_end..]);
    Ok(updated)
}

pub fn docs_region(content: &str) -> Result<&str, String> {
    let start = content
        .find(BEGIN_MARKER)
        .ok_or_else(|| format!("docs page is missing `{BEGIN_MARKER}`"))?;
    let after_start = start + BEGIN_MARKER.len();
    let end = content[after_start..]
        .find(END_MARKER)
        .map(|offset| after_start + offset)
        .ok_or_else(|| format!("docs page is missing `{END_MARKER}`"))?;
    Ok(&content[start..end + END_MARKER.len()])
}

fn split_description(value: &schemars::schema::Schema) -> (String, Option<String>) {
    let schemars::schema::Schema::Object(object) = value else {
        return (String::new(), None);
    };
    let Some(description) = object
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.description.as_deref())
    else {
        return (String::new(), None);
    };

    let mut default = None;
    let mut lines = Vec::new();
    for line in description.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("@defaultValue") {
            let rest = rest.trim();
            let value = rest
                .strip_prefix('`')
                .and_then(|value| value.strip_suffix('`'))
                .unwrap_or(rest);
            default = Some(value.to_string());
        } else if !trimmed.is_empty() {
            lines.push(trimmed);
        }
    }

    (lines.join(" "), default)
}

fn escape_cell(value: &str) -> String {
    value.replace('|', "\\|")
}

fn render_table(header: [&str; 4], rows: Vec<Vec<String>>) -> String {
    let mut table_rows = Vec::new();
    table_rows.push(
        header
            .iter()
            .map(|cell| (*cell).to_string())
            .collect::<Vec<_>>(),
    );
    table_rows.extend(rows);

    let mut widths = [3usize; 4];
    for row in &table_rows {
        for (index, cell) in row.iter().enumerate() {
            widths[index] = widths[index].max(cell.chars().count());
        }
    }

    let mut output = String::new();
    for (row_index, row) in table_rows.iter().enumerate() {
        output.push('|');
        for (index, cell) in row.iter().enumerate() {
            let width = widths[index];
            let padding = width.saturating_sub(cell.chars().count());
            output.push(' ');
            output.push_str(cell);
            output.push_str(&" ".repeat(padding));
            output.push_str(" |");
        }
        output.push('\n');
        if row_index == 0 {
            output.push('|');
            for width in widths {
                output.push(' ');
                output.push_str(&"-".repeat(width));
                output.push_str(" |");
            }
            output.push('\n');
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn generated() -> String {
        generate_key_table(&crate::generate_schema())
    }

    fn table_rows() -> Vec<Vec<String>> {
        generated()
            .lines()
            .map(|line| {
                let cells = line[1..line.len() - 1]
                    .split(" | ")
                    .map(|cell| cell.trim().to_string())
                    .collect::<Vec<_>>();
                assert_eq!(cells.len(), 4, "unexpected table row: {line}");
                cells
            })
            .collect()
    }

    #[test]
    fn table_lists_every_root_key_in_schema_order() {
        let schema = serde_json::to_value(crate::generate_schema()).unwrap();
        let expected = schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        let actual = table_rows()
            .into_iter()
            .skip(2)
            .map(|row| row[0].trim_matches('`').to_string())
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);
    }

    #[test]
    fn table_separates_defaults_from_descriptions() {
        let row = table_rows()
            .into_iter()
            .skip(2)
            .find(|row| row[0] == "`cacheMaxAge`")
            .expect("cacheMaxAge row");
        assert_eq!(row[1], "`string`");
        assert_eq!(row[2], "`\"0\"`");
        assert!(!row[3].contains("@defaultValue"));
        assert!(row[3].contains("Maximum age of local cache entries"));
    }

    #[test]
    fn docs_page_matches_generated_table() {
        let docs = include_str!("../../../apps/docs/content/docs/reference/configuration.mdx");
        let expected = render_docs_region(&generated());
        assert_eq!(docs_region(docs).unwrap(), expected);
    }

    #[test]
    fn replacing_docs_region_preserves_surrounding_content() {
        let content = format!("before\n{BEGIN_MARKER}\nold\n{END_MARKER}\nafter\n");
        let updated = replace_docs_region(&content, &render_docs_region("new\n")).unwrap();
        assert_eq!(
            updated,
            format!("before\n{BEGIN_MARKER}\nnew\n{END_MARKER}\nafter\n")
        );
    }
}
