import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import vm from "node:vm";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const uiDir = path.join(__dirname, "..", "ui");

function loadWorkletClass(workletSampleRate) {
  const code = fs.readFileSync(path.join(uiDir, "audio-worklet.js"), "utf8");
  let registered = null;
  class FakeAudioWorkletProcessor {
    constructor() {
      this.port = { onmessage: null };
    }
  }
  const globals = {
    Float32Array,
    Math,
    AudioWorkletProcessor: FakeAudioWorkletProcessor,
    registerProcessor: (_name, cls) => {
      registered = cls;
    },
  };
  if (workletSampleRate !== undefined) {
    globals.sampleRate = workletSampleRate;
  }
  const ctx = vm.createContext(globals);
  vm.runInContext(code, ctx);
  assert.ok(registered, "PcmRingProcessor should register");
  return registered;
}

function loadPlayerHelpers() {
  const code = fs.readFileSync(path.join(uiDir, "player.js"), "utf8");
  const ctx = vm.createContext({
    Float32Array,
    Int16Array,
    Int32Array,
    Uint8Array,
    ArrayBuffer,
    DataView,
    URLSearchParams,
    Math,
  });
  ctx.globalThis = ctx;
  vm.runInContext(code, ctx);
  assert.ok(ctx.__qsPlayerHelpers);
  return ctx.__qsPlayerHelpers;
}

test("PcmRingProcessor handles push, bounds, drift crossfade, underrun, and reset", () => {
  const Proc = loadWorkletClass();
  const p = new Proc();

  // Short right channel must fall back to left instead of writing NaN.
  const left = new Float32Array(5000).fill(0.5);
  const right = new Float32Array(100).fill(0.25);
  p.port.onmessage({ data: { type: "push", left, right } });
  const outL = new Float32Array(128);
  const outR = new Float32Array(128);
  p.process([], [[outL, outR]]);
  assert.ok(!Number.isNaN(outR[120]), "short right channel must not emit NaN");
  assert.equal(outR[50], 0.25);
  assert.equal(outR[120], 0.5);

  // Trigger drift trim (>11520 samples at 48kHz -> trimmed to 4800 with crossfade).
  const big = new Float32Array(8000).fill(1.0);
  p.port.onmessage({ data: { type: "push", left: big, right: big } });
  assert.equal(p.buffered, 4800);
  assert.ok(p.left[p.readPos] >= 0.4 && p.left[p.readPos] <= 1.0);

  // Overflow past capacity (>28800 samples) clamps cleanly without negative or runaway buffer.
  const huge = new Float32Array(32000).fill(0.75);
  p.port.onmessage({ data: { type: "push", left: huge, right: huge } });
  assert.equal(p.buffered, 4800);

  // Reset clears buffer completely.
  p.port.onmessage({ data: { type: "reset" } });
  assert.equal(p.buffered, 0);
  assert.equal(p.playing, false);

  // Wrap-around drift crossfade across capacity boundary (28800).
  const chunk = new Float32Array(12000).fill(0.2);
  p.port.onmessage({ data: { type: "push", left: chunk, right: chunk } });
  const drainL = new Float32Array(128);
  const drainR = new Float32Array(128);
  for (let i = 0; i < 40; i++) p.process([], [[drainL, drainR]]);
  p.port.onmessage({ data: { type: "push", left: new Float32Array(22000).fill(0.8), right: new Float32Array(22000).fill(0.8) } });
  assert.equal(p.buffered, 4800);
});

test("player.js closes newly created decoder if configure throws", () => {
  const { configureWithCloseOnError } = loadPlayerHelpers();
  let closed = 0;
  const badDecoder = {
    configure: () => { throw new Error("unsupported"); },
    close: () => { closed += 1; },
  };
  assert.throws(() => configureWithCloseOnError(badDecoder, { codec: "av01" }));
  assert.equal(closed, 1);
});

test("player.js fragment parser rejects unanchored, duplicate, non-qst1, and malformed percent-encoding", () => {
  const { parseTicketStateFromHash, parseSessionEpoch, shouldHandleShortcut, computeFps } = loadPlayerHelpers();
  assert.deepEqual({ ...parseTicketStateFromHash("#ticket=qst1_abc") }, { state: "valid", value: "qst1_abc" });
  assert.deepEqual({ ...parseTicketStateFromHash("#foo_ticket=qst1_evil") }, { state: "absent", value: null });
  assert.deepEqual({ ...parseTicketStateFromHash("#ticket=qst1_a&ticket=qst1_b") }, { state: "invalid", value: null });
  assert.deepEqual({ ...parseTicketStateFromHash("#ticket=%E0%A4%A") }, { state: "invalid", value: null });
  assert.deepEqual({ ...parseTicketStateFromHash("#ticket=bad_prefix") }, { state: "invalid", value: null });
  assert.deepEqual({ ...parseTicketStateFromHash("") }, { state: "absent", value: null });
  assert.equal(parseSessionEpoch(0), 0);
  assert.equal(parseSessionEpoch(65535), 65535);
  assert.equal(parseSessionEpoch(-1), null);
  assert.equal(parseSessionEpoch(65536), null);
  assert.equal(parseSessionEpoch(Number.NaN), null);
  assert.equal(computeFps(30, 500), 60);
  assert.equal(computeFps(30, 1000), 30);
  assert.equal(computeFps(10, 0), 0);

  // [UI-11] Shortcut guard ignores modifiers and editable targets safely.
  assert.equal(shouldHandleShortcut({ key: "f", target: null }), true);
  assert.equal(shouldHandleShortcut({ key: "f", ctrlKey: true, target: { tagName: "DIV" } }), false);
  assert.equal(shouldHandleShortcut({ key: "h", metaKey: true, target: { tagName: "DIV" } }), false);
  assert.equal(shouldHandleShortcut({ key: "h", altKey: true, target: { tagName: "DIV" } }), false);
  assert.equal(shouldHandleShortcut({ key: "h", target: { tagName: "INPUT" } }), false);
  assert.equal(shouldHandleShortcut({ key: "h", target: { tagName: "TEXTAREA" } }), false);
  assert.equal(shouldHandleShortcut({ key: "h", target: { tagName: "SELECT" } }), false);
  assert.equal(shouldHandleShortcut({ key: "h", target: { tagName: "DIV", isContentEditable: true } }), false);
  assert.equal(shouldHandleShortcut({ key: "h", target: { tagName: "DIV" } }), true);
});

test("player.js always closes VideoFrame and AudioData even when callbacks throw", () => {
  const { consumeVideoFrame, consumeAudioData } = loadPlayerHelpers();

  let videoClosed = 0;
  const frame = { close: () => { videoClosed += 1; } };
  assert.throws(() => consumeVideoFrame(frame, () => { throw new Error("draw boom"); }));
  assert.equal(videoClosed, 1);

  let audioClosed = 0;
  const audioData = {
    numberOfChannels: 2,
    numberOfFrames: 64,
    format: "f32-planar",
    copyTo: () => { throw new Error("copy boom"); },
    close: () => { audioClosed += 1; },
  };
  assert.throws(() => consumeAudioData(audioData, () => {}));
  assert.equal(audioClosed, 1);
});

test("PcmRingProcessor scales buffer thresholds from worklet sampleRate", () => {
  const Proc44 = loadWorkletClass(44100);
  const p44 = new Proc44();
  assert.equal(p44.capacity, 26460);
  assert.equal(p44.prefillTarget, 4410);
  assert.equal(p44.maxBuffered, 10584);
  assert.equal(p44.trimTarget, 4410);

  const Proc16 = loadWorkletClass(16000);
  const p16 = new Proc16();
  assert.equal(p16.capacity, 9600);
  assert.equal(p16.prefillTarget, 1600);
  assert.equal(p16.maxBuffered, 3840);
  assert.equal(p16.trimTarget, 1600);
});

test("player.js audio failure policy backs off, caps to failed, ignores stale gen, and detects sample-rate changes", () => {
  const { recordRetry, nextAudioFailureAction, needsAudioContextReset } = loadPlayerHelpers();
  const retries = [];
  for (let i = 0; i < 5; i++) {
    const action = nextAudioFailureAction(3, 3, retries, (l) => recordRetry(l, 1000 + i * 100));
    assert.equal(action, "backoff");
  }
  // 6th failure within 5s window transitions to failed instead of retrying forever.
  assert.equal(
    nextAudioFailureAction(3, 3, retries, (l) => recordRetry(l, 1600)),
    "failed"
  );
  // Stale generation must not record a retry or mutate state.
  const staleRetries = [];
  assert.equal(
    nextAudioFailureAction(1, 2, staleRetries, (l) => recordRetry(l, 1000)),
    "stale"
  );
  assert.equal(staleRetries.length, 0);

  // After retry window elapses, retries are allowed again.
  assert.equal(
    nextAudioFailureAction(3, 3, retries, (l) => recordRetry(l, 7000)),
    "backoff"
  );

  assert.equal(needsAudioContextReset(48000, 44100), true);
  assert.equal(needsAudioContextReset(48000, 48000), false);
  assert.equal(needsAudioContextReset(null, 44100), false);
});

