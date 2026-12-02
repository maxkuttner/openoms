import { test } from "node:test";
import assert from "node:assert/strict";
import { versionView } from "./omsVersion.ts";

test("same version is not stale", () => {
  assert.deepEqual(versionView("0.26.0", "0.26.0"), { label: "v0.26.0", stale: false });
});

test("a newer server under an open tab is stale", () => {
  assert.deepEqual(versionView("0.27.0", "0.26.0"), { label: "v0.27.0", stale: true });
});

test("unknown server version shows the build and is not stale", () => {
  assert.deepEqual(versionView(null, "0.26.0"), { label: "v0.26.0", stale: false });
});

test("a dev build never claims to be stale", () => {
  assert.equal(versionView("0.26.0", "dev").stale, false);
});
