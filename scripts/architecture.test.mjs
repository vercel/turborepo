import assert from "node:assert/strict";
import test from "node:test";

import { renderGuide } from "./architecture.mjs";

const ROOT = "/repo";

function crate(name, directory, concept, dependencies = []) {
  return {
    id: `${name} 0.1.0 (path+file://${ROOT}/${directory})`,
    name,
    manifest_path: `${ROOT}/${directory}/Cargo.toml`,
    metadata: concept == null ? null : { concept },
    dependencies
  };
}

function workspaceDependency(directory, kind = null) {
  return {
    name: directory,
    kind,
    path: `${ROOT}/${directory}`,
    source: null
  };
}

function metadata(packages) {
  return {
    workspace_members: packages.map((pkg) => pkg.id),
    packages
  };
}

const FIRST = crate("turborepo-first", "crates/first", "The first decision.");
const SECOND = crate("turborepo-second", "crates/second", "The second decision.", [
  workspaceDependency("crates/first"),
  workspaceDependency("crates/first")
]);
const EXTERNAL = {
  name: "serde",
  id: "serde 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)",
  manifest_path: "/registry/serde/Cargo.toml",
  metadata: null,
  dependencies: []
};

const FIXTURE = {
  workspace_members: [FIRST.id, SECOND.id],
  packages: [SECOND, FIRST, EXTERNAL]
};

test("renderGuide lists each crate with its concept and its workspace dependencies", () => {
  const guide = renderGuide(FIXTURE, ROOT);

  assert.match(
    guide,
    /## `turborepo-first` \(crates\/first\)\n\nThe first decision\.\n\nNo dependencies inside this workspace\./
  );
  assert.match(
    guide,
    /## `turborepo-second` \(crates\/second\)\n\nThe second decision\.\n\nDirect dependencies: `turborepo-first`\./
  );
  assert.doesNotMatch(guide, /## `serde`/);
});

test("renderGuide sorts crates by package name, not by manifest order or path", () => {
  const guide = renderGuide(FIXTURE, ROOT);

  assert.ok(
    guide.indexOf("## `turborepo-first`") <
      guide.indexOf("## `turborepo-second`")
  );
});

test("renderGuide leaves out development dependencies", () => {
  const withDevDependency = {
    workspace_members: [FIRST.id, SECOND.id],
    packages: [
      FIRST,
      crate("turborepo-second", "crates/second", "The second decision.", [
        workspaceDependency("crates/first", "dev")
      ])
    ]
  };

  assert.match(
    renderGuide(withDevDependency, ROOT),
    /The second decision\.\n\nNo dependencies inside this workspace\./
  );
});

test("renderGuide refuses a crate that declares no concept", () => {
  const withoutConcept = crate("turborepo-first", "crates/first", null);

  assert.throws(
    () =>
      renderGuide(
        { workspace_members: [withoutConcept.id], packages: [withoutConcept] },
        ROOT
      ),
    /crates\/first\/Cargo\.toml declares no concept/
  );
});
