// Run with: node --test scripts/

import assert from "node:assert/strict";
import test from "node:test";

import { assetName, assetUrl, mergeManifest, platforms } from "./generate-latest-json.mjs";

const mac = { signature: "mac-sig", url: "https://example.test/mac.tar.gz" };
const win = { signature: "win-sig", url: "https://example.test/setup.exe" };

test("a release asset is named with dots where the file has spaces", () => {
  assert.equal(assetName("Claude Memory Manager.app.tar.gz"), "Claude.Memory.Manager.app.tar.gz");
  assert.equal(
    assetUrl("0.4.24", "C:\\build\\Claude Memory Manager_0.4.24_x64-setup.exe".replaceAll("\\", "/")),
    "https://github.com/byronfichardt/claude-memory-manager/releases/download/v0.4.24/Claude.Memory.Manager_0.4.24_x64-setup.exe",
  );
});

test("the Windows build is the NSIS installer for that version", () => {
  const windows = platforms("0.4.24").find((p) => p.key === "windows-x86_64");
  assert.equal(windows.bundleDir, "nsis");
  assert.equal(windows.file, "Claude Memory Manager_0.4.24_x64-setup.exe");
});

test("a second computer adds its platform to the same release", () => {
  const manifest = mergeManifest({
    version: "0.4.24",
    notes: "",
    pubDate: "2026-12-01T00:00:00Z",
    existing: { version: "0.4.24", notes: "Windows support.", platforms: { "darwin-aarch64": mac } },
    built: { "windows-x86_64": win },
  });
  assert.deepEqual(manifest.platforms, { "darwin-aarch64": mac, "windows-x86_64": win });
  assert.equal(manifest.notes, "Windows support.");
  assert.equal(manifest.pub_date, "2026-12-01T00:00:00Z");
});

test("entries from an older release are not carried over", () => {
  const manifest = mergeManifest({
    version: "0.4.24",
    notes: "New.",
    pubDate: "2026-12-01T00:00:00Z",
    existing: { version: "0.4.23", notes: "Old.", platforms: { "darwin-aarch64": mac } },
    built: { "windows-x86_64": win },
  });
  assert.deepEqual(manifest.platforms, { "windows-x86_64": win });
  assert.equal(manifest.notes, "New.");
});

test("a rebuilt platform replaces its earlier entry", () => {
  const rebuilt = { signature: "win-sig-2", url: win.url };
  const manifest = mergeManifest({
    version: "0.4.24",
    notes: "",
    pubDate: "2026-12-01T00:00:00Z",
    existing: { version: "0.4.24", notes: "", platforms: { "windows-x86_64": win } },
    built: { "windows-x86_64": rebuilt },
  });
  assert.deepEqual(manifest.platforms, { "windows-x86_64": rebuilt });
});
