import { Readable, type Writable } from "node:stream";
import { pipeline } from "node:stream/promises";
import type { ReadableStream } from "node:stream/web";
import { createGunzip } from "node:zlib";
import { createWriteStream, mkdirSync, rmSync, cpSync } from "node:fs";
import { mkdtemp, rm } from "node:fs/promises";
import { dirname, resolve, relative, join, isAbsolute } from "node:path";
import { tmpdir } from "node:os";
import { execFileSync } from "node:child_process";
import { Parser, type ReadEntry, extract } from "tar";
import { ProxyAgent, type Dispatcher } from "undici";
import { error, warn } from "./logger";

const REQUEST_TIMEOUT = 10000;
const DOWNLOAD_TIMEOUT = 120000;

const GITHUB_API_HOSTS = new Set(["api.github.com", "codeload.github.com"]);

/**
 * Reads a GitHub personal access token from the environment.
 * GITHUB_TOKEN takes precedence over GH_TOKEN, matching the GitHub CLI convention.
 * Requires `repo` scope (classic PAT) or `contents:read` (fine-grained PAT).
 */
function getGitHubToken(): string | undefined {
  const token = (process.env.GITHUB_TOKEN || process.env.GH_TOKEN || "").trim();
  if (!token) return undefined;
  // eslint-disable-next-line no-control-regex -- Intentional: reject tokens containing control characters
  if (/[\r\n\u0000]/.test(token)) {
    warn("GITHUB_TOKEN/GH_TOKEN contains invalid characters, ignoring.");
    return undefined;
  }
  return token;
}

function getGitHubAuthHeaders(url: string): Record<string, string> {
  try {
    const { hostname } = new URL(url);
    if (!GITHUB_API_HOSTS.has(hostname)) {
      return {};
    }
  } catch {
    return {};
  }

  const token = getGitHubToken();
  if (!token) {
    return {};
  }

  return { Authorization: `Bearer ${token}` };
}

/**
 * Returns true when NO_PROXY / no_proxy says `parsedUrl` should be fetched
 * directly. Entries are comma or whitespace separated. `*` matches every host.
 * Any other entry matches its host and all of its subdomains, as in curl and
 * Go (a leading `.` or `*.` is ignored), and may be limited to one port with a
 * `:port` suffix. IPv6 entries may be bare (`::1`) or bracketed (`[::1]`,
 * `[::1]:8080`).
 */
function shouldBypassProxy(parsedUrl: URL): boolean {
  const noProxy = (process.env.no_proxy || process.env.NO_PROXY || "").trim();
  if (!noProxy) {
    return false;
  }

  // URL keeps the brackets around an IPv6 host; compare without them.
  const hostname = parsedUrl.hostname.toLowerCase().replace(/^\[(.*)\]$/, "$1");
  const port =
    parsedUrl.port || (parsedUrl.protocol === "https:" ? "443" : "80");

  return noProxy.split(/[\s,]+/).some((rawEntry) => {
    const entry = rawEntry.toLowerCase();
    if (entry === "*") {
      return true;
    }

    const portMatch = /^(?<host>[^:]+|\[[^\]]+\]):(?<port>\d+)$/.exec(entry);
    if (portMatch?.groups && portMatch.groups.port !== port) {
      return false;
    }

    const entryHost = (portMatch?.groups?.host ?? entry)
      .replace(/^\[(.*)\]$/, "$1")
      .replace(/^\*?\./, "");
    return (
      entryHost !== "" &&
      (hostname === entryHost || hostname.endsWith(`.${entryHost}`))
    );
  });
}

function getProxyForUrl(url: string): string | undefined {
  const parsedUrl = new URL(url);
  if (shouldBypassProxy(parsedUrl)) {
    return undefined;
  }
  const isHttps = parsedUrl.protocol === "https:";

  if (isHttps) {
    return (
      process.env.https_proxy ||
      process.env.HTTPS_PROXY ||
      process.env.http_proxy ||
      process.env.HTTP_PROXY
    );
  }
  return process.env.http_proxy || process.env.HTTP_PROXY;
}

let cachedProxyAgent: ProxyAgent | undefined;
let cachedProxyUrl: string | undefined;

