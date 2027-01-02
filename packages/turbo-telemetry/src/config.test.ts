import { describe, it, afterEach, beforeEach } from "node:test";
import { strict as assert } from "node:assert";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { TelemetryConfig } from "./config";

const OPT_OUT_CASES = JSON.parse(
  fs.readFileSync(
    path.join(
      __dirname,
      "../../../crates/turborepo-telemetry/tests/fixtures/opt-out/cases.json"
    ),
    "utf8"
  )
) as {
  cases: Array<{
    name: string;
    env: Record<string, string>;
    disabled: boolean;
    config?: {
      telemetry_enabled?: boolean;
    };
  }>;
};

type TelemetryEnvVar =
  | "DO_NOT_TRACK"
  | "TURBO_TELEMETRY_DISABLED"
  | "TURBO_TELEMETRY_DEBUG"
  | "TURBO_CONFIG_DIR_PATH";

describe("TelemetryConfig", () => {
  let savedEnv: Record<TelemetryEnvVar, string | undefined>;
  let tempRoot: string;

  function configFilePath(root = tempRoot): string {
    return path.join(root, "turborepo", "telemetry.json");
  }

  function writeConfigFile(content: unknown, root = tempRoot): string {
    const filePath = configFilePath(root);
    fs.mkdirSync(path.dirname(filePath), { recursive: true });
    fs.writeFileSync(
      filePath,
      typeof content === "string" ? content : JSON.stringify(content, null, 2)
    );
    return filePath;
  }

  beforeEach(() => {
    savedEnv = {
      DO_NOT_TRACK: process.env.DO_NOT_TRACK,
      TURBO_TELEMETRY_DISABLED: process.env.TURBO_TELEMETRY_DISABLED,
      TURBO_TELEMETRY_DEBUG: process.env.TURBO_TELEMETRY_DEBUG,
      TURBO_CONFIG_DIR_PATH: process.env.TURBO_CONFIG_DIR_PATH
    };

    delete process.env.DO_NOT_TRACK;
    delete process.env.TURBO_TELEMETRY_DISABLED;
    delete process.env.TURBO_TELEMETRY_DEBUG;
    delete process.env.TURBO_CONFIG_DIR_PATH;

    tempRoot = fs.mkdtempSync(
      path.join(os.tmpdir(), "turbo-telemetry-config-")
    );
    process.env.TURBO_CONFIG_DIR_PATH = tempRoot;
  });

  afterEach(() => {
    if (savedEnv.DO_NOT_TRACK === undefined) {
      delete process.env.DO_NOT_TRACK;
    } else {
      process.env.DO_NOT_TRACK = savedEnv.DO_NOT_TRACK;
    }
    if (savedEnv.TURBO_TELEMETRY_DISABLED === undefined) {
      delete process.env.TURBO_TELEMETRY_DISABLED;
    } else {
      process.env.TURBO_TELEMETRY_DISABLED = savedEnv.TURBO_TELEMETRY_DISABLED;
    }
    if (savedEnv.TURBO_TELEMETRY_DEBUG === undefined) {
      delete process.env.TURBO_TELEMETRY_DEBUG;
    } else {
      process.env.TURBO_TELEMETRY_DEBUG = savedEnv.TURBO_TELEMETRY_DEBUG;
    }
    if (savedEnv.TURBO_CONFIG_DIR_PATH === undefined) {
      delete process.env.TURBO_CONFIG_DIR_PATH;
    } else {
      process.env.TURBO_CONFIG_DIR_PATH = savedEnv.TURBO_CONFIG_DIR_PATH;
    }

    fs.rmSync(tempRoot, { recursive: true, force: true });
  });

  describe("fromDefaultConfig", () => {
    it("loads an existing valid config from TURBO_CONFIG_DIR_PATH", async () => {
      writeConfigFile({
        telemetry_enabled: true,
        telemetry_id: "654321",
        telemetry_salt: "default-salt"
      });

      const result = await TelemetryConfig.fromDefaultConfig();

      assert.equal(result instanceof TelemetryConfig, true);
      assert.equal(result?.id, "654321");
      assert.equal(result?.config.telemetry_salt, "default-salt");
      assert.equal(result?.isEnabled(), true);
    });

    it("loads an existing config containing legacy telemetry_alerted field without replacing it", async () => {
      const rawContent = JSON.stringify(
        {
          telemetry_enabled: true,
          telemetry_id: "654321",
          telemetry_salt: "default-salt",
          telemetry_alerted: "2026-01-01T00:00:00.000Z"
        },
        null,
        2
      );
      const filePath = writeConfigFile(rawContent);

      const result = await TelemetryConfig.fromDefaultConfig();

      assert.equal(result instanceof TelemetryConfig, true);
      assert.equal(result?.id, "654321");
      assert.equal(result?.config.telemetry_salt, "default-salt");
      assert.equal(fs.readFileSync(filePath, "utf-8"), rawContent);
    });

    it("creates and persists a new config when none exists", async () => {
      const filePath = configFilePath();
      fs.mkdirSync(path.dirname(filePath), { recursive: true });

      const created = await TelemetryConfig.fromDefaultConfig();

      assert.equal(created instanceof TelemetryConfig, true);
      assert.equal(created?.config.telemetry_enabled, true);
      assert.equal(created?.id.length, 64);
      assert.equal((created?.config.telemetry_salt.length ?? 0) > 0, true);

      const persisted = JSON.parse(fs.readFileSync(filePath, "utf-8")) as {
        telemetry_enabled: boolean;
        telemetry_id: string;
        telemetry_salt: string;
      };
      assert.deepEqual(persisted, created?.config);

      const reloaded = await TelemetryConfig.fromDefaultConfig();
      assert.equal(reloaded?.id, created?.id);
      assert.equal(
        reloaded?.config.telemetry_salt,
        created?.config.telemetry_salt
      );
    });

    for (const { name, content } of [
      {
        name: "missing a required key",
        content: {
          telemetry_id: "654321",
          telemetry_salt: "default-salt"
        }
      },
      {
        name: "wrong value type",
        content: {
          telemetry_enabled: true,
          telemetry_id: true,
          telemetry_salt: "default-salt"
        }
      },
      {
        name: "malformed JSON",
        content: "{not valid json"
      }
    ]) {
      it(`replaces invalid config (${name}) without throwing`, async () => {
        writeConfigFile(content);

        const result = await TelemetryConfig.fromDefaultConfig();

        assert.equal(result instanceof TelemetryConfig, true);
        assert.equal(result?.config.telemetry_enabled, true);
        assert.equal(result?.id.length, 64);
        assert.notEqual(result?.id, "654321");
        assert.notEqual(result?.config.telemetry_salt, "default-salt");

        const reloaded = await TelemetryConfig.fromDefaultConfig();
        assert.equal(reloaded?.id, result?.id);
        assert.equal(
          reloaded?.config.telemetry_salt,
          result?.config.telemetry_salt
        );
      });
    }

    it("returns undefined without throwing when the config directory does not exist", async () => {
      const result = await TelemetryConfig.fromDefaultConfig();

      assert.equal(result, undefined);
      assert.equal(fs.existsSync(configFilePath()), false);
    });
  });

  describe("persistence", () => {
    it("persists disable and enable transitions across reloads", () => {
      const filePath = configFilePath();
      fs.mkdirSync(path.dirname(filePath), { recursive: true });

      const config = new TelemetryConfig({
        configPath: filePath,
        config: {
          telemetry_enabled: true,
          telemetry_id: "123456",
          telemetry_salt: "private-salt"
        }
      });

      assert.equal(config.tryWrite(), true);

      config.disable();
      assert.equal(config.isEnabled(), false);
      const reloadedDisabled = TelemetryConfig.fromConfigPath(filePath);
      assert.equal(reloadedDisabled?.isEnabled(), false);
      assert.equal(reloadedDisabled?.id, "123456");

      config.enable();
      assert.equal(config.isEnabled(), true);
      const reloadedEnabled = TelemetryConfig.fromConfigPath(filePath);
      assert.equal(reloadedEnabled?.isEnabled(), true);
      assert.equal(reloadedEnabled?.id, "123456");
    });

    it("returns false without throwing when writing to a missing directory fails", () => {
      const missingPath = path.join(tempRoot, "missing-dir", "telemetry.json");
      const config = new TelemetryConfig({
        configPath: missingPath,
        config: {
          telemetry_enabled: true,
          telemetry_id: "123456",
          telemetry_salt: "private-salt"
        }
      });

      assert.equal(config.tryWrite(), false);
      assert.equal(fs.existsSync(missingPath), false);
    });
  });

  describe("isEnabled", () => {
    for (const {
      name,
      env,
      disabled,
      config: fixtureConfig
    } of OPT_OUT_CASES.cases) {
      it(name, () => {
        const filePath = writeConfigFile({
          telemetry_enabled: fixtureConfig?.telemetry_enabled ?? true,
          telemetry_id: "123456",
          telemetry_salt: "private-salt"
        });
        const config = TelemetryConfig.fromConfigPath(filePath);
        assert.ok(config);

        for (const [envVar, value] of Object.entries(env)) {
          process.env[envVar] = value;
        }

        assert.equal(config.isEnabled(), !disabled);
      });
    }
  });

  describe("oneWayHash", () => {
    it("hashes values deterministically using the config telemetry_salt", () => {
      const config = new TelemetryConfig({
        configPath: configFilePath(),
        config: {
          telemetry_enabled: true,
          telemetry_id: "123456",
          telemetry_salt: "private-salt"
        }
      });
      const otherSaltConfig = new TelemetryConfig({
        configPath: configFilePath(),
        config: {
          telemetry_enabled: true,
          telemetry_id: "123456",
          telemetry_salt: "other-salt"
        }
      });

      const hashed = config.oneWayHash("a-sensitive-value");
      assert.equal(
        hashed,
        "568d39ba8435f9c37e80e01c6bb6e27d7b65b4edf837e44dee662ffc99206eec"
      );
      assert.equal(hashed.includes("a-sensitive-value"), false);
      assert.notEqual(otherSaltConfig.oneWayHash("a-sensitive-value"), hashed);
    });
  });

  describe("isDebug", () => {
    for (const { label, value, expected } of [
      { label: "unset", value: undefined, expected: false },
      { label: "'0'", value: "0", expected: false },
      { label: "'false'", value: "false", expected: false },
      { label: "'1'", value: "1", expected: true },
      { label: "'true'", value: "true", expected: true },
      { label: "'TRUE'", value: "TRUE", expected: true }
    ]) {
      it(`returns ${expected} when TURBO_TELEMETRY_DEBUG is ${label}`, () => {
        if (value !== undefined) {
          process.env.TURBO_TELEMETRY_DEBUG = value;
        }

        assert.equal(TelemetryConfig.isDebug(), expected);
      });
    }
  });
});
