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
    drawer: { hidden: true }, more: { hidden: true }, scrubbing: false, fullscreen: element(), pip: element(),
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

test("closing already-hidden panels does not reveal idle fullscreen controls", async () => {
  const p = player();
  p.view.panel = Object.assign(p.watch.constructor ? new EventTarget() : {}, { hidden: true, replaceChildren() {} });
  p.view.comments = { hidden: true };
  p.view.menu = { setAttribute() {}, focus() {} };
  p.view.moreButton = { setAttribute() {}, focus() {} };
  p.view.commentsButton = { setAttribute() {}, focus() {} };
  p.view.drawer = { hidden: true, dataset: {} };
  p.watch.toggleAttribute("data-fullscreen", true);
  p.watch.dataset.idle = "true";
  p.run("toggleEpisodes(state.player, false); toggleMore(state.player, false);");
  await p.run("toggleComments(state.player, false);");
  assert.equal(p.watch.hasAttribute("data-fullscreen"), true);
  assert.equal(p.watch.dataset.idle, "true");
});

test("auto-advancing across episodes keeps fullscreen and hides controls without flashing", async () => {
  const timers = new Map();
  let clock = 0;
  let timerId = 0;
  function element(tag = "div") {
    const attributes = new Map();
    const el = Object.assign(new EventTarget(), {
      tagName: tag.toUpperCase(),
      dataset: {},
      children: [],
      hidden: false,
      disabled: false,
      textContent: "",
      style: {},
      setAttribute: (key, value) => attributes.set(key, String(value)),
      getAttribute: key => attributes.get(key) ?? null,
      hasAttribute: key => attributes.has(key),
      removeAttribute: key => attributes.delete(key),
      toggleAttribute(key, enabled) { if (enabled) attributes.set(key, ""); else attributes.delete(key); },
      append(...nodes) {
        for (const n of nodes) {
          if (typeof n === "object" && n) {
            n.parentElement = this;
            this.children.push(n);
          }
        }
      },
      prepend(...nodes) {
        for (const n of nodes.reverse()) {
          if (typeof n === "object" && n) {
            n.parentElement = this;
            this.children.unshift(n);
          }
        }
      },
      replaceChildren(...nodes) {
        this.children = [];
        this.append(...nodes);
      },
      remove() {
        if (!this.parentElement) return;
        this.parentElement.children = this.parentElement.children.filter(c => c !== this);
        this.parentElement = null;
      },
      contains() { return false; },
      focus() { document.activeElement = this; },
      querySelector() { return null; },
      closest() { return null; },
    });
    if (tag === "video") {
      Object.assign(el, {
        paused: true,
        ended: false,
        duration: 60,
        currentTime: 0,
        readyState: 4,
        seeking: false,
        error: null,
        load() {},
        pause() {
          this.paused = true;
          this.dispatchEvent(new Event("pause"));
        },
        play() {
          this.paused = false;
          this.dispatchEvent(new Event("play"));
          return Promise.resolve();
        },
      });
    }
    return el;
  }
  const watch = Object.assign(element("section"), {
    hovered: false,
    focused: false,
    querySelector(selector) {
      return this.hovered && selector.includes(":hover") || this.focused && selector.includes(":focus-within") ? {} : null;
    },
  });
  const shell = element("main");
  const document = Object.assign(new EventTarget(), {
    fullscreenElement: null,
    fullscreenEnabled: true,
    activeElement: null,
    querySelector: selector => selector === "#watch" ? watch : shell,
    querySelectorAll: () => [],
    createElement: tag => element(tag),
    createElementNS: (_ns, tag) => element(tag),
    createTextNode: text => ({ textContent: text }),
    exitFullscreen: async () => {
      document.fullscreenElement = null;
      document.dispatchEvent(new Event("fullscreenchange"));
    },
  });
  watch.requestFullscreen = async () => {
    document.fullscreenElement = watch;
    document.dispatchEvent(new Event("fullscreenchange"));
  };
  const window = new EventTarget();
  let playCalls = 0;
  const fetch = (url, options = {}) => {
    if (url === "api/preferences") return new Promise(() => {});
    if (url === "api/play" && options.method === "POST") {
      playCalls += 1;
      return Promise.resolve({
        ok: true,
        status: 200,
        json: async () => ({
          token: `tok-${playCalls}`,
          scope: "full",
          quality: 720,
          qualities: [720],
          recoverable: false,
          compatible: false,
          cached: false,
        }),
      });
    }
    return Promise.resolve({ ok: true, status: 200, json: async () => ({}) });
  };
  const context = vm.createContext({
    document,
    window,
    navigator: { platform: "MacIntel" },
    performance: { now: () => clock },
    Event,
    AbortController,
    AbortSignal,
    URLSearchParams,
    MediaError: { MEDIA_ERR_DECODE: 3, MEDIA_ERR_SRC_NOT_SUPPORTED: 4 },
    HTMLVideoElement: function () {},
    discoveryState: () => ({}),
    shouldPreferAvc: () => false,
    shouldUseHighSpeedMse: () => false,
    attachHighSpeedMse: () => { throw new Error("unexpected mse"); },
    attachDanmaku: () => ({ update() {}, destroy() {} }),
    danmakuOptions: [],
    frameOptions: [["fit", "适应"]],
    speedSteps: [100, 150, 200],
    fetch,
    setTimeout: (callback, delay) => { timers.set(++timerId, { callback, at: clock + delay }); return timerId; },
    clearTimeout: id => timers.delete(id),
    setInterval: () => 0,
    clearInterval() {},
  });
  vm.runInContext(source, context);
  const episodes = [
    { id: "ep1", number: 1, available: true, full: true },
    { id: "ep2", number: 2, available: true, full: true },
  ];
  vm.runInContext(`
    state.preferences.auto_next = true;
    state.preferences.season_autoplay = false;
    state.detail = { series: { id: "s1", title: "测试剧" }, episodes: ${JSON.stringify(episodes)} };
  `, context);

  await vm.runInContext("openPlayer(state.detail.episodes[0], 0);", context);
  await vm.runInContext("toggleFullscreen(state.player);", context);
  assert.equal(document.fullscreenElement, watch);
  assert.equal(watch.hasAttribute("data-fullscreen"), true);

  // Let controls auto-hide after 1.5s.
  clock += 1500;
  for (const [id, timer] of [...timers]) {
    if (timer.at <= clock) {
      timers.delete(id);
      timer.callback();
    }
  }
  assert.equal(watch.dataset.idle, "true");

  // Simulate episode 1 ending (including browser firing pause with ended=true before ended).
  const firstVideo = vm.runInContext("state.playing.video", context);
  firstVideo.ended = true;
  firstVideo.paused = true;
  firstVideo.dispatchEvent(new Event("pause"));
  firstVideo.dispatchEvent(new Event("ended"));
  // Flush async openPlayer(ep2) (savePosition -> release -> api/play -> video.play).
  await new Promise(resolve => setImmediate(resolve));

  assert.equal(vm.runInContext("state.player.index", context), 1);
  assert.equal(document.fullscreenElement, watch);
  assert.equal(watch.hasAttribute("data-fullscreen"), true);
  assert.equal(watch.dataset.idle, "true");

  // Explicit user pause should still reveal controls.
  const secondVideo = vm.runInContext("state.playing.video", context);
  secondVideo.pause();
  assert.equal(watch.dataset.idle, undefined);

  // Resume playback and let controls hide again, then end the final episode -> controls should appear.
  await secondVideo.play();
  clock += 1500;
  for (const [id, timer] of [...timers]) {
    if (timer.at <= clock) {
      timers.delete(id);
      timer.callback();
    }
  }
  assert.equal(watch.dataset.idle, "true");
  secondVideo.ended = true;
  secondVideo.paused = true;
  secondVideo.dispatchEvent(new Event("ended"));
  assert.equal(watch.dataset.idle, undefined);
});