function getProxyAgent(proxyUrl: string): ProxyAgent {
  if (cachedProxyAgent && cachedProxyUrl === proxyUrl) {
    return cachedProxyAgent;
  }
  cachedProxyUrl = proxyUrl;
  cachedProxyAgent = new ProxyAgent(proxyUrl);
  return cachedProxyAgent;
}

interface FetchInitWithDispatcher extends RequestInit {
  dispatcher?: Dispatcher;
}

function buildFetchInit(
  url: string,
  options: RequestInit = {}
): FetchInitWithDispatcher {
  const proxyUrl = getProxyForUrl(url);
  const dispatcher: Dispatcher | undefined = proxyUrl
    ? getProxyAgent(proxyUrl)
    : undefined;

  const authHeaders = getGitHubAuthHeaders(url);
  let headers: HeadersInit | undefined = options.headers;
  if (Object.keys(authHeaders).length > 0) {
    let existing: Record<string, string> | undefined;
    if (options.headers instanceof Headers) {
      existing = {};
      for (const [key, value] of options.headers as unknown as Iterable<
        [string, string]
      >) {
        existing[key] = value;
      }
    } else if (Array.isArray(options.headers)) {
      existing = {};
      for (const [key, value] of options.headers) {
        existing[key] = value;
      }
    } else {
      existing = options.headers as Record<string, string> | undefined;
    }
    headers = { ...authHeaders, ...existing };
  }

  return {
    ...options,
    headers,
    dispatcher
  };
}

async function fetchWithTimeout(
  url: string,
  options: RequestInit = {},
  timeoutMs: number = REQUEST_TIMEOUT
): Promise<Response> {
  const controller = new AbortController();
  const timeoutId = setTimeout(() => {
    controller.abort();
  }, timeoutMs);

  try {
    return await fetch(url, {
      ...buildFetchInit(url, options),
      signal: controller.signal
    });
  } finally {
    clearTimeout(timeoutId);
  }
}

export interface RepoInfo {
  username: string;
  name: string;
  branch: string;
  filePath: string;
}

export async function isUrlOk(url: string): Promise<boolean> {
  try {
    const res = await fetchWithTimeout(url, { method: "HEAD" });
    if (
      !res.ok &&
      getGitHubToken() &&
      (res.status === 401 || res.status === 403)
    ) {
      warn(
        `GitHub auth failed (HTTP ${res.status}). Check GITHUB_TOKEN/GH_TOKEN permissions.`
      );
    }
    return res.ok;
  } catch {
    return false;
  }
}

