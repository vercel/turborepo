import path from "node:path";
import { RuleTester } from "eslint";
import { afterAll } from "@jest/globals";
import { RULES } from "../../../lib/constants";
import rule, { clearCache } from "../../../lib/rules/no-undeclared-env-vars";

interface ModuleFormat {
  readonly name: "commonjs" | "module";
  readonly sourceType: "script" | "module";
  readonly envObject: "process.env" | "import.meta.env";
}

interface RuleCase {
  readonly code: string;
  readonly filename?: string;
  readonly allowList?: Array<string>;
  readonly errors: ReadonlyArray<string>;
}

interface RuleSuite {
  readonly name: string;
  readonly cwd: string;
  readonly cases: ReadonlyArray<RuleCase>;
}

const FIXTURES_DIR = path.join(__dirname, "../../../__fixtures__");
const fixture = (relativePath: string) => path.join(FIXTURES_DIR, relativePath);

const MODULE_FORMATS: ReadonlyArray<ModuleFormat> = [
  { name: "commonjs", sourceType: "script", envObject: "process.env" },
  { name: "module", sourceType: "module", envObject: "import.meta.env" }
];

const undeclared = (key: string) =>
  `${key} is not listed as a dependency in turbo.json`;

const undeclaredInWorkspace = (key: string, workspaceRelPath: string) =>
  `${key} is not listed as a dependency in the root turbo.json or workspace (${workspaceRelPath}) turbo.json`;

const wildcardAdversarialKey = (suffix: string) => `${suffix}${"A".repeat(36)}`;
const wildcardMatchingKey = (suffix: string) => `${"A".repeat(10)}${suffix}`;

