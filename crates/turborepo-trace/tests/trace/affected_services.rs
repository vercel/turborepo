#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{path::Path, process::Command};

use crate::support;

fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

fn git(root: &Path, args: &[&str]) {
    let o = Command::new("git")
        .args(["-c", "user.email=t@t", "-c", "user.name=t"])
        .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
}

const WORKFLOW: &str = "\
name: Stack tests
on: [pull_request]
jobs:
  ingest-stack:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@v4
      - name: Boot the ingest stack
        working-directory: services/ingest
        run: docker compose up --wait
      - name: Stack suite
        working-directory: services/ingest
        run: pnpm integration
  other-stack:
    runs-on: ubuntu-24.04
    env:
      COMPOSE_FILE: 'packages/other/docker-compose.e2e.yml'
    steps:
      - uses: actions/checkout@v4
      - name: Boot
        run: |
          docker compose version
          docker compose up -d
      - name: Suite
        run: pnpm --filter=@fx/other run test
";

const COMPOSE: &str = "\
services:
  store:
    image: example/store:25
    volumes:
      - ./integration/config/store-init.sql:/docker-entrypoint-initdb.d/init.sql
      - store-data:/var/lib/store
  mock:
    image: example/mockserver:5
    volumes:
      - type: bind
        source: ./integration/config/expectations.json
        target: /config/expectations.json
    env_file: integration/config/mock.env
  ingest:
    build:
      context: ../..
      dockerfile: services/ingest/Dockerfile
    depends_on: [store, mock]
    ports: ['8888:8888']
volumes:
  store-data:
";

const DOCKERFILE: &str = "\
FROM golang:1.24-alpine AS builder
WORKDIR /build
COPY services/ingest/app services/ingest/app
COPY services/ingest/app/notes,extra.go services/ingest/app/notes,extra.go
COPY pkg/schema pkg/schema
COPY pkg/schema,v2 pkg/schema,v2
RUN go build -o /out/ingestd ./services/ingest/app