export async function getRepoInfo(
  url: URL,
  examplePath?: string
): Promise<RepoInfo | undefined> {
  const [, username, name, tree, sourceBranch, ...file] = url.pathname.split(
    "/"
  ) as Array<string | undefined>;
  const filePath = examplePath
    ? examplePath.replace(/^\//, "")
    : file.join("/");

  if (tree === undefined || (tree === "" && sourceBranch === undefined)) {
    try {
      const infoResponse = await fetchWithTimeout(
        `https://api.github.com/repos/${username}/${name}`
      );
      if (!infoResponse.ok) {
        return;
      }
      const info = (await infoResponse.json()) as { default_branch: string };
      return {
        username,
        name,
        branch: info.default_branch,
        filePath
      } as RepoInfo;
    } catch {
      return;
    }
  }

  const branch = examplePath
    ? `${sourceBranch}/${file.join("/")}`.replace(
        new RegExp(`/${filePath}|/$`),
        ""
      )
    : sourceBranch;

  if (username && name && branch && tree === "tree") {
    return { username, name, branch, filePath };
  }
}

export function hasRepo({
  username,
  name,
  branch,
  filePath
}: RepoInfo): Promise<boolean> {
  const contentsUrl = `https://api.github.com/repos/${username}/${name}/contents`;
  const packagePath = `${filePath ? `/${filePath}` : ""}/package.json`;

  return isUrlOk(`${contentsUrl + packagePath}?ref=${branch}`);
}

export function existsInRepo(nameOrUrl: string): Promise<boolean> {
  try {
    const url = new URL(nameOrUrl);
    return isUrlOk(url.href);
  } catch {
    return isUrlOk(
      `https://api.github.com/repos/vercel/turborepo/contents/examples/${encodeURIComponent(
        nameOrUrl
      )}`
    );
  }
}

export function isPathSafe(
  root: string,
  strippedPath: string,
  resolvedRoot?: string
): boolean {
  if (strippedPath.includes("\0")) {
    return false;
  }

  const normalizedPath = strippedPath.replace(/\\/g, "/");

  const unicodeNormalizedPath = normalizedPath.normalize("NFC");

  const rootPath = resolvedRoot ?? resolve(root);
  const destPath = resolve(rootPath, unicodeNormalizedPath);
  const relativePath = relative(rootPath, destPath);
  return !relativePath.startsWith("..") && resolve(destPath) === destPath;
}

export function isLinkEntry(entryType: string): boolean {
  return entryType === "SymbolicLink" || entryType === "Link";
}

export interface StreamingExtractOptions {
  url: string;
  root: string;
  strip: number;
  filter: (path: string, rootPath: string | null) => boolean;
}

export async function streamingExtract({
  url,
  root,
  strip,
  filter
}: StreamingExtractOptions) {
  const controller = new AbortController();
  const timeoutId = setTimeout(() => {
    controller.abort();
  }, DOWNLOAD_TIMEOUT);

  const writeStreams: Array<Writable> = [];

  const resolvedRoot = resolve(root);

  const createdDirs = new Set<string>();

  try {
    const response = await fetch(url, {
      ...buildFetchInit(url),
      signal: controller.signal
    });
    if (!response.ok || !response.body) {
      throw new Error(`Failed to download: ${response.status}`);
    }

    const body = Readable.fromWeb(response.body as ReadableStream);
    let rootPath: string | null = null;

    const fileWritePromises: Array<Promise<void>> = [];

    const parser = new Parser({
      filter: (p: string) => {
        if (rootPath === null) {
          const pathSegments = p.split("/");
          rootPath = pathSegments.length ? pathSegments[0] : null;
        }
        return filter(p, rootPath);
      },
      onReadEntry: (entry: ReadEntry) => {
        const pathParts = entry.path.split("/");
        const strippedPath = pathParts.slice(strip).join("/");

        if (!strippedPath) {
          entry.resume();
          return;
        }

        if (!isPathSafe(root, strippedPath, resolvedRoot)) {
          error(`Blocked path traversal attempt: ${entry.path}`);
          entry.resume();
          return;
        }

        if (entry.type && isLinkEntry(entry.type)) {
          warn(`Blocked symlink: ${entry.path}`);
          entry.resume();
          return;
        }

        const destPath = resolve(resolvedRoot, strippedPath);

        if (entry.type === "Directory") {
          if (!createdDirs.has(destPath)) {
            mkdirSync(destPath, { recursive: true });
            createdDirs.add(destPath);
          }
          entry.resume();
        } else if (entry.type === "File") {
          const dirPath = dirname(destPath);
          if (!createdDirs.has(dirPath)) {
            mkdirSync(dirPath, { recursive: true });
            createdDirs.add(dirPath);
          }
          const writeStream = createWriteStream(destPath);
          writeStreams.push(writeStream);

          fileWritePromises.push(
            new Promise<void>((resolvePromise, rejectPromise) => {
              writeStream.on("finish", resolvePromise);
              writeStream.on("error", rejectPromise);
            })
          );

          entry.pipe(writeStream);
        } else {
          entry.resume();
        }
      }
    });

    await pipeline(
      body,
      createGunzip(),
      parser as unknown as NodeJS.ReadWriteStream
    );

    await Promise.all(fileWritePromises);
  } finally {
    clearTimeout(timeoutId);
    for (const stream of writeStreams) {
      stream.destroy();
    }
  }
}

export async function downloadAndExtractRepo(
  root: string,
  { username, name, branch, filePath }: RepoInfo
) {
  const url = `https://codeload.github.com/${username}/${name}/tar.gz/${branch}`;

  const controller = new AbortController();
  const timeoutId = setTimeout(() => {
    controller.abort();
  }, DOWNLOAD_TIMEOUT);

  try {
    const response = await fetch(url, {
      ...buildFetchInit(url),
      signal: controller.signal
    });
    if (!response.ok || !response.body) {
      throw new Error(`Failed to download: ${response.status}`);
    }

    const tempDir = await mkdtemp(join(tmpdir(), "turbo-download-"));
    const tempFile = join(tempDir, "archive.tar.gz");

    try {
      await pipeline(
        Readable.fromWeb(response.body as ReadableStream),
        createWriteStream(tempFile, { flags: "wx" })
      );

      let rootPath: string | null = null;
      await extract({
        file: tempFile,
        cwd: root,
        strip: filePath ? filePath.split("/").length + 1 : 1,
        filter: (p: string) => {
          if (rootPath === null) {
            const pathSegments = p.split("/");
            rootPath = pathSegments.length ? pathSegments[0] : null;
          }
          return p.startsWith(`${rootPath}${filePath ? `/${filePath}/` : "/"}`);
        }
      });
    } finally {
      await rm(tempDir, { recursive: true, force: true });
    }
  } finally {
    clearTimeout(timeoutId);
  }
}

/**
 * Validates that a path is safe to use as a git CLI argument.
 * Prevents argument injection by rejecting paths that:
 * - Are empty or not a string
 * - Contain NUL bytes (could truncate the argument)
 * - Start with "-" (could be interpreted as a git option)
 * - Are not absolute filesystem paths (helps ensure they cannot be mistaken
 *   for URLs or additional git options like "--upload-pack")
 */
function assertSafeGitArgument(value: string, description: string): void {
  if (
    !value ||
    typeof value !== "string" ||
    value.includes("\0") ||
    value.includes("\n") ||
    value.startsWith("-") ||
    !isAbsolute(value)
  ) {
    throw new Error(
      `Invalid ${description}: path must be an absolute, non-empty string without NUL or newline characters and cannot start with "-"`
    );
  }
}

function formatError(error: unknown): string {
  if (error && typeof error === "object" && "stderr" in error) {
    const { stderr } = error as { stderr?: unknown };
    if (typeof stderr === "string" || Buffer.isBuffer(stderr)) {
      const output = stderr.toString().trim();
      if (output) {
        return output;
      }
    }
  }

  return error instanceof Error ? error.message : String(error);
}

function runGit(args: Array<string>, cwd?: string): void {
  try {
    execFileSync("git", args, { cwd, stdio: "pipe" });
  } catch (error) {
    throw new Error(`\`git ${args[0]}\` failed:\n${formatError(error)}`);
  }
}

function cleanupCloneDirectory(tempDir: string): void {
  try {
    rmSync(tempDir, {
      recursive: true,
      force: true,
      maxRetries: 5,
      retryDelay: 100
    });
  } catch (error) {
    warn(
      `Unable to remove temporary directory ${tempDir}:\n${formatError(error)}`
    );
  }
}

export async function downloadAndExtractExample(root: string, name: string) {
  if (!name || !/^[a-zA-Z0-9_-]+$/.test(name)) {
    throw new Error(`Invalid example name: ${name}`);
  }

  const normalizedRoot = resolve(root);
  assertSafeGitArgument(normalizedRoot, "project root");

  const tempDir = join(normalizedRoot, ".turbo-clone-temp");
  assertSafeGitArgument(tempDir, "temporary directory");

  try {
    runGit([
      "clone",
      "--filter=blob:none",
      "--no-checkout",
      "--depth",
      "1",
      "--sparse",
      "https://github.com/vercel/turborepo.git",
      tempDir
    ]);

    runGit(["sparse-checkout", "set", `examples/${name}`], tempDir);

    runGit(["checkout"], tempDir);

    const examplePath = join(tempDir, "examples", name);
    cpSync(examplePath, normalizedRoot, { recursive: true });
  } catch (gitError) {
    warn(
      `Git download failed:\n${formatError(gitError)}\n` +
        "Falling back to downloading the example via tarball."
    );
    cleanupCloneDirectory(tempDir);

    await streamingExtract({
      url: "https://codeload.github.com/vercel/turborepo/tar.gz/main",
      root: normalizedRoot,
      strip: 3,
      filter: (p: string, rootPath: string | null) => {
        return p.startsWith(`${rootPath}/examples/${name}/`);
      }
    });

    return;
  }

  cleanupCloneDirectory(tempDir);
}
