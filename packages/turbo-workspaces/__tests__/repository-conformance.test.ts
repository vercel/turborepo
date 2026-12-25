import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { describe, it, expect } from "@jest/globals";
import { ConvertError } from "../src/errors";
import { getWorkspaceDetails } from "../src/get-workspace-details";
import type { PackageManager } from "../src/types";

// The table lives beside the Rust crate that owns repository facts, and the Rust
// test in `crates/turborepo-repository/tests/repository_conformance.rs` runs the
// same rows through `PackageManager::read_or_detect_package_manager`. A row
// states one answer for both sides; where they differ today it names one of the
// table's `policies` and records both answers.
const TABLE = path.join(
  __dirname,
  "../../../crates/turborepo-repository/tests/fixtures/repository-conformance/cases.json"
);

type Answer = PackageManager | "unresolved";

interface Divergence {
  rust: Answer;
  typescript: Answer;
  policy: string;
}

interface RawCase {
  name: string;
  files: Record<string, string | object>;
  expected?: Answer;
  divergence?: Divergence;
}

interface TestCase {
  name: string;
  files: Record<string, string | object>;
  expected: Answer;
}

function readCases(): TestCase[] {
  const table = JSON.parse(fs.readFileSync(TABLE, "utf8")) as {
    cases: RawCase[];
  };

  return table.cases.map((rawCase) => {
    // Both languages read one table, so a row may not carry a shared answer and
    // a divergence at once: that would let one side assert an answer the other
    // side never agreed to.
    const expected = rawCase.expected ?? rawCase.divergence?.typescript;
    if (expected === undefined) {
      throw new Error(
        `${rawCase.name} states neither a shared answer nor a TypeScript answer`
      );
    }
    if (rawCase.expected !== undefined && rawCase.divergence !== undefined) {
      throw new Error(
        `${rawCase.name} states both a shared answer and a divergence`
      );
    }
    return { name: rawCase.name, files: rawCase.files, expected };
  });
}

function materialize(files: Record<string, string | object>): string {
  const root = fs.mkdtempSync(
    path.join(os.tmpdir(), "repository-conformance-")
  );
  for (const [relativePath, contents] of Object.entries(files)) {
    const filePath = path.join(root, relativePath);
    fs.mkdirSync(path.dirname(filePath), { recursive: true });
    const text =
      typeof contents === "string"
        ? contents
        : JSON.stringify(contents, null, 2);
    fs.writeFileSync(filePath, text);
  }
  return root;
}

async function resolveTypescript(root: string): Promise<Answer> {
  try {
    const project = await getWorkspaceDetails({ root });
    return project.packageManager;
  } catch (error) {
    // A repository the package cannot name is the answer this table records.
    // Any other failure is a bug and belongs in the test output.
    if (
      error instanceof ConvertError &&
      error.type === "package_manager-unable_to_detect"
    ) {
      return "unresolved";
    }
    throw error;
  }
}

describe("repository conformance", () => {
  const cases = readCases();

  it.each(cases)("$name", async ({ files, expected }) => {
    const root = materialize(files);
    try {
      await expect(resolveTypescript(root)).resolves.toBe(expected);
    } finally {
      fs.rmSync(root, { recursive: true, force: true });
    }
  });
});
