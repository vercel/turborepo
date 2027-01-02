// Keep the tracing callsites isolated from concurrent lockfile resolution in
// the unit tests.
#![allow(clippy::unwrap_used)]

use std::{
    str::FromStr,
    sync::{Arc, Mutex},
};

use turborepo_lockfiles::{BerryLockfile, Lockfile, Yarn1Lockfile};

const SECRET: &str = "sentinel-dependency-token";

#[test]
fn resolution_spans_do_not_record_dependency_credentials() {
    let credential_url = format!("https://user:{SECRET}@example.com/org/repo.git#abc123");
    let yaml = format!(
        r#"__metadata:
  version: 8
  cacheKey: 10c0

"a@workspace:packages/a":
  version: 0.0.0-use.local
  resolution: "a@workspace:packages/a"
  languageName: unknown
  linkType: soft

"secret-pkg@{credential_url}":
  version: 1.0.0
  resolution: "secret-pkg@{credential_url}"
  checksum: 10c0-abc123
  languageName: node
  linkType: hard
"#
    );
    let berry = BerryLockfile::load(yaml.as_bytes(), None).unwrap();
    check_resolution(&berry, "packages/a", "secret-pkg", &credential_url);

    let specifier = format!("git+https://user:{SECRET}@example.com/private/repo.git");
    let key = format!("private@{specifier}");
    let lockfile = Yarn1Lockfile::from_str(&format!(
        r#"# yarn lockfile v1

"{key}":
  version "1.0.0"
  dependencies:
    child "^1.0.0"
"#
    ))
    .unwrap();

    check_resolution(&lockfile, "", "private", &specifier);
}

fn check_resolution(lockfile: &dyn Lockfile, workspace: &str, name: &str, specifier: &str) {
    let recorder = FieldRecorder::default();
    tracing::subscriber::with_default(recorder.clone(), || {
        let package = lockfile
            .resolve_package(workspace, name, specifier)
            .unwrap()
            .unwrap();
        assert_eq!(package.key, format!("{name}@{specifier}"));
        assert!(lockfile.all_dependencies(&package.key).unwrap().is_some());
    });
    let spans = recorder.spans.lock().unwrap();
    for span in ["resolve_package", "all_dependencies"] {
        assert!(spans.contains(&span), "expected {span} span to be recorded");
    }
    let fields = recorder.fields.lock().unwrap().join("\n");
    assert!(
        !fields.contains(SECRET),
        "span fields recorded dependency credentials: {fields}"
    );
}

#[derive(Clone, Default)]
struct FieldRecorder {
    fields: Arc<Mutex<Vec<String>>>,
    spans: Arc<Mutex<Vec<&'static str>>>,
}

impl tracing::Subscriber for FieldRecorder {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        self.spans.lock().unwrap().push(span.metadata().name());
        span.record(&mut FieldVisitor(self.fields.clone()));
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, values: &tracing::span::Record<'_>) {
        values.record(&mut FieldVisitor(self.fields.clone()));
    }

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, _event: &tracing::Event<'_>) {}

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

struct FieldVisitor(Arc<Mutex<Vec<String>>>);

impl tracing::field::Visit for FieldVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0
            .lock()
            .unwrap()
            .push(format!("{}={value:?}", field.name()));
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0
            .lock()
            .unwrap()
            .push(format!("{}={value}", field.name()));
    }
}
