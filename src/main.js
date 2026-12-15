const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);

const el = {
  shell: document.querySelector(".shell"),
  commandStrip: $("commandStrip"),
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
  sparkPeak: $("sparkPeak"),
  lanesGrid: $("lanesGrid"),
  lanesPanel: $("lanesPanel"),
  vizTabs: $("vizTabs"),
  curveLegend: $("curveLegend"),
  lanesLegend: $("lanesLegend"),
  openBtn: $("openBtn"),
  clearLogBtn: $("clearLogBtn"),
  log: $("log"),
  footerStatus: $("footerStatus"),
  themeDarkBtn: $("themeDarkBtn"),
  themeLightBtn: $("themeLightBtn"),
  winMinBtn: $("winMinBtn"),
  winMaxBtn: $("winMaxBtn"),
  winCloseBtn: $("winCloseBtn"),
};

let probed = null;
let pendingProbe = null;
let suggestionBase = null;
let task = null;
let completedPath = "";
let listenersReady = false;
const initialHint = el.hint.textContent;
let selectedChunk = 0;
let samples = [];
let defaultSaveDir = "";
const MAX_SAMPLES = 120;

/* ---------- 工具函数 ---------- */
function fmtBytes(n) {
  if (n == null) return "大小未知";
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
  const iconMax = el.winMaxBtn.querySelector(".icon-max");
  const iconRestore = el.winMaxBtn.querySelector(".icon-restore");
  const syncMaximized = async () => {
    try {
      const max = Boolean(await appWin.isMaximized?.());
      if (el.shell) el.shell.dataset.maximized = String(max);
      iconMax?.classList.toggle("hidden", max);
      iconRestore?.classList.toggle("hidden", !max);
    } catch (_) {}
  };
  el.winMinBtn.addEventListener("click", () => appWin.minimize().catch(() => {}));
  el.winMaxBtn.addEventListener("click", () => appWin.toggleMaximize().then(syncMaximized).catch(() => {}));
  el.winCloseBtn.addEventListener("click", () => appWin.close().catch(() => {}));
  appWin.onResized?.(syncMaximized);
  syncMaximized();
}

/* ---------- 并发与分段控制 ---------- */
function syncConns(val) {
  const v = Math.max(1, Math.min(64, Number.isNaN(val) ? 24 : Math.round(val)));
  el.conns.value = v;
  el.connsNum.value = v;
  el.conns.style.setProperty("--pct", `${((v - 1) / 63) * 100}%`);
  const estMiB = (v * 400) / 1024;
  el.speedEst.textContent = `按单路 400 KiB/s 估算，峰值约 ${estMiB.toFixed(1)} MiB/s${v === 24 ? "（默认推荐）" : ""}`;
  if (!task) showConcurrency(0, v);
  el.connPresets.querySelectorAll("button").forEach((btn) => {
    btn.setAttribute("aria-pressed", String(Number(btn.dataset.conns) === v));
  });
}

el.conns.addEventListener("input", () => syncConns(Number(el.conns.value)));
el.connsNum.addEventListener("input", () => {
  if (el.connsNum.value !== "") syncConns(Number(el.connsNum.value));
});
el.connsNum.addEventListener("change", () => syncConns(Number(el.connsNum.value || el.conns.value)));
el.connPresets.addEventListener("click", (e) => {
  const btn = e.target.closest("button[data-conns]");
  if (!btn || task) return;
  syncConns(Number(btn.dataset.conns));
});

el.chunkGroup.addEventListener("click", (e) => {
  const btn = e.target.closest("button[data-chunk]");
  if (!btn || task) return;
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
    el.lanesPanel.classList.add("hidden");
    el.curveLegend.classList.remove("hidden");
    el.lanesLegend.classList.add("hidden");
    drawSpark();
  } else {
    el.spark.classList.add("hidden");
    el.lanesPanel.classList.remove("hidden");
    el.curveLegend.classList.add("hidden");
    el.lanesLegend.classList.remove("hidden");
  }
}

el.vizTabs.addEventListener("click", (e) => {
  const btn = e.target.closest("button[data-view]");
  if (!btn) return;
  setVizView(btn.dataset.view);
});

