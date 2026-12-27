// Checks against the built site in dist/ (run `npm run build` first, or
// `npm run check` for both). These pin what Starlight's own build does not:
// the install URL people pipe into a shell, and that everything works under
// the root path GitHub Pages serves the site from.
import { test } from "node:test";
import assert from "node:assert/strict";
import { existsSync, readFileSync, readdirSync, statSync } from "node:fs";
import { join } from "node:path";

const DIST = new URL("../dist/", import.meta.url).pathname;
const BASE = "/";

function htmlFiles(dir) {
  return readdirSync(dir).flatMap((name) => {
    const p = join(dir, name);
    if (statSync(p).isDirectory()) return htmlFiles(p);
    return name.endsWith(".html") ? [p] : [];
  });
}

test("compose.yaml in dist is byte-identical to the repo copy", () => {
  assert.deepEqual(readFileSync(join(DIST, "compose.yaml")), readFileSync(new URL("../../compose.yaml", import.meta.url)));
});

test("install.sh in dist is byte-identical to the repo copy", () => {
  const built = readFileSync(join(DIST, "install.sh"));
  const repo = readFileSync(new URL("../../install.sh", import.meta.url));
  assert.deepEqual(built, repo);
});

test("the home page sends people to Getting started", () => {
  const html = readFileSync(join(DIST, "index.html"), "utf8");
  assert.ok(html.includes('href="/getting-started/"'), "no Get started link on the home page");
});

// Starlight puts the theme switch in the ☰ menu on phones, and pages without a
// sidebar (the landing page) have no ☰ menu, so the header carries one there.
test("phones can switch the theme on the landing page", () => {
  const count = (page) =>
    (readFileSync(join(DIST, page), "utf8").match(/<starlight-theme-select/g) ?? []).length;
  assert.equal(count("index.html"), 2, "the landing page header has no theme switch for phones");
  assert.equal(count("getting-started/index.html"), 2, "a docs page should keep its two: header and ☰ menu");
});

// The web app (clients/web/src/styles/tokens.css) draws its brand colours from the
// docs' --oms-* tokens; CSS cannot import across the two builds, so this keeps
// each shared colour equal.
test("the app's colour tokens match the docs' brand colours", () => {
  const app = readFileSync(new URL("../../clients/web/src/styles/tokens.css", import.meta.url), "utf8");
  const css = readFileSync(new URL("../src/styles/theme.css", import.meta.url), "utf8");
  const hex = (src, name) => src.match(new RegExp(`--${name}:\\s*(#[0-9a-f]{6})`, "i"))?.[1]?.toLowerCase();
  const pairs = {
    "oms-black": ["sidebar", "card"],
    "oms-surface": ["background"],
    "oms-raised": ["accent", "popover"],
    "oms-border": ["border", "input"],
    "oms-green": ["buy", "primary", "ring"],
    "oms-amber": ["warn", "brand-amber"],
  };
  for (const [docs, appNames] of Object.entries(pairs)) {
    const want = hex(css, docs);
    assert.ok(want, `theme.css has no --${docs}`);
    for (const n of appNames) assert.equal(hex(app, n), want, `tokens.css --${n} differs from docs --${docs}`);
  }
});

// brand/ holds the marks. Each build only sees its own folder, so the favicons
// are copies that must stay byte-equal.
test("the favicons are copies of brand/", () => {
  const brand = (f) => readFileSync(new URL(`../../brand/${f}`, import.meta.url), "utf8");
  const copies = {
    "../../clients/web/public/favicon.svg": "logo-3d.svg",
    "../public/favicon.svg": "logo-3d.svg",
  };
  for (const [f, src] of Object.entries(copies))
    assert.equal(readFileSync(new URL(f, import.meta.url), "utf8"), brand(src), `${f} differs from brand/${src}`);
});

// Env vars win over oms.toml. An install from before env-only setup keeps its
// role password and master key in oms.toml: the compose file must pass these
// through only when set, never require or default them.
test("compose.yaml never forces OMS_PASSWORD or OMS_MASTER_KEY", () => {
  const compose = readFileSync(new URL("../../compose.yaml", import.meta.url), "utf8");
  for (const v of ["OMS_PASSWORD", "OMS_MASTER_KEY"]) {
    const line = compose.split("\n").find((l) => l.trim().startsWith(`${v}:`));
    assert.ok(line, `compose.yaml does not pass ${v}`);
    assert.ok(line.includes(`\${${v}:-}`), `${v} must be passed as \${${v}:-}: ${line.trim()}`);
  }
});