FROM alpine:3.20
COPY --from=builder /out/ingestd /usr/local/bin/ingestd
ENTRYPOINT [\"ingestd\"]
";

fn repo() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(r, ".gitignore", "node_modules\n.turbo/trace\n");
    write(r, ".dockerignore", "**/node_modules\n.git/\n");
    write(r, "package.json", r#"{"name":"root","private":true}"#);
    write(
        r,
        "pnpm-workspace.yaml",
        "packages:\n  - 'services/*'\n  - 'packages/*'\n",
    );
    write(r, ".github/workflows/integration.yml", WORKFLOW);
    write(
        r,
        "services/ingest/package.json",
        r#"{"name":"ingest","version":"1.0.0","scripts":{"test":"cd app && go test ./...","integration":"jest"}}"#,
    );
    write(
        r,
        "services/ingest/jest.config.js",
        "module.exports = {};\n",
    );
    write(r, "services/ingest/docker-compose.yml", COMPOSE);
    write(r, "services/ingest/Dockerfile", DOCKERFILE);
    write(r, "services/ingest/README.md", "# ingest\n");
    write(
        r,
        "services/ingest/app/go.mod",
        "module example.com/ingest\n\ngo 1.24\n",
    );
    write(
        r,
        "services/ingest/app/main.go",
        "package main\n\nfunc main() {}\n",
    );
    write(
        r,
        "services/ingest/app/handler/handler.go",
        "package handler\n\nfunc Handle() int { return 200 }\n",
    );
    write(
        r,
        "pkg/schema/schema.go",
        "package schema\n\nconst Version = 1\n",
    );
    write(
        r,
        "services/ingest/app/notes,extra.go",
        "package main\n\nconst Extra = 1\n",
    );
    write(
        r,
        "pkg/schema,v2/types.go",
        "package schema\n\nconst Version = 2\n",
    );
    write(
        r,
        "services/ingest/integration/config/store-init.sql",
        "CREATE TABLE events (id String) ENGINE = Memory;\n",
    );
    write(
        r,
        "services/ingest/integration/config/expectations.json",
        "[]\n",
    );
    write(
        r,
        "services/ingest/integration/config/mock.env",
        "MOCK_PORT=1080\n",
    );
    write(
        r,
        "services/ingest/integration/utils/urls.ts",
        "export const URL_INGEST = process.env.URL_INGEST ?? 'http://localhost:8888';\n",
    );
    write(
        r,
        "services/ingest/integration/events.test.ts",
        "import { URL_INGEST } from './utils/urls';\n\ntest('accepts events', async () => {\n  \
         const res = await fetch(`${URL_INGEST}/v1/events`, { method: 'POST', body: '{}' });\n  \
         expect(res.status).toBe(200);\n});\n",
    );
    write(
        r,
        "packages/registry/package.json",
        r#"{"name":"@fx/registry","version":"1.0.0","scripts":{"services:up":"docker compose up -d","test:integration":"pnpm services:up && jest"}}"#,
    );
    write(
        r,
        "packages/registry/jest.config.js",
        "module.exports = {};\n",
    );
    write(
        r,
        "packages/registry/docker-compose.yml",
        "services:\n  db:\n    image: example/db-local:2\n    volumes:\n      - \
         ./seed/tables.json:/seed/tables.json:ro\n",
    );
    write(r, "packages/registry/seed/tables.json", "{}\n");
    write(
        r,
        "packages/registry/src/client.js",
        "module.exports = 1;\n",
    );
    write(
        r,
        "packages/registry/src/client.test.js",
        "const c = require('./client');\n\ntest('client', () => {\n  expect(c).toBe(1);\n});\n",
    );
    write(
        r,
        "docker-compose.yml",
        "services:\n  cache:\n    image: example/cache:7\n",
    );
    write(
        r,
        "packages/other/docker-compose.e2e.yml",
        "services:\n  queue:\n    image: example/queue:1\n    volumes:\n      - \
         './e2e/queues.conf:/etc/queues.conf'\n",
    );
    write(r, "packages/other/e2e/queues.conf", "queues {}\n");
    write(
        r,
        "packages/other/package.json",
        r#"{"name":"@fx/other","version":"1.0.0","scripts":{"test":"jest"}}"#,
    );
    write(r, "packages/other/jest.config.js", "module.exports = {};\n");
    write(r, "packages/other/src/o.js", "module.exports = 1;\n");
    write(
        r,
        "packages/other/src/o.test.js",
        "const o = require('./o');\n\ntest('o', () => {\n  expect(o).toBe(1);\n});\n",
    );
    git(r, &["init", "-q", "-b", "main"]);
    git(r, &["add", "-A"]);
    git(r, &["commit", "-qm", "base"]);
    d
}

fn harness(root: &Path, args: &[&str]) -> String {
    let o = Command::new(support::harness())
        .args(args)
        .current_dir(root)
        .output()
        .expect("run the harness");
    assert!(
        o.status.success(),
        "harness {args:?} failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout).unwrap()
}

fn selected(root: &Path, path: &str) -> Vec<String> {
    harness(
        root,
        &[
            "affected",
            "--tests",
            "jest",
            "--changed",
            path,
            "--on-uncertain",
            "ignore",
        ],
    )
    .lines()
    .map(str::to_owned)
    .collect()
}

const INGEST: &[&str] = &["services/ingest/integration/events.test.ts"];
const REGISTRY: &[&str] = &["packages/registry/src/client.test.js"];

#[test]
fn a_job_that_starts_a_compose_project_runs_its_tests_against_it() {
    let d = repo();
    let r = d.path();
    assert_eq!(selected(r, "services/ingest/app/main.go"), INGEST);
    assert_eq!(
        selected(r, "services/ingest/app/handler/handler.go"),
        INGEST
    );
    assert_eq!(selected(r, "pkg/schema/schema.go"), INGEST);
    assert_eq!(selected(r, "services/ingest/app/notes,extra.go"), INGEST);
    assert_eq!(selected(r, "pkg/schema,v2/types.go"), INGEST);
    write(r, "services/ingest/app/new.go", "package main\n");
    assert_eq!(selected(r, "services/ingest/app/new.go"), INGEST);
    assert_eq!(selected(r, "services/ingest/Dockerfile"), INGEST);
    assert_eq!(selected(r, "services/ingest/docker-compose.yml"), INGEST);
    assert_eq!(
        selected(r, "services/ingest/integration/config/store-init.sql"),
        INGEST
    );
    assert_eq!(
        selected(r, "services/ingest/integration/config/expectations.json"),
        INGEST
    );
    assert_eq!(
        selected(r, "services/ingest/integration/config/mock.env"),
        INGEST
    );
}

#[test]
fn a_script_that_starts_a_project_through_another_script() {
    let d = repo();
    let r = d.path();
    assert_eq!(selected(r, "packages/registry/seed/tables.json"), REGISTRY);
    assert_eq!(
        selected(r, "packages/registry/docker-compose.yml"),
        REGISTRY
    );
}

#[test]
fn a_job_names_its_compose_file_in_the_environment() {
    let d = repo();
    let r = d.path();
    let other: &[&str] = &["packages/other/src/o.test.js"];
    assert_eq!(selected(r, "packages/other/e2e/queues.conf"), other);
    assert_eq!(selected(r, "packages/other/docker-compose.e2e.yml"), other);
    assert!(selected(r, "docker-compose.yml").is_empty());
}

#[test]
fn files_outside_the_services_select_nothing_through_them() {
    let d = repo();
    let r = d.path();
    assert!(selected(r, "services/ingest/README.md").is_empty());
    assert_eq!(
        selected(r, "packages/other/src/o.js"),
        ["packages/other/src/o.test.js"]
    );
    assert_eq!(
        selected(r, "services/ingest/integration/utils/urls.ts"),
        INGEST
    );
    assert_eq!(selected(r, "packages/registry/src/client.js"), REGISTRY);
}

#[test]
fn the_reason_names_the_service_and_the_task() {
    let d = repo();
    let r = d.path();
    let why = harness(
        r,
        &[
            "affected",
            "--tests",
            "jest",
            "--changed",
            "services/ingest/app/main.go",
            "--on-uncertain",
            "ignore",
            "--explain",
            "services/ingest/integration/events.test.ts",
        ],
    );
    assert!(
        why.contains("affected services/ingest/integration/events.test.ts")
            && why.contains("services/ingest/app/main.go")
            && why.contains("docker:services/ingest/docker-compose.yml")
            && why.contains("gha:.github/workflows/integration.yml#ingest-stack"),
        "{why}"
    );
}
