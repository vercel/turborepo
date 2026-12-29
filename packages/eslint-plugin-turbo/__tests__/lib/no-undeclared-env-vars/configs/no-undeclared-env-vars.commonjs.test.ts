import path from "node:path";
import { RuleTester } from "eslint";
import { RULES } from "../../../../lib/constants";
import rule from "../../../../lib/rules/no-undeclared-env-vars";

const ruleTester = new RuleTester({
  languageOptions: { ecmaVersion: 2020, sourceType: "script" }
});

const cwd = path.join(__dirname, "../../../../__fixtures__/configs/single");
const options = (extra: Record<string, unknown> = {}) => ({
  options: [
    {
      cwd,
      ...extra
    }
  ]
});

ruleTester.run(RULES.noUndeclaredEnvVars, rule, {
  valid: [
    {
      code: `
          const { TASK_ENV_KEY, ANOTHER_ENV_KEY } = process.env;
        `,
      ...options()
    },
    {
      code: `
          const { NEW_STYLE_ENV_KEY, TASK_ENV_KEY } = process.env;
        `,
      ...options()
    },
    {
      code: `
          const { NEW_STYLE_GLOBAL_ENV_KEY, TASK_ENV_KEY } = process.env;
        `,
      ...options()
    },
    {
      code: `
          const val = process.env["NEW_STYLE_GLOBAL_ENV_KEY"];
        `,
      ...options()
    },
    {
      code: `
          const { ANOTHER_ENV_KEY, TASK_ENV_KEY } = process.env;
        `,
      ...options()
    },
    {
      code: `
          const x = process.env.GLOBAL_ENV_KEY;
          const { TASK_ENV_KEY, GLOBAL_ENV_KEY: renamedX } = process.env;
        `,
      ...options()
    },
    {
      code: "var x = process.env.GLOBAL_ENV_KEY;",
      ...options()
    },
    {
      code: "let x = process.env.TASK_ENV_KEY;",
      ...options()
    },
    {
      code: "const x = process.env.ANOTHER_KEY_VALUE;",
      ...options({
        allowList: ["^ANOTHER_KEY_[A-Z]+$"]
      })
    },
    {
      code: `
          var x = process.env.ENV_VAR_ONE;
          var y = process.env.ENV_VAR_TWO;
        `,
      ...options({
        allowList: ["^ENV_VAR_[A-Z]+$"]
      })
    },
    {
      code: `
          var x = process.env.ENV_VAR_ONE;
          var y = process.env.ENV_VAR_TWO;
        `,
      ...options({
        allowList: ["^ENV_VAR_O[A-Z]+$", "ENV_VAR_TWO"]
      })
    },
    {
      code: `
          var globalOrTask = process.env.TASK_ENV_KEY || process.env.GLOBAL_ENV_KEY;
          var oneOrTwo = process.env.ENV_VAR_ONE || process.env.ENV_VAR_TWO;
        `,
      ...options({
        allowList: ["^ENV_VAR_[A-Z]+$"]
      })
    },
    {
      code: `
          () => { return process.env.GLOBAL_ENV_KEY }
          () => { return process.env.TASK_ENV_KEY }
          () => { return process.env.ENV_VAR_ALLOWED }
        `,
      ...options({
        allowList: ["^ENV_VAR_[A-Z]+$"]
      })
    },
    {
      code: `
          var foo = process?.env.GLOBAL_ENV_KEY
          var foo = process?.env.TASK_ENV_KEY
          var foo = process?.env.ENV_VAR_ALLOWED
        `,
      ...options({
        allowList: ["^ENV_VAR_[A-Z]+$"]
      })
    },
    {
      code: `
          function test(arg1 = process.env.GLOBAL_ENV_KEY) {};
          function test(arg1 = process.env.TASK_ENV_KEY) {};
          function test(arg1 = process.env.ENV_VAR_ALLOWED) {};
        `,
      ...options({
        allowList: ["^ENV_VAR_[A-Z]+$"]
      })
    },
    {
      code: `
          (arg1 = process.env.GLOBAL_ENV_KEY) => {}
          (arg1 = process.env.TASK_ENV_KEY) => {}
          (arg1 = process.env.ENV_VAR_ALLOWED) => {}
        `,
      ...options({
        allowList: ["^ENV_VAR_[A-Z]+$"]
      })
    },
    {
      code: "const getEnv = (key) => process.env[key];",
      ...options()
    },
    {
      code: "function getEnv(key) { return process.env[key]; }",
      ...options()
    },
    {
      code: "const getEnv = (key) => { const { [key]: value } = process.env; return value; };",
      ...options()
    },
    {
      code: 'const { "TASK_ENV_KEY": a, ["GLOBAL_ENV_KEY"]: b } = process.env;',
      ...options()
    },
    {
      code: `const { [\`TASK_ENV_KEY\`]: a, [\`\${key}_ENV_KEY\`]: b } = process.env;`,
      ...options()
    },
    {
      code: `const a = process.env[\`TASK_ENV_KEY\`]; const b = process.env[\`\${key}_ENV_KEY\`];`,
      ...options()
    },
    {
      code: "for (let x of ['ONE', 'TWO', 'THREE']) { console.log(process.env[x]); }",
      ...options()
    },
    {
      code: `
          process.env.TZ = "UTC";
          process.env["NODE_OPTIONS"] = "--max-old-space-size=4096";
          delete process.env.CI;
        `,
      ...options()
    }
  ],
  invalid: [
    {
      code: `
          process.env.NODE_OPTIONS += " --enable-source-maps";
          process.env.TZ = process.env.DEFAULT_TZ;
        `,
      ...options(),
      errors: [
        { message: "NODE_OPTIONS is not listed as a dependency in turbo.json" },
        { message: "DEFAULT_TZ is not listed as a dependency in turbo.json" }
      ]
    },
    {
      code: "let { X } = process.env;",
      ...options(),
      errors: [{ message: "X is not listed as a dependency in turbo.json" }]
    },
    {
      code: "const { X, Y, Z } = process.env;",
      ...options(),
      errors: [
        { message: "X is not listed as a dependency in turbo.json" },
        { message: "Y is not listed as a dependency in turbo.json" },
        { message: "Z is not listed as a dependency in turbo.json" }
      ]
    },
    {
      code: "const { [`X`]: a } = process.env; const b = process.env[`Y`];",
      ...options(),
      errors: [
        {
          message: "X is not listed as a dependency in turbo.json"
        },
        {
          message: "Y is not listed as a dependency in turbo.json"
        }
      ]
    },
    {
      code: 'const { "X": a, ["Y"]: b, [key]: c, Z } = process.env;',
      ...options(),
      errors: [
        { message: "X is not listed as a dependency in turbo.json" },
        { message: "Y is not listed as a dependency in turbo.json" },
        { message: "Z is not listed as a dependency in turbo.json" }
      ]
    },
    {
      code: "const { X, Y: NewName, Z } = process.env;",
      ...options(),
      errors: [
        { message: "X is not listed as a dependency in turbo.json" },
        { message: "Y is not listed as a dependency in turbo.json" },
        { message: "Z is not listed as a dependency in turbo.json" }
      ]
    },
    {
      code: "var x = process.env.NOT_THERE;",
      ...options(),
      errors: [
        {
          message: "NOT_THERE is not listed as a dependency in turbo.json"
        }
      ]
    },
    {
      code: "var x = process.env.KEY;",
      ...options({
        allowList: ["^ANOTHER_KEY_[A-Z]+$"]
      }),

      errors: [{ message: "KEY is not listed as a dependency in turbo.json" }]
    },
    {
      code: `
          var globalOrTask = process.env.TASK_ENV_KEY_NEW || process.env.GLOBAL_ENV_KEY_NEW;
          var oneOrTwo = process.env.ENV_VAR_ONE || process.env.ENV_VAR_TWO;
        `,
      ...options(),
      errors: [
        {
          message:
            "TASK_ENV_KEY_NEW is not listed as a dependency in turbo.json"
        },
        {
          message:
            "GLOBAL_ENV_KEY_NEW is not listed as a dependency in turbo.json"
        },
        {
          message: "ENV_VAR_ONE is not listed as a dependency in turbo.json"
        },
        {
          message: "ENV_VAR_TWO is not listed as a dependency in turbo.json"
        }
      ]
    },
    {
      code: `
          () => { return process.env.GLOBAL_ENV_KEY_NEW }
          () => { return process.env.TASK_ENV_KEY_NEW }
          () => { return process.env.ENV_VAR_NOT_ALLOWED }
        `,
      ...options(),
      errors: [
        {
          message:
            "GLOBAL_ENV_KEY_NEW is not listed as a dependency in turbo.json"
        },
        {
          message:
            "TASK_ENV_KEY_NEW is not listed as a dependency in turbo.json"
        },
        {
          message:
            "ENV_VAR_NOT_ALLOWED is not listed as a dependency in turbo.json"
        }
      ]
    },
    {
      code: `
          var foo = process?.env.GLOBAL_ENV_KEY_NEW
          var foo = process?.env.TASK_ENV_KEY_NEW
          var foo = process?.env.ENV_VAR_NOT_ALLOWED
        `,
      ...options(),
      errors: [
        {
          message:
            "GLOBAL_ENV_KEY_NEW is not listed as a dependency in turbo.json"
        },
        {
          message:
            "TASK_ENV_KEY_NEW is not listed as a dependency in turbo.json"
        },
        {
          message:
            "ENV_VAR_NOT_ALLOWED is not listed as a dependency in turbo.json"
        }
      ]
    },
    {
      code: `
          function test(arg1 = process.env.GLOBAL_ENV_KEY_NEW) {};
          function test(arg1 = process.env.TASK_ENV_KEY_NEW) {};
          function test(arg1 = process.env.ENV_VAR_NOT_ALLOWED) {};
        `,
      ...options(),
      errors: [
        {
          message:
            "GLOBAL_ENV_KEY_NEW is not listed as a dependency in turbo.json"
        },
        {
          message:
            "TASK_ENV_KEY_NEW is not listed as a dependency in turbo.json"
        },
        {
          message:
            "ENV_VAR_NOT_ALLOWED is not listed as a dependency in turbo.json"
        }
      ]
    },
    {
      code: `
          (arg1 = process.env.GLOBAL_ENV_KEY_NEW) => {}
          (arg1 = process.env.TASK_ENV_KEY_NEW) => {}
          (arg1 = process.env.ENV_VAR_NOT_ALLOWED) => {}
        `,
      ...options(),
      errors: [
        {
          message:
            "GLOBAL_ENV_KEY_NEW is not listed as a dependency in turbo.json"
        },
        {
          message:
            "TASK_ENV_KEY_NEW is not listed as a dependency in turbo.json"
        },
        {
          message:
            "ENV_VAR_NOT_ALLOWED is not listed as a dependency in turbo.json"
        }
      ]
    }
  ]
});