const SUITES: ReadonlyArray<RuleSuite> = [
  {
    name: "missing turbo.json",
    cwd: "/some/random/path",
    cases: [
      { code: "const { TZ } = $ENV;", errors: [] },
      { code: "const { ENV_1 } = $ENV;", errors: [] }
    ]
  },
  {
    name: "single config",
    cwd: fixture("configs/single"),
    cases: [
      { code: "const { TASK_ENV_KEY, ANOTHER_ENV_KEY } = $ENV;", errors: [] },
      { code: "const { NEW_STYLE_ENV_KEY, TASK_ENV_KEY } = $ENV;", errors: [] },
      {
        code: "const { NEW_STYLE_GLOBAL_ENV_KEY, TASK_ENV_KEY } = $ENV;",
        errors: []
      },
      { code: 'const val = $ENV["NEW_STYLE_GLOBAL_ENV_KEY"];', errors: [] },
      {
        code: `
          const x = $ENV.GLOBAL_ENV_KEY;
          const { TASK_ENV_KEY, GLOBAL_ENV_KEY: renamedX } = $ENV;
        `,
        errors: []
      },
      { code: "var x = $ENV.GLOBAL_ENV_KEY;", errors: [] },
      { code: "let x = $ENV.TASK_ENV_KEY;", errors: [] },
      {
        code: "const x = $ENV.ANOTHER_KEY_VALUE;",
        allowList: ["^ANOTHER_KEY_[A-Z]+$"],
        errors: []
      },
      {
        code: `
          var x = $ENV.ENV_VAR_ONE;
          var y = $ENV.ENV_VAR_TWO;
        `,
        allowList: ["^ENV_VAR_[A-Z]+$"],
        errors: []
      },
      {
        code: `
          var x = $ENV.ENV_VAR_ONE;
          var y = $ENV.ENV_VAR_TWO;
        `,
        allowList: ["^ENV_VAR_O[A-Z]+$", "ENV_VAR_TWO"],
        errors: []
      },
      {
        code: `
          var globalOrTask = $ENV.TASK_ENV_KEY || $ENV.GLOBAL_ENV_KEY;
          var oneOrTwo = $ENV.ENV_VAR_ONE || $ENV.ENV_VAR_TWO;
        `,
        allowList: ["^ENV_VAR_[A-Z]+$"],
        errors: []
      },
      {
        code: `
          () => { return $ENV.GLOBAL_ENV_KEY }
          () => { return $ENV.TASK_ENV_KEY }
          () => { return $ENV.ENV_VAR_ALLOWED }
        `,
        allowList: ["^ENV_VAR_[A-Z]+$"],
        errors: []
      },
      {
        code: `
          var foo = process?.env.GLOBAL_ENV_KEY
          var foo = process?.env.TASK_ENV_KEY
          var foo = process?.env.ENV_VAR_ALLOWED
        `,
        allowList: ["^ENV_VAR_[A-Z]+$"],
        errors: []
      },
      {
        code: `
          function test1(arg1 = $ENV.GLOBAL_ENV_KEY) {};
          function test2(arg1 = $ENV.TASK_ENV_KEY) {};
          function test3(arg1 = $ENV.ENV_VAR_ALLOWED) {};
        `,
        allowList: ["^ENV_VAR_[A-Z]+$"],
        errors: []
      },
      {
        code: `
          (arg1 = $ENV.GLOBAL_ENV_KEY) => {}
          (arg1 = $ENV.TASK_ENV_KEY) => {}
          (arg1 = $ENV.ENV_VAR_ALLOWED) => {}
        `,
        allowList: ["^ENV_VAR_[A-Z]+$"],
        errors: []
      },
      { code: "const getEnv = (key) => $ENV[key];", errors: [] },
      { code: "function getEnv(key) { return $ENV[key]; }", errors: [] },
      { code: "const { TASK_ENV_KEY } = $ENV ?? {};", errors: [] },
      { code: "const value = $ENV[`TASK_ENV_KEY`];", errors: [] },
      {
        code: "for (let x of ['ONE', 'TWO', 'THREE']) { console.log($ENV[x]); }",
        errors: []
      },
      {
        code: `
          $ENV.TZ = "UTC";
          $ENV["NODE_OPTIONS"] = "--max-old-space-size=4096";
          delete $ENV.CI;
        `,
        errors: []
      },
      {
        code: `
          $ENV.NODE_OPTIONS += " --enable-source-maps";
          $ENV.TZ = $ENV.DEFAULT_TZ;
        `,
        errors: [undeclared("NODE_OPTIONS"), undeclared("DEFAULT_TZ")]
      },
      { code: "let { X } = $ENV;", errors: [undeclared("X")] },
      {
        code: "const { X, Y } = $ENV ?? {};",
        errors: [undeclared("X"), undeclared("Y")]
      },
      { code: "const value = $ENV[`X`];", errors: [undeclared("X")] },
      {
        code: "const { X, Y, Z } = $ENV;",
        errors: [undeclared("X"), undeclared("Y"), undeclared("Z")]
      },
      {
        code: "const { X, Y: NewName, Z } = $ENV;",
        errors: [undeclared("X"), undeclared("Y"), undeclared("Z")]
      },
      { code: "var x = $ENV.NOT_THERE;", errors: [undeclared("NOT_THERE")] },
      {
        code: "var x = $ENV.KEY;",
        allowList: ["^ANOTHER_KEY_[A-Z]+$"],
        errors: [undeclared("KEY")]
      },
      {
        code: `
          var globalOrTask = $ENV.TASK_ENV_KEY_NEW || $ENV.GLOBAL_ENV_KEY_NEW;
          var oneOrTwo = $ENV.ENV_VAR_ONE || $ENV.ENV_VAR_TWO;
        `,
        errors: [
          undeclared("TASK_ENV_KEY_NEW"),
          undeclared("GLOBAL_ENV_KEY_NEW"),
          undeclared("ENV_VAR_ONE"),
          undeclared("ENV_VAR_TWO")
        ]
      },
      {
        code: `
          () => { return $ENV.GLOBAL_ENV_KEY_NEW }
          () => { return $ENV.TASK_ENV_KEY_NEW }
          () => { return $ENV.ENV_VAR_NOT_ALLOWED }
        `,
        errors: [
          undeclared("GLOBAL_ENV_KEY_NEW"),
          undeclared("TASK_ENV_KEY_NEW"),
          undeclared("ENV_VAR_NOT_ALLOWED")
        ]
      },
      {
        code: `
          var foo = process?.env.GLOBAL_ENV_KEY_NEW
          var foo = process?.env.TASK_ENV_KEY_NEW
          var foo = process?.env.ENV_VAR_NOT_ALLOWED
        `,
        errors: [
          undeclared("GLOBAL_ENV_KEY_NEW"),
          undeclared("TASK_ENV_KEY_NEW"),
          undeclared("ENV_VAR_NOT_ALLOWED")
        ]
      },
      {
        code: `
          function test1(arg1 = $ENV.GLOBAL_ENV_KEY_NEW) {};
          function test2(arg1 = $ENV.TASK_ENV_KEY_NEW) {};
          function test3(arg1 = $ENV.ENV_VAR_NOT_ALLOWED) {};
        `,
        errors: [
          undeclared("GLOBAL_ENV_KEY_NEW"),
          undeclared("TASK_ENV_KEY_NEW"),
          undeclared("ENV_VAR_NOT_ALLOWED")
        ]
      },
      {
        code: `
          (arg1 = $ENV.GLOBAL_ENV_KEY_NEW) => {}
          (arg1 = $ENV.TASK_ENV_KEY_NEW) => {}
          (arg1 = $ENV.ENV_VAR_NOT_ALLOWED) => {}
        `,
        errors: [
          undeclared("GLOBAL_ENV_KEY_NEW"),
          undeclared("TASK_ENV_KEY_NEW"),
          undeclared("ENV_VAR_NOT_ALLOWED")
        ]
      }
    ]
  },
  {
    name: "no tasks/pipeline key",
    cwd: fixture("configs/empty-tasks"),
    cases: [
      {
        code: "var x = $ENV.ANY_ENV_VAR;",
        errors: [undeclared("ANY_ENV_VAR")]
      }
    ]
  },
  {
    name: "futureFlags.globalConfiguration",
    cwd: fixture("configs/global-configuration"),
    cases: [
      { code: "var x = $ENV.GLOBAL_BLOCK_ENV_KEY;", errors: [] },
      { code: "var x = $ENV.NODE_ENV;", errors: [] },
      { code: "var x = $ENV.GLOBAL_BLOCK_PASS_THROUGH_TOKEN;", errors: [] },
      { code: "var x = $ENV.TASK_ENV_KEY;", errors: [] },
      {
        code: "var x = $ENV.NOT_DECLARED;",
        errors: [undeclared("NOT_DECLARED")]
      }
    ]
  },
  {
    name: "wildcards",
    cwd: fixture("configs/wildcard-matching"),
    cases: [
      { code: `var x = $ENV.${wildcardMatchingKey("B")};`, errors: [] },
      { code: `var x = $ENV.${wildcardMatchingKey("C")};`, errors: [] },
      {
        code: `var x = $ENV.${wildcardAdversarialKey("B")};`,
        errors: [undeclared(wildcardAdversarialKey("B"))]
      },
      {
        code: `var x = $ENV.${wildcardAdversarialKey("C")};`,
        errors: [undeclared(wildcardAdversarialKey("C"))]
      }
    ]
  },
  {
    name: "framework inference",
    cwd: fixture("framework-inference"),
    cases: [
      {
        code: "const { NEXT_PUBLIC_ZILTOID } = $ENV;",
        filename: "apps/nextjs/index.js",
        errors: []
      },
      {
        code: "const { NEXT_DEPLOYMENT_ID } = $ENV;",
        filename: "apps/nextjs/index.js",
        errors: []
      },
      {
        code: "const { VITE_THINGS } = $ENV;",
        filename: "apps/vite/index.js",
        errors: []
      },
      {
        code: "const { NEXT_PUBLIC_ZILTOID, GATSBY_THE, NITRO_OMNISCIENT } = $ENV;",
        filename: "apps/kitchen-sink/index.js",
        errors: []
      },
      {
        code: "const { NEXT_PUBLIC_ZILTOID } = $ENV;",
        filename: "apps/vite/index.js",
        errors: [undeclared("NEXT_PUBLIC_ZILTOID")]
      },
      {
        code: "const { VITE_THINGS } = $ENV;",
        filename: "apps/nextjs/index.js",
        errors: [undeclared("VITE_THINGS")]
      },
      {
        code: "const { INVITE_CODE } = $ENV;",
        filename: "apps/vite/index.js",
        errors: [undeclared("INVITE_CODE")]
      },
      {
        code: "const { NEXT_DEPLOYMENT_ID_SECRET } = $ENV;",
        filename: "apps/nextjs/index.js",
        errors: [undeclared("NEXT_DEPLOYMENT_ID_SECRET")]
      },
      {
        code: "const { MY_NEXT_PUBLIC_KEY } = $ENV;",
        filename: "apps/nextjs/index.js",
        errors: [undeclared("MY_NEXT_PUBLIC_KEY")]
      },
      {
        code: "const { VITE_THINGS } = $ENV;",
        filename: "apps/kitchen-sink/index.js",
        errors: [undeclared("VITE_THINGS")]
      }
    ]
  },
  {
    name: "workspace configs",
    cwd: fixture("workspace-configs"),
    cases: [
      {
        code: "const env2 = $ENV['ENV_2'];",
        filename: "apps/web/index.js",
        errors: []
      },
      {
        code: 'const env2 = $ENV["ENV_2"];',
        filename: "apps/web/index.js",
        errors: []
      },
      {
        code: "const { ENV_2 } = $ENV;",
        filename: "apps/web/index.js",
        errors: []
      },
      {
        code: "const { ROOT_DOT_ENV, WEB_DOT_ENV } = $ENV;",
        filename: "apps/web/index.js",
        errors: []
      },
      {
        code: "const { NEXT_PUBLIC_HAHAHAHA } = $ENV;",
        filename: "apps/web/index.js",
        errors: []
      },
      {
        code: "const { ENV_1 } = $ENV;",
        filename: "apps/web/index.js",
        errors: []
      },
      {
        code: "const { CI } = $ENV;",
        filename: "apps/web/index.js",
        errors: []
      },
      {
        code: "const env2 = $ENV['ENV_3'];",
        filename: "apps/web/index.js",
        errors: [undeclaredInWorkspace("ENV_3", "apps/web")]
      },
      {
        code: 'const env2 = $ENV["ENV_3"];',
        filename: "apps/web/index.js",
        errors: [undeclaredInWorkspace("ENV_3", "apps/web")]
      },
      {
        code: "const { ENV_2 } = $ENV;",
        filename: "apps/docs/index.js",
        errors: [undeclaredInWorkspace("ENV_2", "apps/docs")]
      },
      {
        code: "const { NEXT_PUBLIC_HAHAHAHA, NEXT_PUBLIC_EXCLUDE, NEXT_PUBLIC_EXCLUDED } = $ENV;",
        filename: "apps/web/index.js",
        errors: [
          undeclaredInWorkspace("NEXT_PUBLIC_EXCLUDE", "apps/web"),
          undeclaredInWorkspace("NEXT_PUBLIC_EXCLUDED", "apps/web")
        ]
      }
    ]
  }
];

afterAll(() => {
  clearCache();
});

for (const format of MODULE_FORMATS) {
  const ruleTester = new RuleTester({
    languageOptions: { ecmaVersion: 2020, sourceType: format.sourceType }
  });

  for (const suite of SUITES) {
    const valid: Array<RuleTester.ValidTestCase> = [];
    const invalid: Array<RuleTester.InvalidTestCase> = [];

    for (const testCase of suite.cases) {
      const baseCase: RuleTester.ValidTestCase = {
        code: testCase.code.replaceAll("$ENV", format.envObject),
        options: [
          {
            cwd: suite.cwd,
            ...(testCase.allowList ? { allowList: testCase.allowList } : {})
          }
        ],
        ...(testCase.filename
          ? { filename: path.join(suite.cwd, testCase.filename) }
          : {})
      };

      if (testCase.errors.length === 0) {
        valid.push(baseCase);
      } else {
        invalid.push({
          ...baseCase,
          errors: testCase.errors.map((message) => ({ message }))
        });
      }
    }

    ruleTester.run(
      `${RULES.noUndeclaredEnvVars} (${suite.name} - ${format.name})`,
      rule,
      { valid, invalid }
    );
  }
}
