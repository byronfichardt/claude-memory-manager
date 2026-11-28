#!/usr/bin/env node
// Generate the `latest.json` manifest the Tauri updater reads.
//
// Run it after `npm run tauri:build` with TAURI_SIGNING_PRIVATE_KEY set, which
// leaves these signed updater artifacts under src-tauri/target/:
//
//   macOS    [<target>/]release/bundle/macos/Claude Memory Manager.app.tar.gz  (+ .sig)
//   Windows  [<target>/]release/bundle/nsis/Claude Memory Manager_<version>_x64-setup.exe  (+ .sig)
//
// One release has ONE latest.json covering every platform, but the macOS and
// Windows builds are made on different computers. So when a latest.json for
// the same version is already there, the platforms it lists are kept and this
// computer's build is added to it: run the script on the first computer, carry
// latest.json to the second (commit it, or copy it), and run it again there.
//
// Usage:
//   node scripts/generate-latest-json.mjs <version> [release-notes]
// Example:
//   node scripts/generate-latest-json.mjs 0.4.24 "Windows support."

import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { basename, join } from "node:path";
import { fileURLToPath } from "node:url";

const REPO = "byronfichardt/claude-memory-manager";
const PRODUCT = "Claude Memory Manager";
const ROOT = join(fileURLToPath(import.meta.url), "..", "..");
const TARGET_DIR = join(ROOT, "src-tauri", "target");
const MANIFEST = join(ROOT, "latest.json");

/** Updater platform key -> where its build lands and what the file is called. */
export function platforms(version) {
  return [
    {
      key: "darwin-aarch64",
      rustTarget: "aarch64-apple-darwin",
      host: { platform: "darwin", arch: "arm64" },
      bundleDir: "macos",
      file: `${PRODUCT}.app.tar.gz`,
    },
    {
      key: "darwin-x86_64",
      rustTarget: "x86_64-apple-darwin",
      host: { platform: "darwin", arch: "x64" },
      bundleDir: "macos",
      file: `${PRODUCT}.app.tar.gz`,
    },
    {
      key: "windows-x86_64",
      rustTarget: "x86_64-pc-windows-msvc",
      host: { platform: "win32", arch: "x64" },
      bundleDir: "nsis",
      file: `${PRODUCT}_${version}_x64-setup.exe`,
    },
  ];
}

/** GitHub stores a release asset under its file name with spaces turned into dots. */
export function assetName(file) {
  return basename(file).replaceAll(" ", ".");
}

export function assetUrl(version, file) {
  return `https://github.com/${REPO}/releases/download/v${version}/${assetName(file)}`;
}

/**
 * The build for one platform, or null when this computer has none. A build
 * made with `--target` sits under the target's own folder; one made without
 * belongs to the computer it was made on.
 */
function findBundle(platform, host) {
  const candidates = [join(TARGET_DIR, platform.rustTarget, "release", "bundle", platform.bundleDir, platform.file)];
  if (platform.host.platform === host.platform && platform.host.arch === host.arch) {
    candidates.push(join(TARGET_DIR, "release", "bundle", platform.bundleDir, platform.file));
  }
  return candidates.find((path) => existsSync(path)) ?? null;
}

/**
 * Combine this computer's builds with the entries already published for the
 * same version. Entries for another version are dropped: they point at files
 * of a different release.
 */
export function mergeManifest({ version, notes, pubDate, existing, built }) {
  const sameRelease = existing?.version === version;
  return {
    version,
    notes: notes || (sameRelease ? existing.notes : "") || "",
    pub_date: pubDate,
    platforms: { ...(sameRelease ? existing.platforms : {}), ...built },
  };
}

function main() {
  const [version, notes = ""] = process.argv.slice(2);
  if (!version || !/^\d+\.\d+\.\d+/.test(version)) {
    console.error("usage: node scripts/generate-latest-json.mjs <version> [release-notes]   e.g. 0.4.24");
    process.exit(1);
  }

  const host = { platform: process.platform, arch: process.arch };
  const built = {};
  for (const platform of platforms(version)) {
    const bundle = findBundle(platform, host);
    if (!bundle) continue;
    const sig = `${bundle}.sig`;
    if (!existsSync(sig)) {
      console.error(`error: ${bundle} has no .sig next to it. Was TAURI_SIGNING_PRIVATE_KEY set during the build?`);
      process.exit(1);
    }
    built[platform.key] = {
      signature: readFileSync(sig, "utf8").trim(),
      url: assetUrl(version, bundle),
    };
    console.error(`${platform.key}: ${bundle}`);
  }

  if (Object.keys(built).length === 0) {
    console.error(`error: no signed build for v${version} under ${TARGET_DIR}. Did 'npm run tauri:build' run for this version?`);
    process.exit(1);
  }

  let existing = null;
  if (existsSync(MANIFEST)) {
    try {
      existing = JSON.parse(readFileSync(MANIFEST, "utf8"));
    } catch {
      console.error("warn: the existing latest.json is not valid JSON; starting afresh");
    }
  }

  const manifest = mergeManifest({
    version,
    notes,
    pubDate: new Date().toISOString().replace(/\.\d{3}Z$/, "Z"),
    existing,
    built,
  });
  writeFileSync(MANIFEST, JSON.stringify(manifest, null, 2) + "\n");

  const listed = Object.keys(manifest.platforms);
  console.error(`wrote latest.json for v${version}: ${listed.join(", ")}`);
  const missing = ["darwin-aarch64", "windows-x86_64"].filter((key) => !listed.includes(key));
  if (missing.length > 0) {
    console.error(
      `note: no ${missing.join(" or ")} build in it. The app on that platform reports an error when it ` +
        "checks for updates until its build is added: run this script again on that computer with this latest.json in place.",
    );
  }
}

// Run only when started as a script, not when imported by the tests.
if (process.argv[1] && basename(process.argv[1]) === basename(fileURLToPath(import.meta.url))) {
  main();
}
