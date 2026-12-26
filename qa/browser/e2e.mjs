import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { chromium } from "playwright";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "..", "..");
const hostBin = process.env.QS_HOST_BIN || path.join(repoRoot, "target", "debug", "quicstreamer-host");
const rxBin = process.env.QS_RX_BIN || path.join(repoRoot, "target", "debug", "quicstreamer-rx");
const reportDir = path.join(repoRoot, "target", "qa-reports");
const reportMdPath = process.env.QS_E2E_REPORT_MD || null;

fs.mkdirSync(reportDir, { recursive: true });

function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}

function hasExited(proc) {
  return !proc || proc.exitCode !== null || proc.signalCode !== null;
}

function isCodecFallbackLog(logs) {
  // Matches crates/qs-sender/src/main.rs: "No encoder for {}; falling back to {}"
  return /No encoder (?:found )?for /i.test(stripAnsi(logs));
}

function escapeMdCell(text) {
  return String(text)
    .replace(/\r?\n|\r/g, " ")
    .slice(0, 180)
    .replaceAll("\\", "\\\\")
    .replaceAll("|", "\\|");
}

function formatFailureDetail(err, { hostLogs = "", rxLogs = "", pageErrors = [], consoleErrors = [] } = {}) {
  const parts = [err?.message || String(err)];
  if (pageErrors.length > 0) parts.push(`Page errors: ${pageErrors.join(" | ")}`);
  if (consoleErrors.length > 0) parts.push(`Console: ${consoleErrors.slice(-3).join(" | ")}`);
  if (hostLogs) parts.push(`Host tail: ${stripAnsi(hostLogs).slice(-500)}`);
  if (rxLogs) parts.push(`Rx tail: ${stripAnsi(rxLogs).slice(-300)}`);
  return parts.join("\n");
}

function spawnHost(hostArgs, { tmpDir }) {
  const cfgDir = path.join(tmpDir, "xdg-cfg");
  fs.mkdirSync(cfgDir, { recursive: true });
  const logs = createTailBuffer(4096);
  const proc = spawn(hostBin, hostArgs, {
    env: { ...process.env, XDG_CONFIG_HOME: cfgDir },
    stdio: ["ignore", "pipe", "pipe"],
  });
  proc.stdout.on("data", (d) => logs.append(d));
  proc.stderr.on("data", (d) => logs.append(d));
  return { proc, getLogs: () => logs.get() };
}

async function openTrackedPage(browser) {
  const pageErrors = [];
  const consoleErrors = [];
  const page = await browser.newPage({ viewport: { width: 1024, height: 720 } });
  page.on("pageerror", (e) => pageErrors.push(e.message));
  page.on("console", (msg) => {
    if (msg.type() === "error" || msg.type() === "warning") {
      consoleErrors.push(`[${msg.type()}] ${msg.text()}`);
    }
  });
  return { page, pageErrors, consoleErrors };
}

function isMissingEncoderLog(logs) {
  // Matches exact host error strings in crates/qs-sender/src/main.rs:758,765.
  return /no supported GStreamer video encoders found|No encoder (?:found )?for /i.test(stripAnsi(logs));
}

async function waitForFileContent(filePath, timeoutMs = 10_000, proc = null) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (fs.existsSync(filePath)) {
      const text = fs.readFileSync(filePath, "utf8").trim();
      if (text.startsWith("qst1_")) return text;
    }
    if (proc && hasExited(proc)) {
      throw new Error(
        `Process exited before writing ticket file: ${filePath} (exitCode=${proc.exitCode}, signalCode=${proc.signalCode})`
      );
    }
    await sleep(100);
  }
  throw new Error(`Timed out waiting for ticket file: ${filePath}`);
}

function createTailBuffer(maxChars = 4096) {
  let buf = "";
  return {
    append: (chunk) => {
      buf += chunk.toString("utf8");
      if (buf.length > maxChars) buf = buf.slice(-maxChars);
    },
    get: () => buf,
  };
}

function stripAnsi(text) {
  return text
    .replace(/\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)/g, "")
    .replace(/\x1b\[[0-?]*[ -/]*[@-~]/g, "");
}

function spawnReceiver(ticket, name) {
  const logs = createTailBuffer(4096);
  const proc = spawn(
    rxBin,
    [ticket, "--port", "0", "--no-open", "--no-relays", "--name", name],
    { stdio: ["ignore", "pipe", "pipe"] }
  );
  proc.stdout.on("data", logs.append);
  proc.stderr.on("data", logs.append);
  return { proc, getLogs: logs.get };
}

