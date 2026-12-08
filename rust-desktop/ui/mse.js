// SPDX-License-Identifier: GPL-3.0-only
// High-speed (>2x) MediaSource playback for WebKit/WKWebView.
// Apple's AVPlayer switches progressive MP4 playback to keyframe-only trick play
// above 2.0x; feeding keyframe-aligned fMP4 segments via MediaSource routes
// playback through AVSampleBufferDisplayLayer with full-rate video frames.

const LOOKAHEAD_SECS = 20;
const MIN_LOOKAHEAD_SEGMENTS = 3;

export function isWebKitEngine(ua = typeof navigator === "object" ? navigator.userAgent : "") {
  return /AppleWebKit\//i.test(ua) && !/(Chrome|Chromium|Edg|OPR)\//i.test(ua);
}

export function shouldUseHighSpeedMse(rate, ua) {
  return rate > 2 && typeof MediaSource === "function" && isWebKitEngine(ua);
}

// Windows 10 WebView2 lacks an HEVC decoder by default and silently renders
// HEVC streams as a black screen with audio. Probe HEVC playback support so
// platforms without native HEVC decoding request H.264/AVC upfront.
export function shouldPreferAvc(videoLike) {
  const probe = videoLike ?? (typeof document === "object" ? document.createElement("video") : null);
  if (!probe || typeof probe.canPlayType !== "function") return false;
  return probe.canPlayType('video/mp4; codecs="hvc1.1.6.L93.B0"') !== "probably"
    && probe.canPlayType('video/mp4; codecs="hev1.1.6.L93.B0"') !== "probably";
}

export function findSegmentIndex(segments, time) {
  if (!segments.length) return -1;
  const target = Number.isFinite(time) ? Math.max(0, time) : 0;
  for (let i = 0; i < segments.length; i++) {
    if (target < segments[i].end) return i;
  }
  return segments.length - 1;
}

function isRangeCovered(buffered, start, end) {
  if (!buffered || buffered.length === 0) return false;
  const probe = start + (end - start) * 0.5;
  for (let i = 0; i < buffered.length; i++) {
    if (buffered.start(i) <= probe + 0.05 && buffered.end(i) >= probe - 0.05) {
      return true;
    }
  }
  return false;
}

export function isSegmentBuffered(buffered, seg, isLast = false, tailAppended = false) {
  if (!seg) return true;
  if (isRangeCovered(buffered, seg.start, seg.end)) return true;
  if (isLast && tailAppended && buffered && buffered.length > 0) {
    // WebKit computes SourceBuffer.buffered as the intersection of video and audio tracks.
    // If one track finishes slightly earlier than the other, buffered.end stops before the
    // nominal segment midpoint; treat the tail as buffered once appended unless evicted.
    const lastEnd = buffered.end(buffered.length - 1);
    if (lastEnd >= Math.max(0, seg.start - 5)) return true;
  }
  return false;
}

function waitUpdateEnd(sourceBuffer, signal) {
  if (!sourceBuffer.updating) return Promise.resolve();
  return new Promise((resolve, reject) => {
    const done = () => {
      sourceBuffer.removeEventListener("updateend", done);
      sourceBuffer.removeEventListener("error", fail);
      signal.removeEventListener("abort", abort);
      resolve();
    };
    const fail = () => {
      sourceBuffer.removeEventListener("updateend", done);
      sourceBuffer.removeEventListener("error", fail);
      signal.removeEventListener("abort", abort);
      reject(new Error("SourceBuffer 更新失败"));
    };
    const abort = () => {
      sourceBuffer.removeEventListener("updateend", done);
      sourceBuffer.removeEventListener("error", fail);
      reject(new DOMException("Aborted", "AbortError"));
    };
    sourceBuffer.addEventListener("updateend", done);
    sourceBuffer.addEventListener("error", fail);
    signal.addEventListener("abort", abort, { once: true });
  });
}

