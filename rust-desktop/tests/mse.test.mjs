// SPDX-License-Identifier: GPL-3.0-only
import assert from "node:assert/strict";
import test from "node:test";
import { findSegmentIndex, isWebKitEngine, shouldPreferAvc, shouldUseHighSpeedMse } from "../ui/mse.js";

test("detects WebKit vs Chromium/Edge engines accurately", () => {
  const macWkWebView = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko)";
  const winWebView2 = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36 Edg/134.0.0.0";
  assert.equal(isWebKitEngine(macWkWebView), true);
  assert.equal(isWebKitEngine(winWebView2), false);

  const prev = globalThis.MediaSource;
  globalThis.MediaSource = function MediaSource() {};
  try {
    assert.equal(shouldUseHighSpeedMse(2.0, macWkWebView), false);
    assert.equal(shouldUseHighSpeedMse(2.5, macWkWebView), true);
    assert.equal(shouldUseHighSpeedMse(3.0, macWkWebView), true);
    assert.equal(shouldUseHighSpeedMse(2.5, winWebView2), false);
    assert.equal(shouldUseHighSpeedMse(3.0, winWebView2), false);
  } finally {
    if (prev === undefined) delete globalThis.MediaSource;
    else globalThis.MediaSource = prev;
  }
});

test("maps timestamps to PTS-aligned segment indices", () => {
  const segments = [
    { index: 0, start: 0.067, end: 5.0 },
    { index: 1, start: 5.0, end: 10.133 },
    { index: 2, start: 10.133, end: 15.5 },
  ];
  assert.equal(findSegmentIndex(segments, 0), 0);
  assert.equal(findSegmentIndex(segments, 10.0), 1);
  assert.equal(findSegmentIndex(segments, 10.133), 2);
  assert.equal(findSegmentIndex(segments, 999), 2);
  assert.equal(findSegmentIndex([], 1), -1);
});

test("prefers AVC when platform lacks native HEVC decoding", () => {
  const noHevc = { canPlayType: () => "" };
  const maybeOnly = { canPlayType: () => "maybe" };
  const hvc1Supported = { canPlayType: mime => (mime.includes("hvc1") ? "probably" : "") };
  const hev1Supported = { canPlayType: mime => (mime.includes("hev1") ? "probably" : "") };

  assert.equal(shouldPreferAvc(noHevc), true);
  assert.equal(shouldPreferAvc(maybeOnly), true);
  assert.equal(shouldPreferAvc(hvc1Supported), false);
  assert.equal(shouldPreferAvc(hev1Supported), false);
  assert.equal(shouldPreferAvc(null), false);
});