test("the home page shows the supported brokers, not screenshots", () => {
  const html = readFileSync(join(DIST, "index.html"), "utf8");
  const strip = html.match(/<section class="brokers[ "][\s\S]*?<\/section>/)?.[0] ?? "";
  assert.ok(strip, "no broker carousel on the home page");
  for (const name of ["Alpaca", "Binance", "Bybit", "Interactive Brokers"]) {
    assert.ok(strip.includes(name), `broker carousel lacks ${name}`);
  }
  assert.ok(!/screenshot/i.test(html), "the home page still references a screenshot");
});

test("getting started points to Installation instead of repeating it", () => {
  const html = readFileSync(join(DIST, "getting-started/index.html"), "utf8");
  assert.ok(!html.includes("install.sh"), "getting started repeats the install script");
  assert.ok(!html.includes("brew install"), "getting started repeats the brew install");
  assert.ok(
    html.includes('href="/getting-started/installation/"'),
    "getting started does not link to Installation",
  );
});

test("every internal href in dist resolves to a built file", () => {
  const broken = [];
  for (const file of htmlFiles(DIST)) {
    const html = readFileSync(file, "utf8");
    for (const [, url] of html.matchAll(/\s(?:href|src)="(\/[^"]*)"/g)) {
      if (url.startsWith("//")) continue; // protocol-relative: external
      if (!url.startsWith(BASE)) {
        broken.push(`${file}: ${url} (outside ${BASE})`);
        continue;
      }
      let rel = decodeURI(url.slice(BASE.length).split("#")[0].split("?")[0]);
      if (rel === "" || rel.endsWith("/")) rel += "index.html";
      if (!existsSync(join(DIST, rel))) broken.push(`${file}: ${url}`);
    }
  }
  assert.deepEqual(broken, []);
});

// The trading endpoints API users need most. Each must have
// its own generated page, so a plugin change or a spec-shape the plugin skips
// cannot silently drop them from the reference.
const TRADING_OPERATIONS = [
  ["get", "/portfolios"],
  ["post", "/orders/submit"],
  ["post", "/orders/cancel"],
  ["get", "/orders"],
  ["get", "/orders/{id}"],
];

test("the API reference has a page for each trading endpoint", () => {
  const spec = JSON.parse(readFileSync(new URL("../../docs/openapi.json", import.meta.url), "utf8"));
  const pages = htmlFiles(join(DIST, "api")).map((f) => readFileSync(f, "utf8"));
  for (const [method, path] of TRADING_OPERATIONS) {
    const op = spec.paths[path]?.[method];
    assert.ok(op, `${method.toUpperCase()} ${path} is not in docs/openapi.json`);
    const title = op.summary ?? op.operationId;
    const page = pages.find((html) => html.includes(`<title>${title}`) && html.includes(path));
    assert.ok(page, `no API page titled "${title}" showing ${path}`);
  }
});

test("every operation in the spec has its own page", () => {
  const spec = JSON.parse(readFileSync(new URL("../../docs/openapi.json", import.meta.url), "utf8"));
  const ids = Object.values(spec.paths).flatMap((ops) => Object.values(ops).map((op) => op.operationId));
  // Pages are keyed by operationId: two operations sharing one get one page.
  assert.equal(new Set(ids).size, ids.length, "duplicate operationIds in docs/openapi.json");
  const missing = ids.filter((id) => !existsSync(join(DIST, "api", "operations", id, "index.html")));
  assert.deepEqual(missing, []);
});