async function fetchBytes(url, signal, retries = 2) {
  let lastError = null;
  for (let attempt = 0; attempt <= retries; attempt++) {
    if (attempt > 0) {
      await new Promise((resolve, reject) => {
        const timer = setTimeout(() => {
          signal.removeEventListener("abort", onAbort);
          resolve();
        }, 180 * attempt);
        const onAbort = () => {
          clearTimeout(timer);
          reject(new DOMException("Aborted", "AbortError"));
        };
        if (signal.aborted) onAbort();
        else signal.addEventListener("abort", onAbort, { once: true });
      });
    }
    try {
      const response = await fetch(url, { signal, cache: "no-store" });
      if (response.ok) return await response.arrayBuffer();
      lastError = new Error(`媒体分片读取失败 (${response.status})`);
      if (response.status >= 400 && response.status < 500 && response.status !== 408 && response.status !== 429) {
        throw lastError;
      }
    } catch (error) {
      if (signal.aborted || error?.name === "AbortError") throw error;
      lastError = error;
    }
  }
  throw lastError || new Error("媒体分片读取失败");
}

export function attachHighSpeedMse(video, token, options = {}) {
  const controller = new AbortController();
  const { signal } = controller;
  const startTime = Number.isFinite(options.startTime) ? Math.max(0, options.startTime) : 0;
  let blobUrl = null;
  let fetchController = null;
  let activeFetchIndex = -1;
  let destroyed = false;
  let failed = false;
  let errorHandler = options.onError || null;

  const setErrorHandler = handler => {
    errorHandler = typeof handler === "function" ? handler : null;
  };

  const fail = error => {
    if (destroyed || failed || signal.aborted) return;
    failed = true;
    destroy();
    errorHandler?.(error);
  };

  const destroy = () => {
    if (destroyed) return;
    destroyed = true;
    fetchController?.abort();
    fetchController = null;
    controller.abort();
    if (blobUrl) {
      URL.revokeObjectURL(blobUrl);
      blobUrl = null;
    }
  };

  (async () => {
    try {
      const response = await fetch(`media/${token}/fmp4/manifest`, { signal, cache: "no-store" });
      if (!response.ok) throw new Error(`媒体索引读取失败 (${response.status})`);
      const manifest = await response.json();
      if (destroyed || signal.aborted) return;
      if (!manifest?.mime || !Array.isArray(manifest.segments) || !manifest.segments.length) {
        throw new Error("媒体索引无效");
      }
      if (!MediaSource.isTypeSupported(manifest.mime)) {
        throw new Error(`不支持的 MSE 编码: ${manifest.mime}`);
      }

      const mediaSource = new MediaSource();
      blobUrl = URL.createObjectURL(mediaSource);
      const openPromise = new Promise((resolve, reject) => {
        const onOpen = () => {
          signal.removeEventListener("abort", onAbort);
          resolve();
        };
        const onAbort = () => {
          mediaSource.removeEventListener("sourceopen", onOpen);
          reject(new DOMException("Aborted", "AbortError"));
        };
        mediaSource.addEventListener("sourceopen", onOpen, { once: true });
        signal.addEventListener("abort", onAbort, { once: true });
      });

      video.src = blobUrl;
      await openPromise;
      if (destroyed || signal.aborted) return;

      if (Number.isFinite(manifest.duration) && manifest.duration > 0) {
        try {
          mediaSource.duration = manifest.duration;
        } catch {}
      }
      const sourceBuffer = mediaSource.addSourceBuffer(manifest.mime);
      const initBytes = await fetchBytes(`media/${token}/fmp4/init`, signal);
      if (destroyed || signal.aborted) return;
      await waitUpdateEnd(sourceBuffer, signal);
      sourceBuffer.appendBuffer(initBytes);
      await waitUpdateEnd(sourceBuffer, signal);
      if (destroyed || signal.aborted) return;

      const segments = manifest.segments;
      const appended = new Set();
      let tailAppended = false;
      let initialized = false;
      let pumping = false;
      let dirty = false;

      const isBuffered = index => {
        const seg = segments[index];
        if (!seg) return true;
        if (!appended.has(index)) return false;
        return isSegmentBuffered(
          sourceBuffer.buffered,
          seg,
          index === segments.length - 1,
          tailAppended,
        );
      };

      const appendWithEviction = async bytes => {
        if (mediaSource.readyState === "closed") {
          throw new Error("MediaSource 已关闭");
        }
        await waitUpdateEnd(sourceBuffer, signal);
        try {
          sourceBuffer.appendBuffer(bytes);
          await waitUpdateEnd(sourceBuffer, signal);
        } catch (error) {
          if (error?.name !== "QuotaExceededError") throw error;
          const now = Number.isFinite(video.currentTime) ? video.currentTime : 0;
          if (now > 12 && sourceBuffer.buffered.length > 0) {
            const removeStart = sourceBuffer.buffered.start(0);
            const keepBehind = now > 30 ? 25 : 8;
            const removeEnd = Math.max(removeStart, now - keepBehind);
            if (removeEnd > removeStart + 1) {
              sourceBuffer.remove(removeStart, removeEnd);
              await waitUpdateEnd(sourceBuffer, signal);
              for (const idx of [...appended]) {
                if (segments[idx] && segments[idx].end <= removeEnd) {
                  appended.delete(idx);
                  if (idx === segments.length - 1) tailAppended = false;
                }
              }
            }
          }
          sourceBuffer.appendBuffer(bytes);
          await waitUpdateEnd(sourceBuffer, signal);
        }
      };

      const nextMissingIndex = () => {
        const anchor = initialized ? (video.currentTime || 0) : startTime;
        const base = findSegmentIndex(segments, anchor);
        if (base < 0) return -1;
        // Include the preceding segment when seeking right onto a segment boundary
        // so B-frame composition offsets never leave a gap before currentTime.
        if (base > 0 && anchor - segments[base].start < 0.35 && !isBuffered(base - 1)) {
          return base - 1;
        }
        for (let i = base; i < segments.length; i++) {
          const withinCount = i - base < MIN_LOOKAHEAD_SEGMENTS;
          const withinTime = segments[i].start - anchor <= LOOKAHEAD_SECS;
          if (!withinCount && !withinTime) break;
          if (!isBuffered(i)) return i;
        }
        return -1;
      };

      const pump = async () => {
        if (destroyed || signal.aborted) return;
        if (pumping) {
          dirty = true;
          return;
        }
        pumping = true;
        try {
          while (!destroyed && !signal.aborted) {
            dirty = false;
            const index = nextMissingIndex();
            if (index < 0) {
              if (
                initialized &&
                isBuffered(segments.length - 1) &&
                mediaSource.readyState === "open" &&
                !sourceBuffer.updating
              ) {
                try {
                  mediaSource.endOfStream();
                } catch {}
              }
              if (!dirty) break;
              continue;
            }
            activeFetchIndex = index;
            fetchController = new AbortController();
            const onParentAbort = () => fetchController?.abort();
            signal.addEventListener("abort", onParentAbort, { once: true });
            let bytes;
            try {
              bytes = await fetchBytes(`media/${token}/fmp4/segment/${index}`, fetchController.signal);
            } catch (error) {
              if (signal.aborted || destroyed) return;
              if (error?.name === "AbortError") {
                dirty = true;
                continue;
              }
              throw error;
            } finally {
              signal.removeEventListener("abort", onParentAbort);
              fetchController = null;
              activeFetchIndex = -1;
            }
            if (destroyed || signal.aborted) return;
            await appendWithEviction(bytes);
            if (destroyed || signal.aborted) return;
            appended.add(index);
            if (index === segments.length - 1) tailAppended = true;
            const buffered = sourceBuffer.buffered;
            if (!initialized) {
              initialized = true;
              if (startTime > 0) {
                let target = Math.min(startTime, Math.max(0, manifest.duration - 0.5));
                if (buffered.length > 0 && target < buffered.start(0)) {
                  target = buffered.start(0);
                }
                video.currentTime = target;
              } else if (buffered.length > 0 && video.currentTime < buffered.start(0)) {
                video.currentTime = buffered.start(0);
              }
              options.onReady?.();
            } else if (video.seeking && index === 0 && buffered.length > 0) {
              const firstStart = buffered.start(0);
              if (video.currentTime < firstStart && firstStart - video.currentTime < 0.6) {
                video.currentTime = firstStart;
              }
            }
          }
        } catch (error) {
          fail(error);
        } finally {
          pumping = false;
        }
      };

      const onSeek = () => {
        if (destroyed || signal.aborted || !initialized) return;
        const wanted = findSegmentIndex(segments, video.currentTime || 0);
        if (wanted >= 0 && !isBuffered(wanted) && activeFetchIndex >= 0 && activeFetchIndex !== wanted) {
          fetchController?.abort();
        }
        pump();
      };

      for (const event of ["timeupdate", "waiting", "play"]) {
        video.addEventListener(event, pump, { signal });
      }
      video.addEventListener("seeking", onSeek, { signal });
      pump();
    } catch (error) {
      fail(error);
    }
  })();

  return { destroy, setErrorHandler };
}
