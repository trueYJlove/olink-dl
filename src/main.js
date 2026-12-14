const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);

const el = {
  url: $("url"),
  probeBtn: $("probeBtn"),
  startBtn: $("startBtn"),
  cancelBtn: $("cancelBtn"),
  hint: $("hint"),
  fileInfo: $("fileInfo"),
  fiName: $("fiName"),
  fiSize: $("fiSize"),
  fiHost: $("fiHost"),
  fiRange: $("fiRange"),
  outPath: $("outPath"),
  pickDir: $("pickDir"),
  conns: $("conns"),
  connsNum: $("connsNum"),
  connPresets: $("connPresets"),
  speedEst: $("speedEst"),
  chunkGroup: $("chunkGroup"),
  verify: $("verify"),
  insecure: $("insecure"),
  engineStatus: $("engineStatus"),
  pgTitle: $("pgTitle"),
  pgSub: $("pgSub"),
  pgPct: $("pgPct"),
  progressBar: $("progressBar"),
  barFill: $("barFill"),
  stBytes: $("stBytes"),
  stSpeed: $("stSpeed"),
  stEta: $("stEta"),
  stConns: $("stConns"),
  stErr: $("stErr"),
  spark: $("spark"),
  lanesGrid: $("lanesGrid"),
  vizTabs: $("vizTabs"),
  curveLegend: $("curveLegend"),
  openBtn: $("openBtn"),
  clearLogBtn: $("clearLogBtn"),
  log: $("log"),
  themeDarkBtn: $("themeDarkBtn"),
  themeLightBtn: $("themeLightBtn"),
  winMinBtn: $("winMinBtn"),
  winMaxBtn: $("winMaxBtn"),
  winCloseBtn: $("winCloseBtn"),
};

let probed = null;
let running = false;
let selectedChunk = 0;
let activeTargetConns = 24;
let samples = [];
let lanes = [];
let defaultSaveDir = "";
let lastProbedFilename = "";
const MAX_SAMPLES = 120;

/* ---------- 工具函数 ---------- */
function fmtBytes(n) {
  if (!n || n < 0) return "0 B";
  const u = ["B", "KiB", "MiB", "GiB", "TiB"];
  let i = 0;
  let v = n;
  while (v >= 1024 && i < u.length - 1) {
    v /= 1024;
    i++;
  }
  return `${v < 10 && i > 0 ? v.toFixed(2) : v < 100 && i > 0 ? v.toFixed(1) : Math.round(v)} ${u[i]}`;
}

function fmtSpeed(n) {
  return n > 0 ? `${fmtBytes(n)}/s` : "0 B/s";
}

function fmtEta(s) {
  if (!s || s <= 0 || !isFinite(s) || s > 86400 * 7) return "--";
  s = Math.round(s);
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const sec = s % 60;
  if (h) return `${h}h ${String(m).padStart(2, "0")}m`;
  if (m) return `${m}m ${String(sec).padStart(2, "0")}s`;
  return `${sec}s`;
}

function joinPath(dir, name) {
  if (!dir) return name;
  const sep = dir.includes("\\") ? "\\" : "/";
  return dir.replace(/[\\/]+$/, "") + sep + name;
}

function resolveSaveDir(currentVal, fallbackDir) {
  if (!currentVal) return fallbackDir;
  const trimmed = currentVal.replace(/[\\/]+$/, "");
  if (lastProbedFilename && trimmed.endsWith(lastProbedFilename)) {
    const parent = trimmed.slice(0, trimmed.length - lastProbedFilename.length).replace(/[\\/]+$/, "");
    return parent || fallbackDir;
  }
  const lastSep = Math.max(trimmed.lastIndexOf("\\"), trimmed.lastIndexOf("/"));
  const tail = lastSep >= 0 ? trimmed.slice(lastSep + 1) : trimmed;
  const normDefault = defaultSaveDir.replace(/[\\/]+$/, "");
  if (lastSep >= 0 && tail.includes(".") && trimmed !== normDefault) {
    return trimmed.slice(0, lastSep);
  }
  return trimmed;
}