async function stopProcess(proc, timeoutMs = 3_000) {
  if (hasExited(proc)) return;
  proc.kill("SIGTERM");
  const deadline = Date.now() + timeoutMs;
  while (!hasExited(proc) && Date.now() < deadline) {
    await sleep(50);
  }
  if (!hasExited(proc)) {
    proc.kill("SIGKILL");
    const killDeadline = Date.now() + 500;
    while (!hasExited(proc) && Date.now() < killDeadline) {
      await sleep(25);
    }
  }
}

async function waitForReceiverUrl(proc, timeoutMs = 10_000) {
  return new Promise((resolve, reject) => {
    let buf = "";
    let settled = false;
    const cleanup = () => {
      clearTimeout(timer);
      proc.stdout.off("data", onData);
      proc.stderr.off("data", onData);
      proc.off("exit", onExit);
    };
    const timer = setTimeout(() => {
      if (settled) return;
      settled = true;
      cleanup();
      reject(new Error(`Timed out waiting for receiver URL. Output:\n${buf}`));
    }, timeoutMs);
    const onData = (chunk) => {
      if (settled) return;
      buf += chunk.toString("utf8");
      if (buf.length > 8192) buf = buf.slice(-8192);
      const m = buf.match(/http:\/\/127\.0\.0\.1:\d+\/[^\s]*/);
      if (m) {
        settled = true;
        cleanup();
        resolve(m[0]);
      }
    };
    const onExit = (code) => {
      if (settled) return;
      settled = true;
      cleanup();
      reject(new Error(`Receiver exited early (code=${code}). Output:\n${buf}`));
    };
    proc.stdout.on("data", onData);
    proc.stderr.on("data", onData);
    proc.once("exit", onExit);
  });
}

