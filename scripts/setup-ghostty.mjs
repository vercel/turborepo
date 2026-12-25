#!/usr/bin/env node

import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  renameSync,
  rmSync
} from "node:fs";
import { join, resolve } from "node:path";

// Ghostty 1.1.0. Keep these pins in sync with libghostty-rs in Cargo.toml.
// https://release.files.ghostty.org/libghostty-vt/1.1.0/SHA256SUMS
const official = "https://release.files.ghostty.org/libghostty-vt/1.1.0";
const windows = new Map([
  [
    "x86_64-pc-windows-msvc",
    "60682358c929102311e06f73581359bbf2f14deeb6aa146ceb56d013755a2d7c"
  ],
  [
    "aarch64-pc-windows-msvc",
    "23186ef7ae9984d3a490f576694b24f8519144fefc88b4dc56192356e7e04d3e"
  ]
]);
// Ghostty doesn't publish Linux binaries. Hashes from ghostty-vt-rs-sys 0.4.0/prebuilt.rs.
const linux = new Map([
  [
    "x86_64-unknown-linux-gnu",
    "70ecd3fe163fc0c93d77cbf5de44cf787128c0f41e055551f96b3fcd32691678"
  ],
  [
    "x86_64-unknown-linux-musl",
    "416e374e591bef73025596f50d266daee8eb10afb6b5e9e792fb3f1512680aaf"
  ],
  [
    "aarch64-unknown-linux-gnu",
    "4662d08fee92b85f86a95879c67794e16798ec0f68b0c28653a49b22c2dbe28c"
  ],
  [
    "aarch64-unknown-linux-musl",
    "ade6978f3cec6c337134c37e5162f8894a6ddffbca48f768e128fd2fb53c761c"
  ]
]);

function artifact(target) {
  if (linux.has(target)) {
    const release =
      "https://github.com/nklmilojevic/ghostty-vt-rs/releases/download/ghostty-58deb5fb9250";
    return {
      url: `${release}/ghostty-vt-58deb5fb9250-${target}.tar.gz`,
      sha: linux.get(target),
      prefix: "."
    };
  }
  if (windows.has(target)) {
    const prefix = `ghostty-vt-1.1.0-${target.split("-")[0]}-windows-gnu`;
    return {
      url: `${official}/${prefix}.zip`,
      sha: windows.get(target),
      prefix
    };
  }
  if (target === "aarch64-apple-darwin" || target === "x86_64-apple-darwin") {
    return {
      url: `${official}/ghostty-vt-1.1.0.xcframework.zip`,
      sha: "b5f38b438b152a9814ecb17b97b8303e61a56533613034f4486af4395def236a",
      prefix: "ghostty-vt.xcframework/macos-arm64_x86_64"
    };
  }
  throw new Error(`No libghostty-vt prebuild for ${target}`);
}

function install(target) {
  const { url, sha, prefix } = artifact(target);
  const cache = resolve(import.meta.dirname, "../target/ghostty");
  const destination = join(cache, sha);
  const library = windows.has(target)
    ? "ghostty-vt-static.lib"
    : "libghostty-vt.a";
  const ready = (dir) =>
    existsSync(join(dir, "lib", library)) &&
    existsSync(join(dir, "include/ghostty/vt.h"));
  if (ready(destination)) return destination;

  mkdirSync(cache, { recursive: true });
  const tmp = mkdtempSync(join(cache, "download-"));
  try {
    const archive = join(tmp, "archive");
    execFileSync("curl", ["-fsSL", "--retry", "3", "-o", archive, url], {
      stdio: "inherit"
    });
    if (
      createHash("sha256").update(readFileSync(archive)).digest("hex") !== sha
    ) {
      throw new Error(`Checksum mismatch for ${url}`);
    }
    const unpacked = join(tmp, "unpacked");
    mkdirSync(unpacked);
    if (url.endsWith(".zip") && process.platform !== "win32") {
      execFileSync("unzip", ["-q", archive, "-d", unpacked]);
    } else {
      execFileSync("tar", ["-xf", archive, "-C", unpacked]);
    }
    const dir = join(unpacked, prefix);
    if (target.endsWith("-apple-darwin")) {
      mkdirSync(join(dir, "lib"));
      renameSync(join(dir, library), join(dir, "lib", library));
      renameSync(join(dir, "Headers"), join(dir, "include"));
    }
    if (!ready(dir)) throw new Error(`Missing library or headers in ${url}`);
    try {
      renameSync(dir, destination);
    } catch (error) {
      // A concurrent setup may have published the same verified archive first.
      if (!ready(destination)) throw error;
    }
    return destination;
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
}

const target =
  process.argv[2] ||
  execFileSync("rustc", ["-vV"], { encoding: "utf8" }).match(
    /^host: (\S+)/m
  )[1];
console.log(install(target));
