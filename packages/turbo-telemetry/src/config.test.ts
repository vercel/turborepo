import { describe, it, mock, afterEach, beforeEach } from "node:test";
import { strict as assert } from "node:assert";
import fs from "node:fs";
import path from "node:path";
import { TelemetryConfig } from "./config";
import utils from "./utils";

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

describe("TelemetryConfig", () => {
  let telemetryConfig: TelemetryConfig;

  beforeEach(() => {
    telemetryConfig = new TelemetryConfig({
      configPath: "/path/to/config.json",
      config: {
        telemetry_enabled: true,
        telemetry_id: "123456",
        telemetry_salt: "private-salt"
      }
    });
  });

  afterEach(() => {
    mock.reset();

    delete process.env.DO_NOT_TRACK;
    delete process.env.TURBO_TELEMETRY_DISABLED;
    delete process.env.TURBO_TELEMETRY_DEBUG;
  });

  describe("fromDefaultConfig", () => {
    it("should create TelemetryConfig instance from default config", async (t) => {
      const mockConfigPath = "/path/to/defaultConfig.json";
      const mockFileContent = JSON.stringify({
        telemetry_enabled: true,
        telemetry_id: "654321",
        telemetry_salt: "default-salt"
      });

      const mockDefaultConfigPath = mock.fn(() => mockConfigPath);
      const mockReadFileSync = mock.fn(() => mockFileContent);

      t.mock.method(utils, "defaultConfigPath", mockDefaultConfigPath);
      t.mock.method(fs, "readFileSync", mockReadFileSync);

      const result = await TelemetryConfig.fromDefaultConfig();

      assert.equal(mockDefaultConfigPath.mock.calls.length > 0, true);
      assert.deepEqual(mockReadFileSync.mock.calls[0].arguments, [
        mockConfigPath,
        "utf-8"
      ]);
      assert.equal(result instanceof TelemetryConfig, true);
      assert.equal(result?.id, "654321");
    });

    it("should load existing config containing legacy telemetry_alerted field", async (t) => {
      const mockConfigPath = "/path/to/defaultConfig.json";
      const mockFileContent = JSON.stringify({
        telemetry_enabled: true,
        telemetry_id: "654321",
        telemetry_salt: "default-salt",
        telemetry_alerted: "2026-01-01T00:00:00.000Z"
      });

      const mockDefaultConfigPath = mock.fn(() => mockConfigPath);
      const mockReadFileSync = mock.fn(() => mockFileContent);
      const mockRmSync = mock.fn();

      t.mock.method(utils, "defaultConfigPath", mockDefaultConfigPath);
      t.mock.method(fs, "readFileSync", mockReadFileSync);
      t.mock.method(fs, "rmSync", mockRmSync);

      const result = await TelemetryConfig.fromDefaultConfig();

      assert.equal(mockRmSync.mock.calls.length, 0);
      assert.equal(result instanceof TelemetryConfig, true);
      assert.equal(result?.id, "654321");
    });

    it("should generate new config if default config doesn't exist", async (t) => {
      const mockConfigPath = "/path/to/defaultConfig.json";
      const mockDefaultConfigPath = mock.fn(() => mockConfigPath);
      const mockReadFileSync = mock.fn(() => {
        throw new Error("File not found");
      });
      const mockRmSync = mock.fn();
      const mockWriteFileSync = mock.fn();

      t.mock.method(utils, "defaultConfigPath", mockDefaultConfigPath);
      t.mock.method(fs, "readFileSync", mockReadFileSync);
      t.mock.method(fs, "rmSync", mockRmSync);
      t.mock.method(fs, "writeFileSync", mockWriteFileSync);

      const result = await TelemetryConfig.fromDefaultConfig();

      assert.equal(mockDefaultConfigPath.mock.calls.length > 0, true);
      assert.deepEqual(mockReadFileSync.mock.calls[0].arguments, [
        mockConfigPath,
        "utf-8"
      ]);
      assert.equal(mockRmSync.mock.calls.length, 1);
      assert.deepEqual(mockRmSync.mock.calls[0].arguments, [
        mockConfigPath,
        {
          force: true
        }
      ]);

      assert.equal(mockWriteFileSync.mock.calls.length, 1);

      assert.deepEqual(
        mockWriteFileSync.mock.calls[0].arguments[0],
        mockConfigPath
      );

      // eslint-disable-next-line @typescript-eslint/no-unsafe-assignment -- types are wrong?
      const parsedSecondArg = JSON.parse(
        mockWriteFileSync.mock.calls[0].arguments[1]
      );
      assert.deepEqual(parsedSecondArg.telemetry_enabled, true);
      assert.deepEqual(typeof parsedSecondArg.telemetry_id, "string");
      assert.deepEqual(typeof parsedSecondArg.telemetry_salt, "string");

      assert.equal(result instanceof TelemetryConfig, true);
      assert.equal(typeof result?.id, "string");
      assert.equal(result?.config.telemetry_enabled, true);
    });

    it("should not throw if default config is missing a key", async (t) => {
      const mockConfigPath = "/path/to/defaultConfig.json";
      const id = "654321";
      const mockFileContent = JSON.stringify({
        // missing telemetry_enabled
        telemetry_id: id,
        telemetry_salt: "default-salt"
      });
      const mockRmSync = mock.fn();
      const mockWriteFileSync = mock.fn();

      const mockDefaultConfigPath = mock.fn(() => mockConfigPath);
      const mockReadFileSync = mock.fn(() => mockFileContent);

      t.mock.method(utils, "defaultConfigPath", mockDefaultConfigPath);
      t.mock.method(fs, "readFileSync", mockReadFileSync);
      t.mock.method(fs, "rmSync", mockRmSync);
      t.mock.method(fs, "writeFileSync", mockWriteFileSync);

      const result = await TelemetryConfig.fromDefaultConfig();

      assert.equal(mockDefaultConfigPath.mock.calls.length, 1);
      assert.deepEqual(mockReadFileSync.mock.calls[0].arguments, [
        mockConfigPath,
        "utf-8"
      ]);
      assert.equal(mockRmSync.mock.calls.length, 1);
      assert.deepEqual(mockRmSync.mock.calls[0].arguments, [
        mockConfigPath,
        {
          force: true
        }
      ]);
      assert.equal(mockWriteFileSync.mock.calls.length, 1);
      assert.deepEqual(
        mockWriteFileSync.mock.calls[0].arguments[0],
        mockConfigPath
      );
      assert.equal(
        typeof mockWriteFileSync.mock.calls[0].arguments[1],
        "string"
      );

      assert.equal(result instanceof TelemetryConfig, true);
      assert.equal(typeof result?.id, "string");
      // this shouldn't match because we threw away the file and made a new one
      assert.notEqual(result?.id, id);
      assert.equal(result?.config.telemetry_enabled, true);
    });

    it("should not throw if default config has a key of the wrong type", async (t) => {
      const mockConfigPath = "/path/to/defaultConfig.json";
      const salt = "default-salt";
      const mockFileContent = JSON.stringify({
        telemetry_enabled: true,
        // telemetry_id should be a string
        telemetry_id: true,
        telemetry_salt: salt
      });
      const mockRmSync = mock.fn();
      const mockWriteFileSync = mock.fn();

      const mockDefaultConfigPath = mock.fn(() => mockConfigPath);
      const mockReadFileSync = mock.fn(() => mockFileContent);

      t.mock.method(utils, "defaultConfigPath", mockDefaultConfigPath);
      t.mock.method(fs, "readFileSync", mockReadFileSync);
      t.mock.method(fs, "rmSync", mockRmSync);
      t.mock.method(fs, "writeFileSync", mockWriteFileSync);

      const result = await TelemetryConfig.fromDefaultConfig();

      assert.equal(mockDefaultConfigPath.mock.calls.length, 1);
      assert.deepEqual(mockReadFileSync.mock.calls[0].arguments, [
        mockConfigPath,
        "utf-8"
      ]);
      assert.equal(mockRmSync.mock.calls.length, 1);
      assert.deepEqual(mockRmSync.mock.calls[0].arguments, [
        mockConfigPath,
        {
          force: true
        }
      ]);
      assert.equal(mockWriteFileSync.mock.calls.length, 1);
      assert.equal(
        mockWriteFileSync.mock.calls[0].arguments[0],
        mockConfigPath
      );
      assert.equal(
        typeof mockWriteFileSync.mock.calls[0].arguments[1],
        "string"
      );
      assert.equal(result instanceof TelemetryConfig, true);
      assert.equal(typeof result?.id, "string");
      // this shouldn't match because we threw away the file and made a new one
      assert.notEqual(result?.config.telemetry_salt, salt);
      assert.equal(result?.config.telemetry_enabled, true);
    });
  });

  describe("write", () => {
    it("should write the config to the file", (t) => {
      const mockWriteFileSync = mock.fn();
      t.mock.method(fs, "writeFileSync", mockWriteFileSync);

      const mockJson = JSON.stringify(telemetryConfig.config, null, 2);
      telemetryConfig.tryWrite();

      assert.deepEqual(mockWriteFileSync.mock.calls[0].arguments, [
        "/path/to/config.json",
        mockJson
      ]);
    });

    it("should not throw if write fails", (t) => {
      const mockWriteFileSync = t.mock.method(fs, "writeFileSync", () => {
        throw new Error("Write error");
      });

      const mockJson = JSON.stringify(telemetryConfig.config, null, 2);
      // this shouldn't throw
      telemetryConfig.tryWrite();
      assert.deepStrictEqual(mockWriteFileSync.mock.calls[0].arguments, [
        "/path/to/config.json",
        mockJson
      ]);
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
        const config = new TelemetryConfig({
          configPath: "/path/to/config.json",
          config: {
            telemetry_enabled: fixtureConfig?.telemetry_enabled ?? true,
            telemetry_id: "123456",
            telemetry_salt: "private-salt"
          }
        });

        delete process.env.DO_NOT_TRACK;
        delete process.env.TURBO_TELEMETRY_DISABLED;
        for (const [envVar, value] of Object.entries(env)) {
          process.env[envVar] = value;
        }

        const result = config.isEnabled();
        assert.equal(result, !disabled);
      });
    }
  });

  describe("enable", () => {
    it("should set telemetry_enabled to true and write the config", (t) => {
      const mockWriteFileSync = t.mock.method(fs, "writeFileSync");

      telemetryConfig.enable();
      assert.equal(telemetryConfig.isEnabled(), true);
      assert.equal(mockWriteFileSync.mock.calls.length, 1);
      assert.deepStrictEqual(mockWriteFileSync.mock.calls[0].arguments, [
        "/path/to/config.json",
        JSON.stringify(telemetryConfig.config, null, 2)
      ]);
    });
  });

  describe("disable", () => {
    it("should set telemetry_enabled to false and write the config", (t) => {
      const mockWriteFileSync = t.mock.method(fs, "writeFileSync");
      telemetryConfig.disable();

      assert.equal(telemetryConfig.isEnabled(), false);
      assert.equal(mockWriteFileSync.mock.calls.length, 1);
      assert.deepStrictEqual(mockWriteFileSync.mock.calls[0].arguments, [
        "/path/to/config.json",
        JSON.stringify(telemetryConfig.config, null, 2)
      ]);
    });
  });

  describe("oneWayHash", () => {
    it("should call oneWayHashWithSalt with the input and telemetry_salt from the config", (t) => {
      const mockOneWayHashWithSalt = mock.fn(() => "hashed-value");
      t.mock.method(utils, "oneWayHashWithSalt", mockOneWayHashWithSalt);

      const result = telemetryConfig.oneWayHash("input-value");
      assert.deepEqual(mockOneWayHashWithSalt.mock.calls[0].arguments, [
        {
          input: "input-value",
          salt: "private-salt"
        }
      ]);
      assert.equal(result, "hashed-value");
    });
  });

  describe("isDebug", () => {
    it("should return true if TURBO_TELEMETRY_DEBUG is set to '1'", () => {
      process.env.TURBO_TELEMETRY_DEBUG = "1";

      const result = TelemetryConfig.isDebug();

      assert.equal(result, true);
    });

    it("should return true if TURBO_TELEMETRY_DEBUG is set to 'true'", () => {
      process.env.TURBO_TELEMETRY_DEBUG = "true";

      const result = TelemetryConfig.isDebug();

      assert.equal(result, true);
    });

    it("should return false if TURBO_TELEMETRY_DEBUG is not set", () => {
      const result = TelemetryConfig.isDebug();

      assert.equal(result, false);
    });
  });
});
