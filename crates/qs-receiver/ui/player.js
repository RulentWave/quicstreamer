(() => {
  const MAX_AUDIO_DECODE_QUEUE = 12;
  const MAX_VIDEO_DECODE_QUEUE = 2;
  const MAX_DECODER_RETRIES = 5;
  const DECODER_RETRY_WINDOW_MS = 5000;
  const DECODER_RETRY_DELAY_MS = 250;

  function parseTicketFromHash(hash) {
    if (!hash || !hash.startsWith("#")) return null;
    try {
      const params = new URLSearchParams(hash.slice(1));
      const t = params.get("ticket");
      return t && t.trim() ? t.trim() : null;
    } catch (_) {
      return null;
    }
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

  function consumeAudioData(audioData, postFn) {
    try {
      const chCount = audioData.numberOfChannels;
      const n = audioData.numberOfFrames;
      const left = new Float32Array(n);
      const right = new Float32Array(n);
      if (audioData.format && audioData.format.startsWith("f32-planar")) {
        audioData.copyTo(left, { planeIndex: 0, format: "f32-planar" });
        if (chCount > 1) {
          audioData.copyTo(right, { planeIndex: 1, format: "f32-planar" });
        } else {
          right.set(left);
        }
      } else {
        const inter = new Float32Array(n * chCount);
        audioData.copyTo(inter, { planeIndex: 0, format: "f32" });
        for (let i = 0; i < n; i++) {
          left[i] = inter[i * chCount];
          right[i] = chCount > 1 ? inter[i * chCount + 1] : left[i];
        }
      }
      postFn(left, right);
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

  // Expose pure helpers for Node unit testing without affecting browsers.
  if (typeof globalThis !== "undefined" && typeof document === "undefined") {
    globalThis.__qsPlayerHelpers = {
      parseTicketFromHash,
      computeFps,
      consumeVideoFrame,
      consumeAudioData,
      configureWithCloseOnError,
      recordRetry,
      nextAudioFailureAction,
      needsAudioContextReset,
      attachAudioGraph,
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
  let lastErrorText = null;
  let supportedVideo = ["h264"];
  let supportedAudio = [];

  let videoDecoder = null;
  let videoDecoderConfig = null;
  let videoConfigGen = 0;
  let videoRetryTimer = null;
  let videoRetryTimestamps = [];
  let currentVideoCodecString = null;
  let awaitingKeyframe = true;
  let pendingFrame = null;
  let framesDecodedInWindow = 0;
  let lastFpsTick = performance.now();
  let lastResolution = "—";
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
  let muted = false;

  function canDisconnect() {
    return (
      connectionState === "connected" ||
      connectionState === "connecting" ||
      connectionState === "reconnecting"
    );
  }

  function renderStatusBadge() {
    if (lastErrorText && connectionState !== "disconnected") {
      statusBadge.className = "badge error";
      statusBadge.textContent = lastErrorText;
    } else {
      statusBadge.className = `badge ${connectionState}`;
    }
    connectBtn.textContent = canDisconnect() ? "Disconnect" : "Connect";
  }

  function setStatus(state, message) {
    connectionState = state;
    if (state === "connected" || state === "disconnected") {
      lastErrorText = null;
    }
    statusBadge.className = `badge ${state}`;
    statusBadge.textContent = message;
    connectBtn.textContent = canDisconnect() ? "Disconnect" : "Connect";
  }

  function setDecoderError(message) {
    lastErrorText = message;
    renderStatusBadge();
  }

  function clearDecoderError() {
    if (lastErrorText !== null) {
      lastErrorText = null;
      statusBadge.className = `badge ${connectionState}`;
      statusBadge.textContent =
        connectionState === "connected" ? "Connected" : statusBadge.textContent;
      connectBtn.textContent = canDisconnect() ? "Disconnect" : "Connect";
    }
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

  async function probeCapabilities() {
    const vCaps = [];
    if (typeof VideoDecoder === "function") {
      try {
        const av1 = await VideoDecoder.isConfigSupported({
          codec: "av01.0.08M.08",
          optimizeForLatency: true,
        });
        if (av1.supported) vCaps.push("av1");
      } catch (_) {}
      try {
        const h264 = await VideoDecoder.isConfigSupported({
          codec: "avc1.640028",
          optimizeForLatency: true,
        });
        if (h264.supported) {
          vCaps.push("h264");
        } else {
          const base = await VideoDecoder.isConfigSupported({
            codec: "avc1.42E01F",
            optimizeForLatency: true,
          });
          if (base.supported) vCaps.push("h264");
        }
      } catch (_) {}
    }
    if (vCaps.length > 0) supportedVideo = vCaps;

    const aCaps = [];
    if (typeof AudioDecoder === "function") {
      try {
        const opus = await AudioDecoder.isConfigSupported({
          codec: "opus",
          sampleRate: 48000,
          numberOfChannels: 2,
        });
        if (opus.supported) aCaps.push("opus");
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
    videoDecoderConfig = null;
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
    audioState = "idle";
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
    framesDecodedInWindow = 0;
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
    if (
      videoDecoder &&
      currentVideoCodecString === cfg.codec_string &&
      videoDecoder.state === "configured"
    ) {
      return;
    }

    const myGen = ++videoConfigGen;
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

    let chosen = {
      codec: cfg.codec_string,
      optimizeForLatency: true,
      hardwareAcceleration: "prefer-hardware",
    };
    try {
      const check = await VideoDecoder.isConfigSupported(chosen);
      if (!check.supported) {
        chosen = {
          codec: cfg.codec_string,
          optimizeForLatency: true,
          hardwareAcceleration: "no-preference",
        };
      }
    } catch (_) {
      chosen = { codec: cfg.codec_string, optimizeForLatency: true };
    }

    if (myGen !== videoConfigGen) return;

    try {
      videoDecoderConfig = chosen;
      currentVideoCodecString = cfg.codec_string;
      videoRetryTimestamps = [];
      videoDecoder = createVideoDecoderInstance(chosen, myGen);
      clearDecoderError();
      $("st-codec").textContent = cfg.codec;
      lastResolution = `${cfg.width}x${cfg.height}`;
      $("st-res").textContent = `${lastResolution} @ ${cfg.fps}`;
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
        consumeAudioData(audioData, (left, right) => {
          if (audioNode) {
            audioNode.port.postMessage(
              { type: "push", left, right },
              [left.buffer, right.buffer]
            );
          }
        });
      },
      error: (err) => {
        if (gen !== audioGen || self !== audioDecoder) return;
        console.warn("AudioDecoder closed with error; recreating:", err);
        audioDecoder = null;
        if (!recordRetry(audioRetryTimestamps)) {
          audioState = "failed";
          return;
        }
        audioState = "backoff";
        if (audioRetryTimer !== null) clearTimeout(audioRetryTimer);
        audioRetryTimer = setTimeout(() => {
          audioRetryTimer = null;
          if (gen !== audioGen || !audioConfig || !audioConfig.enabled) return;
          try {
            audioDecoder = createAudioDecoderInstance(audioConfig, gen);
            activeAudioKey = `${audioConfig.sample_rate}:${audioConfig.channels}`;
            audioState = "configured";
          } catch (recreateErr) {
            console.warn("Failed to recreate AudioDecoder:", recreateErr);
            audioState = "failed";
          }
        }, DECODER_RETRY_DELAY_MS);
      },
    });
    return configureWithCloseOnError(self, {
      codec: "opus",
      sampleRate: cfg.sample_rate,
      numberOfChannels: cfg.channels,
    });
  }

  function syncAudioUnlockBanner() {
    if (!audioCtx) {
      audioUnlockBtn.classList.add("hidden");
      return;
    }
    if (audioCtx.state === "running") {
      audioUnlockBtn.classList.add("hidden");
    } else if (audioConfig && audioConfig.enabled) {
      audioUnlockBtn.classList.remove("hidden");
    } else {
      audioUnlockBtn.classList.add("hidden");
    }
  }

  async function ensureAudioPipeline(cfg) {
    if (!cfg || !cfg.enabled) {
      teardownAudioDecoder();
      syncAudioUnlockBanner();
      return;
    }
    if (typeof AudioDecoder !== "function") {
      audioState = "failed";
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
    audioState = "initializing";
    activeAudioKey = targetKey;
    if (isNewKey) {
      audioRetryTimestamps = [];
    }

    let createdCtx = null;
    async function ensureContextAndNode(targetSampleRate) {
      if (
        audioCtx &&
        needsAudioContextReset(requestedAudioSampleRate, targetSampleRate)
      ) {
        const oldCtx = audioCtx;
        audioCtx = null;
        requestedAudioSampleRate = null;
        audioNode = null;
        gainNode = null;
        try {
          await oldCtx.close();
        } catch (_) {}
        if (activeGen !== audioGen || !audioConfig || !audioConfig.enabled) {
          return false;
        }
      }
      if (!audioCtx) {
        createdCtx = new AudioContext({
          sampleRate: targetSampleRate,
          latencyHint: "interactive",
        });
        audioCtx = createdCtx;
        requestedAudioSampleRate = targetSampleRate;
        audioCtx.onstatechange = syncAudioUnlockBanner;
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
        audioState = "configured";
        syncAudioUnlockBanner();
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
          audioState = "failed";
          return;
        }
        audioState = "backoff";
        if (audioRetryTimer !== null) clearTimeout(audioRetryTimer);
        audioRetryTimer = setTimeout(() => {
          audioRetryTimer = null;
          if (retryGen !== audioGen || !audioConfig || !audioConfig.enabled) return;
          audioState = "idle";
          ensureAudioPipeline(audioConfig);
        }, DECODER_RETRY_DELAY_MS);
      } finally {
        audioInitPromise = null;
        if (pendingAudioReinit) {
          pendingAudioReinit = false;
          if (audioConfig && audioConfig.enabled && audioState === "idle") {
            ensureAudioPipeline(audioConfig);
          }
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
    if (buf.byteLength <= 10) return;
    const kind = view.getUint8(0);
    const flags = view.getUint8(1);
    const ptsUs = Number(view.getBigUint64(2));
    const payload = new Uint8Array(buf, 10);

    if (kind === 1) {
      if (!videoDecoder || videoDecoder.state !== "configured") return;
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
      } catch (_) {}
    }
  }

  function connectWs() {
    const proto = location.protocol === "https:" ? "wss:" : "ws:";
    ws = new WebSocket(`${proto}//${location.host}/ws`);
    ws.binaryType = "arraybuffer";

    ws.onopen = () => {
      const ticket = parseTicketFromHash(location.hash);
      if (ticket) {
        ticketInput.value = ticket;
        try {
          history.replaceState(null, "", location.pathname + location.search);
        } catch (_) {}
        startSession();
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
            teardownMedia();
            syncAudioUnlockBanner();
            emptyState.classList.remove("hidden");
          }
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
            teardownAudioDecoder();
            syncAudioUnlockBanner();
          } else if (nextKey !== activeAudioKey || audioState === "idle") {
            audioConfig = next;
            ensureAudioPipeline(audioConfig);
          } else {
            audioConfig = next;
          }
          break;
        }
        case "stats":
          $("st-codec").textContent = msg.active_codec || $("st-codec").textContent;
          $("st-res").textContent = lastResolution;
          $("st-fps").textContent = `${lastFps}`;
          $("st-rtt").textContent = msg.rtt_ms == null ? "—" : `${msg.rtt_ms} ms`;
          $("st-loss").textContent = `${msg.loss_pct.toFixed(1)}%`;
          $("st-jitter").textContent = `${msg.jitter_ms} ms`;
          $("st-recv").textContent = `${(msg.recv_kbps / 1000).toFixed(2)} Mbps`;
          $("st-host-br").textContent = `${(msg.host_bitrate_kbps / 1000).toFixed(2)} Mbps`;
          $("st-viewers").textContent = `${msg.viewer_count}`;
          $("st-dropped").textContent = `${msg.dropped_frames}`;
          break;
        case "error":
          setStatus("error", msg.message);
          break;
      }
    };

    ws.onclose = () => {
      teardownMedia();
      syncAudioUnlockBanner();
      setStatus("disconnected", "Local UI disconnected");
      emptyState.classList.remove("hidden");
    };
  }

  function startSession() {
    const ticket = ticketInput.value.trim();
    if (!ticket) {
      setStatus("error", "Enter a ticket first");
      return;
    }
    if (!ws || ws.readyState !== WebSocket.OPEN) return;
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
    teardownMedia();
    syncAudioUnlockBanner();
    setStatus("disconnected", "Disconnected");
    emptyState.classList.remove("hidden");
  }

  connectBtn.addEventListener("click", () => {
    tryResumeAudio();
    if (canDisconnect()) stopSession();
    else startSession();
  });

  ticketInput.addEventListener("keydown", (e) => {
    if (e.key === "Enter") startSession();
  });

  audioUnlockBtn.addEventListener("click", tryResumeAudio);
  window.addEventListener("pointerdown", tryResumeAudio, { passive: true });
  window.addEventListener("keydown", (e) => {
    tryResumeAudio();
    if (e.target.tagName === "INPUT") return;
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
