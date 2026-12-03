const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);

const el = {
  url: $("url"), probeBtn: $("probeBtn"), hint: $("hint"),
  fileInfo: $("fileInfo"), fiName: $("fiName"), fiSize: $("fiSize"),
  fiHost: $("fiHost"), fiRange: $("fiRange"),
  outPath: $("outPath"), pickDir: $("pickDir"),
  conns: $("conns"), connsNum: $("connsNum"), chunk: $("chunk"),
  verify: $("verify"), insecure: $("insecure"),
  progressCard: $("progressCard"), pgTitle: $("pgTitle"), pgPct: $("pgPct"),
  barFill: $("barFill"), stBytes: $("stBytes"), stSpeed: $("stSpeed"),
  stEta: $("stEta"), stConns: $("stConns"), stErr: $("stErr"),
  spark: $("spark"), cancelBtn: $("cancelBtn"), openBtn: $("openBtn"),
  log: $("log"), badge: $("engineBadge"),
  progressCard: $("progressCard"),
};

let probed = null;
let running = false;
let samples = [];
const MAX_SAMPLES = 120;

/* ---------- 工具 ---------- */
function fmtBytes(n) {
  if (!n || n < 0) return "0 B";
  const u = ["B", "KiB", "MiB", "GiB", "TiB"];
  let i = 0, v = n;
  while (v >= 1024 && i < u.length - 1) { v /= 1024; i++; }
  return `${v < 10 && i > 0 ? v.toFixed(2) : Math.round(v)} ${u[i]}`;
}
function fmtSpeed(n) { return n > 0 ? fmtBytes(n) + "/s" : "0 B/s"; }
function fmtEta(s) {
  if (!s || s <= 0 || !isFinite(s) || s > 86400 * 7) return "--";
  s = Math.round(s);
  const h = Math.floor(s / 3600), m = Math.floor((s % 3600) / 60), sec = s % 60;
  if (h) return `${h}h${String(m).padStart(2, "0")}m`;
  if (m) return `${m}m${String(sec).padStart(2, "0")}s`;
  return `${sec}s`;
}
function setBadge(text, cls) {
  el.badge.textContent = text;
  el.badge.className = "badge" + (cls ? " " + cls : "");
}
function logLine(msg, cls) {
  const d = document.createElement("div");
  if (cls) d.className = cls;
  const t = new Date().toLocaleTimeString("zh-CN", { hour12: false });
  d.textContent = `[${t}] ${msg}`;
  el.log.appendChild(d);
  el.log.scrollTop = el.log.scrollHeight;
  while (el.log.children.length > 120) el.log.removeChild(el.log.firstChild);
}

/* ---------- 并发滑块 ---------- */
function syncConns(from) {
  let v = from === "range" ? +el.conns.value : +el.connsNum.value;
  v = Math.max(1, Math.min(64, isNaN(v) ? 24 : v));
  el.conns.value = v;
  el.connsNum.value = v;
  el.conns.style.setProperty("--pct", ((v - 1) / 63 * 100) + "%");
}
el.conns.addEventListener("input", () => syncConns("range"));
el.connsNum.addEventListener("input", () => syncConns("num"));
syncConns("num");

/* ---------- 速度曲线 ---------- */
function drawSpark() {
  const cv = el.spark;
  const dpr = window.devicePixelRatio || 1;
  const w = cv.clientWidth, h = cv.clientHeight || 72;
  if (cv.width !== w * dpr || cv.height !== h * dpr) {
    cv.width = w * dpr; cv.height = h * dpr;
  }
  const ctx = cv.getContext("2d");
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.clearRect(0, 0, w, h);
  if (samples.length < 2) return;

  const max = Math.max(...samples, 1) * 1.18;
  const pad = 7;
  const plotW = w - pad * 2, plotH = h - pad * 2;

  // 网格
  ctx.strokeStyle = "rgba(255,255,255,.045)";
  ctx.lineWidth = 1;
  for (let i = 1; i <= 3; i++) {
    const y = pad + (plotH * i) / 4;
    ctx.beginPath(); ctx.moveTo(pad, y); ctx.lineTo(w - pad, y); ctx.stroke();
  }

  const pts = samples.map((v, i) => [
    pad + (i / (MAX_SAMPLES - 1)) * plotW,
    pad + plotH - (v / max) * plotH,
  ]);

  // 填充渐变
  const grad = ctx.createLinearGradient(0, pad, 0, h - pad);
  grad.addColorStop(0, "rgba(59,130,246,.42)");
  grad.addColorStop(1, "rgba(34,211,238,.02)");
  ctx.beginPath();
  ctx.moveTo(pts[0][0], h - pad);
  for (const [x, y] of pts) ctx.lineTo(x, y);
  ctx.lineTo(pts[pts.length - 1][0], h - pad);
  ctx.closePath();
  ctx.fillStyle = grad;
  ctx.fill();

  // 折线
  ctx.beginPath();
  pts.forEach(([x, y], i) => (i ? ctx.lineTo(x, y) : ctx.moveTo(x, y)));
  ctx.strokeStyle = "#60a5fa";
  ctx.lineWidth = 1.8;
  ctx.lineJoin = "round";
  ctx.stroke();

  // 末端光点
  const [lx, ly] = pts[pts.length - 1];
  ctx.beginPath();
  ctx.arc(lx, ly, 3, 0, Math.PI * 2);
  ctx.fillStyle = "#a5f3fc";
  ctx.shadowColor = "#22d3ee";
  ctx.shadowBlur = 9;
  ctx.fill();
  ctx.shadowBlur = 0;
}