test("the architecture page renders all three diagrams", () => {
  const html = readFileSync(join(DIST, "concepts/architecture/index.html"), "utf8");
  for (const name of ["overview", "er", "runtime"]) {
    assert.ok(html.includes(`data-diagram="${name}"`), `diagram "${name}" missing`);
  }
  // Rendered in the browser (no headless Chromium in CI): the page must ship
  // the source for mermaid to render, not an empty placeholder.
  assert.equal(html.match(/<pre class="mermaid\b/g)?.length, 3, "expected three mermaid blocks");
  assert.ok(html.includes("flowchart LR") && html.includes("erDiagram"), "diagram source not shipped");
});

test("every diagram link opens its own full-screen page", () => {
  const pages = ["concepts/architecture", "concepts/market-data"].map((p) => readFileSync(join(DIST, p, "index.html"), "utf8"));
  const links = pages.flatMap((html) => [...html.matchAll(/href="\/diagrams\/([\w-]+)\/"/g)].map((m) => m[1]));
  assert.deepEqual([...new Set(links)].sort(), ["er", "market-data", "overview", "runtime"]);
  for (const name of links) {
    const html = readFileSync(join(DIST, "diagrams", name, "index.html"), "utf8");
    assert.ok(html.includes(`data-diagram="${name}"`), `full page for "${name}" has no diagram`);
    assert.equal(html.match(/<pre class="mermaid\b/g)?.length, 1, `full page for "${name}" ships no source`);
  }
});

test("the market data page shows the small overview", () => {
  const html = readFileSync(join(DIST, "concepts/market-data/index.html"), "utf8");
  assert.ok(html.includes('data-diagram="market-data-overview"'));
  assert.ok(html.includes("flowchart TB"), "overview source not shipped");
});

// The old hand-built site's pages. Every shipped cockpit links to
// /architecture.html, so these must keep resolving.
for (const [old, target] of [
  ["architecture.html", "/concepts/architecture/"],
  ["api.html", "/api/"],
  ["getting-started/first-run/index.html", "/getting-started/"],
]) {
  test(`the old /${old} redirects to ${target}`, () => {
    const html = readFileSync(join(DIST, old), "utf8");
    assert.match(html, new RegExp(`<meta http-equiv="refresh" content="0; url=${target}"`));
    assert.ok(existsSync(join(DIST, target.slice(BASE.length), "index.html")), `${target} is not built`);
  });
}

test("operation pages show cURL, Python and Rust samples, not JavaScript", () => {
  const html = readFileSync(join(DIST, "api/operations/orders_submit/index.html"), "utf8");
  assert.ok(html.includes("curl --request POST"), "no cURL sample");
  assert.ok(html.includes("requests.post("), "no Python sample");
  assert.ok(html.includes("reqwest::Client::new()"), "no Rust sample");
  assert.ok(!html.includes("fetch(url, options)"), "JavaScript sample still present");
});

test("the home page hero plays the product clip beside the headline", () => {
  const html = readFileSync(join(DIST, "index.html"), "utf8");
  const hero = html.match(/<div class="home-hero[\s\S]*?<\/figure>/)?.[0] ?? "";
  assert.ok(hero, "no home hero with the clip");
  assert.match(hero, /<h1[^>]*data-page-title/, "the hero lost its headline");
  const video = hero.match(/<video[^>]*>/)?.[0] ?? "";
  for (const attr of ["autoplay", "muted", "loop", "playsinline"]) {
    assert.match(video, new RegExp(`\\s${attr}[\\s>=]`), `the clip is not ${attr}`);
  }
  const poster = video.match(/poster="([^"]+)"/)?.[1];
  const sources = [...hero.matchAll(/<source src="([^"]+)" type="video\/(webm|mp4)"/g)];
  assert.deepEqual(sources.map((s) => s[2]), ["webm", "mp4"], "the clip needs a WebM and an MP4 source");
  for (const url of [poster, ...sources.map((s) => s[1])]) {
    assert.ok(url?.startsWith(BASE), `${url} is not under ${BASE}`);
    const file = join(DIST, url.slice(BASE.length));
    assert.ok(existsSync(file), `${url} is not built`);
    assert.ok(statSync(file).size < 3_000_000, `${url} is over 3 MB`);
  }
  const other = readFileSync(join(DIST, "getting-started/index.html"), "utf8");
  assert.ok(!other.includes("platform-demo"), "the clip leaked onto a docs page");
});

test("with reduced motion the clip waits on its poster", () => {
  const html = readFileSync(join(DIST, "index.html"), "utf8");
  const inline = [...html.matchAll(/<script[^>]*>([\s\S]*?)<\/script>/g)].map((m) => m[1]);
  const bundled = [...html.matchAll(/<script[^>]*src="\/(_astro\/[^"]+\.js)"/g)].map((m) =>
    readFileSync(join(DIST, m[1]), "utf8"),
  );
  const script = inline.concat(bundled).find((src) => src.includes("platform-demo"));
  assert.ok(script, "no script handling the clip");
  assert.match(script, /prefers-reduced-motion/, "the clip ignores reduced motion");
  assert.match(script, /\.pause\(\)/, "the clip keeps playing with reduced motion");
});

test("the landing page has its background image, in dark mode only", () => {
  const css = readdirSync(join(DIST, "_astro"))
    .filter((f) => f.endsWith(".css"))
    .map((f) => readFileSync(join(DIST, "_astro", f), "utf8"))
    .join("\n");
  const rule = css.match(/\[data-theme=["']?dark["']?\]\[data-has-hero\][^{]*\{[^}]*background-image:url\(([^)]+)\)/);
  assert.ok(rule, "no dark-mode, landing-only background rule");
  const url = rule[1].replace(/["']/g, "");
  assert.ok(url.startsWith(BASE), `background url ${url} is not under ${BASE}`);
  assert.ok(existsSync(join(DIST, url.slice(BASE.length))), `${url} is not built`);
});

// The landing page's scripts that draw the background, inline or bundled.
function grainScripts(html) {
  const inline = [...html.matchAll(/<script[^>]*>([\s\S]*?)<\/script>/g)].map((m) => m[1]);
  const bundled = [...html.matchAll(/<script[^>]*src="([^"]+\.js)"/g)]
    .filter((m) => m[1].startsWith(BASE + "_astro/"))
    .map((m) => readFileSync(join(DIST, m[1].slice(BASE.length)), "utf8"));
  return inline.concat(bundled).filter((src) => src.includes("grain-bg"));
}

test("the landing page ships the interactive grain canvas", () => {
  const html = readFileSync(join(DIST, "index.html"), "utf8");
  assert.match(html, /<canvas[^>]*id="grain-bg"/, "no grain canvas on the landing page");
  assert.match(html, /aria-hidden="true"/, "the decorative canvas must be hidden from screen readers");
  const other = readFileSync(join(DIST, "getting-started/index.html"), "utf8");
  assert.ok(!other.includes('id="grain-bg"'), "grain canvas leaked onto a docs page");
});

test("the landing background loops, holds still for reduced motion, ignores the pointer", () => {
  const html = readFileSync(join(DIST, "index.html"), "utf8");
  // Only the script that draws the grain: Starlight's own scripts on the page
  // (code blocks, search) legitimately use requestAnimationFrame.
  const grain = grainScripts(html);
  assert.equal(grain.length, 1, "expected exactly one script drawing the grain background");
  assert.ok(/requestAnimationFrame/.test(grain[0]), "drops background does not animate");
  assert.ok(/prefers-reduced-motion/.test(grain[0]), "drops background ignores reduced motion");
  assert.ok(!/pointermove/.test(grain[0]), "grain background still follows the pointer");
});

// Phones drop WebGL when the browser goes to the background (ERO-58). The
// background must pick up again once WebGL comes back, and rest while hidden.
test("the landing background recovers a lost WebGL context and pauses while hidden", () => {
  const grain = grainScripts(readFileSync(join(DIST, "index.html"), "utf8")).join("\n");
  assert.match(grain, /webglcontextlost/, "a lost WebGL context is not handled");
  assert.match(grain, /webglcontextrestored/, "a restored WebGL context is not picked up again");
  assert.match(grain, /visibilitychange/, "the background keeps drawing while the tab is hidden");
  assert.match(grain, /pageshow/, "a page restored from the back/forward cache is not resumed");
});

test("without WebGL the landing background falls back to a moving gradient", () => {
  const html = readFileSync(join(DIST, "index.html"), "utf8");
  const css = readdirSync(join(DIST, "_astro"))
    .filter((f) => f.endsWith(".css"))
    .map((f) => readFileSync(join(DIST, "_astro", f), "utf8"))
    .concat([...html.matchAll(/<style[^>]*>([\s\S]*?)<\/style>/g)].map((m) => m[1]))
    .join("\n");
  assert.match(grainScripts(html).join("\n"), /bg\s*=\s*["'`]css["'`]/, "the script never switches to the CSS fallback");
  assert.match(css, /\[data-bg=["']?css["']?\][^{]*::?before\{[^}]*radial-gradient/, "no CSS fallback gradient");
  assert.match(css, /\[data-bg=["']?css["']?\][^{]*::?before\{[^}]*animation:/, "the CSS fallback does not move");
});

test("?bg=debug shows what the landing background is doing", () => {
  const grain = grainScripts(readFileSync(join(DIST, "index.html"), "utf8")).join("\n");
  assert.match(grain, /["'`]bg["'`]\)\s*===\s*["'`]debug["'`]/, "no ?bg=debug switch");
  for (const word of ["webgl", "reduced motion", "fps"]) assert.ok(grain.includes(word), `debug line lacks "${word}"`);
});

test("the grain background shows in light mode too", () => {
  const html = readFileSync(join(DIST, "index.html"), "utf8");
  // Astro inlines a small component stylesheet into the page; check both.
  const css = readdirSync(join(DIST, "_astro"))
    .filter((f) => f.endsWith(".css"))
    .map((f) => readFileSync(join(DIST, "_astro", f), "utf8"))
    .concat([...html.matchAll(/<style[^>]*>([\s\S]*?)<\/style>/g)].map((m) => m[1]))
    .join("\n");
  // The reveal rule must not be limited to the dark theme.
  // Astro scopes component styles: #grain-bg:where(.astro-…)[data-ready].
  const reveal = css.match(/([^{}]*)#grain-bg(?::where\([^)]*\))?\[data-ready\][^{]*\{[^}]*opacity:\s*1/);
  assert.ok(reveal, "no rule revealing the drawn canvas");
  assert.ok(!/data-theme=["']?dark/.test(reveal[1]), `reveal rule is dark-only: ${reveal[1].trim()}`);
  assert.match(grainScripts(html).join("\n"), /uniform float light/, "shader has no light-scheme variant");
});

test("installation has OS tabs and links the installer source, not the raw script", () => {
  const html = readFileSync(join(DIST, "getting-started/installation/index.html"), "utf8");
  for (const tab of ["macOS &amp; Linux", "Windows", "Docker"]) assert.ok(html.includes(`>${tab}<`), `${tab} tab missing`);
  assert.ok(html.includes('data-sync-key="os"'), "tabs not synced across pages");
  assert.ok(html.includes("https://github.com/maxkuttner/openoms/blob/main/install.sh"));
  assert.ok(!html.includes('href="/install.sh"'), "still links the raw script");
});

test("installation's Docker tab gives real commands", () => {
  const html = readFileSync(join(DIST, "getting-started/installation/index.html"), "utf8");
  // The first tab group's panels, in label order: macOS & Linux, Windows, Docker.
  const panels = html.split(/<div[^>]*role="tabpanel"/).slice(1, 4);
  const docker = panels[2];
  assert.ok(docker.includes("docker compose up -d"), "no compose flow");
  assert.ok(docker.includes("OMS_MASTER_KEY"), "the master key is not generated into .env");
  // The last panel runs on into the page; the text after the tabs may mention `oms init`.
  const dockerTab = docker.split("The install script downloads")[0];
  assert.ok(!dockerTab.includes("oms init"), "the Docker tab still needs oms init");
  assert.ok(docker.includes("compose.yaml"), "compose.yaml not linked");
  // The file comes from the latest release, pinned to that release's image, not
  // from main (which can be ahead of the release users install).
  assert.ok(docker.includes("releases/latest/download/compose.yaml"), "compose.yaml is not downloaded from the latest release");
  assert.ok(!docker.includes("To be implemented"), "Docker tab still says To be implemented");
  assert.ok(existsSync(join(DIST, "compose.yaml")), "compose.yaml is not published");
  // Re-running the block must not replace the password the Postgres volume already holds.
  assert.ok(docker.includes("[ -f .env ] ||"), ".env is overwritten on a re-run");
  assert.ok(/Back up\s*<code[^>]*>\.env<\/code>/.test(dockerTab), "no instruction to back up .env (the master key)");
});

test("the Trade sidebar lists the risk and kill page", () => {
  const html = readFileSync(join(DIST, "trade", "risk-and-kill", "index.html"), "utf8");
  assert.ok(html.includes('href="/trade/risk-and-kill/"'), "risk-and-kill is not in the sidebar");
});