test("player.js attachAudioGraph commits atomically only after full connect", () => {
  const { attachAudioGraph } = loadPlayerHelpers();
  let committed = null;
  const fakeCtx = {
    destination: { id: "dest" },
    createGain: () => ({
      gain: { value: 0 },
      connect: () => {
        throw new Error("connect failed");
      },
    }),
  };
  assert.throws(() => {
    committed = attachAudioGraph(
      fakeCtx,
      () => ({ connect: () => {} }),
      0.5
    );
  });
  assert.equal(committed, null);

  let destConnected = null;
  const okGain = {
    gain: { value: 0 },
    connect: (target) => {
      destConnected = target;
    },
  };
  const okCtx = {
    destination: { id: "dest" },
    createGain: () => okGain,
  };
  let gainConnected = null;
  const okNode = {
    connect: (target) => {
      gainConnected = target;
    },
  };
  committed = attachAudioGraph(okCtx, () => okNode, 0.75);
  assert.equal(committed.node, okNode);
  assert.equal(committed.gain, okGain);
  assert.equal(okGain.gain.value, 0.75);
  assert.equal(gainConnected, okGain);
  assert.equal(destConnected, okCtx.destination);
});

async function flushMicrotasks(n = 64) {
  for (let i = 0; i < n; i++) {
    await Promise.resolve();
  }
}