// Test that eslint-plugin-turbo does not crash when turbo.json has no tasks/pipeline key
const emptyTasksCwd = path.join(
  __dirname,
  "../../../../__fixtures__/configs/empty-tasks"
);
const emptyTasksOptions = () => ({
  options: [{ cwd: emptyTasksCwd }]
});

const emptyTasksRuleTester = new RuleTester({
  languageOptions: { ecmaVersion: 2020, sourceType: "script" }
});

emptyTasksRuleTester.run(
  `${RULES.noUndeclaredEnvVars} (no tasks/pipeline key)`,
  rule,
  {
    valid: [],
    invalid: [
      {
        code: "var x = process.env.ANY_ENV_VAR;",
        ...emptyTasksOptions(),
        errors: [
          {
            message: "ANY_ENV_VAR is not listed as a dependency in turbo.json"
          }
        ]
      }
    ]
  }
);

// Test that the `global` block is read when `futureFlags.globalConfiguration` is enabled
const globalConfigurationCwd = path.join(
  __dirname,
  "../../../../__fixtures__/configs/global-configuration"
);
const globalConfigurationOptions = () => ({
  options: [{ cwd: globalConfigurationCwd }]
});

const globalConfigurationRuleTester = new RuleTester({
  languageOptions: { ecmaVersion: 2020, sourceType: "script" }
});