test("desktop mini-window toggles via native IPC, auto-hides controls, and exits on fullscreen or leave", async () => {
  const p = player();
  p.video.videoWidth = 720;
  p.video.videoHeight = 1280;
  await p.run("togglePip(state.player)");
  assert.equal(p.watch.hasAttribute("data-mini"), true);
  assert.equal(p.view.pip.title, "退出小窗");
  assert.equal(p.view.pip.getAttribute("aria-pressed"), "true");
  assert.deepEqual(p.messages.at(-1), { type: "mini", value: true, portrait: true });

  // Controls auto-hide in mini-window mode.
  p.watch.dispatchEvent(new Event("pointermove"));
  p.advance(1500);
  assert.equal(p.watch.dataset.idle, "true");

  // Entering fullscreen clears mini mode.
  await p.run("toggleFullscreen(state.player)");
  assert.equal(p.watch.hasAttribute("data-mini"), false);
  assert.equal(p.watch.hasAttribute("data-fullscreen"), true);
  assert.equal(p.view.pip.title, "小窗播放");

  // Native minichange event restores mini layout and clears fullscreen.
  p.window.dispatchEvent(Object.assign(new Event("hongguo:minichange"), { detail: true }));
  assert.equal(p.watch.hasAttribute("data-mini"), true);
  assert.equal(p.watch.hasAttribute("data-fullscreen"), false);

  // Leaving player exits native mini mode.
  p.run("state.playing = null;");
  await p.run("leavePlayer()");
  assert.equal(p.watch.hasAttribute("data-mini"), false);
  assert.deepEqual(p.messages.at(-1), { type: "mini", value: false });
});

