(() => {
  const MAX_AUDIO_DECODE_QUEUE = 24;
  const MAX_VIDEO_DECODE_QUEUE = 8;
  const MAX_DECODER_RETRIES = 5;
  const DECODER_RETRY_WINDOW_MS = 5000;
  const DECODER_RETRY_DELAY_MS = 250;

  // Three-state fail-closed fragment parser:
  // - Absent / empty / no ticket key -> { state: "absent", value: null }
  // - Duplicate, invalid percent-encoding, empty, or missing qst1_ prefix -> { state: "invalid", value: null }
  // - Exactly one valid qst1_ ticket -> { state: "valid", value: ticket }
  function parseTicketStateFromHash(hash) {
    if (!hash || !hash.startsWith("#")) return { state: "absent", value: null };
    const body = hash.slice(1);
    if (!body) return { state: "absent", value: null };
    const matches = [];
    for (const part of body.split("&")) {
      if (!part) continue;
      const eq = part.indexOf("=");
      const rawKey = eq === -1 ? part : part.slice(0, eq);
      const rawVal = eq === -1 ? "" : part.slice(eq + 1);
      let key;
      try {
        key = decodeURIComponent(rawKey);
      } catch (_) {
        return { state: "invalid", value: null };
      }
      if (key === "ticket") {
        let val;
        try {
          val = decodeURIComponent(rawVal);
        } catch (_) {
          return { state: "invalid", value: null };
        }
        matches.push(val);
      }
    }
    if (matches.length === 0) return { state: "absent", value: null };
    if (matches.length !== 1) return { state: "invalid", value: null };
    const trimmed = matches[0].trim();
    if (!trimmed || !trimmed.startsWith("qst1_")) {
      return { state: "invalid", value: null };
    }
    return { state: "valid", value: trimmed };
  }

  function parseSessionEpoch(value) {
    return Number.isInteger(value) && value >= 0 && value <= 0xffff
      ? value
      : null;
  }

  function shouldHandleShortcut(e) {
    if (!e || e.ctrlKey || e.metaKey || e.altKey) return false;
    const t = e.target;
    if (t) {
      const tag = typeof t.tagName === "string" ? t.tagName.toUpperCase() : "";
      if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return false;
      if (t.isContentEditable) return false;
    }
    return true;
  }

  function computeFps(frameCount, elapsedMs) {
    if (!elapsedMs || elapsedMs <= 0) return 0;
    return Math.round((frameCount * 1000) / elapsedMs);
  }

  function consumeVideoFrame(frame, drawFn) {
    try {
      drawFn(frame);
    } finally {
      frame.close();
    }
  }

  function buildOpusHead(sampleRate = 48000, channels = 2) {
    const buf = new ArrayBuffer(19);
    const bytes = new Uint8Array(buf);
    const view = new DataView(buf);
    // RFC 7845 §5.1 Identification Header: "OpusHead"
    bytes[0] = 0x4f; // O
    bytes[1] = 0x70; // p
    bytes[2] = 0x75; // u
    bytes[3] = 0x73; // s
    bytes[4] = 0x48; // H
    bytes[5] = 0x65; // e
    bytes[6] = 0x61; // a
    bytes[7] = 0x64; // d
    view.setUint8(8, 1); // version
    view.setUint8(9, channels); // channel count
    view.setUint16(10, 0, true); // pre-skip (LE)
    view.setUint32(12, sampleRate >>> 0, true); // input sample rate (LE)
    view.setInt16(16, 0, true); // output gain (LE)
    view.setUint8(18, 0); // mapping family 0
    return bytes;
  }

  function makeTypedBufferForFormat(format, count) {
    switch (format) {
      case "f32":
        return { arr: new Float32Array(count), scale: 1, bias: 0 };
      case "s16":
      case "s16-planar":
        return { arr: new Int16Array(count), scale: 1 / 32768, bias: 0 };
      case "s32":
      case "s32-planar":
        return { arr: new Int32Array(count), scale: 1 / 2147483648, bias: 0 };
      case "u8":
      case "u8-planar":
        return { arr: new Uint8Array(count), scale: 1 / 128, bias: -128 };
      default:
        return null;
    }
  }

  function consumeAudioData(audioData, postFn) {
    try {
      const chCount = audioData.numberOfChannels;
      const n = audioData.numberOfFrames;
      const left = new Float32Array(n);
      const right = new Float32Array(n);
      const fmt = audioData.format || "";
      let copied = false;

      // Always try the spec-mandated `f32-planar` conversion target first.
      try {
        audioData.copyTo(left, { planeIndex: 0, format: "f32-planar" });
        if (chCount > 1) {
          audioData.copyTo(right, { planeIndex: 1, format: "f32-planar" });
        } else {
          right.set(left);
        }
        copied = true;
      } catch (err) {
        if (!fmt || fmt === "f32-planar") {
          throw err;
        }
        const nativeSpec = makeTypedBufferForFormat(fmt, fmt.endsWith("-planar") ? n : n * chCount);
        if (!nativeSpec) {
          throw err;
        }
        if (fmt.endsWith("-planar")) {
          const p0 = nativeSpec.arr;
          audioData.copyTo(p0, { planeIndex: 0, format: fmt });
          for (let i = 0; i < n; i++) {
            left[i] = (p0[i] + nativeSpec.bias) * nativeSpec.scale;
          }
          if (chCount > 1) {
            const p1 = makeTypedBufferForFormat(fmt, n).arr;
            audioData.copyTo(p1, { planeIndex: 1, format: fmt });
            for (let i = 0; i < n; i++) {
              right[i] = (p1[i] + nativeSpec.bias) * nativeSpec.scale;
            }
          } else {
            right.set(left);
          }
        } else {
          const inter = nativeSpec.arr;
          audioData.copyTo(inter, { planeIndex: 0, format: fmt });
          for (let i = 0; i < n; i++) {
            const base = i * chCount;
            left[i] = (inter[base] + nativeSpec.bias) * nativeSpec.scale;
            right[i] =
              chCount > 1
                ? (inter[base + 1] + nativeSpec.bias) * nativeSpec.scale
                : left[i];
          }
        }
        copied = true;
      }

      if (copied) {
        postFn(left, right, audioData.sampleRate);
      }
    } finally {
      audioData.close();
    }
  }

  function configureWithCloseOnError(decoder, config) {
    try {
      decoder.configure(config);
      return decoder;
    } catch (err) {
      try {
        decoder.close();
      } catch (_) {}
      throw err;
    }
  }

  function recordRetry(list, now = performance.now()) {
    while (list.length > 0 && now - list[0] > DECODER_RETRY_WINDOW_MS) {
      list.shift();
    }
    if (list.length >= MAX_DECODER_RETRIES) return false;
    list.push(now);
    return true;
  }

  function nextAudioFailureAction(startGen, currentGen, retryTimestamps, recordFn) {
    if (startGen !== currentGen) return "stale";
    return recordFn(retryTimestamps) ? "backoff" : "failed";
  }

  function needsAudioContextReset(currentSampleRate, desiredSampleRate) {
    return (
      typeof currentSampleRate === "number" &&
      typeof desiredSampleRate === "number" &&
      currentSampleRate !== desiredSampleRate
    );
  }

  function attachAudioGraph(ctxForNode, createNodeFn, gainValue) {
    const node = createNodeFn(ctxForNode);
    const gain = ctxForNode.createGain();
    gain.gain.value = gainValue;
    node.connect(gain);
    gain.connect(ctxForNode.destination);
    return { node, gain };
  }

  function alternateHevcCodecString(codecStr) {
    if (typeof codecStr !== "string") return null;
    if (codecStr.startsWith("hev1.")) return "hvc1." + codecStr.slice(5);
    if (codecStr.startsWith("hvc1.")) return "hev1." + codecStr.slice(5);
    return null;
  }

  function buildVideoProbeCandidates(codecStr) {
    const out = [
      { codec: codecStr, optimizeForLatency: true, hardwareAcceleration: "prefer-hardware" },
      { codec: codecStr, optimizeForLatency: true, hardwareAcceleration: "no-preference" },
    ];
    const alt = alternateHevcCodecString(codecStr);
    if (alt) {
      out.push({ codec: alt, optimizeForLatency: true, hardwareAcceleration: "prefer-hardware" });
      out.push({ codec: alt, optimizeForLatency: true, hardwareAcceleration: "no-preference" });
    }
    return out;
  }

  // Expose pure helpers for Node unit testing without affecting browsers.
  if (typeof globalThis !== "undefined" && typeof document === "undefined") {
    globalThis.__qsPlayerHelpers = {
      parseTicketStateFromHash,
      parseSessionEpoch,
      shouldHandleShortcut,
      computeFps,
      consumeVideoFrame,
      consumeAudioData,
      buildOpusHead,
      configureWithCloseOnError,
      recordRetry,
      nextAudioFailureAction,
      needsAudioContextReset,
      attachAudioGraph,
      alternateHevcCodecString,
      buildVideoProbeCandidates,
    };
    return;
  }

  const $ = (id) => document.getElementById(id);

  const ticketInput = $("ticket-input");
  const nameInput = $("name-input");
  const connectBtn = $("connect-btn");
  const statusBadge = $("status-badge");
  const muteBtn = $("mute-btn");
  const volumeSlider = $("volume-slider");
  const statsBtn = $("stats-btn");
  const fullscreenBtn = $("fullscreen-btn");
  const stage = $("stage");
  const canvas = $("video-canvas");
  const ctx = canvas.getContext("2d", { alpha: false, desynchronized: true });
  const emptyState = $("empty-state");
  const audioUnlockBtn = $("audio-unlock-btn");
  const statsHud = $("stats-hud");

  let ws = null;
  let connectionState = "disconnected";
  let lastStatusMessage = "Disconnected";
  let lastPathKind = null;
  let lastErrorText = null;
  let supportedVideo = [];
  let supportedAudio = [];

  let videoDecoder = null;
  let videoDecoderConfig = null;
  let videoConfigGen = 0;
  let videoRetryTimer = null;
  let videoRetryTimestamps = [];
  let currentVideoCodecString = null;
  let currentVideoEpoch = null;
  let awaitingKeyframe = true;
  let pendingFrame = null;
  let framesDecodedInWindow = 0;
  let lastFpsTick = performance.now();
  let lastResolution = "—";
  let lastConfiguredWidth = null;
  let lastConfiguredHeight = null;
  let lastConfiguredFps = null;
  let lastFps = 0;

  let audioCtx = null;
  let requestedAudioSampleRate = null;
  let audioNode = null;
  let gainNode = null;
  let audioDecoder = null;
  // Null until the server explicitly sends `audio_config` (keeps video-only sessions quiet).
  let audioConfig = null;
  let activeAudioKey = null;
  // Explicit state machine: "idle" | "initializing" | "configured" | "backoff" | "failed"
  let audioState = "idle";
  let audioInitPromise = null;
  let pendingAudioReinit = false;
  let audioGen = 0;
  let audioRetryTimer = null;
  let audioRetryTimestamps = [];
  let audioNeedsOpusHead = false;
  let audioPacketsReceived = 0;
  let audioWorkletStats = null;
  let audioErrorText = null;
  let audioErrorDismissed = false;
  // Explicit 3-state banner mode: "hidden" | "unlock" | "error"
  let audioBannerMode = "hidden";
  let muted = false;
  let hostAudioMuted = false;

  function canDisconnect() {
    return (
      connectionState === "connected" ||
      connectionState === "standby" ||
      connectionState === "connecting" ||
      connectionState === "reconnecting"
    );
  }

  function formatConnectedBadgeText(base) {
    if (lastPathKind === "direct") return `${base} · Direct`;
    if (lastPathKind === "relay") return `${base} · Relay`;
    return base;
  }

  function resetPathHud() {
    lastPathKind = null;
    const pathEl = $("st-path");
    if (pathEl) {
      pathEl.textContent = "—";
      pathEl.className = "";
    }
  }

  function resetStatsHud() {
    lastFps = 0;
    for (const id of [
      "st-fps",
      "st-rtt",
      "st-recv",
      "st-host-br",
      "st-viewers",
      "st-dropped",
    ]) {
      const el = $(id);
      if (el) el.textContent = "—";
    }
  }

  function resetVideoHud() {
    lastResolution = "—";
    lastConfiguredWidth = null;
    lastConfiguredHeight = null;
    lastConfiguredFps = null;
    currentVideoEpoch = null;
    renderResolutionHud();
    const codecEl = $("st-codec");
    if (codecEl) {
      codecEl.textContent = "—";
    }
  }

  function renderStatusBadge() {
    if (lastErrorText && connectionState !== "disconnected") {
      statusBadge.className = "badge error";
      statusBadge.textContent = lastErrorText;
    } else {
      statusBadge.className = `badge ${connectionState}`;
      statusBadge.textContent =
        connectionState === "connected"
          ? formatConnectedBadgeText(lastStatusMessage)
          : lastStatusMessage;
    }
    connectBtn.textContent = canDisconnect() ? "Disconnect" : "Connect";
  }

  function setStatus(state, message) {
    connectionState = state;
    lastStatusMessage = message;
    if (state !== "error") {
      lastErrorText = null;
    }
    if (state !== "connected") {
      resetPathHud();
    }
    renderStatusBadge();
  }

  function clearCanvas() {
    if (canvas) {
      canvas.width = 0;
      canvas.height = 0;
    }
  }

  function setDecoderError(message) {
    lastErrorText = message;
    renderStatusBadge();
  }

  function clearDecoderError() {
    if (lastErrorText !== null) {
      lastErrorText = null;
      renderStatusBadge();
    }
  }

  function resetToOverlayView(headingText) {
    teardownMedia();
    clearCanvas();
    hostAudioMuted = false;
    syncAudioUnlockBanner();
    emptyState.classList.remove("hidden");
    const heading = emptyState.querySelector ? emptyState.querySelector("h1") : null;
    if (heading) heading.textContent = headingText;
  }

  function enterStandbyView() {
    resetToOverlayView("Host is in Standby");
  }

  function clearRetryTimers() {
    if (videoRetryTimer !== null) {
      clearTimeout(videoRetryTimer);
      videoRetryTimer = null;
    }
    if (audioRetryTimer !== null) {
      clearTimeout(audioRetryTimer);
      audioRetryTimer = null;
    }
  }

  async function probeFirstSupported(candidates) {
    for (const candidate of candidates) {
      try {
        const check = await VideoDecoder.isConfigSupported(candidate);
        if (check.supported) return candidate;
      } catch (_) {}
    }
    return null;
  }

  function renderResolutionHud() {
    const el = $("st-res");
    if (!el) return;
    el.textContent =
      lastConfiguredFps != null && lastResolution !== "—"
        ? `${lastResolution} @ ${lastConfiguredFps}`
        : lastResolution;
  }

  async function probeCapabilities() {
    const vCaps = [];
    if (typeof VideoDecoder === "function") {
      const codecProbes = [
        ["av1", [{ codec: "av01.0.08M.08", optimizeForLatency: true }]],
        [
          "h265",
          [
            { codec: "hev1.1.6.L120.90", optimizeForLatency: true },
            { codec: "hvc1.1.6.L120.90", optimizeForLatency: true },
          ],
        ],
        [
          "h264",
          [
            { codec: "avc1.640028", optimizeForLatency: true },
            { codec: "avc1.42E01F", optimizeForLatency: true },
          ],
        ],
        ["vp9", [{ codec: "vp09.00.41.08", optimizeForLatency: true }]],
      ];
      for (const [name, candidates] of codecProbes) {
        if (await probeFirstSupported(candidates)) {
          vCaps.push(name);
        }
      }
    }
    supportedVideo = vCaps;

    const aCaps = [];
    audioNeedsOpusHead = false;
    if (typeof AudioDecoder === "function") {
      try {
        const opus = await AudioDecoder.isConfigSupported({
          codec: "opus",
          sampleRate: 48000,
          numberOfChannels: 2,
        });
        if (opus.supported) {
          aCaps.push("opus");
        } else {
          const opusHead = await AudioDecoder.isConfigSupported({
            codec: "opus",
            sampleRate: 48000,
            numberOfChannels: 2,
            description: buildOpusHead(48000, 2),
          });
          if (opusHead.supported) {
            aCaps.push("opus");
            audioNeedsOpusHead = true;
          }
        }
      } catch (_) {}
    }
    supportedAudio = aCaps;
  }

  function requestKeyframe() {
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify({ type: "request_keyframe" }));
    }
  }

  function closePendingFrame() {
    if (pendingFrame) {
      const f = pendingFrame;
      pendingFrame = null;
      try {
        f.close();
      } catch (_) {}
    }
  }

  function teardownVideoDecoder() {
    videoConfigGen += 1;
    if (videoRetryTimer !== null) {
      clearTimeout(videoRetryTimer);
      videoRetryTimer = null;
    }
    if (videoDecoder) {
      const old = videoDecoder;
      videoDecoder = null;
      try {
        old.close();
      } catch (_) {}
    }
    closePendingFrame();
    currentVideoCodecString = null;
    currentVideoEpoch = null;
    videoDecoderConfig = null;
    lastConfiguredWidth = null;
    lastConfiguredHeight = null;
    awaitingKeyframe = true;
  }

  function teardownAudioDecoder() {
    audioGen += 1;
    pendingAudioReinit = false;
    if (audioRetryTimer !== null) {
      clearTimeout(audioRetryTimer);
      audioRetryTimer = null;
    }
    if (audioDecoder) {
      const old = audioDecoder;
      audioDecoder = null;
      try {
        old.close();
      } catch (_) {}
    }
    activeAudioKey = null;
    audioWorkletStats = null;
    setAudioState("idle");
    if (audioNode) {
      audioNode.port.postMessage({ type: "reset" });
    }
  }

  // Keep AudioContext alive across reconnects to preserve browser autoplay unlock.
  function teardownMedia() {
    clearRetryTimers();
    teardownVideoDecoder();
    teardownAudioDecoder();
    audioConfig = null;
    audioRetryTimestamps = [];
    audioPacketsReceived = 0;
    audioWorkletStats = null;
    resetVideoHud();
    resetPathHud();
    resetStatsHud();
    framesDecodedInWindow = 0;
    renderAudioHud();
  }

  function renderLoop() {
    if (pendingFrame) {
      const frame = pendingFrame;
      pendingFrame = null;
      consumeVideoFrame(frame, (f) => {
        if (canvas.width !== f.displayWidth || canvas.height !== f.displayHeight) {
          canvas.width = f.displayWidth;
          canvas.height = f.displayHeight;
          lastResolution = `${f.displayWidth}x${f.displayHeight}`;
          renderResolutionHud();
        }
        ctx.drawImage(f, 0, 0, canvas.width, canvas.height);
        emptyState.classList.add("hidden");
      });
    }
    requestAnimationFrame(renderLoop);
  }
  requestAnimationFrame(renderLoop);

  function createVideoDecoderInstance(config, gen) {
    let self = null;
    self = new VideoDecoder({
      output: (frame) => {
        if (gen !== videoConfigGen || self !== videoDecoder) {
          try {
            frame.close();
          } catch (_) {}
          return;
        }
        framesDecodedInWindow += 1;
        closePendingFrame();
        pendingFrame = frame;
      },
      error: (err) => {
        if (gen !== videoConfigGen || self !== videoDecoder) return;
        console.warn("VideoDecoder closed with error; recreating:", err);
        videoDecoder = null;
        awaitingKeyframe = true;
        closePendingFrame();
        if (!recordRetry(videoRetryTimestamps)) {
          setDecoderError("Video decoder failed repeatedly");
          return;
        }
        if (videoRetryTimer !== null) clearTimeout(videoRetryTimer);
        videoRetryTimer = setTimeout(() => {
          videoRetryTimer = null;
          if (gen !== videoConfigGen || !videoDecoderConfig) return;
          try {
            videoDecoder = createVideoDecoderInstance(videoDecoderConfig, gen);
            clearDecoderError();
            requestKeyframe();
          } catch (recreateErr) {
            setDecoderError(`Video decoder error: ${recreateErr.message || recreateErr}`);
          }
        }, DECODER_RETRY_DELAY_MS);
      },
    });
    return configureWithCloseOnError(self, config);
  }

  async function configureVideoDecoder(cfg) {
    if (typeof VideoDecoder !== "function") {
      setDecoderError("WebCodecs not supported in this browser");
      return;
    }
    const nextEpoch = parseSessionEpoch(cfg.session_epoch);
    if (
      videoDecoder &&
      currentVideoCodecString === cfg.codec_string &&
      videoDecoder.state === "configured"
    ) {
      const epochChanged =
        nextEpoch !== null && currentVideoEpoch !== nextEpoch;
      const dimsChanged =
        lastConfiguredWidth !== null &&
        (lastConfiguredWidth !== cfg.width || lastConfiguredHeight !== cfg.height);
      if (nextEpoch !== null) {
        currentVideoEpoch = nextEpoch;
      }
      $("st-codec").textContent = cfg.codec;
      lastResolution = `${cfg.width}x${cfg.height}`;
      lastConfiguredWidth = cfg.width;
      lastConfiguredHeight = cfg.height;
      lastConfiguredFps = cfg.fps;
      renderResolutionHud();
      if (epochChanged || dimsChanged) {
        closePendingFrame();
        awaitingKeyframe = true;
        requestKeyframe();
      }
      return;
    }

    const myGen = ++videoConfigGen;
    currentVideoEpoch = nextEpoch;
    if (videoRetryTimer !== null) {
      clearTimeout(videoRetryTimer);
      videoRetryTimer = null;
    }
    if (videoDecoder) {
      const old = videoDecoder;
      videoDecoder = null;
      try {
        old.close();
      } catch (_) {}
    }
    closePendingFrame();
    awaitingKeyframe = true;

    const candidates = buildVideoProbeCandidates(cfg.codec_string);
    const chosen = (await probeFirstSupported(candidates)) || {
      codec: cfg.codec_string,
      optimizeForLatency: true,
    };

    if (myGen !== videoConfigGen) return;

    try {
      videoDecoderConfig = chosen;
      currentVideoCodecString = cfg.codec_string;
      videoRetryTimestamps = [];
      videoDecoder = createVideoDecoderInstance(chosen, myGen);
      clearDecoderError();
      $("st-codec").textContent = cfg.codec;
      lastResolution = `${cfg.width}x${cfg.height}`;
      lastConfiguredWidth = cfg.width;
      lastConfiguredHeight = cfg.height;
      lastConfiguredFps = cfg.fps;
      renderResolutionHud();
      requestKeyframe();
    } catch (err) {
      videoDecoder = null;
      currentVideoCodecString = null;
      setDecoderError(`Failed to configure video decoder: ${err.message || err}`);
    }
  }

  function createAudioDecoderInstance(cfg, gen) {
    let self = null;
    self = new AudioDecoder({
      output: (audioData) => {
        if (gen !== audioGen || self !== audioDecoder) {
          try {
            audioData.close();
          } catch (_) {}
          return;
        }
        try {
          consumeAudioData(audioData, (left, right, sampleRate) => {
            if (audioNode) {
              audioNode.port.postMessage(
                { type: "push", left, right, sampleRate },
                [left.buffer, right.buffer]
              );
            }
          });
          clearAudioError();
        } catch (err) {
          console.warn("AudioData copy error:", err);
          setAudioError(`Audio decode error: ${err.message || err}`);
        }
      },
      error: (err) => {
        if (gen !== audioGen || self !== audioDecoder) return;
        console.warn("AudioDecoder closed with error; recreating:", err);
        audioDecoder = null;
        if (!recordRetry(audioRetryTimestamps)) {
          setAudioState("failed", `Audio decoder failed: ${err.message || err}`);
          return;
        }
        setAudioState("backoff");
        if (audioRetryTimer !== null) clearTimeout(audioRetryTimer);
        audioRetryTimer = setTimeout(() => {
          audioRetryTimer = null;
          if (gen !== audioGen || !audioConfig || !audioConfig.enabled) return;
          try {
            audioDecoder = createAudioDecoderInstance(audioConfig, gen);
            activeAudioKey = `${audioConfig.sample_rate}:${audioConfig.channels}`;
            setAudioState("configured");
          } catch (recreateErr) {
            console.warn("Failed to recreate AudioDecoder:", recreateErr);
            setAudioState(
              "failed",
              `Audio decoder failed: ${recreateErr.message || recreateErr}`
            );
          }
        }, DECODER_RETRY_DELAY_MS);
      },
    });
    const decCfg = {
      codec: "opus",
      sampleRate: cfg.sample_rate,
      numberOfChannels: cfg.channels,
    };
    if (audioNeedsOpusHead) {
      decCfg.description = buildOpusHead(cfg.sample_rate, cfg.channels);
    }
    return configureWithCloseOnError(self, decCfg);
  }

  function renderAudioHud() {
    const el = $("st-audio");
    if (!el) return;
    if (!audioConfig || !audioConfig.enabled) {
      el.textContent = "Off";
      return;
    }
    if (hostAudioMuted) {
      el.textContent = "Muted by host";
      return;
    }
    if (audioErrorText || audioState === "failed") {
      el.textContent = audioErrorText || "Unsupported (use Chrome/Firefox)";
      return;
    }
    if (audioCtx && audioCtx.state !== "running") {
      el.textContent = "Suspended (click)";
      return;
    }
    if (audioWorkletStats) {
      const outKhz = `${Math.round(audioWorkletStats.sampleRate / 100) / 10}kHz`;
      let text = `${outKhz} · ${audioWorkletStats.bufferedMs}ms · ${audioWorkletStats.underruns}u/${audioWorkletStats.trims}t`;
      if (
        typeof audioWorkletStats.inputSampleRate === "number" &&
        Math.abs(audioWorkletStats.inputSampleRate - audioWorkletStats.sampleRate) > 1
      ) {
        const inKhz = `${Math.round(audioWorkletStats.inputSampleRate / 100) / 10}kHz`;
        text += ` ← ${inKhz}`;
      }
      el.textContent = text;
      return;
    }
    if (audioPacketsReceived === 0) {
      el.textContent = "Waiting (0 pkts)";
      return;
    }
    el.textContent = "Starting...";
  }

  function setAudioError(text) {
    const next = text || "Audio decoder failed";
    if (next === audioErrorText) return;
    audioErrorText = next;
    audioErrorDismissed = false;
    syncAudioUnlockBanner();
  }

  function clearAudioError() {
    if (audioErrorText === null) return;
    audioErrorText = null;
    audioErrorDismissed = false;
    syncAudioUnlockBanner();
  }

  function setAudioState(state, errorText = null) {
    audioState = state;
    const nextError = state === "failed" ? errorText || "Audio decoder failed" : null;
    if (nextError !== audioErrorText) {
      audioErrorText = nextError;
      audioErrorDismissed = false;
    }
    syncAudioUnlockBanner();
  }

  function syncAudioUnlockBanner() {
    const hasError = Boolean(audioErrorText) || audioState === "failed";
    if (audioConfig && audioConfig.enabled && hasError && !audioErrorDismissed) {
      audioBannerMode = "error";
      audioUnlockBtn.textContent = audioErrorText || "Audio decoder failed";
      audioUnlockBtn.title = "Click to dismiss";
      audioUnlockBtn.classList.add("error");
      audioUnlockBtn.classList.remove("hidden");
      renderAudioHud();
      return;
    }
    if (
      !hasError &&
      audioCtx &&
      audioCtx.state !== "running" &&
      audioConfig &&
      audioConfig.enabled
    ) {
      audioBannerMode = "unlock";
      audioUnlockBtn.textContent = "Click to enable audio";
      audioUnlockBtn.title = "";
      audioUnlockBtn.classList.remove("error");
      audioUnlockBtn.classList.remove("hidden");
      renderAudioHud();
      return;
    }
    audioBannerMode = "hidden";
    audioUnlockBtn.title = "";
    audioUnlockBtn.classList.remove("error");
    audioUnlockBtn.classList.add("hidden");
    renderAudioHud();
  }

  async function ensureAudioPipeline(cfg) {
    if (!cfg || !cfg.enabled) {
      teardownAudioDecoder();
      return;
    }
    if (typeof AudioDecoder !== "function") {
      setAudioState(
        "failed",
        "Audio unsupported in this browser — open in Chrome, Firefox, or Safari 26+"
      );
      return;
    }

    const targetKey = `${cfg.sample_rate}:${cfg.channels}`;
    // Preserve backoff/failed state unless the audio config key actually changed.
    if (
      activeAudioKey === targetKey &&
      (audioState === "configured" ||
        audioState === "backoff" ||
        audioState === "failed" ||
        audioState === "initializing")
    ) {
      return;
    }
    if (audioInitPromise) {
      pendingAudioReinit = true;
      return audioInitPromise;
    }

    if (audioRetryTimer !== null) {
      clearTimeout(audioRetryTimer);
      audioRetryTimer = null;
    }
    audioGen += 1;

    const startGen = audioGen;
    let activeGen = startGen;
    let activeKey = targetKey;
    const isNewKey = activeAudioKey !== targetKey;
    activeAudioKey = targetKey;
    if (isNewKey) {
      audioRetryTimestamps = [];
    }
    setAudioState("initializing");

    let createdCtx = null;
    async function ensureContextAndNode(targetSampleRate) {
      if (
        audioCtx &&
        needsAudioContextReset(requestedAudioSampleRate, targetSampleRate)
      ) {
        const oldCtx = audioCtx;
        const oldNode = audioNode;
        audioCtx = null;
        requestedAudioSampleRate = null;
        audioNode = null;
        gainNode = null;
        if (oldNode) {
          if (oldNode.port) oldNode.port.onmessage = null;
          if (typeof oldNode.disconnect === "function") {
            try {
              oldNode.disconnect();
            } catch (_) {}
          }
        }
        try {
          await oldCtx.close();
        } catch (_) {}
        if (activeGen !== audioGen || !audioConfig || !audioConfig.enabled) {
          return false;
        }
      }
      if (!audioCtx) {
        try {
          createdCtx = new AudioContext({
            sampleRate: targetSampleRate,
            latencyHint: "interactive",
          });
        } catch (_) {
          createdCtx = new AudioContext({ latencyHint: "interactive" });
        }
        audioCtx = createdCtx;
        requestedAudioSampleRate = targetSampleRate;
        audioCtx.onstatechange = syncAudioUnlockBanner;
        if (audioCtx.state === "suspended") {
          audioCtx.resume().catch(() => {});
        }
      }
      if (!audioNode) {
        const ctxForNode = audioCtx;
        await ctxForNode.audioWorklet.addModule("/audio-worklet.js");
        if (activeGen !== audioGen || ctxForNode !== audioCtx) return false;
        const graph = attachAudioGraph(
          ctxForNode,
          (c) =>
            new AudioWorkletNode(c, "pcm-ring-processor", {
              outputChannelCount: [2],
            }),
          muted ? 0 : parseFloat(volumeSlider.value)
        );
        // Commit both references only after the full graph connects cleanly.
        audioNode = graph.node;
        gainNode = graph.gain;
        if (audioNode.port) {
          audioNode.port.onmessage = (ev) => {
            if (ev.data && ev.data.type === "stats") {
              audioWorkletStats = ev.data;
              renderAudioHud();
            }
          };
        }
      }
      return true;
    }

    audioInitPromise = (async () => {
      try {
        // Yield once so `audioInitPromise` is assigned before any synchronous
        // browser/event-handler side effects inside `ensureContextAndNode`.
        await Promise.resolve();
        if (activeGen !== audioGen || !audioConfig || !audioConfig.enabled) {
          return;
        }
        const ready = await ensureContextAndNode(cfg.sample_rate);
        if (!ready || activeGen !== audioGen || !audioConfig || !audioConfig.enabled) {
          return;
        }
        let latestCfg = audioConfig;
        let latestKey = `${latestCfg.sample_rate}:${latestCfg.channels}`;
        if (latestKey !== activeKey) {
          activeKey = latestKey;
          activeAudioKey = latestKey;
          audioRetryTimestamps = [];
        }
        if (
          audioCtx &&
          needsAudioContextReset(requestedAudioSampleRate, latestCfg.sample_rate)
        ) {
          const rebuilt = await ensureContextAndNode(latestCfg.sample_rate);
          if (!rebuilt || activeGen !== audioGen || !audioConfig || !audioConfig.enabled) {
            return;
          }
          latestCfg = audioConfig;
          latestKey = `${latestCfg.sample_rate}:${latestCfg.channels}`;
          if (latestKey !== activeKey) {
            // Do not reset retry budget on rapid/oscillating mid-init config changes.
            activeKey = latestKey;
            activeAudioKey = latestKey;
          }
          if (
            !audioCtx ||
            needsAudioContextReset(requestedAudioSampleRate, latestCfg.sample_rate)
          ) {
            throw new Error("Audio sample rate changed repeatedly during init");
          }
        }
        teardownAudioDecoder();
        activeGen = audioGen;
        activeAudioKey = activeKey;
        audioDecoder = createAudioDecoderInstance(latestCfg, activeGen);
        setAudioState("configured");
      } catch (err) {
        console.warn("Audio pipeline initialization failed:", err);
        if (createdCtx && createdCtx === audioCtx && !audioNode) {
          const toClose = createdCtx;
          createdCtx = null;
          audioCtx = null;
          requestedAudioSampleRate = null;
          gainNode = null;
          try {
            await toClose.close();
          } catch (_) {}
        }
        const action = nextAudioFailureAction(
          activeGen,
          audioGen,
          audioRetryTimestamps,
          recordRetry
        );
        if (action === "stale") return;
        teardownAudioDecoder();
        const retryGen = audioGen;
        activeAudioKey = activeKey;
        if (action === "failed") {
          setAudioState(
            "failed",
            `Audio decoder failed: ${err && err.message ? err.message : err}`
          );
          return;
        }
        setAudioState("backoff");
        if (audioRetryTimer !== null) clearTimeout(audioRetryTimer);
        audioRetryTimer = setTimeout(() => {
          audioRetryTimer = null;
          if (retryGen !== audioGen || !audioConfig || !audioConfig.enabled) return;
          setAudioState("idle");
          ensureAudioPipeline(audioConfig);
        }, DECODER_RETRY_DELAY_MS);
      } finally {
        audioInitPromise = null;
        const wasPending = pendingAudioReinit;
        pendingAudioReinit = false;
        const pendingKey =
          audioConfig && audioConfig.enabled
            ? `${audioConfig.sample_rate}:${audioConfig.channels}`
            : null;
        // Also replay when `teardownAudioDecoder()` inside `catch` cleared
        // `pendingAudioReinit` after a new config key arrived mid-init.
        if (
          pendingKey !== null &&
          ((wasPending && audioState === "idle") || pendingKey !== activeAudioKey)
        ) {
          ensureAudioPipeline(audioConfig);
        }
      }
    })();
    return audioInitPromise;
  }

  function tryResumeAudio() {
    if (audioCtx && audioCtx.state !== "running") {
      audioCtx.resume().catch(() => {});
    }
  }

  function handleMediaBinary(buf) {
    const view = new DataView(buf);
    if (buf.byteLength <= 12) return;
    const kind = view.getUint8(0);
    const flags = view.getUint8(1);
    const configEpoch = view.getUint16(2);
    const ptsUs = Number(view.getBigUint64(4));
    const payload = new Uint8Array(buf, 12);

    if (kind === 1) {
      if (!videoDecoder || videoDecoder.state !== "configured") return;
      if (currentVideoEpoch !== null && configEpoch !== currentVideoEpoch) return;
      const isKey = (flags & 1) !== 0;
      if (awaitingKeyframe && !isKey) return;
      if (isKey) awaitingKeyframe = false;
      if (videoDecoder.decodeQueueSize > MAX_VIDEO_DECODE_QUEUE && !isKey) {
        awaitingKeyframe = true;
        requestKeyframe();
        return;
      }
      try {
        videoDecoder.decode(
          new EncodedVideoChunk({
            type: isKey ? "key" : "delta",
            timestamp: ptsUs,
            data: payload,
          })
        );
      } catch (err) {
        console.warn("decode error:", err);
        awaitingKeyframe = true;
        requestKeyframe();
      }
    } else if (kind === 2) {
      if (!audioConfig || !audioConfig.enabled) return;
      audioPacketsReceived += 1;
      if (audioState === "idle") {
        ensureAudioPipeline(audioConfig);
        return;
      }
      if (
        audioState !== "configured" ||
        !audioDecoder ||
        audioDecoder.state !== "configured"
      ) {
        return;
      }
      if (audioDecoder.decodeQueueSize > MAX_AUDIO_DECODE_QUEUE) return;
      try {
        audioDecoder.decode(
          new EncodedAudioChunk({
            type: "key",
            timestamp: ptsUs,
            data: payload,
          })
        );
      } catch (err) {
        console.warn("AudioDecoder.decode error:", err);
      }
    }
  }

  function connectWs() {
    const proto = location.protocol === "https:" ? "wss:" : "ws:";
    ws = new WebSocket(`${proto}//${location.host}/ws`);
    ws.binaryType = "arraybuffer";

    ws.onopen = () => {
      const res = parseTicketStateFromHash(location.hash);
      switch (res.state) {
        case "valid":
          ticketInput.value = res.value;
          try {
            history.replaceState(null, "", location.pathname + location.search);
          } catch (_) {}
          startSession();
          break;
        case "invalid":
          try {
            history.replaceState(null, "", location.pathname + location.search);
          } catch (_) {}
          setStatus("error", "Invalid session ticket in URL fragment");
          break;
        case "absent":
          break;
      }
    };

    ws.onmessage = (event) => {
      if (event.data instanceof ArrayBuffer) {
        handleMediaBinary(event.data);
        return;
      }
      let msg;
      try {
        msg = JSON.parse(event.data);
      } catch (_) {
        return;
      }
      switch (msg.type) {
        case "init":
          if (msg.default_name && !nameInput.value) nameInput.value = msg.default_name;
          break;
        case "status":
          setStatus(msg.state, msg.message);
          if (msg.state === "disconnected") {
            resetToOverlayView("Ready to watch");
          } else if (msg.state === "standby") {
            enterStandbyView();
          }
          break;
        case "stream_standby":
          setStatus("standby", "Connected · Standby");
          enterStandbyView();
          break;
        case "audio_mute":
          hostAudioMuted = Boolean(msg.muted);
          audioWorkletStats = null;
          if (hostAudioMuted && audioNode) {
            audioNode.port.postMessage({ type: "reset" });
          }
          renderAudioHud();
          break;
        case "video_config":
          configureVideoDecoder(msg);
          break;
        case "audio_config": {
          const next = {
            enabled: Boolean(msg.enabled),
            sample_rate: msg.sample_rate || 48000,
            channels: msg.channels || 2,
            frame_ms: msg.frame_ms || 20,
          };
          const nextKey = `${next.sample_rate}:${next.channels}`;
          if (!next.enabled) {
            audioConfig = next;
            audioPacketsReceived = 0;
            teardownAudioDecoder();
          } else if (nextKey !== activeAudioKey || audioState === "idle") {
            audioConfig = next;
            ensureAudioPipeline(audioConfig);
            renderAudioHud();
          } else {
            audioConfig = next;
            renderAudioHud();
          }
          break;
        }
        case "stats":
          $("st-codec").textContent = msg.active_codec || $("st-codec").textContent;
          renderResolutionHud();
          $("st-fps").textContent = `${lastFps}`;
          $("st-rtt").textContent = msg.rtt_ms == null ? "—" : `${msg.rtt_ms} ms`;
          $("st-recv").textContent = `${(msg.recv_kbps / 1000).toFixed(2)} Mbps`;
          $("st-host-br").textContent = `${(msg.host_bitrate_kbps / 1000).toFixed(2)} Mbps`;
          $("st-viewers").textContent = `${msg.viewer_count}`;
          $("st-dropped").textContent = `${msg.dropped_frames}`;
          if (typeof msg.audio_muted === "boolean") {
            hostAudioMuted = msg.audio_muted;
          }
          const pathEl = $("st-path");
          if (pathEl) {
            pathEl.textContent = msg.path_label || "—";
            pathEl.className =
              msg.path_kind === "direct"
                ? "path-direct"
                : msg.path_kind === "relay"
                  ? "path-relay"
                  : "";
          }
          lastPathKind = msg.path_kind || null;
          if (connectionState === "connected" && !lastErrorText) {
            renderStatusBadge();
          }
          renderAudioHud();
          break;
        case "error":
          setStatus("error", msg.message);
          break;
      }
    };

    ws.onclose = () => {
      resetToOverlayView("Ready to watch");
      setStatus("disconnected", "Local UI disconnected");
    };
  }

  function startSession() {
    const ticket = ticketInput.value.trim();
    if (!ticket) {
      setStatus("error", "Enter a ticket first");
      return;
    }
    if (!ws || ws.readyState !== WebSocket.OPEN) return;
    lastErrorText = null;
    teardownMedia();
    syncAudioUnlockBanner();
    tryResumeAudio();
    ws.send(
      JSON.stringify({
        type: "connect",
        ticket,
        name: nameInput.value.trim() || null,
        supported_video: supportedVideo,
        supported_audio: supportedAudio,
      })
    );
  }

  function stopSession() {
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify({ type: "disconnect" }));
    }
    resetToOverlayView("Ready to watch");
    setStatus("disconnected", "Disconnected");
  }

  connectBtn.addEventListener("click", () => {
    tryResumeAudio();
    if (canDisconnect()) stopSession();
    else startSession();
  });

  ticketInput.addEventListener("keydown", (e) => {
    if (e.key === "Enter") startSession();
  });

  audioUnlockBtn.addEventListener("click", () => {
    if (audioBannerMode === "error") {
      audioErrorDismissed = true;
      syncAudioUnlockBanner();
    } else if (audioBannerMode === "unlock") {
      tryResumeAudio();
    }
  });
  window.addEventListener("pointerdown", tryResumeAudio, { passive: true });
  window.addEventListener("click", tryResumeAudio, { passive: true });
  window.addEventListener("touchend", tryResumeAudio, { passive: true });
  window.addEventListener("keydown", (e) => {
    tryResumeAudio();
    if (!shouldHandleShortcut(e)) return;
    if (e.key === "h" || e.key === "H") statsHud.classList.toggle("hidden");
    if (e.key === "f" || e.key === "F") toggleFullscreen();
  });

  muteBtn.addEventListener("click", () => {
    muted = !muted;
    muteBtn.textContent = muted ? "Muted" : "Vol";
    if (gainNode) gainNode.gain.value = muted ? 0 : parseFloat(volumeSlider.value);
  });

  volumeSlider.addEventListener("input", () => {
    muted = false;
    muteBtn.textContent = "Vol";
    if (gainNode) gainNode.gain.value = parseFloat(volumeSlider.value);
  });

  statsBtn.addEventListener("click", () => statsHud.classList.toggle("hidden"));

  function toggleFullscreen() {
    if (document.fullscreenElement) document.exitFullscreen().catch(() => {});
    else document.documentElement.requestFullscreen().catch(() => {});
  }
  fullscreenBtn.addEventListener("click", toggleFullscreen);
  stage.addEventListener("dblclick", toggleFullscreen);

  setInterval(() => {
    const now = performance.now();
    const elapsed = now - lastFpsTick;
    lastFpsTick = now;
    lastFps = computeFps(framesDecodedInWindow, elapsed);
    framesDecodedInWindow = 0;
    if (ws && ws.readyState === WebSocket.OPEN && connectionState === "connected") {
      ws.send(JSON.stringify({ type: "client_stats", decoded_fps: lastFps }));
    }
  }, 500);

  probeCapabilities().then(connectWs);
})();