function setStatus(text, state) {
  el.engineStatus.textContent = text;
  el.engineStatus.dataset.state = state || "idle";
}

function logLine(msg, level) {
  const row = document.createElement("div");
  if (level) row.className = `log-${level}`;
  const t = new Date().toLocaleTimeString("zh-CN", { hour12: false });
  row.textContent = `[${t}] ${msg}`;
  el.log.appendChild(row);
  el.log.scrollTop = el.log.scrollHeight;
  while (el.log.children.length > 120) {
    el.log.removeChild(el.log.firstChild);
  }
}

/* ---------- 主题切换 ---------- */
function setTheme(theme) {
  document.documentElement.dataset.theme = theme;
  el.themeDarkBtn.setAttribute("aria-pressed", String(theme === "dark"));
  el.themeLightBtn.setAttribute("aria-pressed", String(theme === "light"));
  try { localStorage.setItem("olink_theme", theme); } catch (_) {}
  drawSpark();
}

el.themeDarkBtn.addEventListener("click", () => setTheme("dark"));
el.themeLightBtn.addEventListener("click", () => setTheme("light"));

/* ---------- 无边框窗口控制 ---------- */
if (window.__TAURI__ && window.__TAURI__.window && window.__TAURI__.window.getCurrentWindow) {
  const appWin = window.__TAURI__.window.getCurrentWindow();
  el.winMinBtn.addEventListener("click", () => appWin.minimize().catch(() => {}));
  el.winMaxBtn.addEventListener("click", () => appWin.toggleMaximize().catch(() => {}));
  el.winCloseBtn.addEventListener("click", () => appWin.close().catch(() => {}));
}

/* ---------- 并发与分段控制 ---------- */
function syncConns(val) {
  const v = Math.max(1, Math.min(64, Number.isNaN(val) ? 24 : Math.round(val)));
  el.conns.value = v;
  el.connsNum.value = v;
  el.conns.style.setProperty("--pct", `${((v - 1) / 63) * 100}%`);
  const estMiB = (v * 400) / 1024;
  el.speedEst.textContent = `按单连接限速 400 KiB/s 估算，理论峰值约 ${estMiB.toFixed(1)} MiB/s`;
  if (!running) {
    el.stConns.textContent = `0 / ${v}`;
  }
  el.connPresets.querySelectorAll("button").forEach((btn) => {
    btn.setAttribute("aria-pressed", String(Number(btn.dataset.conns) === v));
  });
}

el.conns.addEventListener("input", () => syncConns(Number(el.conns.value)));
el.connsNum.addEventListener("input", () => syncConns(Number(el.connsNum.value)));
el.connPresets.addEventListener("click", (e) => {
  const btn = e.target.closest("button[data-conns]");
  if (!btn || running) return;
  syncConns(Number(btn.dataset.conns));
});

el.chunkGroup.addEventListener("click", (e) => {
  const btn = e.target.closest("button[data-chunk]");
  if (!btn || running) return;
  selectedChunk = Number(btn.dataset.chunk);
  el.chunkGroup.querySelectorAll("button").forEach((b) => {
    b.setAttribute("aria-pressed", String(b === btn));
  });
});

/* ---------- 监控视图切换 ---------- */
function setVizView(view) {
  el.vizTabs.querySelectorAll("button").forEach((b) => {
    b.setAttribute("aria-pressed", String(b.dataset.view === view));
  });
  if (view === "curve") {
    el.spark.classList.remove("hidden");
    el.lanesGrid.classList.add("hidden");
    el.curveLegend.classList.remove("hidden");
    drawSpark();
  } else {
    el.spark.classList.add("hidden");
    el.lanesGrid.classList.remove("hidden");
    el.curveLegend.classList.add("hidden");
    renderLanes();
  }
}

el.vizTabs.addEventListener("click", (e) => {
  const btn = e.target.closest("button[data-view]");
  if (!btn) return;
  setVizView(btn.dataset.view);
});

