// Low-latency stereo Float32 ring buffer with reset, bounds checks, and drift crossfade.
const CROSSFADE_SAMPLES = 64;

class PcmRingProcessor extends AudioWorkletProcessor {
  constructor() {
    super();
    const sr =
      typeof sampleRate === "number" && sampleRate > 0 ? sampleRate : 48000;
    this.sampleRate = sr;
    this.capacity = Math.round(sr * 0.3); // 300ms
    this.prefillTarget = Math.round(sr * 0.06); // 60ms prefill (3x 20ms Opus frames)
    this.maxBuffered = Math.round(sr * 0.14); // 140ms cap before trimming
    this.trimTarget = Math.round(sr * 0.07); // 70ms target after trim
    this.left = new Float32Array(this.capacity);
    this.right = new Float32Array(this.capacity);
    this.readPos = 0;
    this.writePos = 0;
    this.buffered = 0;
    this.playing = false;

    this.port.onmessage = (event) => {
      const msg = event.data;
      if (!msg || typeof msg !== "object") return;
      if (msg.type === "reset") {
        this.readPos = 0;
        this.writePos = 0;
        this.buffered = 0;
        this.playing = false;
        this.left.fill(0);
        this.right.fill(0);
        return;
      }
      if (msg.type !== "push" || !msg.left) return;

      const left = msg.left;
      const right = msg.right;
      const len = left.length;
      for (let i = 0; i < len; i++) {
        const l = left[i];
        const r = right && i < right.length ? right[i] : l;
        this.left[this.writePos] = l;
        this.right[this.writePos] = r;
        this.writePos = (this.writePos + 1) % this.capacity;
      }
      this.buffered += len;
      if (this.buffered > this.capacity) {
        const overflow = this.buffered - this.capacity;
        this.readPos = (this.readPos + overflow) % this.capacity;
        this.buffered = this.capacity;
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
      }
    };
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
        return true;
      }
      this.playing = true;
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
      return true;
    }

    for (let i = 0; i < n; i++) {
      outL[i] = this.left[this.readPos];
      outR[i] = this.right[this.readPos];
      this.readPos = (this.readPos + 1) % this.capacity;
    }
    this.buffered -= n;
    return true;
  }
}

registerProcessor("pcm-ring-processor", PcmRingProcessor);