function createPlayerBrowserHarness({
  onAudioConfigure,
  onAddModule,
  onAudioDecoderCreated,
  onVideoIsConfigSupported,
  initialAudioCtxState = "running",
  initialHash = "",
  hasVideoDecoder = true,
}) {
  const code = fs.readFileSync(path.join(uiDir, "player.js"), "utf8");
  const html = fs.readFileSync(path.join(uiDir, "index.html"), "utf8");
  const validIds = new Set([...html.matchAll(/\bid="([^"]+)"/g)].map((m) => m[1]));
  const elements = new Map();
  function getEl(id) {
    assert.ok(validIds.has(id), `Unknown DOM element id in test: "${id}"`);
    if (!elements.has(id)) {
      const classes = new Set();
      const listeners = new Map();
      elements.set(id, {
        id,
        value: id === "volume-slider" ? "1.0" : "",
        textContent: "",
        title: "",
        disabled: false,
        className: "",
        width: id === "video-canvas" ? 0 : undefined,
        height: id === "video-canvas" ? 0 : undefined,
        classList: {
          add: (...cs) => cs.forEach((c) => classes.add(c)),
          remove: (...cs) => cs.forEach((c) => classes.delete(c)),
          toggle: (c) => (classes.has(c) ? classes.delete(c) : classes.add(c)),
          contains: (c) => classes.has(c),
        },
        addEventListener: (ev, fn) => {
          listeners.set(ev, fn);
        },
        click: () => {
          const fn = listeners.get("click");
          if (fn) fn();
        },
        getContext: () => ({ drawImage: () => {} }),
        requestFullscreen: async () => {},
      });
    }
    return elements.get(id);
  }

  let wsInstance = null;
  let nowMs = 1000;
  let nextTimerId = 1;
  const timers = new Map();
  const audioCtxCreated = [];
  const audioConfigureCalls = [];
  const audioDecodersCreated = [];
  const videoDecodersCreated = [];
  const workletMessages = [];
  const sentMessages = [];
  let rafQueue = [];

  class FakeWebSocket {
    static OPEN = 1;
    constructor() {
      this.readyState = 1;
      this.binaryType = "";
      this.onmessage = null;
      this.onclose = null;
      wsInstance = this;
    }
    send(msg) {
      sentMessages.push(msg);
    }
  }

  class FakeAudioContext {
    constructor(opts) {
      this.sampleRate = opts.sampleRate;
      this.state = initialAudioCtxState;
      this.onstatechange = null;
      this.destination = { id: "dest" };
      this.audioWorklet = {
        addModule: async () => {
          if (onAddModule) await onAddModule(this);
        },
      };
      audioCtxCreated.push(this);
    }
    createGain() {
      return { gain: { value: 1 }, connect: () => {} };
    }
    async close() {
      this.state = "closed";
    }
    async resume() {}
  }

  class FakeAudioWorkletNode {
    constructor() {
      this.port = {
        postMessage: (msg) => {
          workletMessages.push(msg);
        },
      };
    }
    connect() {}
  }

  class FakeEncodedVideoChunk {
    constructor(init) {
      Object.assign(this, init);
    }
  }

  class FakeEncodedAudioChunk {
    constructor(init) {
      Object.assign(this, init);
    }
  }

  class FakeAudioDecoder {
    static async isConfigSupported() {
      return { supported: true };
    }
    constructor(init) {
      this.state = "unconfigured";
      this.decodeQueueSize = 0;
      this.decodeCalls = [];
      this.closed = false;
      this.outputCb = init?.output || null;
      this.errorCb = init?.error || null;
      audioDecodersCreated.push(this);
      if (onAudioDecoderCreated) onAudioDecoderCreated(this, init);
    }
    configure(cfg) {
      audioConfigureCalls.push(cfg);
      if (onAudioConfigure) onAudioConfigure(cfg, audioConfigureCalls.length);
      this.state = "configured";
    }
    decode(chunk) {
      this.decodeCalls.push(chunk);
    }
    close() {
      this.state = "closed";
      this.closed = true;
    }
  }

  class FakeVideoDecoder {
    static async isConfigSupported(cfg) {
      if (onVideoIsConfigSupported) return onVideoIsConfigSupported(cfg);
      return { supported: true };
    }
    constructor(init) {
      this.state = "unconfigured";
      this.decodeQueueSize = 0;
      this.configureCalls = [];
      this.decodeCalls = [];
      this.closed = false;
      this.outputCb = init?.output || null;
      this.errorCb = init?.error || null;
      videoDecodersCreated.push(this);
    }
    configure(cfg) {
      this.configureCalls.push(cfg);
      this.state = "configured";
    }
    decode(chunk) {
      this.decodeCalls.push(chunk);
    }
    close() {
      this.state = "closed";
      this.closed = true;
    }
  }

  const historyReplaced = [];
  const ctx = vm.createContext({
    Float32Array,
    Uint8Array,
    DataView,
    ArrayBuffer,
    URLSearchParams,
    Math,
    JSON,
    console: { warn: () => {}, log: () => {}, error: () => {} },
    performance: { now: () => nowMs },
    location: { protocol: "http:", host: "127.0.0.1:8080", pathname: "/", search: "", hash: initialHash },
    history: {
      replaceState: (_s, _t, url) => {
        historyReplaced.push(url);
      },
    },
    document: {
      getElementById: getEl,
      fullscreenElement: null,
      documentElement: { requestFullscreen: async () => {} },
      exitFullscreen: async () => {},
    },
    window: {
      addEventListener: () => {},
    },
    WebSocket: FakeWebSocket,
    AudioContext: FakeAudioContext,
    AudioWorkletNode: FakeAudioWorkletNode,
    AudioDecoder: FakeAudioDecoder,
    VideoDecoder: hasVideoDecoder ? FakeVideoDecoder : undefined,
    EncodedVideoChunk: FakeEncodedVideoChunk,
    EncodedAudioChunk: FakeEncodedAudioChunk,
    requestAnimationFrame: (fn) => {
      rafQueue.push(fn);
      return rafQueue.length;
    },
    setInterval: () => 0,
    setTimeout: (fn, delay) => {
      const id = nextTimerId++;
      timers.set(id, { fn, delay });
      return id;
    },
    clearTimeout: (id) => {
      timers.delete(id);
    },
  });
  ctx.globalThis = ctx;
  vm.runInContext(code, ctx);

  function makeAudioPacket(ptsUs = 0) {
    const ab = new ArrayBuffer(16);
    const dv = new DataView(ab);
    dv.setUint8(0, 2); // kind = audio
    dv.setUint8(1, 1);
    dv.setUint16(2, 0); // config_epoch (unused for audio)
    dv.setBigUint64(4, BigInt(ptsUs));
    return ab;
  }

  function makeVideoPacket(isKey, ptsUs = 1000, configEpoch = 1) {
    const ab = new ArrayBuffer(16);
    const dv = new DataView(ab);
    dv.setUint8(0, 1); // kind = video
    dv.setUint8(1, isKey ? 1 : 0);
    dv.setUint16(2, configEpoch & 0xffff);
    dv.setBigUint64(4, BigInt(ptsUs));
    return ab;
  }

  async function fireRetryTimers(advanceMs = 250) {
    nowMs += advanceMs;
    const due = [...timers.entries()].filter(([, t]) => t.delay === 250);
    for (const [id, t] of due) {
      timers.delete(id);
      t.fn();
    }
    await flushMicrotasks();
  }

  return {
    getWs: () => wsInstance,
    getEl,
    audioCtxCreated,
    audioConfigureCalls,
    audioDecodersCreated,
    videoDecodersCreated,
    workletMessages,
    sentMessages,
    timers,
    makeAudioPacket,
    makeVideoPacket,
    fireRetryTimers,
    stepRaf: () => {
      const pending = rafQueue;
      rafQueue = [];
      for (const fn of pending) fn();
    },
    sendVideoConfig: async ({ codec, width, height, fps, codec_string, session_epoch = 1 }) => {
      wsInstance.onmessage({
        data: JSON.stringify({
          type: "video_config",
          codec,
          session_epoch,
          width,
          height,
          fps,
          codec_string,
        }),
      });
      await flushMicrotasks();
    },
    sendVideoPacket: (isKey, ptsUs = 1000, configEpoch = 1) => {
      wsInstance.onmessage({ data: makeVideoPacket(isKey, ptsUs, configEpoch) });
    },
    sendAudioPacket: (ptsUs = 2000) => {
      wsInstance.onmessage({ data: makeAudioPacket(ptsUs) });
    },
    sendAudioConfig: async (sampleRate, channels = 2, enabled = true) => {
      wsInstance.onmessage({
        data: JSON.stringify({
          type: "audio_config",
          enabled,
          sample_rate: sampleRate,
          channels,
          frame_ms: 20,
        }),
      });
      await flushMicrotasks();
    },
    sendAudioBurst: async (count = 20) => {
      for (let i = 0; i < count; i++) {
        wsInstance.onmessage({ data: makeAudioPacket() });
      }
      await flushMicrotasks();
    },
  };
}

test("ensureAudioPipeline backs off and caps in failed when AudioDecoder.configure throws", async () => {
  const h = createPlayerBrowserHarness({
    onAudioConfigure: () => {
      throw new Error("configure boom");
    },
  });
  await flushMicrotasks();
  assert.ok(h.getWs(), "WebSocket should connect after capability probe");

  // 1st attempt throws in AudioDecoder.configure -> must enter backoff (NOT stay idle).
  await h.sendAudioConfig(48000, 2, true);
  assert.equal(h.audioConfigureCalls.length, 1);
  assert.equal(h.timers.size, 1);

  // Burst audio packets during backoff must NOT trigger a retry storm.
  await h.sendAudioBurst(25);
  assert.equal(h.audioConfigureCalls.length, 1);

  // Retries 2..5 enter backoff; 6th failure transitions permanently to failed (no timer).
  for (let attempt = 2; attempt <= 6; attempt++) {
    await h.fireRetryTimers();
    assert.equal(h.audioConfigureCalls.length, attempt);
    if (attempt < 6) {
      assert.equal(h.timers.size, 1);
    } else {
      assert.equal(h.timers.size, 0);
    }
  }

  // Subsequent audio packets and duplicate audio_config must remain stopped in failed state.
  await h.sendAudioBurst(25);
  await h.sendAudioConfig(48000, 2, true);
  assert.equal(h.audioConfigureCalls.length, 6);
});

test("ensureAudioPipeline preserves activeKey across mid-init config change and repeat-mismatch throw", async () => {
  let harness = null;
  let injectedMidInit = false;
  harness = createPlayerBrowserHarness({
    onAddModule: async (ctx) => {
      if (!injectedMidInit && ctx.sampleRate === 48000) {
        injectedMidInit = true;
        // Change server config mid-init so latestKey becomes "44100:2".
        harness.getWs().onmessage({
          data: JSON.stringify({
            type: "audio_config",
            enabled: true,
            sample_rate: 44100,
            channels: 2,
            frame_ms: 20,
          }),
        });
      }
    },
    onAudioConfigure: () => {
      throw new Error("decoder rejected 44100");
    },
  });
  await flushMicrotasks();
  assert.ok(harness.getWs());

  // Initial config 48000:2 switches mid-init to 44100:2, then configure throws for 44100:2.
  await harness.sendAudioConfig(48000, 2, true);
  assert.equal(harness.audioConfigureCalls.length, 1);
  assert.equal(harness.audioConfigureCalls[0].sampleRate, 44100);
  assert.equal(harness.timers.size, 1);

  // Duplicate audio_config for 44100:2 during backoff MUST be ignored (activeAudioKey preserved).
  await harness.sendAudioConfig(44100, 2, true);
  assert.equal(harness.audioConfigureCalls.length, 1);

  // Retries must NOT wipe audioRetryTimestamps, capping at 6th failure in failed state.
  for (let attempt = 2; attempt <= 6; attempt++) {
    await harness.fireRetryTimers();
    assert.equal(harness.audioConfigureCalls.length, attempt);
    assert.equal(harness.audioConfigureCalls[attempt - 1].sampleRate, 44100);
  }
  assert.equal(harness.timers.size, 0);
  await harness.sendAudioBurst(10);
  assert.equal(harness.audioConfigureCalls.length, 6);
});

test("ensureAudioPipeline cancels pending backoff timer on new config key and caps repeat-mismatch throws", async () => {
  let harness = null;
  let releaseAddModule = null;
  let hold44100 = false;
  harness = createPlayerBrowserHarness({
    onAddModule: async (ctx) => {
      if (hold44100 && ctx.sampleRate === 44100) {
        await new Promise((resolve) => {
          releaseAddModule = resolve;
        });
      }
    },
    onAudioConfigure: () => {
      throw new Error("boom");
    },
  });
  await flushMicrotasks();

  // Enter backoff for 48000:2 (pending timer).
  await harness.sendAudioConfig(48000, 2, true);
  assert.equal(harness.timers.size, 1);

  // Switch to 44100:2 while addModule is held -> stale 48000:2 timer MUST be cleared immediately.
  hold44100 = true;
  await harness.sendAudioConfig(44100, 2, true);
  assert.equal(harness.timers.size, 0);
  assert.ok(releaseAddModule, "44100 addModule should be in flight");
  releaseAddModule();
  await flushMicrotasks();
  assert.equal(harness.audioConfigureCalls.length, 2);
  assert.equal(harness.audioConfigureCalls[1].sampleRate, 44100);
  assert.equal(harness.timers.size, 1);

  // Repeat-mismatch throw test: 48000 -> 44100 -> 16000 on attempt 1, then fail retries 2..6 on 16000.
  let h2 = null;
  let phase = 0;
  h2 = createPlayerBrowserHarness({
    onAddModule: async (ctx) => {
      if (phase === 0 && ctx.sampleRate === 48000) {
        phase = 1;
        h2.getWs().onmessage({
          data: JSON.stringify({
            type: "audio_config",
            enabled: true,
            sample_rate: 44100,
            channels: 2,
            frame_ms: 20,
          }),
        });
      } else if (phase === 1 && ctx.sampleRate === 44100) {
        phase = 2;
        h2.getWs().onmessage({
          data: JSON.stringify({
            type: "audio_config",
            enabled: true,
            sample_rate: 16000,
            channels: 2,
            frame_ms: 20,
          }),
        });
      }
    },
    onAudioConfigure: () => {
      throw new Error("boom");
    },
  });
  await flushMicrotasks();

  // Attempt 1 throws before AudioDecoder.configure due to repeat mismatch; sets backoff for 16000:2.
  await h2.sendAudioConfig(48000, 2, true);
  assert.equal(h2.audioConfigureCalls.length, 0);
  assert.equal(h2.timers.size, 1);
  // Duplicate 16000:2 config during backoff must be ignored (activeAudioKey === "16000:2").
  await h2.sendAudioConfig(16000, 2, true);
  assert.equal(h2.audioConfigureCalls.length, 0);

  // Retries 2..6 hit configure and fail; retry 6 (6th total failure incl. attempt 1 throw) caps in failed!
  for (let i = 1; i <= 5; i++) {
    await h2.fireRetryTimers();
    assert.equal(h2.audioConfigureCalls.length, i);
    assert.equal(h2.audioConfigureCalls[i - 1].sampleRate, 16000);
  }
  assert.equal(h2.timers.size, 0);
});

test("ensureAudioPipeline replays re-enable arriving while cancelled init promise settles", async () => {
  const h = createPlayerBrowserHarness({});
  await flushMicrotasks();

  // Same-tick enable(48000) -> disable(48000) -> enable(44100) while 48000 init is queued.
  const ws = h.getWs();
  ws.onmessage({
    data: JSON.stringify({
      type: "audio_config",
      enabled: true,
      sample_rate: 48000,
      channels: 2,
      frame_ms: 20,
    }),
  });
  ws.onmessage({
    data: JSON.stringify({
      type: "audio_config",
      enabled: false,
      sample_rate: 48000,
      channels: 2,
      frame_ms: 20,
    }),
  });
  ws.onmessage({
    data: JSON.stringify({
      type: "audio_config",
      enabled: true,
      sample_rate: 44100,
      channels: 2,
      frame_ms: 20,
    }),
  });
  await flushMicrotasks(24);

  assert.equal(h.audioConfigureCalls.length, 1);
  assert.equal(h.audioConfigureCalls[0].sampleRate, 44100);
});

test("ensureAudioPipeline replays queued new-key audio_config when in-flight old-key init enters failed", async () => {
  let addCalls = 0;
  let rejectSixth = null;
  const h = createPlayerBrowserHarness({
    onAddModule: async () => {
      addCalls += 1;
      if (addCalls <= 5) {
        throw new Error(`boom ${addCalls}`);
      }
      if (addCalls === 6) {
        return new Promise((_resolve, reject) => {
          rejectSixth = reject;
        });
      }
      return undefined;
    },
  });
  await flushMicrotasks();

  // Exhaust 5 failures on 48000:2 so attempt 6 enters "failed".
  await h.sendAudioConfig(48000, 2, true);
  assert.equal(addCalls, 1);
  for (let i = 2; i <= 5; i++) {
    await h.fireRetryTimers();
    assert.equal(addCalls, i);
  }
  // Fire attempt 6 so it suspends inside addModule for 48000:2.
  await h.fireRetryTimers();
  assert.equal(addCalls, 6);
  assert.equal(typeof rejectSixth, "function");

  // Deliver a new key (44100:2) while attempt 6 for 48000:2 is still in flight.
  h.getWs().onmessage({
    data: JSON.stringify({
      type: "audio_config",
      enabled: true,
      sample_rate: 44100,
      channels: 2,
      frame_ms: 20,
    }),
  });
  rejectSixth(new Error("boom 6"));
  await flushMicrotasks();

  // The queued 44100:2 config must replay immediately instead of staying stuck in "failed".
  assert.equal(addCalls, 7);
  assert.equal(h.audioConfigureCalls.length, 1);
  assert.equal(h.audioConfigureCalls[0].sampleRate, 44100);
  assert.equal(h.getEl("audio-unlock-btn").classList.contains("error"), false);
});

test("player.js consumeAudioData tries f32-planar first and falls back to native s16/s16-planar/f32", () => {
  const { consumeAudioData } = loadPlayerHelpers();

  // Case 1: s16 AudioData where f32-planar conversion IS supported -> must request f32-planar first.
  const calls1 = [];
  let posted1 = null;
  const s16Ok = {
    format: "s16",
    numberOfChannels: 2,
    numberOfFrames: 4,
    sampleRate: 48000,
    copyTo: (dst, opts) => {
      calls1.push(opts.format);
      dst.fill(opts.planeIndex === 0 ? 0.25 : -0.5);
    },
    close: () => {},
  };
  consumeAudioData(s16Ok, (l, r, sr) => { posted1 = { l, r, sr }; });
  assert.deepEqual(calls1, ["f32-planar", "f32-planar"]);
  assert.equal(posted1.sr, 48000);
  assert.equal(posted1.l[0], 0.25);
  assert.equal(posted1.r[0], -0.5);

  // Case 2: s16 AudioData where f32-planar conversion throws -> fallback to native interleaved s16.
  const calls2 = [];
  let closed2 = 0;
  let posted2 = null;
  const s16Fallback = {
    format: "s16",
    numberOfChannels: 2,
    numberOfFrames: 2,
    sampleRate: 48000,
    copyTo: (dst, opts) => {
      calls2.push(opts.format);
      if (opts.format === "f32-planar") throw new Error("NotSupportedError");
      dst[0] = 16384;
      dst[1] = -16384;
      dst[2] = 0;
      dst[3] = 32767;
    },
    close: () => { closed2 += 1; },
  };
  consumeAudioData(s16Fallback, (l, r, sr) => { posted2 = { l, r, sr }; });
  assert.deepEqual(calls2, ["f32-planar", "s16"]);
  assert.equal(closed2, 1);
  assert.equal(posted2.sr, 48000);
  assert.ok(Math.abs(posted2.l[0] - 0.5) < 1e-4);
  assert.ok(Math.abs(posted2.r[0] + 0.5) < 1e-4);
  assert.equal(posted2.l[1], 0);
  assert.ok(Math.abs(posted2.r[1] - 32767 / 32768) < 1e-4);

  // Case 3: s16-planar fallback.
  let posted3 = null;
  const s16PlanarFallback = {
    format: "s16-planar",
    numberOfChannels: 2,
    numberOfFrames: 2,
    sampleRate: 44100,
    copyTo: (dst, opts) => {
      if (opts.format === "f32-planar") throw new Error("NotSupportedError");
      assert.equal(opts.format, "s16-planar");
      dst[0] = opts.planeIndex === 0 ? 8192 : -8192;
      dst[1] = opts.planeIndex === 0 ? -16384 : 16384;
    },
    close: () => {},
  };
  consumeAudioData(s16PlanarFallback, (l, r, sr) => { posted3 = { l, r, sr }; });
  assert.equal(posted3.sr, 44100);
  assert.ok(Math.abs(posted3.l[0] - 0.25) < 1e-4);
  assert.ok(Math.abs(posted3.r[0] + 0.25) < 1e-4);

  // Case 4: interleaved f32 fallback.
  let posted4 = null;
  const f32Fallback = {
    format: "f32",
    numberOfChannels: 2,
    numberOfFrames: 2,
    sampleRate: 48000,
    copyTo: (dst, opts) => {
      if (opts.format === "f32-planar") throw new Error("NotSupportedError");
      assert.equal(opts.format, "f32");
      dst[0] = 0.75;
      dst[1] = -0.25;
      dst[2] = -0.5;
      dst[3] = 0.5;
    },
    close: () => {},
  };
  consumeAudioData(f32Fallback, (l, r) => { posted4 = { l, r }; });
  assert.equal(posted4.l[0], 0.75);
  assert.equal(posted4.r[0], -0.25);
  assert.equal(posted4.l[1], -0.5);
  assert.equal(posted4.r[1], 0.5);
});

test("player.js buildOpusHead emits valid 19-byte RFC 7845 OpusHead header", () => {
  const { buildOpusHead } = loadPlayerHelpers();
  const head = buildOpusHead(48000, 2);
  assert.equal(head.byteLength, 19);
  const magic = String.fromCharCode(...head.slice(0, 8));
  assert.equal(magic, "OpusHead");
  const dv = new DataView(head.buffer, head.byteOffset, head.byteLength);
  assert.equal(dv.getUint8(8), 1); // version
  assert.equal(dv.getUint8(9), 2); // channels
  assert.equal(dv.getUint16(10, true), 0); // pre-skip
  assert.equal(dv.getUint32(12, true), 48000); // sampleRate LE
  assert.equal(dv.getInt16(16, true), 0); // output gain
  assert.equal(dv.getUint8(18), 0); // mapping family
});

test("PcmRingProcessor resamples mismatched input sampleRate and emits periodic stats", () => {
  // 48000 Hz input -> 44100 Hz worklet
  const Proc44 = loadWorkletClass(44100);
  const p44 = new Proc44();
  const stats44 = [];
  p44.port.postMessage = (msg) => stats44.push(msg);

  const outL = new Float32Array(128);
  const outR = new Float32Array(128);
  // Push 50x 20ms frames at 48kHz (1 second) and drain ~1s at 44.1kHz.
  for (let frame = 0; frame < 50; frame++) {
    const ch = new Float32Array(960);
    for (let i = 0; i < 960; i++) {
      ch[i] = Math.sin((2 * Math.PI * 440 * (frame * 960 + i)) / 48000);
    }
    p44.port.onmessage({ data: { type: "push", left: ch, right: ch, sampleRate: 48000 } });
    // Drain ~882 samples (approx 7 quanta of 128 samples).
    for (let q = 0; q < 7; q++) {
      p44.process([], [[outL, outR]]);
    }
  }
  assert.equal(p44.overflows, 0);
  assert.equal(p44.trims, 0);
  assert.equal(p44.underruns, 0);
  assert.ok(stats44.length >= 1, "worklet should emit periodic stats");
  const last44 = stats44[stats44.length - 1];
  assert.equal(last44.type, "stats");
  assert.equal(last44.sampleRate, 44100);
  assert.equal(last44.inputSampleRate, 48000);
  assert.ok(last44.bufferedMs > 0 && last44.bufferedMs < 140);

  // 48000 Hz input -> 96000 Hz worklet
  const Proc96 = loadWorkletClass(96000);
  const p96 = new Proc96();
  const out96L = new Float32Array(128);
  const out96R = new Float32Array(128);
  for (let frame = 0; frame < 50; frame++) {
    const ch = new Float32Array(960);
    for (let i = 0; i < 960; i++) {
      ch[i] = Math.sin((2 * Math.PI * 440 * (frame * 960 + i)) / 48000);
    }
    p96.port.onmessage({ data: { type: "push", left: ch, right: ch, sampleRate: 48000 } });
    // Drain ~1920 samples (15 quanta of 128 samples).
    for (let q = 0; q < 15; q++) {
      p96.process([], [[out96L, out96R]]);
    }
  }
  assert.equal(p96.overflows, 0);
  assert.equal(p96.trims, 0);
  assert.equal(p96.underruns, 0);
});

test("player.js consumeAudioData handles full 8-format x mono/stereo matrix and unknown format rethrow", () => {
  const { consumeAudioData } = loadPlayerHelpers();
  const formats = [
    { fmt: "f32", planar: false, vals: [0.5, -0.5] },
    { fmt: "f32-planar", planar: true, vals: [0.5, -0.5] },
    { fmt: "s16", planar: false, vals: [16384, -16384] },
    { fmt: "s16-planar", planar: true, vals: [16384, -16384] },
    { fmt: "s32", planar: false, vals: [1073741824, -1073741824] },
    { fmt: "s32-planar", planar: true, vals: [1073741824, -1073741824] },
    { fmt: "u8", planar: false, vals: [192, 64] },
    { fmt: "u8-planar", planar: true, vals: [192, 64] },
  ];

  for (const { fmt, planar, vals } of formats) {
    for (const chCount of [1, 2]) {
      let posted = null;
      let closed = 0;
      const ad = {
        format: fmt,
        numberOfChannels: chCount,
        numberOfFrames: 2,
        sampleRate: 48000,
        copyTo: (dst, opts) => {
          if (fmt !== "f32-planar" && opts.format === "f32-planar") {
            throw new Error("NotSupportedError");
          }
          assert.equal(opts.format, fmt);
          if (planar) {
            dst[0] = opts.planeIndex === 0 ? vals[0] : vals[1];
            dst[1] = opts.planeIndex === 0 ? vals[0] : vals[1];
          } else {
            for (let f = 0; f < 2; f++) {
              dst[f * chCount] = vals[0];
              if (chCount > 1) dst[f * chCount + 1] = vals[1];
            }
          }
        },
        close: () => {
          closed += 1;
        },
      };
      consumeAudioData(ad, (l, r, sr) => {
        posted = { l, r, sr };
      });
      assert.equal(closed, 1, `${fmt} ch=${chCount} must close`);
      assert.equal(posted.sr, 48000);
      assert.ok(Math.abs(posted.l[0] - 0.5) < 1e-3, `${fmt} ch=${chCount} left=${posted.l[0]}`);
      const expectedR = chCount === 1 ? 0.5 : -0.5;
      assert.ok(
        Math.abs(posted.r[0] - expectedR) < 1e-3,
        `${fmt} ch=${chCount} right=${posted.r[0]}`
      );
    }
  }

  // Unknown native format must rethrow and still call close().
  let unknownClosed = 0;
  assert.throws(() =>
    consumeAudioData(
      {
        format: "bogus",
        numberOfChannels: 2,
        numberOfFrames: 2,
        sampleRate: 48000,
        copyTo: () => {
          throw new Error("NotSupportedError");
        },
        close: () => {
          unknownClosed += 1;
        },
      },
      () => {}
    )
  );
  assert.equal(unknownClosed, 1);
});

test("PcmRingProcessor guards invalid sampleRate, handles edge chunks, fade-in, reset, and stats counters", () => {
  // Invalid global sampleRate falls back to 48000 without throwing RangeError.
  for (const bad of [Infinity, NaN, 0, -48000]) {
    const ProcBad = loadWorkletClass(bad);
    const pb = new ProcBad();
    assert.equal(pb.sampleRate, 48000);
  }

  const Proc = loadWorkletClass(48000);
  const p = new Proc();
  const stats = [];
  // Initially no postMessage — maybePostStats must not throw.
  p.maybePostStats(p.statsInterval);

  p.port.postMessage = (msg) => stats.push(msg);

  // Invalid msg.sampleRate falls back cleanly to this.sampleRate.
  p.port.onmessage({
    data: { type: "push", left: new Float32Array(10).fill(1), sampleRate: Infinity },
  });
  assert.equal(p.inputSampleRate, 48000);
  assert.equal(p.buffered, 10);

  // Empty and 1-sample chunks do not corrupt state during resampling.
  p.port.onmessage({ data: { type: "reset" } });
  p.port.onmessage({
    data: { type: "push", left: new Float32Array(0), sampleRate: 44100 },
  });
  assert.equal(p.buffered, 0);
  p.port.onmessage({
    data: { type: "push", left: new Float32Array([0.5]), sampleRate: 44100 },
  });
  assert.equal(p.hasPrev, true);

  // Cross-chunk linear interpolation accuracy (idx < 0 boundary):
  p.port.onmessage({ data: { type: "reset" } });
  p.port.onmessage({
    data: { type: "push", left: new Float32Array([0.0, 1.0]), sampleRate: 24000 },
  });
  // step = 0.5 -> samples at 0, 0.5 -> [0.0, 0.5], resamplePhase = 1.0 - 2 = -1.0
  assert.equal(p.buffered, 2);
  assert.ok(Math.abs(p.left[0] - 0.0) < 1e-6);
  assert.ok(Math.abs(p.left[1] - 0.5) < 1e-6);
  p.port.onmessage({
    data: { type: "push", left: new Float32Array([2.0, 3.0]), sampleRate: 24000 },
  });
  assert.ok(p.buffered > 2, "chunk boundary should continue interpolating cleanly");

  // Fade-in ramp when starting playback and non-zero underrun/trim/overflow stats.
  p.port.onmessage({ data: { type: "reset" } });
  p.port.onmessage({
    data: { type: "push", left: new Float32Array(5000).fill(1.0), right: new Float32Array(5000).fill(1.0) },
  });
  const outL = new Float32Array(128);
  const outR = new Float32Array(128);
  p.process([], [[outL, outR]]);
  assert.ok(outL[0] > 0 && outL[0] < 0.1, "first sample should fade in from near zero");
  assert.equal(outL[64], 1.0);

  // Force overflow + trim (>28800 capacity at 48kHz).
  p.port.onmessage({
    data: { type: "push", left: new Float32Array(30000).fill(0.5), right: new Float32Array(30000).fill(0.5) },
  });
  assert.ok(p.overflows >= 1);
  assert.ok(p.trims >= 1);

  // Force underrun and emit stats.
  p.buffered = 10;
  p.process([], [[outL, outR]]);
  assert.ok(p.underruns >= 1);
  p.maybePostStats(p.statsInterval);
  const last = stats[stats.length - 1];
  assert.ok(last.underruns >= 1);
  assert.ok(last.trims >= 1);
  assert.ok(last.overflows >= 1);

  // Reset clears all counters and resampler fields.
  p.port.onmessage({ data: { type: "reset" } });
  assert.equal(p.resamplePhase, 0);
  assert.equal(p.hasPrev, false);
  assert.equal(p.fadeInRemaining, 0);
  assert.equal(p.underruns, 0);
  assert.equal(p.trims, 0);
  assert.equal(p.overflows, 0);
  assert.equal(p.statsSamples, 0);
});

test("player.js audio error banner, dismiss, and status/path HUD sync", async () => {
  const h = createPlayerBrowserHarness({
    onAudioConfigure: () => {
      throw new Error("boom");
    },
  });
  await flushMicrotasks();
  const ws = h.getWs();
  const banner = h.getEl("audio-unlock-btn");
  const stAudio = h.getEl("st-audio");
  const stPath = h.getEl("st-path");
  const badge = h.getEl("status-badge");

  // Connected + relay path stats -> badge includes " · Relay" and #st-path uses .path-relay.
  ws.onmessage({
    data: JSON.stringify({ type: "status", state: "connected", message: "Connected (viewer #1)" }),
  });
  ws.onmessage({
    data: JSON.stringify({
      type: "stats",
      rtt_ms: 5,
      recv_kbps: 5000,
      host_bitrate_kbps: 6000,
      dropped_frames: 0,
      viewer_count: 1,
      active_codec: "AV1",
      decoded_fps: 60,
      path_kind: "relay",
      path_label: "Relay (use1-1.relay.n0.iroh.link)",
    }),
  });
  assert.equal(badge.textContent, "Connected (viewer #1) · Relay");
  assert.equal(stPath.textContent, "Relay (use1-1.relay.n0.iroh.link)");
  assert.equal(stPath.className, "path-relay");

  // Transitioning to reconnecting must clear #st-path immediately.
  ws.onmessage({
    data: JSON.stringify({ type: "status", state: "reconnecting", message: "Retrying..." }),
  });
  assert.equal(stPath.textContent, "—");
  assert.equal(stPath.className, "");
  assert.equal(badge.textContent, "Retrying...");

  // 6th ensureAudioPipeline failure must show error banner with .error class & populate #st-audio.
  await h.sendAudioConfig(48000, 2, true);
  for (let i = 2; i <= 6; i++) {
    await h.fireRetryTimers();
  }
  assert.equal(banner.classList.contains("hidden"), false);
  assert.equal(banner.classList.contains("error"), true);
  assert.match(banner.textContent, /Audio decoder failed: boom/);
  assert.match(stAudio.textContent, /Audio decoder failed: boom/);

  // Clicking error banner dismisses it.
  banner.click();
  assert.equal(banner.classList.contains("hidden"), true);
  assert.equal(banner.classList.contains("error"), false);

  // Switching to a new config key resets dismissed state and shows failure again after retries.
  await h.sendAudioConfig(44100, 2, true);
  for (let i = 2; i <= 6; i++) {
    await h.fireRetryTimers();
  }
  assert.equal(banner.classList.contains("hidden"), false);
  assert.equal(banner.classList.contains("error"), true);
});

test("player.js transient consumeAudioData error surfaces in HUD/banner and clears on recovery", async () => {
  let outputCb = null;
  const h = createPlayerBrowserHarness({
    onAudioDecoderCreated: (_dec, init) => {
      outputCb = init.output;
    },
  });
  await flushMicrotasks();
  await h.sendAudioConfig(48000, 2, true);
  assert.ok(outputCb, "AudioDecoder output callback should be captured");

  const banner = h.getEl("audio-unlock-btn");
  const stAudio = h.getEl("st-audio");

  // Emit throwing AudioData (unsupported format) while audioState === "configured".
  let closedBad = 0;
  outputCb({
    format: "bogus",
    numberOfChannels: 2,
    numberOfFrames: 2,
    sampleRate: 48000,
    copyTo: () => {
      throw new Error("copy unsupported");
    },
    close: () => {
      closedBad += 1;
    },
  });
  assert.equal(closedBad, 1);
  assert.equal(banner.classList.contains("hidden"), false);
  assert.equal(banner.classList.contains("error"), true);
  assert.match(banner.textContent, /Audio decode error: copy unsupported/);
  assert.match(stAudio.textContent, /Audio decode error: copy unsupported/);

  // Emit valid AudioData -> clears transient error and hides banner.
  outputCb({
    format: "f32-planar",
    numberOfChannels: 2,
    numberOfFrames: 2,
    sampleRate: 48000,
    copyTo: (dst) => {
      dst.fill(0.1);
    },
    close: () => {},
  });
  assert.equal(banner.classList.contains("hidden"), true);
  assert.equal(banner.classList.contains("error"), false);
  assert.doesNotMatch(stAudio.textContent, /Audio decode error/);
});

test("player.js dismissing error banner while AudioContext is suspended keeps banner hidden", async () => {
  const h = createPlayerBrowserHarness({
    initialAudioCtxState: "suspended",
    onAudioConfigure: () => {
      throw new Error("boom");
    },
  });
  await flushMicrotasks();
  const banner = h.getEl("audio-unlock-btn");
  await h.sendAudioConfig(48000, 2, true);
  for (let i = 2; i <= 6; i++) {
    await h.fireRetryTimers();
  }
  assert.equal(banner.classList.contains("hidden"), false);
  assert.equal(banner.classList.contains("error"), true);

  // Dismissing terminal error must NOT fall back to "Click to enable audio".
  banner.click();
  assert.equal(banner.classList.contains("hidden"), true);
  assert.equal(banner.classList.contains("error"), false);
});

test("player.js builds HEVC hev1/hvc1 fallback probe candidates", () => {
  const { alternateHevcCodecString, buildVideoProbeCandidates } = loadPlayerHelpers();
  assert.equal(alternateHevcCodecString("hev1.1.6.L120.90"), "hvc1.1.6.L120.90");
  assert.equal(alternateHevcCodecString("hvc1.2.4.H150.B0"), "hev1.2.4.H150.B0");
  assert.equal(alternateHevcCodecString("av01.0.08M.08"), null);

  const hevcCands = buildVideoProbeCandidates("hev1.1.6.L120.90");
  assert.equal(hevcCands.length, 4);
  assert.equal(hevcCands[0].codec, "hev1.1.6.L120.90");
  assert.equal(hevcCands[0].hardwareAcceleration, "prefer-hardware");
  assert.equal(hevcCands[1].hardwareAcceleration, "no-preference");
  assert.equal(hevcCands[2].codec, "hvc1.1.6.L120.90");
  assert.equal(hevcCands[3].codec, "hvc1.1.6.L120.90");

  const av1Cands = buildVideoProbeCandidates("av01.0.08M.08");
  assert.equal(av1Cands.length, 2);
});

test("player.js isolates rejecting hev1 probe and keeps #st-res format consistent across stats", async () => {
  const h = createPlayerBrowserHarness({
    onVideoIsConfigSupported: async (cfg) => {
      if (cfg.codec.startsWith("hev1.")) {
        throw new Error("hev1 unsupported throw");
      }
      if (cfg.codec.startsWith("hvc1.")) {
        return { supported: true };
      }
      return { supported: cfg.codec.startsWith("avc1.42") };
    },
  });
  await flushMicrotasks();
  assert.ok(h.getWs(), "WebSocket should connect after capability probe");

  h.getEl("ticket-input").value = "qst1_test";
  h.getEl("connect-btn").click();
  await flushMicrotasks();
  const connectMsg = h.sentMessages
    .map((m) => {
      try {
        return JSON.parse(m);
      } catch (_) {
        return null;
      }
    })
    .find((m) => m && m.type === "connect");
  assert.ok(connectMsg, "should send connect message");
  assert.deepEqual(connectMsg.supported_video, ["h265", "h264"]);

  // Send video_config (falls through rejecting hev1 -> hvc1), then stats; #st-res keeps `@ fps`.
  h.getWs().onmessage({
    data: JSON.stringify({
      type: "video_config",
      codec: "H.265",
      width: 1920,
      height: 1080,
      fps: 60,
      codec_string: "hev1.1.6.L120.90",
    }),
  });
  await flushMicrotasks();
  assert.equal(h.getEl("st-codec").textContent, "H.265");
  assert.equal(h.getEl("st-res").textContent, "1920x1080 @ 60");

  h.getWs().onmessage({
    data: JSON.stringify({
      type: "stats",
      rtt_ms: 10,
      recv_kbps: 4000,
      host_bitrate_kbps: 4000,
      dropped_frames: 0,
      viewer_count: 1,
      active_codec: "H.265",
      decoded_fps: 60,
      path_kind: "direct",
      path_label: "Direct",
    }),
  });
  await flushMicrotasks();
  assert.equal(h.getEl("st-res").textContent, "1920x1080 @ 60");

  // Disconnecting resets #st-res and #st-codec; pre-video_config stats with null active_codec stay clean.
  h.getWs().onmessage({
    data: JSON.stringify({ type: "status", state: "disconnected", message: "bye" }),
  });
  await flushMicrotasks();
  assert.equal(h.getEl("st-res").textContent, "—");
  assert.equal(h.getEl("st-codec").textContent, "—");

  h.getWs().onmessage({
    data: JSON.stringify({
      type: "stats",
      rtt_ms: 10,
      recv_kbps: 5000,
      host_bitrate_kbps: 5000,
      viewer_count: 1,
      dropped_frames: 0,
      active_codec: null,
    }),
  });
  await flushMicrotasks();
  assert.equal(h.getEl("st-res").textContent, "—");
  assert.equal(h.getEl("st-codec").textContent, "—");

  // Same codec_string with new resolution/fps updates HUD in place.
  h.getWs().onmessage({
    data: JSON.stringify({
      type: "video_config",
      codec: "H.265",
      width: 2560,
      height: 1440,
      fps: 120,
      codec_string: "hev1.1.6.L120.90",
    }),
  });
  await flushMicrotasks();
  assert.equal(h.getEl("st-res").textContent, "2560x1440 @ 120");
});

test("player.js handles midstream video codec switch, gates deltas until keyframe, and drops stale async probes", async () => {
  let resolveVp9 = null;
  const h = createPlayerBrowserHarness({
    onVideoIsConfigSupported: async (cfg) => {
      if (cfg.codec === "vp09.00.41.08") {
        await new Promise((resolve) => {
          resolveVp9 = resolve;
        });
        return { supported: true };
      }
      return { supported: true };
    },
  });
  await flushMicrotasks();

  // Wait for initial capability probe to finish (resolveVp9 if held during probe).
  if (resolveVp9) {
    const fn = resolveVp9;
    resolveVp9 = null;
    fn();
    await flushMicrotasks();
  }
  assert.ok(h.getWs(), "WebSocket should connect after capability probe");

  // 1. Initial H.264 stream with keyframe + delta.
  await h.sendVideoConfig({
    codec: "H.264",
    width: 640,
    height: 360,
    fps: 30,
    codec_string: "avc1.42e01f",
  });
  assert.equal(h.videoDecodersCreated.length, 1);
  const d1 = h.videoDecodersCreated[0];
  assert.equal(d1.configureCalls[0].codec, "avc1.42e01f");
  h.sendVideoPacket(true, 1000);
  h.sendVideoPacket(false, 2000);
  assert.equal(d1.decodeCalls.length, 2);

  // 2. Midstream switch to AV1 closes decoder #1, requests keyframe, gates deltas until keyframe.
  const sentBefore = h.sentMessages.length;
  await h.sendVideoConfig({
    codec: "AV1",
    width: 1280,
    height: 720,
    fps: 60,
    codec_string: "av01.0.08M.08",
  });
  assert.equal(d1.closed, true);
  assert.equal(h.videoDecodersCreated.length, 2);
  const d2 = h.videoDecodersCreated[1];
  assert.equal(d2.configureCalls[0].codec, "av01.0.08M.08");
  assert.equal(h.getEl("st-codec").textContent, "AV1");
  assert.equal(h.getEl("st-res").textContent, "1280x720 @ 60");
  const reqKf = h.sentMessages
    .slice(sentBefore)
    .map((m) => JSON.parse(m))
    .find((m) => m.type === "request_keyframe");
  assert.ok(reqKf, "expected request_keyframe after codec switch");

  h.sendVideoPacket(false, 3000);
  assert.equal(d2.decodeCalls.length, 0, "delta before keyframe must be gated");
  h.sendVideoPacket(true, 4000);
  h.sendVideoPacket(false, 5000);
  assert.equal(d2.decodeCalls.length, 2);
  assert.equal(d2.decodeCalls[0].type, "key");
  assert.equal(d2.decodeCalls[1].type, "delta");

  // 3. Rapid racing switch: VP9 probe hangs while H.265 resolves immediately.
  const vp9Promise = h.sendVideoConfig({
    codec: "VP9",
    width: 1280,
    height: 720,
    fps: 60,
    codec_string: "vp09.00.41.08",
  });
  assert.ok(resolveVp9, "VP9 probe should be held in flight");
  await h.sendVideoConfig({
    codec: "H.265",
    width: 1280,
    height: 720,
    fps: 60,
    codec_string: "hev1.1.6.L120.90",
  });
  const finishVp9 = resolveVp9;
  resolveVp9 = null;
  finishVp9();
  await vp9Promise;
  await flushMicrotasks();

  assert.equal(h.getEl("st-codec").textContent, "H.265");
  const lastDecoder = h.videoDecodersCreated[h.videoDecodersCreated.length - 1];
  assert.match(lastDecoder.configureCalls[0].codec, /^(hev1|hvc1)\./);
  assert.equal(lastDecoder.closed, false);
});

test("player.js handles midstream resolution and fps changes in place and resizes canvas on decoded frames", async () => {
  const h = createPlayerBrowserHarness({});
  await flushMicrotasks();

  await h.sendVideoConfig({
    codec: "H.264",
    width: 1280,
    height: 720,
    fps: 30,
    codec_string: "avc1.640028",
  });
  assert.equal(h.videoDecodersCreated.length, 1);
  const dec = h.videoDecodersCreated[0];
  const canvas = h.getEl("video-canvas");

  let closed1 = 0;
  dec.outputCb({
    displayWidth: 1280,
    displayHeight: 720,
    close: () => {
      closed1 += 1;
    },
  });
  h.stepRaf();
  assert.equal(canvas.width, 1280);
  assert.equal(canvas.height, 720);
  assert.equal(closed1, 1);

  // Midstream resolution + fps change with same codec_string updates HUD in place.
  await h.sendVideoConfig({
    codec: "H.264",
    width: 640,
    height: 360,
    fps: 60,
    codec_string: "avc1.640028",
  });
  assert.equal(h.videoDecodersCreated.length, 1);
  assert.equal(dec.closed, false);
  assert.equal(h.getEl("st-res").textContent, "640x360 @ 60");

  let closed2 = 0;
  dec.outputCb({
    displayWidth: 640,
    displayHeight: 360,
    close: () => {
      closed2 += 1;
    },
  });
  h.stepRaf();
  assert.equal(canvas.width, 640);
  assert.equal(canvas.height, 360);
  assert.equal(closed2, 1);
});

test("player.js handles midstream audio mute/disable and re-enable without leaking AudioContext", async () => {
  const h = createPlayerBrowserHarness({});
  await flushMicrotasks();

  await h.sendAudioConfig(48000, 2, true);
  assert.equal(h.audioCtxCreated.length, 1);
  assert.equal(h.audioDecodersCreated.length, 1);
  h.sendAudioPacket(1000);
  assert.equal(h.audioDecodersCreated[0].decodeCalls.length, 1);

  // Disable midstream: decoder closed, worklet reset, HUD Off, packets ignored.
  await h.sendAudioConfig(48000, 2, false);
  assert.equal(h.audioDecodersCreated[0].closed, true);
  assert.ok(h.workletMessages.some((m) => m && m.type === "reset"));
  assert.equal(h.getEl("st-audio").textContent, "Off");
  h.sendAudioPacket(2000);
  assert.equal(h.audioDecodersCreated[0].decodeCalls.length, 1);
  assert.equal(h.audioDecodersCreated.length, 1);

  // Re-enable midstream: reuses AudioContext and creates fresh AudioDecoder.
  await h.sendAudioConfig(48000, 2, true);
  assert.equal(h.audioCtxCreated.length, 1);
  assert.equal(h.audioDecodersCreated.length, 2);
  h.sendAudioPacket(3000);
  assert.equal(h.audioDecodersCreated[1].decodeCalls.length, 1);
});

test("player.js gates deltas and requests keyframe on same-codec_string resolution change", async () => {
  const h = createPlayerBrowserHarness({});
  await flushMicrotasks();

  await h.sendVideoConfig({
    codec: "H.264",
    width: 1280,
    height: 720,
    fps: 30,
    codec_string: "avc1.640028",
  });
  assert.equal(h.videoDecodersCreated.length, 1);
  const dec = h.videoDecodersCreated[0];
  const sentBefore = h.sentMessages.length;

  // Initial keyframe followed by delta decode normally.
  h.sendVideoPacket(true, 1000);
  h.sendVideoPacket(false, 34000);
  assert.equal(dec.decodeCalls.length, 2);

  // Same codec_string, different resolution: must reuse decoder, request keyframe,
  // and drop delta frames until a new keyframe arrives.
  await h.sendVideoConfig({
    codec: "H.264",
    width: 640,
    height: 360,
    fps: 60,
    codec_string: "avc1.640028",
  });
  assert.equal(h.videoDecodersCreated.length, 1);
  assert.equal(dec.closed, false);
  const kfReqs = h.sentMessages
    .slice(sentBefore)
    .filter((m) => m.includes("request_keyframe"));
  assert.ok(kfReqs.length >= 1, "expected request_keyframe on resolution change");

  // Stale delta before new keyframe must be gated.
  h.sendVideoPacket(false, 67000);
  assert.equal(dec.decodeCalls.length, 2);

  // New keyframe unlocks decoding again.
  h.sendVideoPacket(true, 0);
  h.sendVideoPacket(false, 16666);
  assert.equal(dec.decodeCalls.length, 4);

  const canvas = h.getEl("video-canvas");
  dec.outputCb({ displayWidth: 640, displayHeight: 360, close: () => {} });
  h.stepRaf();
  assert.equal(canvas.width, 640);
  assert.equal(canvas.height, 360);
});

test("player.js drops stale pre-epoch video chunks and gates deltas on session_epoch transition including wraparound", async () => {
  const h = createPlayerBrowserHarness({});
  await flushMicrotasks();

  await h.sendVideoConfig({
    codec: "H.264",
    session_epoch: 65535,
    width: 1280,
    height: 720,
    fps: 60,
    codec_string: "avc1.640028",
  });
  assert.equal(h.videoDecodersCreated.length, 1);
  const dec = h.videoDecodersCreated[0];

  h.sendVideoPacket(true, 1000, 65535);
  h.sendVideoPacket(false, 17666, 65535);
  assert.equal(dec.decodeCalls.length, 2);

  // Same codec_string AND same resolution, but session_epoch wraps 65535 -> 0.
  const sentBefore = h.sentMessages.length;
  await h.sendVideoConfig({
    codec: "H.264",
    session_epoch: 0,
    width: 1280,
    height: 720,
    fps: 60,
    codec_string: "avc1.640028",
  });
  assert.equal(h.videoDecodersCreated.length, 1);
  assert.equal(dec.closed, false);
  const kfReqs = h.sentMessages
    .slice(sentBefore)
    .filter((m) => m.includes("request_keyframe"));
  assert.ok(kfReqs.length >= 1, "expected request_keyframe on epoch advance");

  // Stale pre-epoch keyframe and delta from epoch 65535 must BOTH be dropped.
  h.sendVideoPacket(true, 34000, 65535);
  h.sendVideoPacket(false, 50000, 65535);
  assert.equal(dec.decodeCalls.length, 2);

  // Early delta from new epoch 0 before keyframe must be gated.
  h.sendVideoPacket(false, 51000, 0);
  assert.equal(dec.decodeCalls.length, 2);

  // Keyframe from epoch 0 unlocks decoding cleanly.
  h.sendVideoPacket(true, 67000, 0);
  h.sendVideoPacket(false, 83666, 0);
  assert.equal(dec.decodeCalls.length, 4);
  assert.equal(dec.decodeCalls[2].type, "key");
  assert.equal(dec.decodeCalls[2].timestamp, 67000);
  assert.equal(dec.decodeCalls[3].type, "delta");
});

test("player.js handles Standby -> Live transition on same socket and host audio_mute badge", async () => {
  const h = createPlayerBrowserHarness({});
  await flushMicrotasks();

  await h.sendVideoConfig({
    codec: "H.264",
    session_epoch: 1,
    width: 1280,
    height: 720,
    fps: 30,
    codec_string: "avc1.640028",
  });
  await h.sendAudioConfig(48000, 2, true);
  assert.equal(h.videoDecodersCreated.length, 1);
  assert.equal(h.audioDecodersCreated.length, 1);

  // Host toggles soft mute -> HUD shows "Muted by host" and resets worklet without closing AudioContext.
  h.getWs().onmessage({ data: JSON.stringify({ type: "audio_mute", muted: true }) });
  await flushMicrotasks();
  assert.equal(h.getEl("st-audio").textContent, "Muted by host");
  assert.equal(h.audioCtxCreated.length, 1);
  assert.equal(h.audioDecodersCreated[0].closed, false);

  // Host stops to Standby -> keeps WS open, tears down decoders, shows empty state overlay.
  h.getWs().onmessage({ data: JSON.stringify({ type: "status", state: "standby", message: "Connected · Standby" }) });
  await flushMicrotasks();
  assert.equal(h.videoDecodersCreated[0].closed, true);
  assert.equal(h.audioDecodersCreated[0].closed, true);
  assert.equal(h.getEl("empty-state").classList.contains("hidden"), false);
  assert.equal(h.getEl("connect-btn").textContent, "Disconnect");

  // Host restarts Live with new session_epoch and codec on the same connection.
  await h.sendVideoConfig({
    codec: "VP9",
    session_epoch: 2,
    width: 640,
    height: 360,
    fps: 60,
    codec_string: "vp09.00.41.08",
  });
  assert.equal(h.videoDecodersCreated.length, 2);
  assert.equal(h.getEl("st-codec").textContent, "VP9");
  assert.equal(h.getEl("st-res").textContent, "640x360 @ 60");

  // [UI-4] Disconnecting from Live clears non-zero canvas, resets st-audio to Off, and resets stats HUD.
  await h.sendAudioConfig(48000, 2, true);
  h.getWs().onmessage({ data: JSON.stringify({ type: "audio_mute", muted: true }) });
  h.getWs().onmessage({
    data: JSON.stringify({
      type: "stats",
      rtt_ms: 12,
      recv_kbps: 4200,
      host_bitrate_kbps: 6000,
      viewer_count: 2,
      dropped_frames: 3,
      path_kind: "direct",
      path_label: "Direct (127.0.0.1:1234)",
    }),
  });
  h.getEl("video-canvas").width = 1280;
  h.getEl("video-canvas").height = 720;
  await flushMicrotasks();
  assert.equal(h.getEl("st-audio").textContent, "Muted by host");
  h.getWs().onmessage({ data: JSON.stringify({ type: "status", state: "disconnected", message: "Disconnected" }) });
  await flushMicrotasks();
  assert.equal(h.getEl("video-canvas").width, 0);
  assert.equal(h.getEl("video-canvas").height, 0);
  assert.equal(h.getEl("st-audio").textContent, "Off");
  for (const id of ["st-fps", "st-rtt", "st-recv", "st-host-br", "st-viewers", "st-dropped"]) {
    assert.equal(h.getEl(id).textContent, "—", `${id} must reset on disconnect`);
  }

  // [UI-3] Configured decoder preserves epoch filtering on NaN / -1 / 65536 updates,
  // and closes a stale pending frame on real epoch transition.
  await h.sendVideoConfig({
    codec: "VP9",
    session_epoch: 5,
    width: 640,
    height: 360,
    fps: 60,
    codec_string: "vp09.00.41.08",
  });
  const dec = h.videoDecodersCreated[h.videoDecodersCreated.length - 1];
  const makeVideoPacket = (epoch, isKey, ptsUs) => {
    const ab = new ArrayBuffer(16);
    const dv = new DataView(ab);
    dv.setUint8(0, 1); // video
    dv.setUint8(1, isKey ? 1 : 0);
    dv.setUint16(2, epoch, false);
    dv.setBigUint64(4, BigInt(ptsUs), false);
    return ab;
  };
  for (const badEpoch of [Number.NaN, -1, 65536]) {
    await h.sendVideoConfig({
      codec: "VP9",
      session_epoch: badEpoch,
      width: 640,
      height: 360,
      fps: 60,
      codec_string: "vp09.00.41.08",
    });
  }
  const beforeDecode = dec.decodeCalls.length;
  h.getWs().onmessage({ data: makeVideoPacket(0, true, 10) });
  h.getWs().onmessage({ data: makeVideoPacket(65535, true, 20) });
  h.getWs().onmessage({ data: makeVideoPacket(4, true, 30) });
  assert.equal(dec.decodeCalls.length, beforeDecode, "stale/coerced epochs must stay dropped");
  h.getWs().onmessage({ data: makeVideoPacket(5, true, 40) });
  assert.equal(dec.decodeCalls.length, beforeDecode + 1, "active epoch 5 must still decode");

  let closedPending = false;
  dec.outputCb({
    displayWidth: 640,
    displayHeight: 360,
    close: () => {
      closedPending = true;
    },
  });
  await h.sendVideoConfig({
    codec: "VP9",
    session_epoch: 6,
    width: 640,
    height: 360,
    fps: 60,
    codec_string: "vp09.00.41.08",
  });
  assert.equal(closedPending, true, "pending frame from prior epoch must be closed");

  // [UI-5] Status transition to reconnecting clears stale decoder error badge.
  dec.errorCb(new Error("boom"));
  await flushMicrotasks();
  h.getWs().onmessage({
    data: JSON.stringify({ type: "status", state: "reconnecting", message: "Reconnecting..." }),
  });
  await flushMicrotasks();
  assert.equal(h.getEl("status-badge").textContent, "Reconnecting...");
});

test("player.js ws.onopen enforces 3-state ticket fragment parsing", async () => {
  // Invalid fragment fails closed with error status and sends no connect.
  const hInvalid = createPlayerBrowserHarness({ initialHash: "#ticket=qst1_a&ticket=qst1_b" });
  await flushMicrotasks();
  hInvalid.getWs().readyState = 1;
  hInvalid.getWs().onopen();
  await flushMicrotasks();
  assert.equal(hInvalid.getEl("status-badge").className, "badge error");
  assert.match(hInvalid.getEl("status-badge").textContent, /Invalid session ticket/i);
  assert.equal(hInvalid.sentMessages.length, 0);

  // Absent fragment stays disconnected without error.
  const hAbsent = createPlayerBrowserHarness({ initialHash: "" });
  await flushMicrotasks();
  hAbsent.getWs().readyState = 1;
  hAbsent.getWs().onopen();
  await flushMicrotasks();
  assert.equal(hAbsent.sentMessages.length, 0);
  assert.notEqual(hAbsent.getEl("status-badge").className, "badge error");

  // Valid fragment auto-fills and sends connect.
  const hValid = createPlayerBrowserHarness({ initialHash: "#ticket=qst1_valid123" });
  await flushMicrotasks();
  hValid.getWs().readyState = 1;
  hValid.getWs().onopen();
  await flushMicrotasks();
  assert.equal(hValid.getEl("ticket-input").value, "qst1_valid123");
  assert.ok(hValid.sentMessages.some((m) => JSON.parse(m).type === "connect"));
});

test("player.js sends empty supported_video when VideoDecoder is unavailable", async () => {
  const h = createPlayerBrowserHarness({ hasVideoDecoder: false });
  await flushMicrotasks();
  h.getEl("ticket-input").value = "qst1_test";
  h.getWs().readyState = 1;
  h.getEl("connect-btn").click();
  await flushMicrotasks();
  const connectMsg = h.sentMessages.find((s) => JSON.parse(s).type === "connect");
  assert.ok(connectMsg, "expected connect WS message");
  assert.deepEqual(JSON.parse(connectMsg).supported_video, []);
});

test("player.js probeCapabilities fails closed to empty list when VideoDecoder supports zero codecs", async () => {
  const h = createPlayerBrowserHarness({
    onVideoIsConfigSupported: async (cfg) => ({ supported: false, config: cfg }),
  });
  await flushMicrotasks();
  h.getEl("ticket-input").value = "qst1_test";
  h.getWs().readyState = 1;
  h.getEl("connect-btn").click();
  await flushMicrotasks();
  const connectMsg = h.sentMessages.find((s) => {
    try {
      return JSON.parse(s).type === "connect";
    } catch (_) {
      return false;
    }
  });
  assert.ok(connectMsg, "expected connect WS message");
  assert.deepEqual(JSON.parse(connectMsg).supported_video, []);
});

test("e2e.mjs escapeMdCell and isMissingEncoderLog enforce safe formatting and strict skip matching", () => {
  const e2eSrc = fs.readFileSync(path.join(uiDir, "..", "..", "..", "qa", "browser", "e2e.mjs"), "utf8");
  const stripFn = e2eSrc.match(/function stripAnsi\(text\) \{[\s\S]*?\n\}/)?.[0];
  const escapeFn = e2eSrc.match(/function escapeMdCell\(text\) \{[\s\S]*?\n\}/)?.[0];
  const missingFn = e2eSrc.match(/function isMissingEncoderLog\(logs\) \{[\s\S]*?\n\}/)?.[0];
  assert.ok(stripFn && escapeFn && missingFn, "expected helpers in qa/browser/e2e.mjs");
  const helpers = vm.runInNewContext(`${stripFn}\n${escapeFn}\n${missingFn}\n({ escapeMdCell, isMissingEncoderLog });`);

  assert.equal(helpers.escapeMdCell("a\r\nb\rc"), "a b c");
  assert.equal(helpers.escapeMdCell("foo\\|bar"), "foo\\\\\\|bar");
  const edge = helpers.escapeMdCell("a".repeat(179) + "|b");
  assert.equal(edge, "a".repeat(179) + "\\|");
  assert.ok(!edge.endsWith("\\") || edge.endsWith("\\|"));

  assert.equal(helpers.isMissingEncoderLog("file not found"), false);
  assert.equal(helpers.isMissingEncoderLog("device unavailable"), false);
  assert.equal(helpers.isMissingEncoderLog("Error: no supported GStreamer video encoders found"), true);
  assert.equal(helpers.isMissingEncoderLog("WARN No encoder for AV1; falling back to H.264"), true);
});