/* ---------- 吞吐曲线 ---------- */
function drawSpark() {
  const cv = el.spark;
  if (cv.classList.contains("hidden")) return;
  const dpr = window.devicePixelRatio || 1;
  const w = cv.clientWidth || 520;
  const h = cv.clientHeight || 120;
  if (cv.width !== Math.round(w * dpr) || cv.height !== Math.round(h * dpr)) {
    cv.width = Math.round(w * dpr);
    cv.height = Math.round(h * dpr);
  }
  const ctx = cv.getContext("2d");
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.clearRect(0, 0, w, h);

  const styles = getComputedStyle(document.documentElement);
  const accent = styles.getPropertyValue("--accent").trim() || "#ff6b2b";
  const gridColor = styles.getPropertyValue("--canvas-grid").trim() || "rgba(255,255,255,0.06)";
  const baselineColor = styles.getPropertyValue("--baseline-line").trim() || "rgba(150,158,169,0.55)";
  const muted = styles.getPropertyValue("--text-muted").trim() || "#969ea9";

  const padX = 8;
  const padY = 14;
  const plotW = w - padX * 2;
  const plotH = h - padY * 2;

  ctx.strokeStyle = gridColor;
  ctx.lineWidth = 1;
  for (let i = 0; i <= 3; i++) {
    const y = Math.round(padY + (plotH * i) / 3) + 0.5;
    ctx.beginPath();
    ctx.moveTo(padX, y);
    ctx.lineTo(w - padX, y);
    ctx.stroke();
  }

  if (samples.length < 2) {
    ctx.fillStyle = muted;
    ctx.font = '13px "Segoe UI", "Microsoft YaHei UI", sans-serif';
    ctx.textAlign = "center";
    ctx.fillText("启动下载后显示实时聚合吞吐曲线", w / 2, h / 2 + 4);
    ctx.textAlign = "left";
    return;
  }

  const singleLimit = 400 * 1024;
  const maxVal = Math.max(...samples, singleLimit * 2.5) * 1.15;

  const baseY = padY + plotH - (singleLimit / maxVal) * plotH;
  ctx.save();
  ctx.setLineDash([4, 4]);
  ctx.strokeStyle = baselineColor;
  ctx.lineWidth = 1;
  ctx.beginPath();
  ctx.moveTo(padX, baseY);
  ctx.lineTo(w - padX, baseY);
  ctx.stroke();
  ctx.restore();

  const pts = samples.map((v, idx) => [
    padX + (idx / (MAX_SAMPLES - 1)) * plotW,
    padY + plotH - (v / maxVal) * plotH,
  ]);

  const grad = ctx.createLinearGradient(0, padY, 0, h - padY);
  grad.addColorStop(0, "rgba(255, 107, 43, 0.28)");
  grad.addColorStop(1, "rgba(255, 107, 43, 0.01)");
  ctx.beginPath();
  ctx.moveTo(pts[0][0], h - padY);
  for (const [x, y] of pts) ctx.lineTo(x, y);
  ctx.lineTo(pts[pts.length - 1][0], h - padY);
  ctx.closePath();
  ctx.fillStyle = grad;
  ctx.fill();

  ctx.beginPath();
  pts.forEach(([x, y], i) => (i ? ctx.lineTo(x, y) : ctx.moveTo(x, y)));
  ctx.strokeStyle = accent;
  ctx.lineWidth = 2;
  ctx.lineJoin = "round";
  ctx.stroke();

  const [lx, ly] = pts[pts.length - 1];
  ctx.beginPath();
  ctx.arc(lx, ly, 3.5, 0, Math.PI * 2);
  ctx.fillStyle = accent;
  ctx.fill();

  const peak = Math.max(...samples);
  ctx.fillStyle = muted;
  ctx.font = '13px "Cascadia Mono", Consolas, monospace';
  ctx.fillText(`峰值 ${fmtSpeed(peak)}`, padX + 2, padY - 2);
}

/* ---------- 通道矩阵 ---------- */
function initLanes(count) {
  lanes = Array.from({ length: count }, (_, idx) => ({
    id: idx + 1,
    pct: 0,
    speed: 0,
    state: "idle",
  }));
  renderLanes();
}