test("browser PiP preserves the same video element across episode auto-advance and exits on leave", async () => {
  const timers = new Map();
  let clock = 0;
  let timerId = 0;
  function element(tag = "div") {
    const attributes = new Map();
    const el = Object.assign(new EventTarget(), {
      tagName: tag.toUpperCase(),
      className: "",
      dataset: {},
      children: [],
      hidden: false,
      disabled: false,
      textContent: "",
      style: {},
      setAttribute: (key, value) => attributes.set(key, String(value)),
      getAttribute: key => attributes.get(key) ?? null,
      hasAttribute: key => attributes.has(key),
      removeAttribute: key => attributes.delete(key),
      toggleAttribute(key, enabled) { if (enabled) attributes.set(key, ""); else attributes.delete(key); },
      append(...nodes) {
        for (const n of nodes) {
          if (typeof n === "object" && n) {
            n.parentElement = this;
            this.children.push(n);
          }
        }
      },
      prepend(...nodes) {
        for (const n of nodes.reverse()) {
          if (typeof n === "object" && n) {
            n.parentElement = this;
            this.children.unshift(n);
          }
        }
      },
      replaceChildren(...nodes) {
        this.children = [];
        this.append(...nodes);
      },
      remove() {
        if (!this.parentElement) return;
        this.parentElement.children = this.parentElement.children.filter(c => c !== this);
        this.parentElement = null;
      },
      contains() { return false; },
      focus() { document.activeElement = this; },
      querySelector() { return null; },
      closest() { return null; },
    });
    if (tag === "video") {
      Object.assign(el, {
        paused: true,
        ended: false,
        duration: 60,
        currentTime: 0,
        readyState: 4,
        videoWidth: 720,
        videoHeight: 1280,
        seeking: false,
        error: null,
        src: "",
        load() {},
        pause() {
          this.paused = true;
          this.dispatchEvent(new Event("pause"));
        },
        play() {
          this.paused = false;
          this.dispatchEvent(new Event("play"));
          return Promise.resolve();
        },
        async requestPictureInPicture() {
          document.pictureInPictureElement = this;
          this.dispatchEvent(new Event("enterpictureinpicture"));
        },
      });
    }
    return el;
  }
  const watch = Object.assign(element("section"), {
    hovered: false,
    focused: false,
    querySelector() { return null; },
  });
  const shell = element("main");
  const document = Object.assign(new EventTarget(), {
    fullscreenElement: null,
    fullscreenEnabled: true,
    pictureInPictureEnabled: true,
    pictureInPictureElement: null,
    activeElement: null,
    querySelector: selector => selector === "#watch" ? watch : shell,
    querySelectorAll: () => [],
    createElement: tag => element(tag),
    createElementNS: (_ns, tag) => element(tag),
    createTextNode: text => ({ textContent: text }),
    async exitFullscreen() {
      document.fullscreenElement = null;
      document.dispatchEvent(new Event("fullscreenchange"));
    },
    async exitPictureInPicture() {
      const prev = document.pictureInPictureElement;
      document.pictureInPictureElement = null;
      prev?.dispatchEvent(new Event("leavepictureinpicture"));
    },
  });
  const window = new EventTarget();
  let playCalls = 0;
  const fetch = (url, options = {}) => {
    if (url === "api/preferences") return new Promise(() => {});
    if (url === "api/play" && options.method === "POST") {
      playCalls += 1;
      return Promise.resolve({
        ok: true,
        status: 200,
        json: async () => ({
          token: `pip-tok-${playCalls}`,
          scope: "full",
          quality: 720,
          qualities: [720],
          recoverable: false,
          compatible: false,
          cached: false,
        }),
      });
    }
    return Promise.resolve({ ok: true, status: 200, json: async () => ({}) });
  };
  const context = vm.createContext({
    document,
    window,
    navigator: { platform: "MacIntel" },
    performance: { now: () => clock },
    Event,
    AbortController,
    AbortSignal,
    URLSearchParams,
    MediaError: { MEDIA_ERR_DECODE: 3, MEDIA_ERR_SRC_NOT_SUPPORTED: 4 },
    HTMLVideoElement: function () {},
    discoveryState: () => ({}),
    shouldPreferAvc: () => false,
    shouldUseHighSpeedMse: () => false,
    attachHighSpeedMse: () => { throw new Error("unexpected mse"); },
    attachDanmaku: () => ({ update() {}, destroy() {} }),
    danmakuOptions: [],
    frameOptions: [["fit", "适应"]],
    speedSteps: [100, 150, 200],
    fetch,
    setTimeout: (callback, delay) => { timers.set(++timerId, { callback, at: clock + delay }); return timerId; },
    clearTimeout: id => timers.delete(id),
    setInterval: () => 0,
    clearInterval() {},
  });
  vm.runInContext(source, context);
  const episodes = [
    { id: "ep1", number: 1, available: true, full: true },
    { id: "ep2", number: 2, available: true, full: true },
  ];
  vm.runInContext(`
    state.preferences.auto_next = true;
    state.preferences.season_autoplay = false;
    state.detail = { series: { id: "s1", title: "画中画测试" }, episodes: ${JSON.stringify(episodes)} };
  `, context);

  await vm.runInContext("openPlayer(state.detail.episodes[0], 0);", context);
  const firstVideo = vm.runInContext("state.playing.video", context);
  assert.ok(vm.runInContext("state.player.pip", context));

  // Enter browser PiP.
  await vm.runInContext("togglePip(state.player);", context);
  assert.equal(document.pictureInPictureElement, firstVideo);
  assert.equal(vm.runInContext("state.player.pip.title", context), "退出小窗");
  assert.equal(vm.runInContext("state.player.pip.getAttribute('aria-pressed')", context), "true");

  // Episode 1 ends -> auto-advance to episode 2 must reuse firstVideo and keep PiP active.
  firstVideo.ended = true;
  firstVideo.paused = true;
  firstVideo.dispatchEvent(new Event("pause"));
  firstVideo.dispatchEvent(new Event("ended"));
  await new Promise(resolve => setImmediate(resolve));

  const secondVideo = vm.runInContext("state.playing.video", context);
  assert.equal(vm.runInContext("state.player.index", context), 1);
  assert.equal(secondVideo, firstVideo);
  assert.equal(document.pictureInPictureElement, firstVideo);
  assert.equal(secondVideo.src, "media/pip-tok-2");
  assert.equal(vm.runInContext("state.player.pip.title", context), "退出小窗");

  // Leaving player exits browser PiP.
  await vm.runInContext("leavePlayer();", context);
  assert.equal(document.pictureInPictureElement, null);
});


