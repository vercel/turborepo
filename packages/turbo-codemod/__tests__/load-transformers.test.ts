import path from "node:path";
import fs from "fs-extra";
import { describe, it, expect } from "@jest/globals";
import { TRANSFORMS } from "../src/utils/load-transformers";

describe("load-transformers", () => {
  it("lists every transform file in order", () => {
    const transformFiles = fs
      .readdirSync(path.join(__dirname, "../src/transforms"))
      .filter((file) => file.endsWith(".ts"))
      .map((file) => file.slice(0, -".ts".length))
      .sort();

    expect(TRANSFORMS.map((transformer) => transformer.name)).toEqual(
      transformFiles
    );
  });

  it("has a transformer function for every transform", () => {
    for (const transformer of TRANSFORMS) {
      expect(transformer.name.length).toBeGreaterThan(0);
      expect(transformer.description.length).toBeGreaterThan(0);
      expect(transformer.introducedIn.length).toBeGreaterThan(0);
      expect(transformer.transformer).toEqual(expect.any(Function));
    }
  });
});
