import { describe, it, mock, beforeEach, afterEach } from "node:test";
import { strict as assert } from "node:assert";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import got from "got";
import { TelemetryClient } from "./client";
import { TelemetryConfig } from "./config";
import { initTelemetry } from "./init";
import { CreateTurboTelemetry } from "./events/create-turbo";
import type { Event } from "./events/types";

type TelemetryEnvVar =
  | "DO_NOT_TRACK"
  | "TURBO_TELEMETRY_DISABLED"
  | "TURBO_TELEMETRY_DEBUG"
  | "TURBO_CONFIG_DIR_PATH";

interface RecordedRequest {
  url: string;
  timeout: number | undefined;
  headers: Record<string, string>;
  json: Array<Record<"package", Event>>;
}

function stubTransport(
  t: { mock: typeof mock },
  respond: () => Promise<undefined> = () => Promise.resolve(undefined)
): Array<RecordedRequest> {
  const requests: Array<RecordedRequest> = [];
  const mockPost = mock.fn(
    (
      url: string,
      opts: {
        timeout?: number;
        headers: Record<string, string>;
        json: Array<Record<"package", Event>>;
      }
    ) => {
      requests.push({
        url,
        timeout: opts.timeout,
        headers: { ...opts.headers },
        json: structuredClone(opts.json)
      });
      return respond();
    }
  );
  t.mock.method(got, "post", mockPost);
  return requests;
}

