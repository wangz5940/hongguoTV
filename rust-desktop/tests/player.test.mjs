// SPDX-License-Identifier: GPL-3.0-only
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";
import vm from "node:vm";

const source = (await readFile(new URL("../ui/app.js", import.meta.url), "utf8"))
  .replace(/^import .*;\n/gm, "");

function player(native = true) {
  const timers = new Map();
  let clock = 0;
  let timerId = 0;
  function element() {
    const attributes = new Map();
    return Object.assign(new EventTarget(), {
      dataset: {},
      setAttribute: (key, value) => attributes.set(key, String(value)),
      getAttribute: key => attributes.get(key) ?? null,
      hasAttribute: key => attributes.has(key),
      toggleAttribute(key, enabled) { if (enabled) attributes.set(key, ""); else attributes.delete(key); },
      append() {}, replaceChildren() {},
    });
  }
  const watch = Object.assign(element(), {
    hovered: false, focused: false,
    querySelector(selector) {
      return this.hovered && selector.includes(":hover") || this.focused && selector.includes(":focus-within") ? {} : null;
    },
  });
  const shell = element();
  const document = Object.assign(new EventTarget(), {
    fullscreenElement: null, fullscreenEnabled: true,
    querySelector: selector => selector === "#watch" ? watch : shell,
    querySelectorAll: () => [], createElementNS: element,
    exitFullscreen: async () => {
      document.fullscreenElement = null;
      document.dispatchEvent(new Event("fullscreenchange"));
    },
  });
  watch.requestFullscreen = async () => {
    document.fullscreenElement = watch;
    document.dispatchEvent(new Event("fullscreenchange"));
  };
  const messages = [];
  const window = new EventTarget();
  if (native) window.ipc = { postMessage: message => messages.push(JSON.parse(message)) };
  const view = {
    drawer: { hidden: true }, more: { hidden: true }, scrubbing: false, fullscreen: element(),
    stage: { focus() { watch.focused = false; document.activeElement = this; } },
  };
  const video = { paused: false, ended: false };
  const context = vm.createContext({
    document, window, navigator: { platform: "Win32" }, discoveryState: () => ({}), shouldPreferAvc: () => false,
    fetch: () => new Promise(() => {}),
    setTimeout: (callback, delay) => { timers.set(++timerId, { callback, at: clock + delay }); return timerId; },
    clearTimeout: id => timers.delete(id), clearInterval() {},
    fixtureView: view, fixtureVideo: video,
  });
  vm.runInContext(source, context);
  vm.runInContext("state.player = fixtureView; state.playing = { video: fixtureVideo };", context);
  function advance(milliseconds) {
    clock += milliseconds;
    for (const [id, timer] of [...timers]) {
      if (timer.at <= clock) {
        timers.delete(id);
        timer.callback();
      }
    }
  }
  return { watch, document, window, view, video, messages, advance, run: code => vm.runInContext(code, context) };
}

test("fullscreen controls hide after 1.5 seconds and pointer activity reveals them", () => {
  const p = player();
  p.watch.toggleAttribute("data-fullscreen", true);
  p.watch.dispatchEvent(new Event("pointermove"));
  p.advance(1499);
  assert.equal(p.watch.dataset.idle, undefined);
  p.advance(1);
  assert.equal(p.watch.dataset.idle, "true");
  p.watch.dispatchEvent(new Event("pointermove"));
  assert.equal(p.watch.dataset.idle, undefined);
});

test("focus left by a mouse click does not pin fullscreen controls open", async () => {
  const p = player();
  await p.run("toggleFullscreen(state.player)");
  p.watch.focused = true;
  p.document.activeElement = { closest: () => ({}) };
  p.watch.dispatchEvent(new Event("pointermove"));
  p.advance(3000);
  assert.equal(p.watch.dataset.idle, "true");
  assert.equal(p.document.activeElement, p.view.stage);
});

