// Recording helpers for the landing-page clip: a visible cursor, a "camera"
// that zooms the page in and out, frame capture over the Chrome DevTools
// protocol, and the encode to WebM/MP4/poster with ffmpeg.
//
// The camera is a CSS transform on <body>, so zoomed shots are re-rendered at
// full resolution instead of being upscaled pixels. Playwright's clicks read
// the transformed boxes, so they still land on the right element.
import { spawnSync } from "node:child_process";
import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";

export const VIEW = { width: 1600, height: 1000 };

// Runs in the page before the app: cursor overlay and camera state.
function pageSetup() {
  const style = document.createElement("style");
  style.textContent = `
    html.demo-cam { background: linear-gradient(135deg, #0f766e 0%, #134e4a 30%, #312e81 70%, #6d28d9 100%) fixed; overflow: hidden; }
    html.demo-cam body {
      transform-origin: 0 0;
      transition: transform var(--cam-ms, 900ms) cubic-bezier(0.65, 0, 0.35, 1), border-radius 600ms, box-shadow 600ms;
      will-change: transform;
      min-height: 100vh;
    }
    html.demo-cam.demo-framed body { border-radius: 14px; overflow: hidden; box-shadow: 0 30px 80px -20px rgb(0 0 0 / 0.7); }
    #demo-cursor {
      position: fixed; left: 0; top: 0; z-index: 2147483647; pointer-events: none;
      width: 22px; height: 22px; transform: translate(-100px, -100px);
      transition: transform 0s;
    }
    #demo-cursor svg { filter: drop-shadow(0 1px 2px rgb(0 0 0 / 0.6)); }
    .demo-ripple {
      position: fixed; z-index: 2147483646; pointer-events: none; width: 34px; height: 34px;
      margin: -17px 0 0 -17px; border-radius: 50%; background: rgb(255 255 255 / 0.35);
      animation: demo-ripple 450ms ease-out forwards;
    }
    @keyframes demo-ripple { from { transform: scale(0.3); opacity: 1 } to { transform: scale(1.4); opacity: 0 } }
    /* no blinking caret or scrollbars in the clip */
    * { scrollbar-width: none !important; }
  `;
  const cursor = document.createElement("div");
  cursor.id = "demo-cursor";
  cursor.innerHTML =
    '<svg width="22" height="22" viewBox="0 0 24 24"><path d="M4 2 L4 19 L8.5 14.8 L11.4 21.4 L14 20.3 L11.2 13.8 L17.5 13.8 Z" fill="#fff" stroke="#111" stroke-width="1.4" stroke-linejoin="round"/></svg>';
  const mount = () => {
    document.documentElement.classList.add("demo-cam");
    document.documentElement.append(style, cursor);
  };
  if (document.documentElement) mount();
  else document.addEventListener("DOMContentLoaded", mount);
  // The cursor sits on <html>, outside the zoomed <body>, so it keeps its size.
  addEventListener("mousemove", (e) => (cursor.style.transform = `translate(${e.clientX - 3}px, ${e.clientY - 2}px)`), true);
  addEventListener(
    "mousedown",
    (e) => {
      const r = document.createElement("div");
      r.className = "demo-ripple";
      r.style.left = `${e.clientX}px`;
      r.style.top = `${e.clientY}px`;
      document.documentElement.append(r);
      setTimeout(() => r.remove(), 500);
    },
    true,
  );
  window.__cam = { s: 1, x: 0, y: 0 };
}

export async function prepare(page) {
  await page.addInitScript(pageSetup);
}

/** Move the camera: scale s, with page point (x, y) at the viewport's top-left. */
export async function camera(page, { s = 1, x = 0, y = 0, ms = 900, framed = false } = {}) {
  await page.evaluate(
    ({ s, x, y, ms, framed }) => {
      const html = document.documentElement;
      html.style.setProperty("--cam-ms", `${ms}ms`);
      html.classList.toggle("demo-framed", framed);
      document.body.style.transform = `translate(${-x * s}px, ${-y * s}px) scale(${s})`;
      window.__cam = { s, x, y };
    },
    { s, x, y, ms, framed },
  );
  await page.waitForTimeout(ms + 50);
}

