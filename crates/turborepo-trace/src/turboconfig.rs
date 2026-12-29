use serde_json::Value;
use turborepo_trace_tasks::sources::turbo::{GLOBAL_SECTION, task_section};

fn tasks_of(v: &Value) -> Option<&serde_json::Map<String, Value>> {
    v.get("tasks")
        .or_else(|| v.get("pipeline"))
        .and_then(|t| t.as_object())
}

fn key_name(key: &str) -> &str {
    key.rsplit_once('#').map_or(key, |(_, n)| n)
}

fn global_value(v: &Value) -> Value {
    let mut v = v.clone();
    if let Some(o) = v.as_object_mut() {
        o.remove("tasks");
        o.remove("pipeline");
    }
    v
}

fn task_values<'a>(v: &'a Value, name: &str) -> Vec<(&'a String, &'a Value)> {
    let mut out: Vec<(&String, &Value)> = tasks_of(v)
        .into_iter()
        .flatten()
        .filter(|(k, _)| key_name(k) == name)
        .collect();
    out.sort_by(|a, b| a.0.cmp(b.0));
    out
}

pub(crate) fn changed_sections(old: Option<&str>, new: Option<&str>) -> Vec<String> {
    let parsed = |s: Option<&str>| s.and_then(turborepo_trace_core::jsonc::parse);
    let (Some(old), Some(new)) = (parsed(old), parsed(new)) else {
        return vec![GLOBAL_SECTION.to_string()];
    };
    let mut out = Vec::new();
    if global_value(&old) != global_value(&new) {
        out.push(GLOBAL_SECTION.to_string());
    }
    let mut names: Vec<&str> = [&old, &new]
        .into_iter()
        .flat_map(tasks_of)
        .flat_map(|t| t.keys())
        .map(|k| key_name(k))
        .collect();
    names.sort_unstable();
    names.dedup();
    for n in names {
        if task_values(&old, n) != task_values(&new, n) {
            out.push(task_section(n));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use turborepo_trace_tasks::sources::turbo::split_section;

    use super::*;

    #[test]
    fn config_edits_are_per_section() {
        let base = r#"{
          // comment
          "globalEnv": ["CI"],
          "tasks": {
            "build": { "dependsOn": ["^build"], "outputs": ["dist/**"] },
            "web#build": { "outputs": [".next/**"] },
            "lint": {},
            "//#format": {},
          }
        }"#;
        let edit = |from: &str, to: &str| base.replace(from, to);
        let diff = |new: &str| changed_sections(Some(base), Some(new));
        assert!(diff(&edit("// comment", "/* other */\n")).is_empty());
        assert!(diff(base).is_empty());
        assert_eq!(
            diff(&edit(r#""lint": {}"#, r#""lint": {"cache": false}"#)),
            ["#tasks/lint"]
        );
        assert_eq!(diff(&edit(".next/**", ".next/cache/**")), ["#tasks/build"]);
        assert_eq!(diff(&edit(r#""//#format": {},"#, "")), ["#tasks/format"]);
        assert_eq!(
            diff(&edit(
                r#""lint": {},"#,
                r#""lint": {}, "e2e:ci": {"cache": false},"#
            )),
            ["#tasks/e2e:ci"]
        );
        assert_eq!(
            diff(&edit(r#"["CI"]"#, r#"["CI", "TZ"]"#)),
            [GLOBAL_SECTION]
        );
        assert_eq!(changed_sections(None, Some(base)), [GLOBAL_SECTION]);
        assert_eq!(changed_sections(Some(base), None), [GLOBAL_SECTION]);
        assert_eq!(changed_sections(Some(base), Some("{")), [GLOBAL_SECTION]);
        assert_eq!(
            changed_sections(
                Some(r#"{"pipeline": {"test": {}}}"#),
                Some(r#"{"pipeline": {"test": {"cache": false}}}"#)
            ),
            ["#tasks/test"]
        );

        assert_eq!(
            split_section("apps/web/turbo.json#tasks/build"),
            Some(("apps/web/turbo.json", "#tasks/build"))
        );
        assert_eq!(
            split_section("turbo.jsonc#global"),
            Some(("turbo.jsonc", "#global"))
        );
        assert_eq!(split_section("turbo.jsonc"), None);
        assert_eq!(split_section("docs/turbo.json#anchor"), None);
        assert_eq!(split_section("src/a.ts#tasks/build"), None);
        assert_eq!(task_section("a/b"), "#tasks/a%2Fb");
    }
}