globalConfigurationRuleTester.run(
  `${RULES.noUndeclaredEnvVars} (futureFlags.globalConfiguration)`,
  rule,
  {
    valid: [
      {
        code: "var x = process.env.GLOBAL_BLOCK_ENV_KEY;",
        ...globalConfigurationOptions()
      },
      {
        code: "var x = process.env.NODE_ENV;",
        ...globalConfigurationOptions()
      },
      {
        code: "var x = process.env.GLOBAL_BLOCK_PASS_THROUGH_TOKEN;",
        ...globalConfigurationOptions()
      },
      {
        code: "var x = process.env.TASK_ENV_KEY;",
        ...globalConfigurationOptions()
      }
    ],
    invalid: [
      {
        code: "var x = process.env.NOT_DECLARED;",
        ...globalConfigurationOptions(),
        errors: [
          {
            message: "NOT_DECLARED is not listed as a dependency in turbo.json"
          }
        ]
      }
    ]
  }
);

// Test that an env wildcard pattern that fails to match does not explore every
// wildcard split of the key
const wildcardCwd = path.join(
  __dirname,
  "../../../../__fixtures__/configs/wildcard-matching"
);
const wildcardOptions = () => ({
  options: [{ cwd: wildcardCwd }]
});

// A backtracking matcher needs seconds to fail these keys against the
// fixture's `*A*A*A*A*A*A*A*A*A*A*B` and `*A*A*A*A*A*A*A*A*A*A*C` patterns.
const wildcardAdversarialKey = (suffix: string) => `${suffix}${"A".repeat(36)}`;
const wildcardMatchingKey = (suffix: string) => `${"A".repeat(10)}${suffix}`;

const wildcardRuleTester = new RuleTester({
  languageOptions: { ecmaVersion: 2020, sourceType: "script" }
});

wildcardRuleTester.run(`${RULES.noUndeclaredEnvVars} (wildcards)`, rule, {
  valid: [
    {
      code: `var x = process.env.${wildcardMatchingKey("B")};`,
      ...wildcardOptions()
    },
    {
      code: `var x = process.env.${wildcardMatchingKey("C")};`,
      ...wildcardOptions()
    }
  ],
  invalid: [
    {
      code: `var x = process.env.${wildcardAdversarialKey("B")};`,
      ...wildcardOptions(),
      errors: [
        {
          message: `${wildcardAdversarialKey(
            "B"
          )} is not listed as a dependency in turbo.json`
        }
      ]
    },
    {
      code: `var x = process.env.${wildcardAdversarialKey("C")};`,
      ...wildcardOptions(),
      errors: [
        {
          message: `${wildcardAdversarialKey(
            "C"
          )} is not listed as a dependency in turbo.json`
        }
      ]
    }
  ]
});