test("keyboard focus keeps controls visible until pointer interaction resumes", () => {
  const p = player();
  p.watch.toggleAttribute("data-fullscreen", true);
  p.watch.focused = true;
  p.document.activeElement = { closest: () => ({}) };
  p.run('showControls({ type: "keydown" });');
  p.advance(3000);
  assert.equal(p.watch.dataset.idle, undefined);
  p.watch.dispatchEvent(new Event("pointermove"));
  p.advance(1500);
  assert.equal(p.watch.dataset.idle, "true");
});

test("leaving the player surface shortens the hide delay to half a second", () => {
  const p = player();
  p.watch.toggleAttribute("data-fullscreen", true);
  p.watch.dispatchEvent(new Event("pointerleave"));
  p.advance(499);
  assert.equal(p.watch.dataset.idle, undefined);
  p.advance(1);
  assert.equal(p.watch.dataset.idle, "true");
});

test("controls remain visible while paused, ended, windowed, hovering or scrubbing, and while a panel is open", () => {
  for (const change of [
    p => { p.video.paused = true; }, p => { p.video.ended = true; },
    p => { p.watch.toggleAttribute("data-fullscreen", false); }, p => { p.watch.hovered = true; },
    p => { p.view.scrubbing = true; }, p => { p.view.drawer.hidden = false; },
    p => { p.view.more.hidden = false; },
  ]) {
    const p = player();
    p.watch.toggleAttribute("data-fullscreen", true);
    p.watch.dispatchEvent(new Event("pointermove"));
    change(p);
    p.advance(3000);
    assert.equal(p.watch.dataset.idle, undefined);
  }
});

test("startup requests the native window's current fullscreen state", () => {
  assert.deepEqual(player().messages, [{ type: "fullscreen-state" }]);
});

test("an OS fullscreen exit restores the layout, button and next fullscreen request", async () => {
  const p = player();
  await p.run("toggleFullscreen(state.player)");
  p.watch.dataset.idle = "true";
  p.window.dispatchEvent(Object.assign(new Event("hongguo:fullscreenchange"), { detail: false }));
  assert.equal(p.watch.hasAttribute("data-fullscreen"), false);
  assert.equal(p.watch.dataset.idle, undefined);
  assert.equal(p.view.fullscreen.title, "全屏");
  assert.equal(p.view.fullscreen.getAttribute("aria-pressed"), "false");
  await p.run("toggleFullscreen(state.player)");
  assert.deepEqual(p.messages.at(-1), { type: "fullscreen", value: true });
});

test("an existing native fullscreen window restores theater layout on page load", () => {
  const p = player();
  p.window.dispatchEvent(Object.assign(new Event("hongguo:fullscreenchange"), { detail: true }));
  assert.equal(p.watch.hasAttribute("data-fullscreen"), true);
  assert.equal(p.view.fullscreen.title, "退出全屏");
  assert.equal(p.view.fullscreen.getAttribute("aria-pressed"), "true");
});

test("browser preview keeps using DOM fullscreen and synchronizes both transitions", async () => {
  const p = player(false);
  await p.run("toggleFullscreen(state.player)");
  assert.equal(p.document.fullscreenElement, p.watch);
  assert.equal(p.watch.hasAttribute("data-fullscreen"), true);
  assert.equal(p.view.fullscreen.title, "退出全屏");
  await p.run("toggleFullscreen(state.player)");
  assert.equal(p.document.fullscreenElement, null);
  assert.equal(p.watch.hasAttribute("data-fullscreen"), false);
  assert.equal(p.view.fullscreen.title, "全屏");
});

test("leaving playback exits native fullscreen and cancels the hide timer", async () => {
  const p = player();
  await p.run("toggleFullscreen(state.player)");
  p.run("state.playing = null;");
  await p.run("leavePlayer()");
  p.advance(3000);
  assert.equal(p.watch.hasAttribute("data-fullscreen"), false);
  assert.equal(p.watch.hidden, true);
  assert.equal(p.watch.dataset.idle, undefined);
  assert.deepEqual(p.messages.at(-1), { type: "fullscreen", value: false });
});