/* ---------- 吞吐曲线 ---------- */
function drawSpark() {
  if (el.sparkPeak) {
    el.sparkPeak.textContent = samples.length ? `峰值 ${fmtSpeed(Math.max(...samples))}` : "峰值 --";
  }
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
  const fontSans = styles.getPropertyValue("--font-sans").trim() || '"Segoe UI", "Microsoft YaHei UI", sans-serif';
  const fillTop = styles.getPropertyValue("--spark-fill-top").trim() || "rgba(255, 107, 43, 0.28)";
  const fillBottom = styles.getPropertyValue("--spark-fill-bottom").trim() || "rgba(255, 107, 43, 0.01)";

  const padX = 8;
  const padY = 10;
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
    ctx.font = `13px ${fontSans}`;
    ctx.textAlign = "center";
    const note = samples.length ? `当前采样 ${fmtSpeed(samples[0])}` : "暂无吞吐采样";
    ctx.fillText(note, w / 2, h / 2 + 4);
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

  const denom = Math.max(samples.length - 1, 1);
  const pts = samples.map((v, idx) => [
    padX + (idx / denom) * plotW,
    padY + plotH - (v / maxVal) * plotH,
  ]);

  const grad = ctx.createLinearGradient(0, padY, 0, h - padY);
  grad.addColorStop(0, fillTop);
  grad.addColorStop(1, fillBottom);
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
}

/* ---------- 并发概览：后端只有活跃总数，不虚构单连接速度或进度 ---------- */
function showConcurrency(active, total) {
  const value = `${active} / ${total}`;
  const cols = total <= 8 ? Math.max(total, 1) : total <= 16 ? 8 : total <= 24 ? 12 : 16;
  el.lanesGrid.style.setProperty("--lane-cols", String(cols));
  if (el.stConns.textContent === value && el.lanesGrid.childElementCount === total) return;
  el.stConns.textContent = value;
  if (el.lanesGrid.childElementCount !== total) {
    el.lanesGrid.replaceChildren(...Array.from({ length: total }, () => document.createElement("span")));
  }
  Array.from(el.lanesGrid.children).forEach((cell, i) => {
    cell.classList.toggle("active", i < active);
  });
}

function syncControls() {
  const locked = Boolean(task);
  for (const field of [el.url, el.outPath, el.conns, el.connsNum, el.verify, el.insecure]) {
    field.disabled = locked;
  }
  for (const group of [el.connPresets, el.chunkGroup]) {
    group.querySelectorAll("button").forEach((button) => { button.disabled = locked; });
  }
  el.pickDir.disabled = locked || !defaultSaveDir;
  el.probeBtn.disabled = locked || Boolean(pendingProbe);
  el.probeBtn.textContent = pendingProbe ? "解析中..." : "解析";
  el.startBtn.disabled = locked || Boolean(pendingProbe) || !listenersReady;
  el.startBtn.classList.toggle("hidden", locked);
  el.cancelBtn.classList.toggle("hidden", !locked);
  el.cancelBtn.disabled = !locked || task.cancelling;
  el.openBtn.classList.toggle("hidden", !completedPath);
}

function errorMessage(error) {
  return error?.message || String(error);
}

function syncOutPathTitle() {
  el.outPath.title = el.outPath.value.trim() || el.outPath.placeholder || "";
}

function syncFooterStatus() {
  if (!el.footerStatus) return;
  if (el.insecure.checked) {
    el.footerStatus.textContent = "已忽略 TLS 证书错误（存在冒充风险） · 断点续传可用";
    el.footerStatus.dataset.warn = "true";
  } else {
    el.footerStatus.textContent = "TLS 证书校验已开启 · 支持断点续传";
    delete el.footerStatus.dataset.warn;
  }
}

/* ---------- 解析链接 ---------- */
// 自动建议只补全空白或以分隔符结尾的目录，不靠扩展名猜测用户输入。
function suggestOutput() {
  const value = el.outPath.value.trim();
  if (!probed || (value && !/[\\/]$/.test(value))) return;
  suggestionBase = value;
  el.outPath.value = joinPath(value || probed.save_dir || defaultSaveDir, probed.filename);
  syncOutPathTitle();
  el.outPath.scrollLeft = el.outPath.scrollWidth;
}