function updateLanesFromProgress(p, pct) {
  const targetCount = Math.max(1, activeTargetConns || 1);
  if (lanes.length !== targetCount) {
    initLanes(targetCount);
  }
  const active = Math.min(targetCount, Math.max(0, p.conns || 0));
  const avgLaneSpeed = active > 0 ? p.speed / active : 0;
  lanes.forEach((lane, idx) => {
    if (idx < active && running) {
      lane.state = "run";
      lane.speed = avgLaneSpeed;
      lane.pct = pct;
    } else if (pct >= 100) {
      lane.state = "done";
      lane.speed = 0;
      lane.pct = 100;
    } else {
      lane.state = "idle";
      lane.speed = 0;
    }
  });
  renderLanes();
}

function renderLanes() {
  if (el.lanesGrid.classList.contains("hidden")) return;
  if (!lanes.length) {
    el.lanesGrid.innerHTML = `<div class="helper-note">启动任务后将按并发数展示各持久 TLS 连接的活跃状态。</div>`;
    return;
  }
  el.lanesGrid.innerHTML = lanes.map((lane) => {
    const kbs = lane.speed > 0 ? `${Math.round(lane.speed / 1024)}K` : "--";
    return `
      <div class="lane-item">
        <div class="lane-top">
          <span>#${String(lane.id).padStart(2, "0")}</span>
          <span class="lane-speed">${kbs}</span>
        </div>
        <div class="lane-bar">
          <div class="lane-fill ${lane.state}" style="width:${Math.min(100, lane.pct).toFixed(0)}%"></div>
        </div>
      </div>`;
  }).join("");
}

/* ---------- 锁定 / 解锁控件 ---------- */
function setControlsLocked(locked) {
  el.conns.disabled = locked;
  el.connsNum.disabled = locked;
  el.outPath.disabled = locked;
  el.pickDir.disabled = locked;
  el.probeBtn.disabled = locked;
  el.connPresets.querySelectorAll("button").forEach((b) => { b.disabled = locked; });
  el.chunkGroup.querySelectorAll("button").forEach((b) => { b.disabled = locked; });
}

/* ---------- 解析链接 ---------- */
async function doProbe() {
  const url = el.url.value.trim();
  if (!url) {
    el.hint.textContent = "请先粘贴文件链接。";
    return;
  }
  el.probeBtn.disabled = true;
  el.probeBtn.textContent = "解析中...";
  setStatus("解析中", "run");
  el.hint.textContent = "正在跟随跳转并探测源站分段能力...";
  try {
    const r = await invoke("probe", { url, insecure: el.insecure.checked });
    probed = r;
    el.fileInfo.classList.remove("hidden");
    el.fiName.textContent = r.filename;
    el.fiSize.textContent = fmtBytes(r.size);
    el.fiHost.textContent = r.host;
    el.fiRange.textContent = r.ranged ? "支持分段并发" : "不支持分段 (单连接)";

    const currentVal = el.outPath.value.trim();
    const saveDir = r.save_dir || r.saveDir || defaultSaveDir;
    const baseDir = resolveSaveDir(currentVal, saveDir);
    el.outPath.value = joinPath(baseDir, r.filename);
    lastProbedFilename = r.filename;

    el.hint.textContent = r.ranged
      ? `解析完成：共 ${fmtBytes(r.size)}，支持多连接分段并发。`
      : `解析完成：共 ${fmtBytes(r.size)}，源站不支持 Range，将自动回退为单连接。`;
    setStatus("就绪", "idle");
    logLine(`解析成功：${r.filename} (${fmtBytes(r.size)}) @ ${r.host}`, "i");
  } catch (e) {
    const msg = typeof e === "string" ? e : (e && e.message) || JSON.stringify(e);
    el.hint.textContent = `解析失败：${msg}`;
    el.fileInfo.classList.add("hidden");
    probed = null;
    setStatus("解析失败", "err");
    logLine(`解析失败：${msg}`, "e");
  } finally {
    el.probeBtn.disabled = false;
    el.probeBtn.textContent = "解析";
  }
}

