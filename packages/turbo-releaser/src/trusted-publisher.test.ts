import assert from "node:assert/strict";
import { describe, it, mock } from "node:test";
import {
  verifyTrustedPublishers,
  type TrustedPublisherDependencies
} from "./trusted-publisher";

const env = {
  ACTIONS_ID_TOKEN_REQUEST_URL: "https://actions.example/token?api-version=2",
  ACTIONS_ID_TOKEN_REQUEST_TOKEN: "request-token"
};

type Answer = { status: number; body?: unknown } | Error;

// A GitHub token endpoint that works, and an npm that answers each package's
// token exchange with the next entry of its list (the last one repeats).
// Packages without a list are trusted.
function services(exchanges: Record<string, Array<Answer>> = {}) {
  const remaining = new Map(
    Object.entries(exchanges).map(([name, answers]) => [name, [...answers]])
  );
  const fetch = mock.fn<TrustedPublisherDependencies["fetch"]>(
    async (url, _init) => {
      let answer: Answer = { status: 201, body: { token: "npm-token" } };
      if (url.startsWith("https://actions.example/")) {
        answer = { status: 200, body: { value: "id-token" } };
      } else {
        const name = decodeURIComponent(url.split("/package/")[1]);
        const answers = remaining.get(name);
        if (answers) {
          answer =
            answers.length > 1 ? (answers.shift() as Answer) : answers[0];
        }
      }
      if (answer instanceof Error) {
        throw answer;
      }
      const { status, body } = answer;
      return { status, json: () => Promise.resolve(body) };
    }
  );
  const wait = mock.fn(async (_milliseconds: number) => undefined);
  return { env, fetch, wait };
}

const notFound: Answer = { status: 404, body: { message: "Not Found" } };

describe("verifyTrustedPublishers", () => {
  it("accepts packages that npm grants a publish token for", async () => {
    const dependencies = services();

    assert.equal(
      await verifyTrustedPublishers(["turbo", "@turbo/trace"], dependencies),
      "verified"
    );

    const [idToken, ...exchanges] = dependencies.fetch.mock.calls.map(
      ({ arguments: args }) => args
    );
    assert.equal(
      idToken[0],
      "https://actions.example/token?api-version=2&audience=npm%3Aregistry.npmjs.org"
    );
    assert.equal(idToken[1].headers.Authorization, "Bearer request-token");
    assert.deepEqual(
      exchanges.map(([url, init]) => [
        url,
        init.method,
        init.headers.Authorization
      ]),
      [
        [
          "https://registry.npmjs.org/-/npm/v1/oidc/token/exchange/package/turbo",
          "POST",
          "Bearer id-token"
        ],
        [
          "https://registry.npmjs.org/-/npm/v1/oidc/token/exchange/package/@turbo%2ftrace",
          "POST",
          "Bearer id-token"
        ]
      ]
    );
  });

  it("names every package that npm refuses a token for", async () => {
    const dependencies = services({
      "@turbo/trace": [notFound],
      "turbo-ignore": [{ status: 401 }]
    });

    await assert.rejects(
      verifyTrustedPublishers(
        ["@turbo/types", "@turbo/trace", "turbo-ignore", "turbo"],
        dependencies
      ),
      /trusted publisher of: @turbo\/trace \(HTTP 404\), turbo-ignore \(HTTP 401\)\. Nothing was published\. A package that is new must be published once by hand/
    );
    // Every package is asked about, so one run reports all that are missing.
    assert.equal(dependencies.fetch.mock.callCount(), 5);
    assert.equal(dependencies.wait.mock.callCount(), 0);
  });

  it("refuses a package whose answer carries no token", async () => {
    await assert.rejects(
      verifyTrustedPublishers(
        ["turbo"],
        services({ turbo: [{ status: 200, body: {} }] })
      ),
      /trusted publisher of: turbo \(no token in the response\)/
    );
  });

  it("asks again after a rate limit, a server error, and a network error", async () => {
    const dependencies = services({
      turbo: [
        { status: 429 },
        new Error("socket hang up"),
        { status: 201, body: { token: "npm-token" } }
      ],
      "@turbo/trace": [{ status: 503 }, notFound]
    });

    await assert.rejects(
      verifyTrustedPublishers(["turbo", "@turbo/trace"], dependencies),
      /trusted publisher of: @turbo\/trace \(HTTP 404\)\./
    );
    assert.equal(dependencies.wait.mock.callCount(), 3);
  });

  it("fails closed when npm keeps failing", async () => {
    const dependencies = services({ turbo: [{ status: 502 }] });

    await assert.rejects(
      verifyTrustedPublishers(["turbo", "@turbo/trace"], dependencies),
      /Unable to check the trusted publisher of turbo\. Nothing was published\./
    );
    // One identity token, then three attempts for the first package only.
    assert.equal(dependencies.fetch.mock.callCount(), 4);
  });

  it("fails when GitHub issues no identity token", async () => {
    const dependencies = services();
    dependencies.fetch.mock.mockImplementation(async () => ({
      status: 403,
      json: () => Promise.resolve({})
    }));

    await assert.rejects(
      verifyTrustedPublishers(["turbo"], dependencies),
      /Unable to request a GitHub Actions identity token \(status 403\)/
    );
    assert.equal(dependencies.fetch.mock.callCount(), 1);
  });

  it("checks nothing outside GitHub Actions", async () => {
    const dependencies = { ...services(), env: {} };

    assert.equal(
      await verifyTrustedPublishers(["turbo"], dependencies),
      "skipped"
    );
    assert.equal(dependencies.fetch.mock.callCount(), 0);
  });
});
