import { setTimeout } from "node:timers/promises";
import { NPM_REGISTRY } from "./npm";

const MAX_ATTEMPTS = 3;

interface TrustedPublisherResponse {
  status: number;
  json: () => Promise<unknown>;
}

export interface TrustedPublisherDependencies {
  env: Record<string, string | undefined>;
  fetch: (
    url: string,
    init: { method: "GET" | "POST"; headers: Record<string, string> }
  ) => Promise<TrustedPublisherResponse>;
  wait: (milliseconds: number) => Promise<unknown>;
}

const defaultDependencies: TrustedPublisherDependencies = {
  env: process.env,
  fetch: (url, init) => fetch(url, init),
  wait: setTimeout
};

// Asks npm, for every package, for the publish token that `npm publish` will
// ask for, and throws unless npm grants all of them.
//
// npm grants a token only to a workflow that the package lists as its trusted
// publisher. A package that is new on npm, or that has no trusted publisher
// yet, would otherwise stop the release at its own publish, after the
// packages before it are already on npm. The tokens are short-lived and are
// discarded here.
//
// Outside GitHub Actions there is no identity to check, so nothing is
// verified and `npm publish` uses whatever credentials npm is configured with.
export async function verifyTrustedPublishers(
  packageNames: Array<string>,
  dependencies: TrustedPublisherDependencies = defaultDependencies
): Promise<"verified" | "skipped"> {
  const requestUrl = dependencies.env.ACTIONS_ID_TOKEN_REQUEST_URL;
  const requestToken = dependencies.env.ACTIONS_ID_TOKEN_REQUEST_TOKEN;
  if (!requestUrl || !requestToken) {
    console.log(
      "No GitHub Actions identity token is available. Skipping the trusted publisher check."
    );
    return "skipped";
  }

  const idToken = await requestIdToken(requestUrl, requestToken, dependencies);

  const rejected: Array<string> = [];
  for (const packageName of packageNames) {
    const response = await requestWithRetries(
      `the trusted publisher of ${packageName}`,
      // The same request npm makes: the scope separator is the only
      // character of a package name that needs escaping.
      `${NPM_REGISTRY}/-/npm/v1/oidc/token/exchange/package/${packageName.replace("/", "%2f")}`,
      { method: "POST", headers: { Authorization: `Bearer ${idToken}` } },
      dependencies
    );
    if (response.status < 200 || response.status >= 300) {
      rejected.push(`${packageName} (HTTP ${response.status})`);
      continue;
    }
    const body = await response.json().catch(() => undefined);
    const token =
      body && typeof body === "object" ? Reflect.get(body, "token") : undefined;
    if (typeof token !== "string" || token.length === 0) {
      rejected.push(`${packageName} (no token in the response)`);
    }
  }

  if (rejected.length > 0) {
    throw new Error(
      `npm does not accept this workflow as a trusted publisher of: ${rejected.join(", ")}. Nothing was published. A package that is new must be published once by hand. Then add this repository and workflow file as the package's trusted publisher in its settings on npmjs.com, and re-run this job.`
    );
  }

  console.log(
    `npm accepts this workflow as a trusted publisher of all ${packageNames.length} packages.`
  );
  return "verified";
}

async function requestIdToken(
  requestUrl: string,
  requestToken: string,
  dependencies: TrustedPublisherDependencies
) {
  const url = new URL(requestUrl);
  url.searchParams.append("audience", `npm:${new URL(NPM_REGISTRY).hostname}`);
  const response = await requestWithRetries(
    "a GitHub Actions identity token",
    url.href,
    {
      method: "GET",
      headers: {
        Accept: "application/json",
        Authorization: `Bearer ${requestToken}`
      }
    },
    dependencies
  );
  const body =
    response.status >= 200 && response.status < 300
      ? await response.json().catch(() => undefined)
      : undefined;
  const value =
    body && typeof body === "object" ? Reflect.get(body, "value") : undefined;
  if (typeof value !== "string" || value.length === 0) {
    throw new Error(
      `Unable to request a GitHub Actions identity token (status ${response.status}). Nothing was published.`
    );
  }
  return value;
}

// Returns the first response that is an answer. A network error, a rate
// limit, and a server error are not answers: they are tried again, and the
// check fails closed when they persist, while npm is still untouched.
async function requestWithRetries(
  what: string,
  url: string,
  init: { method: "GET" | "POST"; headers: Record<string, string> },
  dependencies: TrustedPublisherDependencies
): Promise<TrustedPublisherResponse> {
  let lastFailure: unknown;
  for (let attempt = 1; attempt <= MAX_ATTEMPTS; attempt += 1) {
    if (attempt > 1) {
      await dependencies.wait((attempt - 1) * 2000);
    }
    try {
      const response = await dependencies.fetch(url, init);
      if (response.status !== 429 && response.status < 500) {
        return response;
      }
      lastFailure = new Error(`HTTP ${response.status}`);
    } catch (error) {
      lastFailure = error;
    }
  }
  throw new Error(`Unable to check ${what}. Nothing was published.`, {
    cause: lastFailure
  });
}