test("uses direct_url when provided and falls back in-place to proxy before recover", async () => {
  const timers = new Map();
  let clock = 0;
  let timerId = 0;
  function element(tag = "div") {
    const attributes = new Map();
    const children = [];
    const el = Object.assign(new EventTarget(), {
      tagName: tag.toUpperCase(),
      dataset: {},
      style: {},
      children,
      hidden: false,
      disabled: false,
      textContent: "",
      title: "",
      value: "",
      parentElement: null,
      setAttribute: (key, value) => attributes.set(key, String(value)),
      getAttribute: key => attributes.get(key) ?? null,
      hasAttribute: key => attributes.has(key),
      removeAttribute(key) {
        attributes.delete(key);
        if (key === "src") this.src = "";
      },
      toggleAttribute(key, enabled) { if (enabled) attributes.set(key, ""); else attributes.delete(key); },
      focus() {},
      scrollIntoView() {},
      append(...nodes) {
        for (const node of nodes) {
          if (node && typeof node === "object") {
            node.parentElement = el;
            children.push(node);
          }
        }
      },
      prepend(...nodes) {
        for (const node of nodes.reverse()) {
          if (node && typeof node === "object") {
            node.parentElement = el;
            children.unshift(node);
          }
        }
      },
      replaceChildren(...nodes) {
        for (const child of children) child.parentElement = null;
        children.length = 0;
        this.append(...nodes);
      },
      remove() {
        if (!this.parentElement) return;
        const list = this.parentElement.children;
        const i = list.indexOf(this);
        if (i >= 0) list.splice(i, 1);
        this.parentElement = null;
      },
      contains: () => false,
      matches: () => false,
      closest: () => null,
      querySelector: () => null,
      querySelectorAll: () => [],
      classList: { toggle() {}, add() {}, remove() {} },
    });
    if (tag === "video") {
      Object.assign(el, {
        src: "",
        paused: true,
        ended: false,
        seeking: false,
        currentTime: 0,
        duration: 120,
        readyState: 0,
        videoWidth: 1080,
        videoHeight: 1920,
        volume: 1,
        muted: false,
        playbackRate: 1,
        defaultPlaybackRate: 1,
        error: null,
        load() {},
        pause() {
          this.paused = true;
          this.dispatchEvent(new Event("pause"));
        },
        play() {
          this.paused = false;
          this.dispatchEvent(new Event("play"));
          return Promise.resolve();
        },
      });
    }
    return el;
  }
  const watch = Object.assign(element("section"), {
    hovered: false,
    focused: false,
    querySelector() { return null; },
  });
  const shell = element("main");
  const document = Object.assign(new EventTarget(), {
    fullscreenElement: null,
    fullscreenEnabled: true,
    pictureInPictureEnabled: false,
    pictureInPictureElement: null,
    activeElement: null,
    querySelector: selector => selector === "#watch" ? watch : shell,
    querySelectorAll: () => [],
    createElement: tag => element(tag),
    createElementNS: (_ns, tag) => element(tag),
    createTextNode: text => ({ textContent: text }),
  });
  const window = new EventTarget();
  let recoverCalls = 0;
  const directUrl = "https://v5-ex-reading-video-a.qznovelvod.com/clip-1080p.mp4?sign=abc";
  const backupDirectUrl = "https://v5-reading-video-b.qznovelvod.com/clip-1080p-backup.mp4?sign=def";

  const fetch = (url, options = {}) => {
    if (url === "api/preferences") return new Promise(() => {});
    if (String(url).startsWith("api/prefetch/")) {
      return Promise.resolve({ ok: true, status: 200, json: async () => ({ episodes: [] }) });
    }
    if (url === "api/play" && options.method === "POST") {
      return Promise.resolve({
        ok: true,
        status: 200,
        json: async () => ({
          token: "direct-tok-1",
          scope: "full",
          quality: 1080,
          qualities: [720, 1080],
          recoverable: true,
          compatible: false,
          cached: false,
          direct_url: directUrl,
        }),
      });
    }
    if (url === "api/play/direct-tok-1/recover" && options.method === "POST") {
      recoverCalls += 1;
      return Promise.resolve({
        ok: true,
        status: 200,
        json: async () => ({
          token: "direct-tok-2",
          scope: "full",
          quality: 1080,
          qualities: [720, 1080],
          recoverable: false,
          compatible: false,
          cached: false,
          direct_url: backupDirectUrl,
        }),
      });
    }
    return Promise.resolve({ ok: true, status: 200, json: async () => ({}) });
  };
  const context = vm.createContext({
    document,
    window,
    navigator: { platform: "MacIntel" },
    performance: { now: () => clock },
    Event,
    AbortController,
    AbortSignal,
    URLSearchParams,
    MediaError: { MEDIA_ERR_DECODE: 3, MEDIA_ERR_SRC_NOT_SUPPORTED: 4 },
    HTMLVideoElement: function () {},
    discoveryState: () => ({}),
    shouldPreferAvc: () => false,
    shouldUseHighSpeedMse: () => false,
    attachHighSpeedMse: () => { throw new Error("unexpected mse"); },
    attachDanmaku: () => ({ update() {}, destroy() {} }),
    danmakuOptions: [],
    frameOptions: [["fit", "适应"]],
    speedSteps: [100, 150, 200],
    fetch,
    setTimeout: (callback, delay) => { timers.set(++timerId, { callback, at: clock + delay }); return timerId; },
    clearTimeout: id => timers.delete(id),
    setInterval: () => 0,
    clearInterval() {},
  });
  vm.runInContext(source, context);
  vm.runInContext(`
    state.detail = {
      series: { id: "s1", title: "直连测试" },
      episodes: [{ id: "ep1", number: 1, available: true, full: true }],
    };
  `, context);

  // 1. Initial open uses direct_url directly.
  await vm.runInContext("openPlayer(state.detail.episodes[0], 0);", context);
  const video = vm.runInContext("state.playing.video", context);
  assert.equal(video.src, directUrl);
  assert.equal(vm.runInContext("state.playing.direct", context), true);
  assert.match(vm.runInContext("state.player.episodeLabel.textContent", context), /直连/);

  // 2. Direct CDN error falls back in-place to server proxy without calling /recover.
  video.currentTime = 12.5;
  video.dispatchEvent(new Event("error"));
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(recoverCalls, 0);
  assert.equal(video.src, "media/direct-tok-1");
  assert.equal(vm.runInContext("state.playing.direct", context), false);
  assert.equal(vm.runInContext("state.playing.directFailed", context), true);
  assert.match(vm.runInContext("state.player.episodeLabel.textContent", context), /代理/);

  // 3. Subsequent proxy error triggers /recover; candidate tries backupDirectUrl and adopts it on canplay.
  video.dispatchEvent(new Event("error"));
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(recoverCalls, 1);
  const stage = vm.runInContext("state.player.stage", context);
  const candidate = stage.children.find(child => child.tagName === "VIDEO" && child !== video);
  assert.ok(candidate);
  assert.equal(candidate.src, backupDirectUrl);
  candidate.dispatchEvent(new Event("canplay"));
  await new Promise(resolve => setImmediate(resolve));
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(vm.runInContext("state.playing.token", context), "direct-tok-2");
  assert.equal(vm.runInContext("state.playing.video.src", context), backupDirectUrl);
  assert.equal(vm.runInContext("state.playing.direct", context), true);
});