function invalidateProbe() {
  // IPC 不能撤回；旧请求后续的成功、失败以及 finally 均不得覆盖当前输入。
  pendingProbe = null;
  probed = null;
  if (suggestionBase !== null) el.outPath.value = suggestionBase;
  suggestionBase = null;
  syncOutPathTitle();
  el.fileInfo.classList.add("hidden");
  el.hint.textContent = initialHint;
  setStatus("就绪");
  syncControls();
}

async function doProbe() {
  if (task || pendingProbe) return false;
  const url = el.url.value.trim();
  invalidateProbe();
  if (!url) {
    el.hint.textContent = "请先粘贴文件链接。";
    return false;
  }
  const request = { url, insecure: el.insecure.checked };
  pendingProbe = request;
  syncControls();
  setStatus("解析中", "run");
  el.hint.textContent = "正在获取文件信息和分段能力...";
  try {
    const r = await invoke("probe", request);
    if (pendingProbe !== request) return false;
    probed = r;
    el.fileInfo.classList.remove("hidden");
    el.fiName.textContent = r.filename;
    el.fiSize.textContent = fmtBytes(r.size);
    el.fiHost.textContent = r.host;
    el.fiRange.textContent = r.ranged ? "支持分段并发" : "单连接";
    suggestOutput();
    el.hint.textContent = r.ranged
      ? "解析完成。开始下载前请确认保存路径。"
      : "不满足安全分段条件，将使用单连接，不支持断点续传。";
    setStatus("就绪");
    logLine(`解析成功：${r.filename} (${fmtBytes(r.size)}) @ ${r.host}`, "i");
    return true;
  } catch (error) {
    if (pendingProbe !== request) return false;
    el.hint.textContent = `解析失败：${errorMessage(error)}`;
    setStatus("解析失败", "err");
    logLine(el.hint.textContent, "e");
    return false;
  } finally {
    if (pendingProbe === request) {
      pendingProbe = null;
      syncControls();
    }
  }
}

/* ---------- 开始 / 取消 ---------- */
async function startDownload() {
  if (task || pendingProbe || !listenersReady) return;
  const url = el.url.value.trim();
  if (!url) {
    el.hint.textContent = "请先粘贴文件链接。";
    return;
  }
  const path = el.outPath.value.trim();
  if (!path || /[\\/]$/.test(path)) {
    if (!probed && !(await doProbe())) return;
    suggestOutput();
  }

  // 任务句柄也用于忽略晚于 finished 返回的 start / cancel 应答。
  const current = { target: probed && !probed.ranged ? 1 : Number(el.conns.value), cancelling: false };
  task = current;
  completedPath = "";
  syncControls();
  samples = [];
  el.log.replaceChildren();
  el.hint.textContent = "任务进行中，如需修改链接或参数请先取消。";
  el.pgTitle.textContent = "正在连接源站";
  el.pgSub.textContent = "正在获取文件信息";
  el.pgPct.textContent = "--";
  el.pgPct.dataset.state = "run";
  el.barFill.style.width = "";
  el.barFill.dataset.state = "indeterminate";
  el.progressBar.removeAttribute("aria-valuenow");
  el.stBytes.textContent = "0 B";
  el.stSpeed.textContent = "0 B/s";
  el.stEta.textContent = "--";
  el.stErr.textContent = "0";
  setStatus("下载中", "run");
  showConcurrency(0, current.target);
  drawSpark();

  try {
    await invoke("start", {
      url,
      outPath: el.outPath.value.trim(),
      conns: Number(el.conns.value),
      chunk: selectedChunk,
      insecure: el.insecure.checked,
      verify: el.verify.checked,
    });
  } catch (error) {
    if (task !== current) return;
    const message = errorMessage(error);
    finishTask({ ok: false, cancelled: message === "已取消", message });
  }
}

el.probeBtn.addEventListener("click", doProbe);
el.startBtn.addEventListener("click", startDownload);
el.cancelBtn.addEventListener("click", async () => {
  const current = task;
  if (!current || current.cancelling) return;
  current.cancelling = true;
  syncControls();
  // 命令应答只表示收到请求。等引擎发出终态再解锁，期间仍显示实际进度。
  setStatus("正在取消", "run");
  el.pgTitle.textContent = "正在取消...";
  el.pgSub.textContent = "等待下载引擎停止并确认";
  el.hint.textContent = "正在等待任务退出，请勿重复启动。";
  try {
    if (!await invoke("cancel")) throw new Error("引擎未接受取消，任务可能已进入最终保存阶段。");
  } catch (error) {
    if (task !== current) return;
    current.cancelling = false;
    syncControls();
    setStatus("下载中", "run");
    el.pgTitle.textContent = "取消未生效，可重试";
    el.hint.textContent = errorMessage(error);
    el.pgSub.textContent = "等待任务进度或重试取消";
    logLine(`取消失败：${errorMessage(error)}`, "e");
  }
});