/* ---------- 开始 / 取消 ---------- */
async function startDownload() {
  if (running) return;
  const url = el.url.value.trim();
  if (!url) {
    el.hint.textContent = "请先粘贴文件链接。";
    return;
  }
  let out = el.outPath.value.trim();
  if (!out) {
    if (!probed) await doProbe();
    out = el.outPath.value.trim();
    if (!out) {
      el.hint.textContent = "请先指定保存路径。";
      return;
    }
  }

  samples = [];
  el.log.innerHTML = "";
  running = true;
  setControlsLocked(true);
  el.startBtn.classList.add("hidden");
  el.cancelBtn.classList.remove("hidden");
  el.cancelBtn.disabled = false;
  el.openBtn.classList.add("hidden");

  el.pgTitle.textContent = "正在连接源站";
  el.pgSub.textContent = "正在初始化持久 TLS 连接池与分段调度器";
  el.pgPct.textContent = "0.0%";
  el.pgPct.dataset.state = "run";
  el.barFill.style.width = "0%";
  el.barFill.dataset.state = "run";
  el.progressBar.setAttribute("aria-valuenow", "0");
  setStatus("下载中", "run");
  activeTargetConns = probed && !probed.ranged ? 1 : Number(el.conns.value);
  initLanes(activeTargetConns);
  drawSpark();

  try {
    await invoke("start", {
      url,
      outPath: out,
      conns: Number(el.conns.value),
      chunk: selectedChunk,
      insecure: el.insecure.checked,
      verify: el.verify.checked,
    });
    logLine("任务已启动", "i");
  } catch (e) {
    const msg = typeof e === "string" ? e : (e && e.message) || String(e);
    logLine(`启动失败：${msg}`, "e");
    el.pgTitle.textContent = "启动失败";
    el.pgSub.textContent = msg;
    el.pgPct.dataset.state = "err";
    el.barFill.dataset.state = "err";
    setStatus("失败", "err");
    endTask(false);
  }
}

function endTask(ok) {
  running = false;
  setControlsLocked(false);
  el.startBtn.classList.remove("hidden");
  el.cancelBtn.classList.add("hidden");
  el.cancelBtn.disabled = false;
  if (ok) {
    el.openBtn.classList.remove("hidden");
  }
}

el.probeBtn.addEventListener("click", doProbe);
el.startBtn.addEventListener("click", startDownload);
el.cancelBtn.addEventListener("click", async () => {
  el.cancelBtn.disabled = true;
  el.pgTitle.textContent = "正在取消...";
  try { await invoke("cancel"); } catch (_) {}
});

el.openBtn.addEventListener("click", () => {
  const p = el.outPath.value.trim();
  if (p) invoke("reveal", { path: p }).catch(() => {});
});

el.pickDir.addEventListener("click", async () => {
  try {
    const dir = await invoke("open_dir");
    if (dir) {
      defaultSaveDir = dir;
      const fname = probed ? probed.filename : "";
      el.outPath.value = fname ? joinPath(dir, fname) : dir;
      logLine(`已重置为默认下载目录：${dir}`, "i");
    }
  } catch (_) {}
});

el.clearLogBtn.addEventListener("click", () => {
  el.log.innerHTML = "";
});

el.url.addEventListener("keydown", (e) => {
  if (e.key === "Enter" && !running) doProbe();
});

el.url.addEventListener("input", () => {
  if (probed) {
    probed = null;
    el.fileInfo.classList.add("hidden");
  }
});

/* ---------- Tauri 事件监听 ---------- */
listen("dl://started", (ev) => {
  const d = ev.payload;
  activeTargetConns = d.ranged ? Number(el.conns.value) : 1;
  logLine(`文件：${d.filename} (${fmtBytes(d.size)})`, "i");
  logLine(d.ranged ? "服务器支持分段，启用并发下载" : "服务器不支持分段，使用单连接", "i");
  initLanes(activeTargetConns);
});

