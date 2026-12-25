import path from "node:path";
import { describe, it, expect } from "@jest/globals";
import fs from "fs-extra";
import { assertWritablePath } from "../src/utils/assert-writable-path";
import { useScratchRoots } from "./test-utils";

describe("assertWritablePath", () => {
  const { scratchRoot } = useScratchRoots();

  function useRepo() {
    const root = path.join(scratchRoot(), "repo");
    fs.mkdirpSync(root);
    return root;
  }

  it("allows a path inside the root", () => {
    const root = useRepo();
    const packageJsonPath = path.join(root, "package.json");
    fs.writeFileSync(packageJsonPath, "{}");
    expect(() => {
      assertWritablePath(root, packageJsonPath);
    }).not.toThrow();
  });

  it("allows a path whose parent does not exist yet", () => {
    const root = useRepo();
    expect(() => {
      assertWritablePath(root, path.join(root, "nested", "turbo.json"));
    }).not.toThrow();
  });

  it("allows an in-root path whose name starts with '..'", () => {
    const root = useRepo();
    expect(() => {
      assertWritablePath(root, path.join(root, "..pkg", "turbo.json"));
      assertWritablePath(root, path.join(root, "..turbo.json"));
    }).not.toThrow();
  });

  it("refuses a path outside the root", () => {
    const root = useRepo();
    expect(() => {
      assertWritablePath(root, path.join(root, "..", "outside.json"));
    }).toThrow(/not inside/);
  });

  it("refuses a symbolic link", () => {
    const root = useRepo();
    const outside = path.join(path.dirname(root), "outside.json");
    fs.writeFileSync(outside, "{}");
    fs.symlinkSync(outside, path.join(root, "turbo.json"));
    expect(() => {
      assertWritablePath(root, path.join(root, "turbo.json"));
    }).toThrow(/symbolic link/);
  });

  it("refuses a path behind a symbolic link directory", () => {
    const root = useRepo();
    const outside = path.join(path.dirname(root), "outside-dir");
    fs.mkdirpSync(outside);
    fs.symlinkSync(outside, path.join(root, "logs"));
    expect(() => {
      assertWritablePath(root, path.join(root, "logs", "turbo.json"));
    }).toThrow(/symbolic link/);
  });
});