el.openBtn.addEventListener("click", () => {
  if (completedPath) {
    invoke("reveal", { path: completedPath }).catch((e) => logLine(errorMessage(e), "e"));
  }
});

el.pickDir.addEventListener("click", () => {
  el.outPath.value = "";
  suggestionBase = null;
  suggestOutput();
  logLine(`已重置为默认下载目录：${defaultSaveDir}`, "i");
});

el.clearLogBtn.addEventListener("click", () => el.log.replaceChildren());

el.url.addEventListener("keydown", (e) => {
  if (e.key === "Enter" && !e.isComposing) doProbe();
});

el.outPath.addEventListener("input", () => {
  suggestionBase = null;
  syncOutPathTitle();
});
el.insecure.addEventListener("change", () => {
  invalidateProbe();
  syncFooterStatus();
});
el.url.addEventListener("input", (e) => {
  invalidateProbe();
  if (e.inputType === "insertFromPaste" && /^https?:\/\//i.test(el.url.value.trim())) doProbe();
});

let dragDepth = 0;
window.addEventListener("dragenter", (e) => {
  e.preventDefault();
  if (task) return;
  dragDepth++;
  el.commandStrip?.setAttribute("data-drag", "over");
});
window.addEventListener("dragover", (e) => e.preventDefault());
window.addEventListener("dragleave", () => {
  dragDepth = Math.max(0, dragDepth - 1);
  if (dragDepth === 0) el.commandStrip?.removeAttribute("data-drag");
});
window.addEventListener("drop", (e) => {
  e.preventDefault();
  dragDepth = 0;
  el.commandStrip?.removeAttribute("data-drag");
  if (task) return;
  const text = e.dataTransfer?.getData("text")?.trim();
  if (text && /^https?:\/\//i.test(text)) {
    invalidateProbe();
    el.url.value = text;
    doProbe();
  }
});

/* ---------- Tauri 事件监听 ---------- */
function onStarted({ payload: d }) {
  if (!task) return;
  task.target = d.ranged ? Number(el.conns.value) : 1;
  task.size = d.size;
  if (d.size == null) {
    el.pgSub.textContent = "总长度未知，按已下载字节显示";
  }
  if (probed) {
    el.fiSize.textContent = fmtBytes(d.size);
    el.fiRange.textContent = d.ranged ? "支持分段并发" : "单连接";
  }
  logLine(`文件：${d.filename} (${fmtBytes(d.size)})`, "i");
  logLine(d.ranged ? "分段下载" : "单连接下载，不支持断点续传", "i");
  showConcurrency(0, task.target);
}

// 单连接下载可能连续发送多次读取进度。只绘制本帧最后一次，结束时同步刷新。
function onProgress({ payload }) {
  if (!task) return;
  task.errors = Math.max(task.errors || 0, payload.errors);
  task.pending = payload;
  task.frame ??= requestAnimationFrame(flushProgress);
}

function flushProgress() {
  if (!task?.pending) return;
  const p = task.pending;
  task.frame = null;
  task.pending = null;
  if (p.total > 0) {
    task.size = p.total;
    const pct = Math.min(100, (p.downloaded / p.total) * 100);
    el.pgPct.textContent = `${pct >= 100 ? "100" : pct.toFixed(1)}%`;
    el.barFill.dataset.state = "run";
    el.barFill.style.width = `${pct}%`;
    el.progressBar.setAttribute("aria-valuenow", pct.toFixed(1));
    el.stBytes.textContent = `${fmtBytes(p.downloaded)} / ${fmtBytes(p.total)}`;
  } else {
    el.pgPct.textContent = "--";
    el.barFill.dataset.state = "indeterminate";
    el.barFill.style.width = "";
    el.progressBar.removeAttribute("aria-valuenow");
    el.stBytes.textContent = fmtBytes(p.downloaded);
  }
  el.stSpeed.textContent = fmtSpeed(p.speed);
  el.stEta.textContent = p.total > 0 ? fmtEta(p.eta) : "--";
  showConcurrency(p.conns, task.target);
  el.stErr.textContent = String(task.errors);

  if (task.cancelling || p.state === "cancelled") {
    el.pgTitle.textContent = "正在取消...";
    el.pgSub.textContent = "正在等待任务退出";
  } else if (p.state === "failed") {
    el.pgTitle.textContent = "下载中止";
    el.pgSub.textContent = "正在整理错误信息";
  } else if (p.state?.startsWith("verifying")) {
    const step = p.state.slice("verifying".length).trim();
    el.pgTitle.textContent = step ? `正在抽样校验 (${step})` : "正在抽样校验";
    el.pgSub.textContent = "回读本地文件片段并与源站比对";
  } else if (p.state === "finishing") {
    el.pgTitle.textContent = "正在收尾";
    el.pgSub.textContent = "正在检查下载结果";
  } else {
    el.pgTitle.textContent = task.target === 1 ? "单连接下载中" : "并发下载中";
    el.pgSub.textContent = p.total > 0 ? "实时速度为所有活跃连接的合计值" : "总长度未知，按已下载字节显示";
    samples.push(p.speed);
    if (samples.length > MAX_SAMPLES) samples.shift();
    drawSpark();
  }
}

function finishTask(f) {
  if (!task) return;
  if (task.frame != null) {
    cancelAnimationFrame(task.frame);
    flushProgress();
  }
  const state = f.ok ? "ok" : f.cancelled ? "idle" : "err";
  el.barFill.dataset.state = state;
  if (!f.ok && task.size == null) {
    el.barFill.style.width = "0%";
  }
  el.pgPct.dataset.state = state;
  el.pgTitle.textContent = f.ok ? "下载完成" : f.cancelled ? "已取消" : "未完成";
  setStatus(f.ok ? "已完成" : f.cancelled ? "已取消" : "失败", state);
  if (f.ok) {
    completedPath = f.path;
    el.pgPct.textContent = "100%";
    el.barFill.style.width = "100%";
    el.progressBar.setAttribute("aria-valuenow", "100");
    if (task.size != null) {
      el.stBytes.textContent = fmtBytes(task.size);
      if (probed) el.fiSize.textContent = fmtBytes(task.size);
    }
    el.pgSub.textContent = `${f.message} · 总耗时 ${fmtEta(f.elapsed)} · 平均速度 ${fmtSpeed(f.avg_speed)}`;
    logLine(el.pgSub.textContent, "s");
    logLine(`保存到 ${f.path}`, "s");
  } else {
    el.pgSub.textContent = f.message || "任务未完成";
    logLine(el.pgSub.textContent, f.cancelled ? "i" : "e");
    f.errors?.filter((m) => m !== f.message).slice(0, 6).forEach((m) => logLine(`  ${m}`, "e"));
  }
  showConcurrency(0, task.target);
  el.stSpeed.textContent = "0 B/s";
  el.stEta.textContent = "--";
  task = null;
  el.hint.textContent = initialHint;
  syncControls();
}

/* ---------- 初始化 ---------- */
window.addEventListener("resize", drawSpark);
try {
  const savedTheme = localStorage.getItem("olink_theme");
  if (savedTheme === "light" || savedTheme === "dark") setTheme(savedTheme);
} catch (_) {}

syncConns(24);
syncFooterStatus();
syncOutPathTitle();
syncControls();
invoke("open_dir").then((d) => {
  defaultSaveDir = d || "";
  if (d) el.outPath.placeholder = joinPath(d, "文件名");
  syncOutPathTitle();
  syncControls();
}).catch((e) => logLine(`无法读取默认下载目录：${errorMessage(e)}`, "e"));
Promise.all([
  listen("dl://started", onStarted),
  listen("dl://progress", onProgress),
  listen("dl://finished", (event) => finishTask(event.payload)),
]).then(() => {
  listenersReady = true;
  syncControls();
}).catch((e) => {
  logLine(`无法监听下载状态，请重启应用：${errorMessage(e)}`, "e");
  el.startBtn.textContent = "监听失败，请重启";
});
drawSpark();
