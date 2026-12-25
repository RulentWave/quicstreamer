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
  const left = new Float32Array(3000).fill(0.5);
  const right = new Float32Array(100).fill(0.25);
  p.port.onmessage({ data: { type: "push", left, right } });
  const outL = new Float32Array(128);
  const outR = new Float32Array(128);
  p.process([], [[outL, outR]]);
  assert.ok(!Number.isNaN(outR[120]), "short right channel must not emit NaN");
  assert.equal(outR[50], 0.25);
  assert.equal(outR[120], 0.5);

  // Trigger drift trim (>6720 samples -> trimmed to 3360 with crossfade).
  const big = new Float32Array(4000).fill(1.0);
  p.port.onmessage({ data: { type: "push", left: big, right: big } });
  assert.equal(p.buffered, 3360);
  assert.ok(p.left[p.readPos] >= 0.4 && p.left[p.readPos] <= 1.0);

  // Overflow past capacity (>14400 samples) clamps cleanly without negative or runaway buffer.
  const huge = new Float32Array(18000).fill(0.75);
  p.port.onmessage({ data: { type: "push", left: huge, right: huge } });
  assert.equal(p.buffered, 3360);

  // Reset clears buffer completely.
  p.port.onmessage({ data: { type: "reset" } });
  assert.equal(p.buffered, 0);
  assert.equal(p.playing, false);

  // Wrap-around drift crossfade across capacity boundary (14400).
  const chunk = new Float32Array(5000).fill(0.2);
  p.port.onmessage({ data: { type: "push", left: chunk, right: chunk } });
  const drainL = new Float32Array(128);
  const drainR = new Float32Array(128);
  for (let i = 0; i < 30; i++) p.process([], [[drainL, drainR]]);
  p.port.onmessage({ data: { type: "push", left: new Float32Array(12000).fill(0.8), right: new Float32Array(12000).fill(0.8) } });
  assert.equal(p.buffered, 3360);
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

test("player.js fragment parser rejects unanchored keys and malformed percent-encoding", () => {
  const { parseTicketFromHash, computeFps } = loadPlayerHelpers();
  assert.equal(parseTicketFromHash("#ticket=qst1_abc"), "qst1_abc");
  assert.equal(parseTicketFromHash("#foo_ticket=qst1_evil"), null);
  const badPct = parseTicketFromHash("#ticket=%E0%A4%A");
  assert.equal(typeof badPct, "string"); // URLSearchParams handles safely without throwing
  assert.equal(parseTicketFromHash(""), null);
  assert.equal(computeFps(30, 500), 60);
  assert.equal(computeFps(30, 1000), 30);
  assert.equal(computeFps(10, 0), 0);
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
  assert.equal(p44.capacity, 13230);
  assert.equal(p44.prefillTarget, 2646);
  assert.equal(p44.maxBuffered, 6174);
  assert.equal(p44.trimTarget, 3087);

  const Proc16 = loadWorkletClass(16000);
  const p16 = new Proc16();
  assert.equal(p16.capacity, 4800);
  assert.equal(p16.prefillTarget, 960);
  assert.equal(p16.maxBuffered, 2240);
  assert.equal(p16.trimTarget, 1120);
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

async function flushMicrotasks(n = 12) {
  for (let i = 0; i < n; i++) {
    await Promise.resolve();
  }
}

function createPlayerBrowserHarness({
  onAudioConfigure,
  onAddModule,
}) {
  const code = fs.readFileSync(path.join(uiDir, "player.js"), "utf8");
  const elements = new Map();
  function getEl(id) {
    if (!elements.has(id)) {
      const classes = new Set();
      elements.set(id, {
        id,
        value: id === "volume-slider" ? "1.0" : "",
        textContent: "",
        disabled: false,
        className: "",
        classList: {
          add: (...cs) => cs.forEach((c) => classes.add(c)),
          remove: (...cs) => cs.forEach((c) => classes.delete(c)),
          toggle: (c) => (classes.has(c) ? classes.delete(c) : classes.add(c)),
          contains: (c) => classes.has(c),
        },
        addEventListener: () => {},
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

  class FakeWebSocket {
    static OPEN = 1;
    constructor() {
      this.readyState = 1;
      this.binaryType = "";
      this.onmessage = null;
      this.onclose = null;
      wsInstance = this;
    }
    send() {}
  }

  class FakeAudioContext {
    constructor(opts) {
      this.sampleRate = opts.sampleRate;
      this.state = "running";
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
      this.port = { postMessage: () => {} };
    }
    connect() {}
  }

  class FakeAudioDecoder {
    static async isConfigSupported() {
      return { supported: true };
    }
    constructor() {
      this.state = "unconfigured";
    }
    configure(cfg) {
      audioConfigureCalls.push(cfg);
      if (onAudioConfigure) onAudioConfigure(cfg, audioConfigureCalls.length);
      this.state = "configured";
    }
    close() {
      this.state = "closed";
    }
  }

  class FakeVideoDecoder {
    static async isConfigSupported() {
      return { supported: true };
    }
    constructor() {
      this.state = "unconfigured";
    }
    configure() {}
    close() {}
  }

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
    location: { protocol: "http:", host: "127.0.0.1:8080", hash: "" },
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
    VideoDecoder: FakeVideoDecoder,
    requestAnimationFrame: () => 0,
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

  function makeAudioPacket() {
    const ab = new ArrayBuffer(14);
    const dv = new DataView(ab);
    dv.setUint8(0, 2); // kind = audio
    dv.setUint8(1, 1);
    dv.setBigUint64(2, 0n);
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
    audioCtxCreated,
    audioConfigureCalls,
    timers,
    makeAudioPacket,
    fireRetryTimers,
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
