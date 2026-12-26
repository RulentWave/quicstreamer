// Low-latency stereo Float32 ring buffer with reset, resampling, fade-in/out, stats, and drift crossfade.
const CROSSFADE_SAMPLES = 64;
const FADE_IN_SAMPLES = 32;

function validSampleRate(v, fallback) {
  return typeof v === "number" && Number.isFinite(v) && v > 0 ? v : fallback;
}

class PcmRingProcessor extends AudioWorkletProcessor {
  constructor() {
    super();
    const sr = validSampleRate(
      typeof sampleRate !== "undefined" ? sampleRate : undefined,
      48000
    );
    this.sampleRate = sr;
    this.inputSampleRate = sr;
    this.capacity = Math.round(sr * 0.6); // 600ms ring capacity
    this.prefillTarget = Math.round(sr * 0.10); // 100ms prefill (5x 20ms Opus frames)
    this.maxBuffered = Math.round(sr * 0.24); // 240ms cap before trimming
    this.trimTarget = Math.round(sr * 0.10); // 100ms target after trim
    this.left = new Float32Array(this.capacity);
    this.right = new Float32Array(this.capacity);
    this.readPos = 0;
    this.writePos = 0;
    this.buffered = 0;
    this.playing = false;
    this.resamplePhase = 0;
    this.prevL = 0;
    this.prevR = 0;
    this.hasPrev = false;
    this.fadeInRemaining = 0;
    this.underruns = 0;
    this.trims = 0;
    this.overflows = 0;
    this.statsSamples = 0;
    this.statsInterval = Math.max(128, Math.round(sr * 0.5));

    this.port.onmessage = (event) => {
      const msg = event.data;
      if (!msg || typeof msg !== "object") return;
      if (msg.type === "reset") {
        this.readPos = 0;
        this.writePos = 0;
        this.buffered = 0;
        this.playing = false;
        this.inputSampleRate = this.sampleRate;
        this.resamplePhase = 0;
        this.prevL = 0;
        this.prevR = 0;
        this.hasPrev = false;
        this.fadeInRemaining = 0;
        this.underruns = 0;
        this.trims = 0;
        this.overflows = 0;
        this.statsSamples = 0;
        this.left.fill(0);
        this.right.fill(0);
        return;
      }
      if (msg.type !== "push" || !msg.left) return;

      const left = msg.left;
      const right = msg.right;
      const len = left.length;
      if (len === 0) return;

      const inSr = validSampleRate(msg.sampleRate, this.sampleRate);
      this.inputSampleRate = inSr;

      if (Math.abs(inSr - this.sampleRate) <= 1) {
        for (let i = 0; i < len; i++) {
          const l = left[i];
          const r = right && i < right.length ? right[i] : l;
          this.left[this.writePos] = l;
          this.right[this.writePos] = r;
          this.writePos = (this.writePos + 1) % this.capacity;
        }
        this.buffered += len;
        this.prevL = left[len - 1];
        this.prevR = right && len - 1 < right.length ? right[len - 1] : this.prevL;
        this.hasPrev = true;
        this.resamplePhase = 0;
      } else {
        const step = inSr / this.sampleRate;
        let phase = this.resamplePhase;
        let written = 0;
        while (phase < len - 1) {
          const idx = Math.floor(phase);
          const frac = phase - idx;
          let l0, r0, l1, r1;
          if (idx < 0) {
            l0 = this.hasPrev ? this.prevL : left[0];
            r0 = this.hasPrev
              ? this.prevR
              : right && right.length > 0
                ? right[0]
                : left[0];
            l1 = left[0];
            r1 = right && right.length > 0 ? right[0] : l1;
          } else {
            l0 = left[idx];
            r0 = right && idx < right.length ? right[idx] : l0;
            l1 = left[idx + 1];
            r1 = right && idx + 1 < right.length ? right[idx + 1] : l1;
          }
          this.left[this.writePos] = l0 + (l1 - l0) * frac;
          this.right[this.writePos] = r0 + (r1 - r0) * frac;
          this.writePos = (this.writePos + 1) % this.capacity;
          written += 1;
          phase += step;
        }
        this.resamplePhase = phase - len;
        this.prevL = left[len - 1];
        this.prevR = right && len - 1 < right.length ? right[len - 1] : this.prevL;
        this.hasPrev = true;
        this.buffered += written;
      }

      if (this.buffered > this.capacity) {
        const overflow = this.buffered - this.capacity;
        this.readPos = (this.readPos + overflow) % this.capacity;
        this.buffered = this.capacity;
        this.overflows += 1;
      }
      if (this.buffered > this.maxBuffered) {
        const oldStart = this.readPos;
        const drop = this.buffered - this.trimTarget;
        const newStart = (oldStart + drop) % this.capacity;
        const xfade = Math.min(CROSSFADE_SAMPLES, this.trimTarget);
        for (let i = 0; i < xfade; i++) {
          const w = (i + 1) / (xfade + 1);
          const oi = (oldStart + i) % this.capacity;
          const ni = (newStart + i) % this.capacity;
          this.left[ni] = this.left[oi] * (1 - w) + this.left[ni] * w;
          this.right[ni] = this.right[oi] * (1 - w) + this.right[ni] * w;
        }
        this.readPos = newStart;
        this.buffered = this.trimTarget;
        this.trims += 1;
      }
    };
  }

  maybePostStats(quantumFrames) {
    this.statsSamples += quantumFrames;
    if (this.statsSamples < this.statsInterval) return;
    this.statsSamples = 0;
    if (typeof this.port.postMessage === "function") {
      this.port.postMessage({
        type: "stats",
        bufferedMs: Math.round((this.buffered * 1000) / this.sampleRate),
        underruns: this.underruns,
        trims: this.trims,
        overflows: this.overflows,
        sampleRate: this.sampleRate,
        inputSampleRate: this.inputSampleRate,
      });
    }
  }

  process(_inputs, outputs) {
    const out = outputs[0];
    if (!out || out.length === 0) return true;
    const outL = out[0];
    const outR = out[1] || out[0];
    const n = outL.length;

    if (!this.playing) {
      if (this.buffered < this.prefillTarget) {
        outL.fill(0);
        if (outR !== outL) outR.fill(0);
        this.maybePostStats(n);
        return true;
      }
      this.playing = true;
      this.fadeInRemaining = FADE_IN_SAMPLES;
    }

    if (this.buffered < n) {
      const avail = this.buffered;
      for (let i = 0; i < avail; i++) {
        const fade = avail > 1 ? 1 - i / avail : 0;
        outL[i] = this.left[this.readPos] * fade;
        outR[i] = this.right[this.readPos] * fade;
        this.readPos = (this.readPos + 1) % this.capacity;
      }
      for (let i = avail; i < n; i++) {
        outL[i] = 0;
        outR[i] = 0;
      }
      this.buffered = 0;
      this.playing = false;
      this.fadeInRemaining = 0;
      this.underruns += 1;
      this.maybePostStats(n);
      return true;
    }

    for (let i = 0; i < n; i++) {
      let gain = 1;
      if (this.fadeInRemaining > 0) {
        gain = (FADE_IN_SAMPLES - this.fadeInRemaining + 1) / (FADE_IN_SAMPLES + 1);
        this.fadeInRemaining -= 1;
      }
      outL[i] = this.left[this.readPos] * gain;
      outR[i] = this.right[this.readPos] * gain;
      this.readPos = (this.readPos + 1) % this.capacity;
    }
    this.buffered -= n;
    this.maybePostStats(n);
    return true;
  }
}

registerProcessor("pcm-ring-processor", PcmRingProcessor);