test("iOS Safari mobile browsers render fullscreen button, use webkitEnterFullscreen, and preserve video across episodes", async () => {
  const timers = new Map();
  let clock = 0;
  let timerId = 0;
  function element(tag = "div") {
    const attributes = new Map();
    const children = [];
    const el = Object.assign(new EventTarget(), {
      tagName: tag.toUpperCase(),
      className: "",
      dataset: {},
      style: {},
      children,
      hidden: false,
      disabled: false,
      textContent: "",
      title: "",
      value: "",
      parentElement: null,
      setAttribute: (key, value) => attributes.set(key, String(value)),
      getAttribute: key => attributes.get(key) ?? null,
      hasAttribute: key => attributes.has(key),
      removeAttribute(key) {
        attributes.delete(key);
        if (key === "src") this.src = "";
      },
      toggleAttribute(key, enabled) { if (enabled) attributes.set(key, ""); else attributes.delete(key); },
      focus() {},
      scrollIntoView() {},
      append(...nodes) {
        for (const node of nodes) {
          if (node && typeof node === "object") {
            node.parentElement = el;
            children.push(node);
          }
        }
      },
      prepend(...nodes) {
        for (const node of nodes.reverse()) {
          if (node && typeof node === "object") {
            node.parentElement = el;
            children.unshift(node);
          }
        }
      },
      replaceChildren(...nodes) {
        for (const child of children) child.parentElement = null;
        children.length = 0;
        this.append(...nodes);
      },
      remove() {
        if (!this.parentElement) return;
        const list = this.parentElement.children;
        const i = list.indexOf(this);
        if (i >= 0) list.splice(i, 1);
        this.parentElement = null;
      },
      contains: () => false,
      matches: () => false,
      closest: () => null,
      querySelector: () => null,
      querySelectorAll: () => [],
    });
    if (tag === "video") {
      Object.assign(el, {
        src: "",
        paused: true,
        ended: false,
        seeking: false,
        currentTime: 0,
        duration: 90,
        readyState: 4,
        videoWidth: 720,
        videoHeight: 1280,
        error: null,
        webkitSupportsFullscreen: true,
        webkitDisplayingFullscreen: false,
        load() {},
        pause() {
          this.paused = true;
          this.dispatchEvent(new Event("pause"));
        },
        play() {
          this.paused = false;
          this.dispatchEvent(new Event("play"));
          return Promise.resolve();
        },
        webkitEnterFullscreen() {
          this.webkitDisplayingFullscreen = true;
          this.dispatchEvent(new Event("webkitbeginfullscreen"));
        },
        webkitExitFullscreen() {
          this.webkitDisplayingFullscreen = false;
          this.dispatchEvent(new Event("webkitendfullscreen"));
        },
      });
    }
    return el;
  }
  const watch = Object.assign(element("section"), {
    hovered: false,
    focused: false,
    querySelector() { return null; },
  });
  const shell = element("main");
  const document = Object.assign(new EventTarget(), {
    fullscreenElement: null,
    fullscreenEnabled: false,
    pictureInPictureEnabled: false,
    pictureInPictureElement: null,
    activeElement: null,
    querySelector: selector => selector === "#watch" ? watch : shell,
    querySelectorAll: () => [],
    createElement: tag => element(tag),
    createElementNS: (_ns, tag) => element(tag),
    createTextNode: text => ({ textContent: text }),
  });
  const window = new EventTarget();
  let playCalls = 0;
  const fetch = (url, options = {}) => {
    if (url === "api/preferences") return new Promise(() => {});
    if (String(url).startsWith("api/prefetch/")) {
      return Promise.resolve({ ok: true, status: 200, json: async () => ({ episodes: [] }) });
    }
    if (url === "api/play" && options.method === "POST") {
      playCalls += 1;
      return Promise.resolve({
        ok: true,
        status: 200,
        json: async () => ({
          token: `ios-tok-${playCalls}`,
          scope: "full",
          quality: 720,
          qualities: [720],
          recoverable: false,
          compatible: false,
          cached: false,
        }),
      });
    }
    return Promise.resolve({ ok: true, status: 200, json: async () => ({}) });
  };
  const context = vm.createContext({
    document,
    window,
    navigator: { platform: "iPhone" },
    performance: { now: () => clock },
    Event,
    AbortController,
    AbortSignal,
    URLSearchParams,
    MediaError: { MEDIA_ERR_DECODE: 3, MEDIA_ERR_SRC_NOT_SUPPORTED: 4 },
    HTMLVideoElement: function () {},
    discoveryState: () => ({}),
    shouldPreferAvc: () => false,
    shouldUseHighSpeedMse: () => false,
    attachHighSpeedMse: () => { throw new Error("unexpected mse"); },
    attachDanmaku: () => ({ update() {}, destroy() {} }),
    danmakuOptions: [],
    frameOptions: [["fit", "适应"]],
    speedSteps: [100, 150, 200],
    fetch,
    setTimeout: (callback, delay) => { timers.set(++timerId, { callback, at: clock + delay }); return timerId; },
    clearTimeout: id => timers.delete(id),
    setInterval: () => 0,
    clearInterval() {},
  });
  vm.runInContext(source, context);
  const episodes = [
    { id: "ep1", number: 1, available: true, full: true },
    { id: "ep2", number: 2, available: true, full: true },
  ];
  vm.runInContext(`
    state.preferences.auto_next = true;
    state.preferences.season_autoplay = false;
    state.detail = { series: { id: "s1", title: "iOS 全屏测试" }, episodes: ${JSON.stringify(episodes)} };
  `, context);

  await vm.runInContext("openPlayer(state.detail.episodes[0], 0);", context);
  const firstVideo = vm.runInContext("state.playing.video", context);
  assert.ok(vm.runInContext("state.player.fullscreen", context));

  await vm.runInContext("toggleFullscreen(state.player);", context);
  assert.equal(firstVideo.webkitDisplayingFullscreen, true);
  assert.equal(vm.runInContext("state.player.fullscreen.title", context), "退出全屏");
  assert.equal(vm.runInContext("state.player.fullscreen.getAttribute('aria-pressed')", context), "true");

  // Episode 1 ends -> auto-advance reuses firstVideo so iOS native fullscreen stays active.
  firstVideo.ended = true;
  firstVideo.paused = true;
  firstVideo.dispatchEvent(new Event("pause"));
  firstVideo.dispatchEvent(new Event("ended"));
  await new Promise(resolve => setImmediate(resolve));

  const secondVideo = vm.runInContext("state.playing.video", context);
  assert.equal(vm.runInContext("state.player.index", context), 1);
  assert.equal(secondVideo, firstVideo);
  assert.equal(secondVideo.webkitDisplayingFullscreen, true);
  assert.equal(secondVideo.src, "media/ios-tok-2");

  // Leaving player exits native iOS video fullscreen.
  await vm.runInContext("leavePlayer();", context);
  assert.equal(firstVideo.webkitDisplayingFullscreen, false);
});

test("browsers without DOM or native video fullscreen fall back to page theater fullscreen without hiding the button", async () => {
  const p = player(false);
  p.document.fullscreenEnabled = false;
  p.watch.requestFullscreen = undefined;
  await p.run("toggleFullscreen(state.player)");
  assert.equal(p.watch.hasAttribute("data-fullscreen"), true);
  assert.equal(p.view.fullscreen.hidden, undefined);
  assert.equal(p.view.fullscreen.title, "退出全屏");
  assert.equal(p.view.fullscreen.getAttribute("aria-pressed"), "true");
  p.advance(1500);
  assert.equal(p.watch.dataset.idle, "true");
  await p.run("toggleFullscreen(state.player)");
  assert.equal(p.watch.hasAttribute("data-fullscreen"), false);
  assert.equal(p.view.fullscreen.title, "全屏");
});