/** Zoom so the element (or the union of elements) fills the view with some margin. */
export async function focus(page, locators, { pad = 40, max = 2.2, ms = 900 } = {}) {
  const list = Array.isArray(locators) ? locators : [locators];
  // Boxes in untransformed page coordinates.
  const boxes = [];
  for (const l of list) {
    boxes.push(
      await l.evaluate((el) => {
        const r = el.getBoundingClientRect();
        const { s, x, y } = window.__cam;
        return { left: r.left / s + x, top: r.top / s + y, right: r.right / s + x, bottom: r.bottom / s + y };
      }),
    );
  }
  const left = Math.min(...boxes.map((b) => b.left)) - pad;
  const top = Math.min(...boxes.map((b) => b.top)) - pad;
  const right = Math.max(...boxes.map((b) => b.right)) + pad;
  const bottom = Math.max(...boxes.map((b) => b.bottom)) + pad;
  const s = Math.max(1, Math.min(max, VIEW.width / (right - left), VIEW.height / (bottom - top)));
  // Centre the box, but never show past the page's edges.
  let x = (left + right) / 2 - VIEW.width / s / 2;
  let y = (top + bottom) / 2 - VIEW.height / s / 2;
  x = Math.max(0, Math.min(x, VIEW.width - VIEW.width / s));
  y = Math.max(0, Math.min(y, VIEW.height - VIEW.height / s));
  await camera(page, { s, x, y, ms });
}

/** The whole app, shrunk onto the gradient like a window on a desk. */
export async function wide(page, { ms = 900 } = {}) {
  const s = 0.86;
  await camera(page, { s, x: -(VIEW.width / s - VIEW.width) / 2, y: -(VIEW.height / s - VIEW.height) / 2, ms, framed: true });
}

export async function reset(page, { ms = 900 } = {}) {
  await camera(page, { s: 1, x: 0, y: 0, ms });
}

/** Glide the cursor to an element's centre, then click it. */
export async function click(page, locator, { steps = 28, pause = 180 } = {}) {
  const box = await locator.boundingBox();
  if (!box) throw new Error(`no box for ${locator}`);
  await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2, { steps });
  await page.waitForTimeout(pause);
  await locator.click();
}

export async function type(page, locator, text, { delay = 70 } = {}) {
  await click(page, locator);
  await locator.pressSequentially(text, { delay });
}

/** Capture frames over CDP while the scenario runs. */
export async function capture(page, dir) {
  rmSync(dir, { recursive: true, force: true });
  mkdirSync(dir, { recursive: true });
  const cdp = await page.context().newCDPSession(page);
  const frames = [];
  cdp.on("Page.screencastFrame", async ({ data, sessionId, metadata }) => {
    const file = join(dir, `f${String(frames.length).padStart(5, "0")}.jpg`);
    writeFileSync(file, Buffer.from(data, "base64"));
    frames.push({ file, t: metadata.timestamp });
    await cdp.send("Page.screencastFrameAck", { sessionId }).catch(() => {});
  });
  await cdp.send("Page.startScreencast", { format: "jpeg", quality: 92, everyNthFrame: 1 });
  return async () => {
    await cdp.send("Page.stopScreencast");
    return frames;
  };
}

/**
 * Frames arrive only when something changes on screen, so each one is held
 * until the next; ffmpeg's concat demuxer takes those durations and the
 * output is resampled to a steady frame rate.
 */
export function encode(frames, { out, from = 0, fps = 30, width = 1440, height = 900 }) {
  const list = frames.filter((f) => f.t >= from);
  const lines = [];
  for (let i = 0; i < list.length; i++) {
    const next = list[i + 1]?.t ?? list[i].t + 1 / fps;
    lines.push(`file '${list[i].file}'`, `duration ${Math.max(next - list[i].t, 0.001).toFixed(4)}`);
  }
  lines.push(`file '${list[list.length - 1].file}'`);
  const concat = join(out, "frames.txt");
  mkdirSync(out, { recursive: true });
  writeFileSync(concat, lines.join("\n") + "\n");
  const scale = `scale=${width}:${height}:flags=lanczos,fps=${fps},format=yuv420p`;
  const run = (args) => {
    const r = spawnSync("ffmpeg", ["-v", "error", "-y", "-f", "concat", "-safe", "0", "-i", concat, ...args], { stdio: "inherit" });
    if (r.status !== 0) throw new Error(`ffmpeg failed: ${args.at(-1)}`);
  };
  run(["-vf", scale, "-c:v", "libx264", "-preset", "slow", "-crf", "30", "-movflags", "+faststart", "-an", join(out, "platform.mp4")]);
  run(["-vf", scale, "-c:v", "libvpx-vp9", "-b:v", "0", "-crf", "44", "-row-mt", "1", "-an", join(out, "platform.webm")]);
  rmSync(concat);
}

/** The poster: one frame of the finished clip, so it matches what plays. */
export function poster(out, at = 1.0) {
  const r = spawnSync(
    "ffmpeg",
    ["-v", "error", "-y", "-ss", String(at), "-i", join(out, "platform.mp4"), "-frames:v", "1", "-q:v", "4", join(out, "platform.jpg")],
    { stdio: "inherit" },
  );
  if (r.status !== 0) throw new Error("ffmpeg poster failed");
}
