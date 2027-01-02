import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { afterEach, describe, it, mock } from "node:test";
import {
  NPM_OUTPUT_BUFFER_BYTES,
  publishWithRetries,
  type NpmSpawn
} from "./npm";

const EXPECTED_NPM_REGISTRY = "https://registry.npmjs.org";

const tempDirectories: Array<string> = [];

afterEach(async () => {
  await Promise.all(
    tempDirectories
      .splice(0)
      .map((directory) => rm(directory, { recursive: true, force: true }))
  );
});

async function createTarball() {
  const directory = await mkdtemp(path.join(tmpdir(), "turbo-releaser-npm-"));
  tempDirectories.push(directory);
  const contents = new TextEncoder().encode("release artifact");
  const tarball = path.join(directory, "package.tgz");
  await writeFile(tarball, contents);
  return {
    tarball,
    integrity: `sha512-${createHash("sha512").update(contents).digest("base64")}`
  };
}

interface RecordedNpmCall {
  args: Array<string>;
}

function createFakeNpmTransport(
  handler: (args: Array<string>) => ReturnType<NpmSpawn>
) {
  const calls: Array<RecordedNpmCall> = [];
  const spawn: NpmSpawn = (command, args, options) => {
    assert.equal(command, "npm");
    assert.deepEqual(options, {
      encoding: "utf8",
      maxBuffer: NPM_OUTPUT_BUFFER_BYTES
    });
    calls.push({ args: [...args] });
    return handler(args);
  };
  return {
    spawn,
    calls,
    views: () => calls.filter(({ args }) => args[0] === "view"),
    publishes: () => calls.filter(({ args }) => args[0] === "publish")
  };
}

const missing = {
  status: 1,
  stdout: "",
  stderr: "npm error code E404"
};

function registryMetadata(
  integrity: string,
  tagVersion = "1.0.0",
  npmTag = "latest",
  includeProvenance = true
) {
  return JSON.stringify({
    "dist.integrity": integrity,
    ...(includeProvenance
      ? {
          "dist.attestations": {
            provenance: { predicateType: "https://slsa.dev/provenance/v1" }
          }
        }
      : {}),
    [`dist-tags.${npmTag}`]: tagVersion
  });
}