/* ---------- 解析链接 ---------- */
async function doProbe() {
  const url = el.url.value.trim();
  if (!url) { el.hint.textContent = "请先粘贴文件链接。"; return; }
  el.probeBtn.disabled = true;
  el.probeBtn.textContent = "解析中…";
  setBadge("解析中", "run");
  el.hint.textContent = "正在解析真实下载地址…";
  try {
    const r = await invoke("probe", { url, insecure: el.insecure.checked });
    probed = r;
    el.fileInfo.classList.remove("hidden");
    el.fiName.textContent = r.filename;
    el.fiSize.textContent = fmtBytes(r.size);
    el.fiHost.textContent = r.host;
    el.fiRange.textContent = r.ranged ? "支持分段" : "不支持分段（单连接）";
    const dir = el.outPath.value.trim() || r.saveDir;
    el.outPath.value = joinPath(dir, r.filename);
    el.hint.textContent = r.ranged
      ? `已解析：共 ${fmtBytes(r.size)}，支持分段并发下载。`
      : `已解析：共 ${fmtBytes(r.size)}，服务器不支持分段，将使用单连接。`;
    setBadge("就绪", "");
    logLine(`解析成功：${r.filename}（${fmtBytes(r.size)}）`, "i");
  } catch (e) {
    const msg = typeof e === "string" ? e : (e && e.message) || JSON.stringify(e);
    el.hint.textContent = "解析失败：" + msg;
    el.fileInfo.classList.add("hidden");
    probed = null;
    setBadge("解析失败", "err");
    logLine("解析失败：" + msg, "e");
  } finally {
    el.probeBtn.disabled = false;
    el.probeBtn.textContent = "解析";
  }
}

function joinPath(dir, name) {
  if (!dir) return name;
  const sep = dir.includes("\\") ? "\\" : "/";
  return dir.replace(/[\\/]+$/, "") + sep + name;
}

el.probeBtn.addEventListener("click", doProbe);
$("startBtn").addEventListener("click", startDownload);
el.url.addEventListener("keydown", (e) => { if (e.key === "Enter") doProbe(); });
el.url.addEventListener("input", () => {
  if (probed) { probed = null; el.fileInfo.classList.add("hidden"); }
});

/* ---------- 开始 / 取消 ---------- */
async function startDownload() {
  if (running) return;
  const url = el.url.value.trim();
  if (!url) { el.hint.textContent = "请先粘贴文件链接。"; return; }
  let out = el.outPath.value.trim();
  if (!out) {
    if (!probed) { await doProbe(); }
    out = el.outPath.value.trim();
    if (!out) { el.hint.textContent = "请先选择保存位置。"; return; }
  }

  samples = [];
  el.log.innerHTML = "";
  el.progressCard.classList.remove("hidden");
  el.pgTitle.textContent = "下载中";
  el.pgPct.textContent = "0%";
  el.barFill.style.width = "0%";
  el.barFill.className = "bar-fill";
  el.openBtn.classList.add("hidden");
  el.cancelBtn.classList.remove("hidden");
  el.cancelBtn.disabled = false;
  el.conns.disabled = true;
  el.connsNum.disabled = true;
  el.chunk.disabled = true;
  running = true;
  setBadge("下载中", "run");
  drawSpark();

  try {
    await invoke("start", {
      url,
      outPath: out,
      conns: +el.conns.value,
      chunk: +el.chunk.value,
      insecure: el.insecure.checked,
      verify: el.verify.checked,
    });
    logLine("任务已启动", "i");
    startBtnState(true);
  } catch (e) {
    const msg = typeof e === "string" ? e : (e && e.message) || String(e);
    logLine("启动失败：" + msg, "e");
    el.pgTitle.textContent = "启动失败";
    setBadge("失败", "err");
    endTask(false);
  }
}

