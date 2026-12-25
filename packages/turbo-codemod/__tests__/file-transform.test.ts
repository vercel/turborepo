import path from "node:path";
import { describe, expect, it } from "@jest/globals";
import fs from "fs-extra";
import { FileTransform } from "../src/runner/file-transform";
import { useScratchRoots } from "./test-utils";

describe("FileTransform", () => {
  const { scratchRoot } = useScratchRoots();

  function useFile(relativePath: string, contents: string) {
    const root = scratchRoot();
    const filePath = path.join(root, relativePath);
    fs.mkdirpSync(path.dirname(filePath));
    fs.writeFileSync(filePath, contents);
    return { root, filePath };
  }

  it("reads and writes text, keeping the comments it was given", () => {
    const before = [
      "{",
      "  // Keep this comment",
      '  "pipeline": {',
      '    "build": {}',
      "  }",
      "}",
      ""
    ].join("\n");
    const after = [
      "{",
      "  // Keep this comment",
      '  "tasks": {',
      '    "build": {}',
      "  }",
      "}",
      ""
    ].join("\n");
    const { root, filePath } = useFile("turbo.json", before);

    const transform = new FileTransform({ rootPath: root, filePath, after });

    expect(transform.before).toBe(before);
    expect(transform.hasChanges()).toBe(true);
    transform.write();
    expect(fs.readFileSync(filePath, "utf8")).toBe(after);
  });

  it("refuses to write turbo.json from an object", () => {
    const before = '{\n  // Keep this comment\n  "pipeline": {}\n}\n';
    const { root, filePath } = useFile("turbo.json", before);

    expect(() => {
      return new FileTransform({
        rootPath: root,
        filePath,
        after: { pipeline: {} } as unknown as string
      });
    }).toThrow(/writes text only/);
    expect(fs.readFileSync(filePath, "utf8")).toBe(before);
  });

  it("refuses a non-text before value", () => {
    const { root, filePath } = useFile("turbo.json", "{}\n");

    expect(() => {
      return new FileTransform({
        rootPath: root,
        filePath,
        before: { pipeline: {} } as unknown as string,
        after: "{}\n"
      });
    }).toThrow(/writes text only/);
  });
});
