import path from "node:path";
import { Linter } from "eslint";
import { afterEach, beforeEach, describe, expect, it } from "@jest/globals";
import { setupTestFixtures } from "@turbo/test-utils";
import { RULES } from "../../../lib/constants";
import rule, { clearCache } from "../../../lib/rules/no-undeclared-env-vars";

const FIXTURE = "workspace-configs-reload";
const linter = new Linter();

describe("no-undeclared-env-vars and how process is resolved", () => {
  const { useFixture } = setupTestFixtures({
    directory: path.join(__dirname, "../../../")
  });

  const lintFile = (filename: string, code: string, cwd: string) =>
    linter.verify(
      code,
      {
        plugins: {
          turbo: { rules: { [RULES.noUndeclaredEnvVars]: rule } }
        },
        languageOptions: { ecmaVersion: 2020, sourceType: "module" },
        rules: { "turbo/no-undeclared-env-vars": ["error", { cwd }] }
      },
      { filename }
    );

  beforeEach(() => clearCache());
  afterEach(() => clearCache());

  it("still reports an undeclared key on the global process.env", () => {
    const { root } = useFixture({ fixture: FIXTURE });
    const filename = path.join(root, "apps/web/index.js");

    const messages = lintFile(
      filename,
      `export const value = process.env.UNDECLARED;`,
      root
    );

    expect(messages).toHaveLength(1);
    expect(messages[0]?.message).toContain("UNDECLARED");
  });

  it("ignores a local object named process", () => {
    const { root } = useFixture({ fixture: FIXTURE });
    const filename = path.join(root, "apps/web/index.js");

    const messages = lintFile(
      filename,
      `function readLocal() {
         const process = { env: { UNDECLARED: "local" } };
         return process.env.UNDECLARED;
       }`,
      root
    );

    expect(messages).toEqual([]);
  });

  it("reports a key read through globalThis.process.env", () => {
    const { root } = useFixture({ fixture: FIXTURE });
    const filename = path.join(root, "apps/web/index.js");

    const messages = lintFile(
      filename,
      `export const value = globalThis.process.env.UNDECLARED;`,
      root
    );

    expect(messages).toHaveLength(1);
    expect(messages[0]?.message).toContain("UNDECLARED");
  });

  it("reports a key read through a computed env access", () => {
    const { root } = useFixture({ fixture: FIXTURE });
    const filename = path.join(root, "apps/web/index.js");

    const messages = lintFile(
      filename,
      `export const value = process["env"].UNDECLARED;`,
      root
    );

    expect(messages).toHaveLength(1);
    expect(messages[0]?.message).toContain("UNDECLARED");
  });
});