describe("TelemetryClient", () => {
  let savedEnv: Record<TelemetryEnvVar, string | undefined>;
  let tempRoot: string;

  function createIsolatedConfig({
    enabled = true,
    id = "telemetry-test-id",
    salt = "telemetry-salt"
  }: {
    enabled?: boolean;
    id?: string;
    salt?: string;
  } = {}): TelemetryConfig {
    const filePath = path.join(tempRoot, "turborepo", "telemetry.json");
    fs.mkdirSync(path.dirname(filePath), { recursive: true });
    fs.writeFileSync(
      filePath,
      JSON.stringify(
        {
          telemetry_enabled: enabled,
          telemetry_id: id,
          telemetry_salt: salt
        },
        null,
        2
      )
    );
    const config = TelemetryConfig.fromConfigPath(filePath);
    assert.ok(config);
    return config;
  }

  beforeEach(() => {
    mock.reset();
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
      path.join(os.tmpdir(), "turbo-telemetry-client-")
    );
    process.env.TURBO_CONFIG_DIR_PATH = tempRoot;
  });

  afterEach(() => {
    mock.reset();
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

  it("sends the expected synthetic event batch once when batch size is reached and does not resend on close", async (t) => {
    const requests = stubTransport(t);
    const config = createIsolatedConfig();
    const client = new TelemetryClient({
      api: "https://example.com",
      packageInfo: {
        name: "create-turbo",
        version: "1.0.0"
      },
      config,
      opts: {
        batchSize: 2,
        timeout: 500
      }
    });

    const startEvent = client.trackCommandStatus({
      command: "test-command",
      status: "start"
    });
    const endEvent = client.trackCommandStatus({
      command: "test-command",
      status: "end"
    });

    assert.equal(requests.length, 1);
    assert.equal(
      requests[0].url,
      "https://example.com/api/turborepo/v1/events"
    );
    assert.equal(requests[0].timeout, 500);
    assert.equal(requests[0].headers["x-turbo-telemetry-id"], config.id);
    assert.equal(requests[0].headers["x-turbo-session-id"].length > 0, true);
    assert.match(requests[0].headers["User-Agent"], /^create-turbo 1\.0\.0 /);

    assert.deepEqual(requests[0].json, [
      {
        package: {
          id: startEvent.id,
          key: "command:test-command",
          value: "start",
          package_name: "create-turbo",
          package_version: "1.0.0",
          parent_id: undefined
        }
      },
      {
        package: {
          id: endEvent.id,
          key: "command:test-command",
          value: "end",
          package_name: "create-turbo",
          package_version: "1.0.0",
          parent_id: undefined
        }
      }
    ]);
    assert.equal(client.hasPendingEvents(), false);

    await client.close();
    await client.waitForFlush();
    assert.equal(requests.length, 1);
  });

  it("buffers below batch size, flushes on close, and ignores repeated close and waitForFlush", async (t) => {
    const requests = stubTransport(t);
    const config = createIsolatedConfig();
    const client = new TelemetryClient({
      api: "https://example.com",
      packageInfo: {
        name: "create-turbo",
        version: "1.0.0"
      },
      config,
      opts: {
        batchSize: 2
      }
    });

    const startEvent = client.trackCommandStatus({
      command: "test-command",
      status: "start"
    });

    assert.equal(requests.length, 0);
    assert.equal(client.hasPendingEvents(), true);

    await client.close();

    assert.equal(requests.length, 1);
    assert.equal(
      requests[0].url,
      "https://example.com/api/turborepo/v1/events"
    );
    assert.equal(requests[0].headers["x-turbo-telemetry-id"], config.id);
    assert.equal(requests[0].headers["x-turbo-session-id"].length > 0, true);
    assert.match(requests[0].headers["User-Agent"], /^create-turbo 1\.0\.0 /);
    assert.deepEqual(requests[0].json, [
      {
        package: {
          id: startEvent.id,
          key: "command:test-command",
          value: "start",
          package_name: "create-turbo",
          package_version: "1.0.0",
          parent_id: undefined
        }
      }
    ]);
    assert.equal(client.hasPendingEvents(), false);

    await client.close();
    await client.waitForFlush();
    assert.equal(requests.length, 1);
  });

  it("splits multiple batches with a consistent session id without duplicating events across repeated close", async (t) => {
    const requests = stubTransport(t);
    const config = createIsolatedConfig();
    const client = new TelemetryClient({
      api: "https://example.com",
      packageInfo: {
        name: "create-turbo",
        version: "1.0.0"
      },
      config,
      opts: {
        batchSize: 2
      }
    });

    const first = client.trackCommandStatus({
      command: "test-command",
      status: "start"
    });
    const second = client.trackCommandWarning("deprecated-flag");
    const third = client.trackCommandError("missing-file");
    assert.ok(second);
    assert.ok(third);

    assert.equal(requests.length, 1);
    assert.equal(client.hasPendingEvents(), true);

    await client.close();
    assert.equal(requests.length, 2);
    assert.equal(client.hasPendingEvents(), false);

    await client.close();
    assert.equal(requests.length, 2);

    assert.equal(
      requests[0].headers["x-turbo-session-id"],
      requests[1].headers["x-turbo-session-id"]
    );
    assert.deepEqual(
      requests.map((req) =>
        req.json.map(({ package: event }) => [event.id, event.key, event.value])
      ),
      [
        [
          [first.id, "command:test-command", "start"],
          [second.id, "warning", "deprecated-flag"]
        ],
        [[third.id, "error", "missing-file"]]
      ]
    );
  });

  it("does not duplicate sends when close is called concurrently while a flush is in flight", async (t) => {
    let resolveTransport: (() => void) | undefined;
    const requests = stubTransport(
      t,
      () =>
        new Promise<undefined>((resolve) => {
          resolveTransport = () => {
            resolve(undefined);
          };
        })
    );
    const config = createIsolatedConfig();
    const client = new TelemetryClient({
      api: "https://example.com",
      packageInfo: {
        name: "create-turbo",
        version: "1.0.0"
      },
      config,
      opts: {
        batchSize: 2
      }
    });

    client.trackCommandStatus({
      command: "test-command",
      status: "start"
    });

    let settled = false;
    const bothClosed = Promise.all([client.close(), client.close()]).then(
      () => {
        settled = true;
      }
    );

    assert.equal(requests.length, 1);
    assert.equal(client.hasPendingEvents(), false);

    await Promise.resolve();
    assert.equal(settled, false);

    assert.ok(resolveTransport);
    resolveTransport();
    await bothClosed;

    assert.equal(settled, true);
    assert.equal(requests.length, 1);
  });

  it("sends nothing when close is called with no tracked events", async (t) => {
    const requests = stubTransport(t);
    const config = createIsolatedConfig();
    const client = new TelemetryClient({
      api: "https://example.com",
      packageInfo: {
        name: "create-turbo",
        version: "1.0.0"
      },
      config
    });

    await client.close();
    await client.close();

    assert.equal(requests.length, 0);
  });

  it("swallows transport failures on close and does not resend on repeated close", async (t) => {
    const requests = stubTransport(t, () =>
      Promise.reject(new Error("transport unavailable"))
    );
    const config = createIsolatedConfig();
    const client = new TelemetryClient({
      api: "https://example.com",
      packageInfo: {
        name: "create-turbo",
        version: "1.0.0"
      },
      config,
      opts: {
        batchSize: 2
      }
    });

    client.trackCommandStatus({
      command: "test-command",
      status: "start"
    });

    await client.close();
    assert.equal(requests.length, 1);
    assert.equal(client.hasPendingEvents(), false);

    await client.close();
    assert.equal(requests.length, 1);
  });

  it("sends nothing when disabled by config even past batch size and on close", async (t) => {
    const requests = stubTransport(t);
    const config = createIsolatedConfig({ enabled: false });
    const client = new TelemetryClient({
      api: "https://example.com",
      packageInfo: {
        name: "create-turbo",
        version: "1.0.0"
      },
      config,
      opts: {
        batchSize: 2
      }
    });

    client.trackCommandStatus({ command: "test-command", status: "start" });
    client.trackCommandStatus({ command: "test-command", status: "middle" });
    client.trackCommandStatus({ command: "test-command", status: "end" });
    await client.close();
    await client.close();

    assert.equal(requests.length, 0);
    assert.equal(client.hasPendingEvents(), false);
  });

  for (const { label, envVar, value } of [
    { label: "DO_NOT_TRACK=1", envVar: "DO_NOT_TRACK", value: "1" },
    {
      label: "TURBO_TELEMETRY_DISABLED=true",
      envVar: "TURBO_TELEMETRY_DISABLED",
      value: "true"
    }
  ]) {
    it(`sends nothing when ${label} overrides an enabled config`, async (t) => {
      const requests = stubTransport(t);
      const config = createIsolatedConfig({ enabled: true });
      process.env[envVar] = value;

      const client = new TelemetryClient({
        api: "https://example.com",
        packageInfo: {
          name: "create-turbo",
          version: "1.0.0"
        },
        config,
        opts: {
          batchSize: 2
        }
      });

      client.trackCommandStatus({ command: "test-command", status: "start" });
      client.trackCommandStatus({ command: "test-command", status: "middle" });
      client.trackCommandStatus({ command: "test-command", status: "end" });
      await client.close();

      assert.equal(requests.length, 0);
      assert.equal(client.hasPendingEvents(), false);
    });
  }

  it("drops queued events without sending if disabled via config before close", async (t) => {
    const requests = stubTransport(t);
    const config = createIsolatedConfig({ enabled: true });
    const client = new TelemetryClient({
      api: "https://example.com",
      packageInfo: {
        name: "create-turbo",
        version: "1.0.0"
      },
      config,
      opts: {
        batchSize: 2
      }
    });

    client.trackCommandStatus({ command: "test-command", status: "start" });
    assert.equal(client.hasPendingEvents(), true);

    config.disable();
    await client.close();

    assert.equal(requests.length, 0);
    assert.equal(client.hasPendingEvents(), false);
  });

  it("drops queued events without sending if opted out via environment before close", async (t) => {
    const requests = stubTransport(t);
    const config = createIsolatedConfig({ enabled: true });
    const client = new TelemetryClient({
      api: "https://example.com",
      packageInfo: {
        name: "create-turbo",
        version: "1.0.0"
      },
      config,
      opts: {
        batchSize: 2
      }
    });

    client.trackCommandStatus({ command: "test-command", status: "start" });
    assert.equal(client.hasPendingEvents(), true);

    process.env.DO_NOT_TRACK = "1";
    await client.close();

    assert.equal(requests.length, 0);
    assert.equal(client.hasPendingEvents(), false);
  });

  describe("initTelemetry", () => {
    it("sends synthetic events using isolated temp config when enabled and does not duplicate on repeated close", async (t) => {
      const requests = stubTransport(t);
      const config = createIsolatedConfig({
        enabled: true,
        id: "isolated-config-id"
      });

      const { telemetry } = await initTelemetry<"create-turbo">({
        packageInfo: {
          name: "create-turbo",
          version: "1.0.0"
        }
      });

      assert.equal(telemetry instanceof CreateTurboTelemetry, true);
      const tracked = telemetry?.trackCommandStatus({
        command: "create",
        status: "start"
      });
      await telemetry?.close();
      await telemetry?.close();

      assert.equal(requests.length, 1);
      assert.equal(
        requests[0].url,
        "https://telemetry.vercel.com/api/turborepo/v1/events"
      );
      assert.equal(requests[0].headers["x-turbo-telemetry-id"], config.id);
      assert.deepEqual(requests[0].json, [
        {
          package: {
            id: tracked?.id,
            key: "command:create",
            value: "start",
            package_name: "create-turbo",
            package_version: "1.0.0",
            parent_id: undefined
          }
        }
      ]);
    });

    it("sends nothing when isolated temp config is disabled", async (t) => {
      const requests = stubTransport(t);
      createIsolatedConfig({ enabled: false });

      const { telemetry } = await initTelemetry<"create-turbo">({
        packageInfo: {
          name: "create-turbo",
          version: "1.0.0"
        }
      });

      assert.equal(telemetry instanceof CreateTurboTelemetry, true);
      telemetry?.trackCommandStatus({ command: "create", status: "start" });
      await telemetry?.close();

      assert.equal(requests.length, 0);
    });

    it("sends nothing when TURBO_TELEMETRY_DISABLED=1 overrides enabled temp config", async (t) => {
      const requests = stubTransport(t);
      createIsolatedConfig({ enabled: true });
      process.env.TURBO_TELEMETRY_DISABLED = "1";

      const { telemetry } = await initTelemetry<"create-turbo">({
        packageInfo: {
          name: "create-turbo",
          version: "1.0.0"
        }
      });

      assert.equal(telemetry instanceof CreateTurboTelemetry, true);
      telemetry?.trackCommandStatus({ command: "create", status: "start" });
      await telemetry?.close();

      assert.equal(requests.length, 0);
    });
  });

  describe("CreateTurboTelemetry", () => {
    it("does not send credential-bearing create-turbo option values", async (t) => {
      const requests = stubTransport(t);
      const config = createIsolatedConfig({ enabled: true });

      const client = new CreateTurboTelemetry({
        api: "https://example.com",
        packageInfo: {
          name: "create-turbo",
          version: "1.0.0"
        },
        config
      });

      client.trackOptionExample(
        "https://user:ghp_secret@github.com/acme/private?token=secret#secret"
      );
      client.trackOptionExample(
        "https://user:other_secret@example.com/private"
      );
      client.trackOptionExample("git@github.com:acme/private");
      client.trackOptionExamplePath("private/path/with-secret");

      await client.close();

      assert.equal(requests.length, 1);
      const payload = requests[0].json;
      assert.deepEqual(
        payload.map(({ package: event }) => [event.key, event.value]),
        [
          ["option:example", "github_url"],
          ["option:example", "other_url"],
          ["option:example", "official"],
          ["option:example_path", "provided"]
        ]
      );

      const serializedPayload = JSON.stringify(payload);
      assert.equal(serializedPayload.includes("ghp_secret"), false);
      assert.equal(serializedPayload.includes("other_secret"), false);
      assert.equal(serializedPayload.includes("git@github.com"), false);
      assert.equal(serializedPayload.includes("token=secret"), false);
      assert.equal(
        serializedPayload.includes("private/path/with-secret"),
        false
      );
    });

    it("classifies create-turbo example option values coarsely", () => {
      const config = createIsolatedConfig({ enabled: false });

      const client = new CreateTurboTelemetry({
        api: "https://example.com",
        packageInfo: {
          name: "create-turbo",
          version: "1.0.0"
        },
        config
      });

      assert.equal(client.trackOptionExample("default")?.value, "default");
      assert.equal(client.trackOptionExample("basic")?.value, "official");
      assert.equal(
        client.trackOptionExample("https://github.com/vercel/turborepo")?.value,
        "github_url"
      );
      assert.equal(
        client.trackOptionExample("https://example.com/template")?.value,
        "other_url"
      );
      assert.equal(
        client.trackOptionExamplePath("examples/basic")?.value,
        "provided"
      );
    });
  });
});