describe("publishWithRetries", () => {
  it("publishes a missing package with exact registry, tag, and access arguments", async () => {
    const { tarball } = await createTarball();
    const scopedTransport = createFakeNpmTransport((args) =>
      args[0] === "view"
        ? missing
        : { status: 0, stdout: "published", stderr: "" }
    );

    await publishWithRetries({
      packageName: "@turbo/darwin-64",
      version: "1.0.0",
      tarball,
      npmTag: "canary",
      accessPublic: true,
      dependencies: {
        spawn: scopedTransport.spawn,
        wait: async () => undefined
      }
    });

    assert.deepEqual(
      scopedTransport.calls.map(({ args }) => args),
      [
        [
          "view",
          "@turbo/darwin-64@1.0.0",
          "dist.integrity",
          "dist.attestations",
          "dist-tags.canary",
          "--json",
          "--registry",
          EXPECTED_NPM_REGISTRY
        ],
        [
          "publish",
          "-ddd",
          "--registry",
          EXPECTED_NPM_REGISTRY,
          "--tag",
          "canary",
          tarball,
          "--access",
          "public"
        ]
      ]
    );

    const unscopedTransport = createFakeNpmTransport((args) =>
      args[0] === "view"
        ? missing
        : { status: 0, stdout: "published", stderr: "" }
    );

    await publishWithRetries({
      packageName: "turbo",
      version: "1.0.0",
      tarball,
      npmTag: "latest",
      dependencies: {
        spawn: unscopedTransport.spawn,
        wait: async () => undefined
      }
    });

    assert.deepEqual(
      unscopedTransport.calls.map(({ args }) => args),
      [
        [
          "view",
          "turbo@1.0.0",
          "dist.integrity",
          "dist.attestations",
          "dist-tags.latest",
          "--json",
          "--registry",
          EXPECTED_NPM_REGISTRY
        ],
        [
          "publish",
          "-ddd",
          "--registry",
          EXPECTED_NPM_REGISTRY,
          "--tag",
          "latest",
          tarball
        ]
      ]
    );
  });

  it("skips an existing package with matching integrity without publishing", async () => {
    const { tarball, integrity } = await createTarball();
    const mismatchedIntegrity = `sha512-${createHash("sha512").update("different").digest("base64")}`;
    const transport = createFakeNpmTransport(() => ({
      status: 0,
      stdout: registryMetadata(`${mismatchedIntegrity} ${integrity}`),
      stderr: ""
    }));

    await publishWithRetries({
      packageName: "turbo",
      version: "1.0.0",
      tarball,
      npmTag: "latest",
      dependencies: { spawn: transport.spawn, wait: async () => undefined }
    });

    assert.equal(transport.views().length, 1);
    assert.equal(transport.publishes().length, 0);
  });

  it("fails closed without publishing when the registry lookup fails", async () => {
    const { tarball } = await createTarball();
    const transport = createFakeNpmTransport(() => ({
      status: 1,
      stdout: "",
      stderr: "npm error code E401"
    }));

    await assert.rejects(
      publishWithRetries({
        packageName: "turbo",
        version: "1.0.0",
        tarball,
        npmTag: "latest",
        dependencies: { spawn: transport.spawn, wait: async () => undefined }
      }),
      /Unable to check whether turbo@1\.0\.0 exists/
    );
    assert.equal(transport.views().length, 1);
    assert.equal(transport.publishes().length, 0);
  });

  it("refuses existing packages with mismatched contents, wrong tag, missing provenance, or malformed metadata without publishing", async () => {
    const { tarball, integrity } = await createTarball();
    const differentIntegrity = `sha512-${createHash("sha512").update("different").digest("base64")}`;
    const cases: ReadonlyArray<{ stdout: string; error: RegExp }> = [
      {
        stdout: registryMetadata(differentIntegrity),
        error: /different contents/
      },
      {
        stdout: registryMetadata(integrity, "0.9.0"),
        error: /npm tag latest points to 0\.9\.0/
      },
      {
        stdout: registryMetadata(integrity, "1.0.0", "latest", false),
        error: /no provenance attestation/
      },
      {
        stdout: registryMetadata("sha1-AAAAAAAAAAAAAAAAAAAAAAAAAAA="),
        error: /unsupported integrity metadata/
      },
      {
        stdout: "not-json",
        error: /invalid metadata/
      }
    ];

    for (const { stdout, error } of cases) {
      const transport = createFakeNpmTransport(() => ({
        status: 0,
        stdout,
        stderr: ""
      }));

      await assert.rejects(
        publishWithRetries({
          packageName: "turbo",
          version: "1.0.0",
          tarball,
          npmTag: "latest",
          dependencies: { spawn: transport.spawn, wait: async () => undefined }
        }),
        error
      );
      assert.equal(transport.views().length, 1);
      assert.equal(transport.publishes().length, 0);
    }
  });

  it("accepts a package committed before npm reported failure", async () => {
    const { tarball, integrity } = await createTarball();
    let lookupCount = 0;
    const transport = createFakeNpmTransport((args) => {
      if (args[0] === "publish") {
        return { status: 1, stdout: "", stderr: "socket closed" };
      }
      lookupCount += 1;
      return lookupCount === 1
        ? missing
        : {
            status: 0,
            stdout: registryMetadata(integrity),
            stderr: ""
          };
    });

    await publishWithRetries({
      packageName: "turbo",
      version: "1.0.0",
      tarball,
      npmTag: "latest",
      dependencies: { spawn: transport.spawn, wait: async () => undefined }
    });

    assert.equal(transport.publishes().length, 1);
    assert.equal(transport.views().length, 2);
  });

  it("retries transient lookups while reconciling a failed publish", async () => {
    const { tarball, integrity } = await createTarball();
    let lookupCount = 0;
    const transport = createFakeNpmTransport((args) => {
      if (args[0] === "publish") {
        return { status: 1, stdout: "", stderr: "socket closed" };
      }
      lookupCount += 1;
      if (lookupCount === 1) {
        return missing;
      }
      if (lookupCount === 2) {
        return { status: 1, stdout: "", stderr: "npm error code E500" };
      }
      return {
        status: 0,
        stdout: registryMetadata(integrity),
        stderr: ""
      };
    });
    const wait = mock.fn((_milliseconds: number) => Promise.resolve());

    await publishWithRetries({
      packageName: "turbo",
      version: "1.0.0",
      tarball,
      npmTag: "latest",
      dependencies: { spawn: transport.spawn, wait }
    });

    assert.equal(transport.publishes().length, 1);
    assert.deepEqual(
      wait.mock.calls.map(({ arguments: args }) => args[0]),
      [2000]
    );
  });

  it("fails closed without retrying publish when reconciliation lookups keep failing", async () => {
    const { tarball } = await createTarball();
    let lookupCount = 0;
    const transport = createFakeNpmTransport((args) => {
      if (args[0] === "publish") {
        return { status: 1, stdout: "", stderr: "socket closed" };
      }
      lookupCount += 1;
      return lookupCount === 1
        ? missing
        : { status: 1, stdout: "", stderr: "npm error code E500" };
    });
    const wait = mock.fn((_milliseconds: number) => Promise.resolve());

    await assert.rejects(
      publishWithRetries({
        packageName: "turbo",
        version: "1.0.0",
        tarball,
        npmTag: "latest",
        dependencies: { spawn: transport.spawn, wait }
      }),
      /Unable to reconcile failed publish for turbo@1\.0\.0/
    );

    assert.equal(transport.publishes().length, 1);
    assert.deepEqual(
      wait.mock.calls.map(({ arguments: args }) => args[0]),
      [2000, 4000]
    );
  });

  it("does not retry non-provenance publish failures when the package stays missing", async () => {
    const { tarball } = await createTarball();
    const transport = createFakeNpmTransport((args) =>
      args[0] === "view"
        ? missing
        : { status: 1, stdout: "", stderr: "npm error code E403" }
    );

    await assert.rejects(
      publishWithRetries({
        packageName: "turbo",
        version: "1.0.0",
        tarball,
        npmTag: "latest",
        dependencies: { spawn: transport.spawn, wait: async () => undefined }
      }),
      /npm publish failed for turbo@1\.0\.0 with status 1/
    );

    assert.equal(transport.publishes().length, 1);
  });

  it("retries provenance failures when the package is still missing and stops after max attempts", async () => {
    const { tarball } = await createTarball();
    let publishAttempts = 0;
    const recoveringTransport = createFakeNpmTransport((args) => {
      if (args[0] === "view") {
        return missing;
      }
      publishAttempts += 1;
      return {
        status: publishAttempts < 3 ? 1 : 0,
        stdout: "",
        stderr: publishAttempts < 3 ? "TLOG_CREATE_ENTRY_ERROR" : "published"
      };
    });
    const recoverWait = mock.fn((_milliseconds: number) => Promise.resolve());

    await publishWithRetries({
      packageName: "turbo",
      version: "1.0.0",
      tarball,
      npmTag: "latest",
      dependencies: { spawn: recoveringTransport.spawn, wait: recoverWait }
    });

    assert.equal(recoveringTransport.publishes().length, 3);
    assert.deepEqual(
      recoverWait.mock.calls.map(({ arguments: args }) => args[0]),
      [2000, 4000, 10_000, 2000, 4000, 20_000]
    );

    const failingTransport = createFakeNpmTransport((args) =>
      args[0] === "view"
        ? missing
        : { status: 1, stdout: "", stderr: "error creating tlog entry" }
    );
    const failWait = mock.fn((_milliseconds: number) => Promise.resolve());

    await assert.rejects(
      publishWithRetries({
        packageName: "turbo",
        version: "1.0.0",
        tarball,
        npmTag: "latest",
        dependencies: { spawn: failingTransport.spawn, wait: failWait }
      }),
      /npm publish failed for turbo@1\.0\.0 with status 1/
    );

    assert.equal(failingTransport.publishes().length, 3);
    assert.deepEqual(
      failWait.mock.calls.map(({ arguments: args }) => args[0]),
      [2000, 4000, 10_000, 2000, 4000, 20_000, 2000, 4000]
    );
  });
});