async function detectBrowserCodecSupport(browser) {
  // WebCodecs (`VideoDecoder`) is only exposed in secure contexts (e.g. http://127.0.0.1),
  // never on `about:blank`.
  const server = http.createServer((_req, res) => {
    res.writeHead(200, { "Content-Type": "text/html" });
    res.end("<!doctype html><html><body></body></html>");
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  const page = await browser.newPage();
  try {
    await page.goto(`http://127.0.0.1:${port}/`, { waitUntil: "domcontentloaded" });
    return await page.evaluate(async () => {
      if (typeof VideoDecoder !== "function") {
        return { _error: `VideoDecoder missing (isSecureContext=${window.isSecureContext})` };
      }
      const checks = {
        h264: [{ codec: "avc1.640028" }, { codec: "avc1.42E01F" }],
        vp9: [{ codec: "vp09.00.41.08" }],
        av1: [{ codec: "av01.0.08M.08" }],
        h265: [{ codec: "hev1.1.6.L120.90" }, { codec: "hvc1.1.6.L120.90" }],
      };
      const out = {};
      for (const [name, cands] of Object.entries(checks)) {
        out[name] = false;
        for (const cfg of cands) {
          try {
            const res = await VideoDecoder.isConfigSupported(cfg);
            if (res.supported) {
              out[name] = true;
              break;
            }
          } catch (_) {}
        }
      }
      return out;
    });
  } finally {
    await page.close();
    await new Promise((resolve) => server.close(resolve));
  }
}

async function sampleCanvasSignature(page) {
  return page.evaluate(() => {
    const canvas = document.getElementById("video-canvas");
    if (!canvas || canvas.width === 0 || canvas.height === 0) return null;
    const ctx = canvas.getContext("2d");
    const data = ctx.getImageData(0, 0, canvas.width, canvas.height).data;
    let nonBlack = 0;
    let checksum = 0;
    // Stride across pixels for speed while detecting the small bouncing ball pattern.
    for (let i = 0; i < data.length; i += 4 * 11) {
      const r = data[i];
      const g = data[i + 1];
      const b = data[i + 2];
      if (r + g + b > 20) nonBlack += 1;
      checksum = (checksum * 31 + r + g * 3 + b * 7) >>> 0;
    }
    return { width: canvas.width, height: canvas.height, nonBlack, checksum };
  });
}

async function runScenario(browser, { codec, withAudio, browserSupport }) {
  if (!browserSupport[codec]) {
    return {
      codec,
      withAudio,
      status: "SKIP",
      notes: `Chromium WebCodecs does not advertise ${codec}`,
    };
  }

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), `qs-e2e-${codec}-`));
  const ticketFile = path.join(tmpDir, "host.ticket");
  const hostArgs = [
    "--synthetic",
    "--no-tui",
    "--no-relays",
    "--codec",
    codec,
    "--width",
    "640",
    "--height",
    "360",
    "--fps",
    "30",
    "--ticket-file",
    ticketFile,
  ];
  if (!withAudio) hostArgs.push("--no-audio");

  let host = null;
  let hostProc = null;
  let hostLogs = "";
  let rx = null;
  let page = null;
  let pageErrors = [];
  let consoleErrors = [];

  try {
    host = spawnHost(hostArgs, { tmpDir });
    hostProc = host.proc;
    hostLogs = "";

    let ticket;
    try {
      ticket = await waitForFileContent(ticketFile, 12_000, hostProc);
    } catch (err) {
      hostLogs = host.getLogs();
      if ((codec === "av1" || codec === "h265") && isMissingEncoderLog(hostLogs)) {
        return { codec, withAudio, status: "SKIP", notes: `Host lacks ${codec} encoder` };
      }
      throw new Error(`${err.message}\nHost logs:\n${hostLogs}`);
    }
    hostLogs = host.getLogs();
    if (isCodecFallbackLog(hostLogs)) {
      if (codec === "av1" || codec === "h265") {
        return { codec, withAudio, status: "SKIP", notes: `Host lacks ${codec} encoder` };
      }
      throw new Error(`Host fell back from requested codec ${codec}\nHost logs:\n${hostLogs}`);
    }

    rx = spawnReceiver(ticket, `E2E-${codec}`);
    const url = await waitForReceiverUrl(rx.proc, 10_000);

    ({ page, pageErrors, consoleErrors } = await openTrackedPage(browser));

    await page.goto(url, { waitUntil: "domcontentloaded" });

    // Wait for Connected status & Direct path & real resolution HUD.
    await page.waitForFunction(
      () => {
        const badge = document.getElementById("status-badge")?.textContent || "";
        const res = document.getElementById("st-res")?.textContent || "";
        return badge.includes("Connected") && res.includes("640x360");
      },
      null,
      { timeout: 15_000 }
    );

    // Wait for real non-black decoded pixels AND verify canvas updates over time.
    await waitForMovingCanvas(page, 640, 360);

    // Verify stats HUD updates (fps > 0, recv > 0, viewers === 1, direct path).
    await page.waitForFunction(
      (wantAudio) => {
        const fps = parseInt(document.getElementById("st-fps")?.textContent || "0", 10);
        const recv = parseFloat(document.getElementById("st-recv")?.textContent || "0");
        const viewers = document.getElementById("st-viewers")?.textContent || "";
        const pathTxt = document.getElementById("st-path")?.textContent || "";
        const audioTxt = document.getElementById("st-audio")?.textContent || "";
        const audioOk = !wantAudio || (/kHz/i.test(audioTxt) && !/off|error|waiting|starting/i.test(audioTxt));
        return fps > 0 && recv > 0 && viewers.trim() === "1" && /direct/i.test(pathTxt) && audioOk;
      },
      withAudio,
      { timeout: 10_000 }
    );

    const hud = await page.evaluate(() => ({
      badge: document.getElementById("status-badge")?.textContent || "",
      codec: document.getElementById("st-codec")?.textContent || "",
      res: document.getElementById("st-res")?.textContent || "",
      fps: document.getElementById("st-fps")?.textContent || "",
      path: document.getElementById("st-path")?.textContent || "",
      audio: document.getElementById("st-audio")?.textContent || "",
      audioError:
        document.getElementById("audio-unlock-btn")?.classList.contains("error") || false,
    }));

    const expectedLabel = codecDisplayName(codec);
    if (hud.codec.trim() !== expectedLabel) {
      if ((codec === "av1" || codec === "h265") && isCodecFallbackLog(host.getLogs())) {
        return { codec, withAudio, status: "SKIP", notes: `Host lacks ${codec} encoder` };
      }
      throw new Error(`Expected HUD codec ${expectedLabel}, got ${JSON.stringify(hud.codec)}`);
    }
    if (hud.audioError) {
      throw new Error(`Audio unlock banner entered error state: ${JSON.stringify(hud)}`);
    }
    if (withAudio && (!/kHz/i.test(hud.audio) || /off|error|waiting|starting/i.test(hud.audio))) {
      throw new Error(`Expected active audio in HUD, got: ${JSON.stringify(hud)}`);
    }
    if (!withAudio && !/off|—/i.test(hud.audio)) {
      throw new Error(`Expected video-only audio HUD off, got: ${JSON.stringify(hud)}`);
    }

    // Disconnect -> verify HUD reset -> reconnect and verify frames resume.
    await page.click("#connect-btn");
    await page.waitForFunction(
      () =>
        document.getElementById("st-res")?.textContent === "—" &&
        document.getElementById("st-codec")?.textContent === "—",
      null,
      { timeout: 8_000 }
    );

    await page.click("#connect-btn");
    await page.waitForFunction(
      () => {
        const badge = document.getElementById("status-badge")?.textContent || "";
        const res = document.getElementById("st-res")?.textContent || "";
        return badge.includes("Connected") && res.includes("640x360");
      },
      null,
      { timeout: 12_000 }
    );
    await waitForMovingCanvas(page, 640, 360);

    if (pageErrors.length > 0) {
      throw new Error(`Page errors: ${pageErrors.join(" | ")}`);
    }

    return {
      codec,
      withAudio,
      status: "PASS",
      notes: `${hud.codec}, ${hud.res}, fps=${hud.fps}, path=${hud.path}, audio=${hud.audio}, reconnect=OK${consoleErrors.length ? ` (console: ${consoleErrors.join("; ")})` : ""}`,
    };
  } catch (err) {
    if (page) {
      const shot = path.join(reportDir, `browser-failure-${codec}.png`);
      await page.screenshot({ path: shot }).catch(() => {});
    }
    return {
      codec,
      withAudio,
      status: "FAIL",
      notes: formatFailureDetail(err, {
        hostLogs: host ? host.getLogs() : hostLogs,
        rxLogs: rx ? rx.getLogs() : "",
        pageErrors,
        consoleErrors,
      }),
    };
  } finally {
    if (page) await page.close().catch(() => {});
    await stopProcess(rx?.proc);
    await stopProcess(hostProc);
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

function codecDisplayName(key) {
  switch (key) {
    case "av1": return "AV1";
    case "h265": return "H.265";
    case "h264": return "H.264";
    case "vp9": return "VP9";
    default: return key;
  }
}

function codecPrefixes(key) {
  switch (key) {
    case "av1": return ["av01."];
    case "h265": return ["hev1.", "hvc1."];
    case "h264": return ["avc1."];
    case "vp9": return ["vp09."];
    default: return [];
  }
}

async function waitForMovingCanvas(page, expectedW, expectedH, timeoutMs = 12_000) {
  let sig1 = null;
  const deadline1 = Date.now() + timeoutMs;
  while (Date.now() < deadline1) {
    const s = await sampleCanvasSignature(page);
    if (
      s &&
      s.width === expectedW &&
      s.height >= expectedH &&
      s.height <= expectedH + 16 &&
      s.nonBlack > 20
    ) {
      sig1 = s;
      break;
    }
    await sleep(150);
  }
  if (!sig1) {
    const diag = await sampleCanvasSignature(page);
    throw new Error(
      `Canvas did not render non-black ${expectedW}x${expectedH} frames (last=${JSON.stringify(diag)})`
    );
  }

  let sig2 = sig1;
  const deadline2 = Date.now() + 6_000;
  while (Date.now() < deadline2) {
    await sleep(250);
    const s = await sampleCanvasSignature(page);
    if (
      s &&
      s.width === expectedW &&
      s.height >= expectedH &&
      s.height <= expectedH + 16 &&
      s.checksum !== sig1.checksum &&
      s.nonBlack > 20
    ) {
      sig2 = s;
      break;
    }
  }
  if (sig2.checksum === sig1.checksum) {
    throw new Error(
      `Canvas appears frozen at ${expectedW}x${expectedH} (checksum ${sig1.checksum})`
    );
  }
  return sig2;
}

function hasPython3() {
  const res = spawnSync("python3", ["--version"], { stdio: "ignore" });
  return res.status === 0;
}

function spawnHostInPty(hostArgs, env, cols = 120, rows = 36) {
  const pyScript = `
import errno, fcntl, os, pty, select, signal, struct, subprocess, sys, termios, time
cols, rows = int(sys.argv[1]), int(sys.argv[2])
cmd = sys.argv[3:]
def write_all(fd, data):
    view = memoryview(data)
    while view:
        try:
            n = os.write(fd, view)
            if n <= 0:
                raise OSError(errno.EPIPE, "short write returned 0")
            view = view[n:]
        except BlockingIOError:
            select.select([], [fd], [], 0.2)
        except OSError as e:
            if e.errno in (errno.EAGAIN, errno.EWOULDBLOCK):
                select.select([], [fd], [], 0.2)
                continue
            if e.errno == errno.EINTR:
                continue
            raise
def signal_pgid(pgid, sig):
    try:
        os.killpg(pgid, sig)
    except ProcessLookupError:
        pass
master, slave = pty.openpty()
proc = None
try:
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
    def preexec():
        os.setsid()
        fcntl.ioctl(slave, termios.TIOCSCTTY, 0)
    proc = subprocess.Popen(cmd, stdin=slave, stdout=slave, stderr=slave, preexec_fn=preexec)
finally:
    try:
        os.close(slave)
    except OSError:
        pass
stop_signal = None
def forward_sig(signum, _frame):
    global stop_signal
    stop_signal = signum
    if proc is not None and proc.poll() is None:
        signal_pgid(proc.pid, signum)
for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
    signal.signal(sig, forward_sig)
stdin_fd = sys.stdin.fileno()
out_fd = sys.stdout.fileno()
open_fds = [master, stdin_fd]
exit_code = 1
try:
    while True:
        if stop_signal is not None or proc.poll() is not None:
            break
        try:
            r, _, _ = select.select(open_fds, [], [], 0.05)
        except (OSError, InterruptedError):
            if stop_signal is not None:
                break
            continue
        if stop_signal is not None:
            break
        if master in r:
            try:
                data = os.read(master, 4096)
                if not data:
                    break
                write_all(out_fd, data)
            except OSError:
                break
        if stdin_fd in r:
            try:
                data = os.read(stdin_fd, 4096)
                if not data:
                    open_fds.remove(stdin_fd)
                else:
                    write_all(master, data)
            except OSError:
                if stdin_fd in open_fds:
                    open_fds.remove(stdin_fd)
    while stop_signal is None:
        try:
            r, _, _ = select.select([master], [], [], 0.05)
            if not r:
                break
            data = os.read(master, 4096)
            if not data:
                break
            write_all(out_fd, data)
        except OSError:
            break
finally:
    try:
        os.close(master)
    except OSError:
        pass
    if proc is not None:
        if stop_signal is None:
            deadline = time.monotonic() + 0.5
            while proc.poll() is None and time.monotonic() < deadline:
                time.sleep(0.02)
            if proc.poll() is None:
                signal_pgid(proc.pid, signal.SIGTERM)
        deadline = time.monotonic() + 1.5
        while proc.poll() is None and time.monotonic() < deadline:
            time.sleep(0.02)
        if proc.poll() is None:
            signal_pgid(proc.pid, signal.SIGKILL)
        try:
            exit_code = proc.wait(timeout=1.0)
        except subprocess.TimeoutExpired:
            exit_code = 137
sys.exit(exit_code)
`;
  const proc = spawn(
    "python3",
    ["-u", "-c", pyScript, String(cols), String(rows), hostBin, ...hostArgs],
    {
      env,
      stdio: ["pipe", "pipe", "pipe"],
    }
  );
  let stdinErr = null;
  proc.stdin.on("error", (err) => {
    stdinErr = err;
  });
  return { proc, stdinError: () => stdinErr };
}

function sendKeys(host, text) {
  const err = host.stdinError();
  if (err) {
    throw new Error(`Host PTY stdin failed before sending ${JSON.stringify(text)}: ${err.message}`);
  }
  if (hasExited(host.proc) || host.proc.stdin.destroyed || !host.proc.stdin.writable) {
    throw new Error(
      `Host PTY closed before sending ${JSON.stringify(text)} (exitCode=${host.proc.exitCode}, signalCode=${host.proc.signalCode})`
    );
  }
  host.proc.stdin.write(text);
}

async function waitForLogText(getLogs, needle, timeoutMs = 8_000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (stripAnsi(getLogs()).includes(needle)) return;
    await sleep(50);
  }
  throw new Error(`Timed out waiting for PTY text ${JSON.stringify(needle)}`);
}

