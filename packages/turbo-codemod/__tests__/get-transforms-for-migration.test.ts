import { describe, it, expect, jest } from "@jest/globals";
import { getTransformsForMigration } from "../src/commands/migrate/steps/get-transforms-for-migration";

describe("get-transforms-for-migration", () => {
  it("ordering", () => {
    const results = getTransformsForMigration({
      fromVersion: "1.0.0",
      toVersion: "1.10.0"
    });

    expect(results.map((transform) => transform.name)).toEqual([
      "add-package-manager",
      "create-turbo-config",
      "migrate-env-var-dependencies",
      "set-default-outputs",
      "stabilize-env-mode",
      "transform-env-literals-to-wildcards"
    ]);
  });

  it("loads v1 transforms only when starting below 2.0.0", () => {
    let v1Loaded = false;
    jest.resetModules();
    jest.doMock("../src/transforms/v1", () => {
      v1Loaded = true;
      return { V1_TRANSFORMS: [] };
    });

    jest.isolateModules(() => {
      const { getTransformsForMigration: loadTransforms } =
        require("../src/commands/migrate/steps/get-transforms-for-migration") as typeof import("../src/commands/migrate/steps/get-transforms-for-migration");

      loadTransforms({ fromVersion: "2.0.0", toVersion: "2.9.3" });
      expect(v1Loaded).toBe(false);

      loadTransforms({ fromVersion: "1.0.0", toVersion: "1.10.0" });
      expect(v1Loaded).toBe(true);
    });
  });
});
