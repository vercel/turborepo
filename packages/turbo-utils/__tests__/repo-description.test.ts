import fs from "node:fs";
import path from "node:path";
import { describe, expect, it } from "@jest/globals";
import { description } from "../__fixtures__/repo-description/example";

const fixturePath = path.join(
  __dirname,
  "../../../crates/turborepo-repository/tests/fixtures/repo-description/example.json"
);

describe("RepoDescription", () => {
  it("matches the Rust repository description fixture", () => {
    const fixture: unknown = JSON.parse(fs.readFileSync(fixturePath, "utf8"));
    expect(fixture).toEqual(description);
  });
});