function startBtnState() {
  el.cancelBtn.disabled = false;
}

function endTask(ok) {
  running = false;
  el.conns.disabled = false;
  el.connsNum.disabled = false;
  el.chunk.disabled = false;
  el.cancelBtn.classList.add("hidden");
  el.openBtn.classList.remove("hidden");
}

el.openBtn.addEventListener("click", () => {
  const p = el.outPath.value.trim();
  if (p) invoke("reveal", { path: p }).catch(() => {});
});

el.cancelBtn.addEventListener("click", async () => {
  el.cancelBtn.disabled = true;
  el.pgTitle.textContent = "正在取消…";
  try { await invoke("cancel"); } catch (_) {}
});

/* ---------- 事件 ---------- */
listen("dl://progress", (ev) => {
  const p = ev.payload;
  const pct = p.total > 0 ? (p.downloaded / p.total) * 100 : 0;
  el.pgPct.textContent = pct.toFixed(pct >= 100 ? 0 : 2) + "%";
  el.barFill.style.width = Math.min(100, pct) + "%";
  el.stBytes.textContent = `${fmtBytes(p.downloaded)} / ${fmtBytes(p.total)}`;
  el.stSpeed.textContent = fmtSpeed(p.speed);
  el.stEta.textContent = fmtEta(p.eta);
  el.stConns.textContent = p.conns;
  el.stErr.textContent = p.errors;

  if (p.state && p.state.startsWith("verifying")) {
    el.pgTitle.textContent = "正在抽样校验…";
  } else if (p.state === "finishing") {
    el.pgTitle.textContent = "正在收尾…";
  } else if (p.state === "cancelled") {
    el.pgTitle.textContent = "已取消";
  } else if (running) {
    el.pgTitle.textContent = "下载中";
  }

  if (p.speed > 0) {
    samples.push(p.speed);
    if (samples.length > MAX_SAMPLES) samples.shift();
    drawSpark();
  }
});

listen("dl://started", (ev) => {
  const d = ev.payload;
  logLine(`文件：${d.filename}（${fmtBytes(d.size)}）`, "i");
  logLine(d.ranged ? "服务器支持分段，启用并发下载" : "服务器不支持分段，使用单连接", "i");
});

listen("dl://finished", (ev) => {
  const f = ev.payload;
  const ok = f.ok;
  el.barFill.className = "bar-fill " + (ok ? "done" : "err");
  el.pgTitle.textContent = ok ? "下载完成" : "未完成";
  setBadge(ok ? "完成" : "失败", ok ? "ok" : "err");
  if (ok) {
    el.pgPct.textContent = "100%";
    el.barFill.style.width = "100%";
    logLine(`完成，用时 ${fmtEta(f.elapsed)}，平均 ${fmtSpeed(f.avg_speed)}`, "s");
    logLine(`保存到 ${f.path}`, "s");
  } else {
    logLine(f.message, "e");
    if (f.errors && f.errors.length) {
      f.errors.slice(0, 6).forEach((m) => logLine("  " + m, "e"));
    }
  }
  endTask(ok);
});

/* ---------- 拖放链接 ---------- */
window.addEventListener("dragover", (e) => e.preventDefault());
window.addEventListener("drop", (e) => {
  e.preventDefault();
  const text = e.dataTransfer?.getData("text");
  if (text && /^https?:\/\//i.test(text.trim())) {
    el.url.value = text.trim();
    doProbe();
  }
});

/* ---------- 粘贴自动解析 ---------- */
el.url.addEventListener("paste", () => {
  setTimeout(() => {
    const v = el.url.value.trim();
    if (/^https?:\/\//i.test(v)) doProbe();
  }, 60);
});

window.addEventListener("resize", drawSpark);
invoke("open_dir").then((d) => { if (!el.outPath.value) el.outPath.placeholder = d; }).catch(() => {});
drawSpark();
