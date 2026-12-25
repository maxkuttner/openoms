// The product is written "OpenOMS" wherever a person reads it: the web app,
// the docs site, the installer, the files `oms init` writes. Lowercase
// "openoms" stays only where it is an address or a key (domain, repo, image,
// Compose project and volumes, login client id, package names), because
// renaming those would break links or existing installs.
import { test } from "node:test";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";

const ROOT = new URL("../../", import.meta.url).pathname;

// Design notes and plans record history; they keep the spelling of their day.
// This file names the wrong spellings on purpose.
const SKIP = [":!docs/superpowers", ":!graft", ":!**/package-lock.json", ":!docs-site/test/product-name.test.mjs"];

// Names that are addresses or keys, removed from a line before it is checked.
const IDENTIFIERS = [
  /https?:\/\/\S+/g,
  /\S*openoms\.dev\S*/g,
  /maxkuttner\/openoms[\w./-]*/g,
  /ghcr\.io\/\S+/g,
  /\bopenoms:\S+/g, // image tags, openoms:ci
  /\bopenoms[_-][\w-]+/g, // volumes, package names, openoms-dev
  /urn:openoms:\w+/g,
  /^name: openoms$/g, // Compose project name
  /client_id = "openoms"/g,
  /\b(mkdir|cd) openoms\b/g,
  /\/openoms\//g,
];

export function misspelled(line) {
  let rest = line;
  for (const re of IDENTIFIERS) rest = rest.replace(re, "");
  return [...rest.matchAll(/\bopen ?oms\b/gi)].map((m) => m[0]).filter((w) => w !== "OpenOMS");
}

test("identifiers stay lowercase, display names do not", () => {
  assert.deepEqual(misspelled("curl -fsSL https://openoms.dev/install.sh | sh"), []);
  assert.deepEqual(misspelled("    image: ghcr.io/maxkuttner/openoms:latest"), []);
  assert.deepEqual(misspelled("name: openoms"), []);
  assert.deepEqual(misspelled("Description=openoms"), ["openoms"]);
  assert.deepEqual(misspelled('<title>openOMS</title>'), ["openOMS"]);
  assert.deepEqual(misspelled("OpenOMS ships as one `oms` binary"), []);
});

test("the product name is spelled OpenOMS everywhere a person reads it", () => {
  let out = "";
  try {
    out = execFileSync("git", ["grep", "-nIiE", "open ?oms", "--", ".", ...SKIP], { cwd: ROOT, encoding: "utf8" });
  } catch (e) {
    if (e.status !== 1) throw e; // 1 = no match at all
  }
  const bad = out
    .split("\n")
    .filter(Boolean)
    .filter((hit) => misspelled(hit.replace(/^[^:]+:\d+:/, "")).length > 0);
  assert.deepEqual(bad, [], `write "OpenOMS":\n${bad.join("\n")}`);
});