async function runIncompatibleRejectionScenario(browser, browserSupport) {
  const candidatePairs = [
    ["av1", "h264"],
    ["h264", "vp9"],
    ["av1", "vp9"],
  ].filter(([p, f]) => browserSupport[p] && browserSupport[f]);
  if (candidatePairs.length === 0) {
    return {
      codec: "incompatible-reject",
      withAudio: false,
      status: "SKIP",
      notes: "Need at least 2 browser-supported codecs for rejection test",
    };
  }

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "qs-e2e-rej-"));
  const cfgDir = path.join(tmpDir, "xdg-cfg");
  fs.mkdirSync(cfgDir, { recursive: true });
  const ticketFile = path.join(tmpDir, "host.ticket");

  let host = null;
  let hostProc = null;
  let rx = null;
  let page = null;
  let pageErrors = [];
  let consoleErrors = [];
  let hostLogs = "";
  try {
    let chosen = null;
    let ticket = null;
    for (const pair of candidatePairs) {
      if (fs.existsSync(ticketFile)) fs.unlinkSync(ticketFile);
      const [primary] = pair;
      host = spawnHost(
        [
          "--synthetic",
          "--no-tui",
          "--no-relays",
          "--no-audio",
          "--codec",
          primary,
          "--width",
          "640",
          "--height",
          "360",
          "--fps",
          "30",
          "--ticket-file",
          ticketFile,
        ],
        { tmpDir }
      );
      hostProc = host.proc;
      try {
        ticket = await waitForFileContent(ticketFile, 12_000, hostProc);
      } catch (err) {
        hostLogs = host.getLogs();
        await stopProcess(hostProc);
        hostProc = null;
        if (isMissingEncoderLog(hostLogs)) continue;
        throw err;
      }
      hostLogs = host.getLogs();
      if (isCodecFallbackLog(hostLogs)) {
        await stopProcess(hostProc);
        hostProc = null;
        continue;
      }
      chosen = pair;
      break;
    }
    if (!chosen || !ticket) {
      return {
        codec: "incompatible-reject",
        withAudio: false,
        status: "SKIP",
        notes: "Host lacks runnable encoder pair",
      };
    }
    const [primary, other] = chosen;
    const primaryLabel = codecDisplayName(primary);

    rx = spawnReceiver(ticket, "IncompatibleViewer");
    const url = await waitForReceiverUrl(rx.proc, 10_000);
    ({ page, pageErrors, consoleErrors } = await openTrackedPage(browser));
    const allowedPrefixes = codecPrefixes(other);
    await page.addInitScript((prefixes) => {
      const orig = VideoDecoder.isConfigSupported.bind(VideoDecoder);
      VideoDecoder.isConfigSupported = async (cfg) => {
        const c = (cfg && cfg.codec) || "";
        if (!prefixes.some((p) => c.startsWith(p))) {
          return { supported: false, config: cfg };
        }
        return orig(cfg);
      };
    }, allowedPrefixes);
    await page.goto(url, { waitUntil: "domcontentloaded" });

    await page.waitForFunction(
      (expected) => {
        const badge = document.getElementById("status-badge")?.textContent || "";
        return /rejected/i.test(badge) && badge.includes(expected);
      },
      primaryLabel,
      { timeout: 12_000 }
    );
    if (pageErrors.length > 0) {
      throw new Error(`Page errors: ${pageErrors.join(" | ")}`);
    }
    return {
      codec: "incompatible-reject",
      withAudio: false,
      status: "PASS",
      notes: `viewer supporting only ${codecDisplayName(other)} rejected from ${primaryLabel} stream`,
    };
  } catch (err) {
    if (page) {
      await page.screenshot({ path: path.join(reportDir, "browser-failure-incompatible-reject.png") }).catch(() => {});
    }
    return {
      codec: "incompatible-reject",
      withAudio: false,
      status: "FAIL",
      notes: formatFailureDetail(err, {
        hostLogs: host ? host.getLogs() : hostLogs,
        rxLogs: rx ? rx.getLogs() : "",
        pageErrors,
        consoleErrors,
      }),
    };
  } finally {
    if (page) await page.close().catch(() => {});
    await stopProcess(rx?.proc);
    await stopProcess(hostProc);
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

async function runStandbyReconfigureRestartScenario(browser, browserSupport) {
  if (!hasPython3()) {
    return {
      codec: "standby-restart",
      withAudio: true,
      status: "SKIP",
      notes: "python3 unavailable for PTY host bridge",
    };
  }
  const supportedKeys = ["h264", "av1", "vp9"].filter((k) => browserSupport[k]);
  if (supportedKeys.length === 0) {
    return {
      codec: "standby-restart",
      withAudio: true,
      status: "SKIP",
      notes: "No supported browser video codec",
    };
  }
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "qs-e2e-standby-"));
  const cfgDir = path.join(tmpDir, "xdg-cfg");
  fs.mkdirSync(cfgDir, { recursive: true });
  const ticketFile = path.join(tmpDir, "host.ticket");

  let host = null;
  let rx = null;
  let page = null;
  let getHostLogs = () => "";
  let pageErrors = [];
  let consoleErrors = [];

  try {
    let primary = null;
    let ticket = null;
    for (const candidate of supportedKeys) {
      const attemptLogs = createTailBuffer(4096);
      getHostLogs = () => attemptLogs.get();
      if (fs.existsSync(ticketFile)) fs.unlinkSync(ticketFile);
      host = spawnHostInPty(
        [
          "--synthetic",
          "--no-relays",
          "--codec",
          candidate,
          "--width",
          "640",
          "--height",
          "360",
          "--fps",
          "30",
          "--bitrate",
          "4000",
          "--ticket-file",
          ticketFile,
        ],
        { ...process.env, XDG_CONFIG_HOME: cfgDir },
        140,
        36
      );
      host.proc.stdout.on("data", (d) => attemptLogs.append(d));
      host.proc.stderr.on("data", (d) => attemptLogs.append(d));
      try {
        ticket = await waitForFileContent(ticketFile, 12_000, host.proc);
        await waitForLogText(() => attemptLogs.get(), "STANDBY", 8_000);
      } catch (err) {
        await stopProcess(host.proc, 6_000);
        host = null;
        if (isMissingEncoderLog(attemptLogs.get())) continue;
        throw err;
      }
      if (isCodecFallbackLog(attemptLogs.get())) {
        await stopProcess(host.proc, 6_000);
        host = null;
        continue;
      }
      primary = candidate;
      break;
    }
    if (!primary || !ticket) {
      return {
        codec: "standby-restart",
        withAudio: true,
        status: "SKIP",
        notes: "Host lacks runnable encoder",
      };
    }

    rx = spawnReceiver(ticket, "StandbyViewer");
    const url = await waitForReceiverUrl(rx.proc, 10_000);
    ({ page, pageErrors, consoleErrors } = await openTrackedPage(browser));
    await page.goto(url, { waitUntil: "domcontentloaded" });

    // 1. Viewer connects in Standby.
    await page.waitForFunction(
      () => /standby/i.test(document.getElementById("status-badge")?.textContent || ""),
      null,
      { timeout: 12_000 }
    );

    // 2. Host presses 's' -> Live video flows.
    sendKeys(host, "s");
    await page.waitForFunction(
      () => {
        const badge = document.getElementById("status-badge")?.textContent || "";
        const res = document.getElementById("st-res")?.textContent || "";
        return badge.includes("Connected") && res.includes("640x360");
      },
      null,
      { timeout: 15_000 }
    );
    await waitForMovingCanvas(page, 640, 360);

    // 3. Soft mute toggle ON then OFF with 'm'.
    sendKeys(host, "m");
    await page.waitForFunction(
      () => /muted by host/i.test(document.getElementById("st-audio")?.textContent || ""),
      null,
      { timeout: 8_000 }
    );
    sendKeys(host, "m");
    await page.waitForFunction(
      () => !/muted by host/i.test(document.getElementById("st-audio")?.textContent || ""),
      null,
      { timeout: 8_000 }
    );

    // 4. Stop back to Standby with 'x' (same ticket).
    sendKeys(host, "x");
    await page.waitForFunction(
      () => /standby/i.test(document.getElementById("status-badge")?.textContent || ""),
      null,
      { timeout: 10_000 }
    );

    // 5. Reconfigure bitrate/FPS while in Setup on the same ticket (Down x5 -> Bitrate, Right -> next preset).
    sendKeys(host, "\x1b[B\x1b[B\x1b[B\x1b[B\x1b[B\x1b[C");
    await sleep(150);
    const ticketAfter = fs.readFileSync(ticketFile, "utf8").trim();
    if (ticketAfter !== ticket) {
      throw new Error("Ticket changed across Stop -> Reconfigure -> Restart");
    }

    // 6. Restart streaming on the same ticket with 's' -> video resumes at reconfigured 6.00 Mbps.
    sendKeys(host, "s");
    await page.waitForFunction(
      () => {
        const badge = document.getElementById("status-badge")?.textContent || "";
        const res = document.getElementById("st-res")?.textContent || "";
        const br = document.getElementById("st-host-br")?.textContent || "";
        return badge.includes("Connected") && res.includes("640x360") && br.includes("6.00 Mbps");
      },
      null,
      { timeout: 15_000 }
    );
    await waitForMovingCanvas(page, 640, 360);

    sendKeys(host, "q");
    if (pageErrors.length > 0) {
      throw new Error(`Page errors: ${pageErrors.join(" | ")}`);
    }
    return {
      codec: "standby-restart",
      withAudio: true,
      status: "PASS",
      notes: "Standby -> Live -> mute/unmute -> Standby -> Reconfigure (4->6 Mbps) -> Restart on same ticket=OK",
    };
  } catch (err) {
    if (page) {
      await page.screenshot({ path: path.join(reportDir, "browser-failure-standby-restart.png") }).catch(() => {});
    }
    return {
      codec: "standby-restart",
      withAudio: true,
      status: "FAIL",
      notes: formatFailureDetail(err, {
        hostLogs: getHostLogs(),
        rxLogs: rx ? rx.getLogs() : "",
        pageErrors,
        consoleErrors,
      }),
    };
  } finally {
    if (page) await page.close().catch(() => {});
    await stopProcess(rx?.proc);
    await stopProcess(host?.proc, 6_000);
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

async function main() {
  if (!fs.existsSync(hostBin) || !fs.existsSync(rxBin)) {
    throw new Error(
      `Missing binaries. Build first with: cargo build -p qs-sender -p qs-receiver\n  host=${hostBin}\n  rx=${rxBin}`
    );
  }

  const browser = await chromium.launch({
    headless: true,
    args: ["--autoplay-policy=no-user-gesture-required", "--disable-gpu-sandbox"],
  });

  const results = [];
  try {
    const browserSupport = await detectBrowserCodecSupport(browser);
    console.log("Chromium WebCodecs support:", browserSupport);

    const scenarios = [
      { codec: "h264", withAudio: true },
      { codec: "vp9", withAudio: false },
      { codec: "av1", withAudio: true },
    ];

    for (const sc of scenarios) {
      const r = await runScenario(browser, { ...sc, browserSupport });
      results.push(r);
      console.log(`[${r.status}] ${sc.codec} (audio=${sc.withAudio}): ${r.notes.split("\n")[0]}`);
    }

    const rejRes = await runIncompatibleRejectionScenario(browser, browserSupport);
    results.push(rejRes);
    console.log(`[${rejRes.status}] ${rejRes.codec}: ${rejRes.notes.split("\n")[0]}`);

    const standbyRes = await runStandbyReconfigureRestartScenario(browser, browserSupport);
    results.push(standbyRes);
    console.log(`[${standbyRes.status}] ${standbyRes.codec}: ${standbyRes.notes.split("\n")[0]}`);
  } finally {
    await browser.close();
  }

  const lines = [
    "### Browser E2E Matrix (Playwright Chromium)",
    "",
    "| Codec | Audio | Status | Notes |",
    "| --- | --- | --- | --- |",
    ...results.map(
      (r) => `| \`${r.codec}\` | ${r.withAudio ? "Opus" : "Off"} | **${r.status}** | ${escapeMdCell(r.notes)} |`
    ),
  ];
  const md = lines.join("\n");
  console.log(`\n${md}\n`);
  if (reportMdPath) {
    fs.writeFileSync(reportMdPath, `${md}\n`);
  }

  const failed = results.filter((r) => r.status === "FAIL");
  if (failed.length > 0) {
    for (const f of failed) {
      console.error(`\n--- FAILURE DETAIL (${f.codec}) ---\n${f.notes}`);
    }
    process.exitCode = 1;
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
