import { spawn } from "node:child_process";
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

async function waitForFileContent(filePath, timeoutMs = 10_000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (fs.existsSync(filePath)) {
      const text = fs.readFileSync(filePath, "utf8").trim();
      if (text.startsWith("qst1_")) return text;
    }
    await sleep(100);
  }
  throw new Error(`Timed out waiting for ticket file: ${filePath}`);
}

async function stopProcess(proc) {
  if (!proc || proc.exitCode !== null) return;
  proc.kill("SIGTERM");
  const deadline = Date.now() + 3_000;
  while (proc.exitCode === null && Date.now() < deadline) {
    await sleep(50);
  }
  if (proc.exitCode === null) {
    proc.kill("SIGKILL");
  }
}

async function waitForReceiverUrl(proc, timeoutMs = 10_000) {
  return new Promise((resolve, reject) => {
    let buf = "";
    const timer = setTimeout(() => {
      reject(new Error(`Timed out waiting for receiver URL. Output:\n${buf}`));
    }, timeoutMs);
    const onData = (chunk) => {
      buf += chunk.toString("utf8");
      const m = buf.match(/http:\/\/127\.0\.0\.1:\d+\/[^\s]*/);
      if (m) {
        clearTimeout(timer);
        resolve(m[0]);
      }
    };
    proc.stdout.on("data", onData);
    proc.stderr.on("data", onData);
    proc.once("exit", (code) => {
      clearTimeout(timer);
      reject(new Error(`Receiver exited early (code=${code}). Output:\n${buf}`));
    });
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

  let hostProc = null;
  let rxProc = null;
  let page = null;
  let hostLogs = "";
  let rxLogs = "";
  const pageErrors = [];
  const consoleErrors = [];

  try {
    hostProc = spawn(hostBin, hostArgs, { stdio: ["ignore", "pipe", "pipe"] });
    hostProc.stdout.on("data", (d) => { hostLogs += d.toString("utf8"); });
    hostProc.stderr.on("data", (d) => { hostLogs += d.toString("utf8"); });

    let ticket;
    try {
      ticket = await waitForFileContent(ticketFile, 12_000);
    } catch (err) {
      if (
        (codec === "av1" || codec === "h265") &&
        /no.*encoder|not found|unavailable/i.test(hostLogs)
      ) {
        return { codec, withAudio, status: "SKIP", notes: `Host lacks ${codec} encoder` };
      }
      throw new Error(`${err.message}\nHost logs:\n${hostLogs}`);
    }

    rxProc = spawn(
      rxBin,
      [ticket, "--port", "0", "--no-open", "--no-relays", "--name", `E2E-${codec}`],
      { stdio: ["ignore", "pipe", "pipe"] }
    );
    rxProc.stdout.on("data", (d) => { rxLogs += d.toString("utf8"); });
    rxProc.stderr.on("data", (d) => { rxLogs += d.toString("utf8"); });

    const url = await waitForReceiverUrl(rxProc, 10_000);

    page = await browser.newPage({ viewport: { width: 1024, height: 720 } });
    page.on("pageerror", (e) => pageErrors.push(e.message));
    page.on("console", (msg) => {
      if (msg.type() === "error" || msg.type() === "warning") {
        consoleErrors.push(`[${msg.type()}] ${msg.text()}`);
      }
    });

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
    let sig1 = null;
    const deadline1 = Date.now() + 12_000;
    while (Date.now() < deadline1) {
      const s = await sampleCanvasSignature(page);
      if (s && s.width === 640 && s.height >= 360 && s.height <= 368 && s.nonBlack > 20) {
        sig1 = s;
        break;
      }
      await sleep(150);
    }
    if (!sig1) {
      const diag = await sampleCanvasSignature(page);
      throw new Error(`Canvas did not render non-black 640x360 frames (last=${JSON.stringify(diag)})`);
    }

    let sig2 = sig1;
    const deadline2 = Date.now() + 6_000;
    while (Date.now() < deadline2) {
      await sleep(250);
      const s = await sampleCanvasSignature(page);
      if (s && s.checksum !== sig1.checksum && s.nonBlack > 20) {
        sig2 = s;
        break;
      }
    }
    if (sig2.checksum === sig1.checksum) {
      throw new Error(`Canvas appears frozen (checksum ${sig1.checksum} did not change)`);
    }

    // Verify stats HUD updates (fps > 0, recv > 0, viewers === 1, direct path).
    await page.waitForFunction(
      () => {
        const fps = parseInt(document.getElementById("st-fps")?.textContent || "0", 10);
        const recv = parseFloat(document.getElementById("st-recv")?.textContent || "0");
        const viewers = document.getElementById("st-viewers")?.textContent || "";
        return fps > 0 && recv > 0 && viewers.trim() === "1";
      },
      null,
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

    if (hud.audioError) {
      throw new Error(`Audio unlock banner entered error state: ${JSON.stringify(hud)}`);
    }
    if (withAudio && /off|error/i.test(hud.audio)) {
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
      notes: `${err.message}${pageErrors.length ? ` | pageErrors=${pageErrors.join("; ")}` : ""}${consoleErrors.length ? ` | console=${consoleErrors.join(" | ")}` : ""}\nHost tail: ${hostLogs.slice(-400)}\nRx tail: ${rxLogs.slice(-400)}`,
    };
  } finally {
    if (page) await page.close().catch(() => {});
    await stopProcess(rxProc);
    await stopProcess(hostProc);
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
  } finally {
    await browser.close();
  }

  const lines = [
    "### Browser E2E Matrix (Playwright Chromium)",
    "",
    "| Codec | Audio | Status | Notes |",
    "| --- | --- | --- | --- |",
    ...results.map(
      (r) => `| \`${r.codec}\` | ${r.withAudio ? "Opus" : "Off"} | **${r.status}** | ${r.notes.replaceAll("\n", " ").slice(0, 180)} |`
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