listen("dl://progress", (ev) => {
  const p = ev.payload;
  const pct = p.total > 0 ? Math.min(100, (p.downloaded / p.total) * 100) : 0;
  el.pgPct.textContent = `${pct >= 100 ? "100" : pct.toFixed(1)}%`;
  el.barFill.style.width = `${pct}%`;
  el.progressBar.setAttribute("aria-valuenow", pct.toFixed(1));
  el.stBytes.textContent = `${fmtBytes(p.downloaded)} / ${fmtBytes(p.total)}`;
  el.stSpeed.textContent = fmtSpeed(p.speed);
  el.stEta.textContent = fmtEta(p.eta);
  el.stConns.textContent = `${p.conns} / ${activeTargetConns}`;
  el.stErr.textContent = String(p.errors);

  if (p.state && p.state.startsWith("verifying")) {
    const step = p.state.slice("verifying".length).trim();
    el.pgTitle.textContent = step ? `正在抽样校验 (${step})` : "正在抽样校验";
    el.pgSub.textContent = "随机回读本地已下载区块并与源站比对完整性";
  } else if (p.state === "finishing") {
    el.pgTitle.textContent = "正在收尾";
    el.pgSub.textContent = "正在合并状态文件并清理 .olinkstate";
  } else if (p.state === "cancelled") {
    el.pgTitle.textContent = "已取消 (保留断点)";
    el.pgSub.textContent = "再次点击开始下载可从断点继续";
  } else if (running) {
    el.pgTitle.textContent = "并发下载中";
    const ratio = p.speed > 0 ? (p.speed / (400 * 1024)).toFixed(1) : "0.0";
    el.pgSub.textContent = `当前聚合速度约为单连接限速的 ${ratio} 倍`;
  }

  if (p.speed > 0) {
    samples.push(p.speed);
    if (samples.length > MAX_SAMPLES) samples.shift();
    drawSpark();
  }
  updateLanesFromProgress(p, pct);
});

listen("dl://finished", (ev) => {
  const f = ev.payload;
  const ok = Boolean(f.ok);
  el.barFill.dataset.state = ok ? "ok" : "err";
  el.pgPct.dataset.state = ok ? "ok" : "err";
  el.pgTitle.textContent = ok ? "下载完成" : "未完成";
  setStatus(ok ? "已完成" : "失败", ok ? "ok" : "err");
  if (ok) {
    el.pgPct.textContent = "100%";
    el.barFill.style.width = "100%";
    el.progressBar.setAttribute("aria-valuenow", "100");
    el.pgSub.textContent = `总耗时 ${fmtEta(f.elapsed)} · 平均速度 ${fmtSpeed(f.avg_speed)}`;
    lanes.forEach((l) => { l.pct = 100; l.speed = 0; l.state = "done"; });
    renderLanes();
    logLine(`完成，用时 ${fmtEta(f.elapsed)}，平均 ${fmtSpeed(f.avg_speed)}`, "s");
    logLine(`保存到 ${f.path}`, "s");
  } else {
    el.pgSub.textContent = f.message || "任务未完成";
    lanes.forEach((l) => { l.speed = 0; l.state = "idle"; });
    renderLanes();
    logLine(f.message || "任务未完成", "e");
    if (f.errors && f.errors.length) {
      f.errors.slice(0, 6).forEach((m) => logLine(`  ${m}`, "e"));
    }
  }
  endTask(ok);
});

/* ---------- 拖放与粘贴自动解析 ---------- */
window.addEventListener("dragover", (e) => e.preventDefault());
window.addEventListener("drop", (e) => {
  e.preventDefault();
  if (running) return;
  const text = e.dataTransfer?.getData("text");
  if (text && /^https?:\/\//i.test(text.trim())) {
    el.url.value = text.trim();
    doProbe();
  }
});

el.url.addEventListener("paste", () => {
  setTimeout(() => {
    const v = el.url.value.trim();
    if (/^https?:\/\//i.test(v) && !running) doProbe();
  }, 60);
});

/* ---------- 初始化 ---------- */
window.addEventListener("resize", drawSpark);
try {
  const savedTheme = localStorage.getItem("olink_theme");
  if (savedTheme === "light" || savedTheme === "dark") setTheme(savedTheme);
} catch (_) {}

syncConns(24);
invoke("open_dir").then((d) => {
  defaultSaveDir = d || "";
  if (!el.outPath.value && d) el.outPath.placeholder = d;
}).catch(() => {});
drawSpark();
