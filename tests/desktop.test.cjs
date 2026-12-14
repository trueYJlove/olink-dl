// Production HTML, CSS and JS; a local in-page substitute for Tauri, no network or files downloaded.
const { test, before, after } = require("node:test");
const assert = require("node:assert/strict");
const { pathToFileURL } = require("node:url");
const { join } = require("node:path");
const { chromium } = require("playwright");

let browser;
before(async () => {
  browser = await chromium.launch({ executablePath: process.env.CHROMIUM_PATH });
});
after(async () => browser?.close());

async function desktop(t, rejectEvents = false) {
  const page = await browser.newPage({ offline: true, viewport: { width: 1080, height: 840 } });
  const errors = [];
  page.on("pageerror", error => errors.push(error.message));
  t.after(async () => {
    await page.close();
    assert.deepEqual(errors, []);
  });
  page.setDefaultTimeout(3000);
  await page.addInitScript((rejectEvents) => {
    const handlers = {};
    window.calls = [];
    window.emit = (event, payload) => handlers["dl://" + event]({ payload });
    window.__TAURI__ = {
      event: {
        async listen(event, handler) {
          if (rejectEvents) throw new Error("event error");
          handlers[event] = handler;
        },
      },
      core: {
        async invoke(name, args) {
          if (name === "open_dir") return "D:\\Downloads";
          return new Promise((resolve, reject) => calls.push({ name, args, resolve, reject }));
        },
      },
    };
  }, rejectEvents);
  await page.goto(pathToFileURL(join(__dirname, "../src/index.html")).href);
  return page;
}

function reply(page, index, value, fail = false) {
  return page.evaluate(([i, v, fail]) => calls[i][fail ? "reject" : "resolve"](v), [index, value, fail]);
}

function file(filename) {
  return { filename, ranged: true, size: 100, host: "files.invalid", save_dir: "D:\\Downloads" };
}

async function begin(page) {
  await page.fill("#url", "https://files.invalid/one");
  await page.fill("#outPath", "D:\\one.bin");
  await page.click("#startBtn");
}

test("certificate verification is on by default; stale replies cannot replace a different source", async t => {
  const page = await desktop(t);
  await page.fill("#url", "https://files.invalid/one");
  await page.press("#url", "Enter");
  await page.press("#url", "Enter");
  assert.deepEqual(await page.evaluate(() => calls.map(c => c.args.insecure)), [false]);
  await page.fill("#url", "https://files.invalid/two");
  await page.click("#probeBtn");
  await reply(page, 1, file("two.bin"));
  await reply(page, 0, file("one.bin"));
  assert.equal(await page.textContent("#fiName"), "two.bin");
  assert.equal(await page.inputValue("#outPath"), "D:\\Downloads\\two.bin");
  await page.fill("#url", "https://files.invalid/three");
  assert.equal(await page.inputValue("#outPath"), "");
  await page.click("#startBtn");
  await reply(page, 2, "不可用", true);
  assert.match(await page.textContent("#hint"), /不可用/);
  assert.equal(await page.isEnabled("#startBtn"), true);
});

test("paste and Enter share one probe; a custom name survives delayed results", async t => {
  const page = await desktop(t);
  await page.evaluate(() => {
    const url = document.querySelector("#url");
    url.value = "https://files.invalid/one";
    url.dispatchEvent(new InputEvent("input", { inputType: "insertFromPaste" }));
  });
  await page.press("#url", "Enter");
  assert.equal(await page.evaluate(() => calls.length), 1);
  await page.fill("#outPath", "D:\\v.1\\my-name");
  await reply(page, 0, file("one.bin"));
  assert.equal(await page.inputValue("#outPath"), "D:\\v.1\\my-name");
  await page.click("#pickDir");
  assert.equal(await page.inputValue("#outPath"), "D:\\Downloads\\one.bin");
});

test("default directory and explicit trailing slash are not submitted as filenames", async t => {
  const page = await desktop(t);
  await page.click("#pickDir");
  await page.fill("#url", "https://files.invalid/one");
  await page.evaluate(() => {
    const start = document.querySelector("#startBtn");
    start.click();
    start.click();
  });
  assert.deepEqual(await page.evaluate(() => calls.map(c => c.name)), ["probe"]);
  await page.fill("#outPath", "D:\\v.1\\");
  await reply(page, 0, file("one.bin"));
  assert.deepEqual(await page.evaluate(() => calls.map(c => c.name)), ["probe", "start"]);
  assert.equal(await page.evaluate(() => calls[1].args.outPath), "D:\\v.1\\one.bin");
  assert.equal(await page.evaluate(() => calls[1].args.insecure), false);
  for (const id of ["url", "outPath", "verify", "insecure", "pickDir", "probeBtn"]) {
    assert.equal(await page.isDisabled("#" + id), true, id);
  }
  await reply(page, 1, "已取消", true);
  assert.equal(await page.textContent("#engineStatus"), "已取消");
  assert.equal(await page.isEnabled("#startBtn"), true);
});

test("failed cancellation permits retry; cancellation is not reported as failure", async t => {
  const page = await desktop(t);
  await begin(page);
  await page.click("#cancelBtn");
  await reply(page, 1, false);
  assert.equal(await page.isEnabled("#cancelBtn"), true);
  await page.click("#cancelBtn");
  await reply(page, 2, "IPC error", true);
  assert.match(await page.textContent("#log"), /IPC error/);
  assert.equal(await page.isEnabled("#cancelBtn"), true);
  await page.click("#cancelBtn");
  await reply(page, 3, true);
  await page.evaluate(() => emit("finished", { ok: false, cancelled: true, message: "已取消" }));
  await reply(page, 0, "late", true);
  assert.equal(await page.textContent("#engineStatus"), "已取消");
  assert.equal(await page.isEnabled("#startBtn"), true);
  assert.equal(await page.isVisible("#openBtn"), false);
});

test("terminal events flush progress; reveal uses completed file, not the next input", async t => {
  const page = await desktop(t);
  await begin(page);
  await page.evaluate(() => {
    emit("started", { filename: "one.bin", size: 1000, ranged: false });
    emit("progress", { downloaded: 999, total: 1000, speed: 500, eta: 2, conns: 1, errors: 3 });
    emit("progress", { downloaded: 1000, total: 1000, speed: 0, eta: 0, conns: 0, errors: 0, state: "finishing" });
    emit("finished", { ok: true, path: "D:\\one.bin", elapsed: 2, avg_speed: 500, message: "已完成，仅长度检查" });
    emit("progress", { downloaded: 1, total: 1000, speed: 20, eta: 99, conns: 1, errors: 0 });
  });
  assert.equal(await page.textContent("#pgPct"), "100%");
  assert.equal(await page.textContent("#stBytes"), "1000 B");
  assert.equal(await page.textContent("#stErr"), "3");
  assert.equal(await page.textContent("#stConns"), "0 / 1");
  assert.equal(await page.textContent("#stSpeed"), "0 B/s");
  assert.match(await page.textContent("#pgSub"), /长度检查/);
  await page.fill("#outPath", "D:\\two.bin");
  await page.click("#openBtn");
  assert.equal(await page.evaluate(() => calls[1].args.path), "D:\\one.bin");
  await page.click("#startBtn");
  assert.equal(await page.textContent("#stErr"), "0");
  assert.equal(await page.textContent("#stBytes"), "0 B");
});

test("progress bursts display the last update once per frame, with no synthetic channel rates", async t => {
  const page = await desktop(t);
  await begin(page);
  await page.click('[data-view="lanes"]');
  const changes = await page.evaluate(async () => {
    let paints = 0;
    const observer = new MutationObserver(ms => { paints += ms.length; });
    observer.observe(document.querySelector("#pgPct"), { childList: true });
    emit("started", { filename: "one.bin", size: 200, ranged: true });
    for (let i = 1; i <= 100; i++) {
      emit("progress", { downloaded: i, total: 200, speed: 300, eta: 1, conns: 3, errors: 0 });
    }
    await new Promise(resolve => requestAnimationFrame(resolve));
    observer.disconnect();
    return paints;
  });
  assert.equal(changes, 1);
  assert.equal(await page.textContent("#pgPct"), "50.0%");
  assert.equal(await page.locator("#lanesGrid .active").count(), 3);
  assert.equal(await page.locator(".lane-speed").count(), 0);
});

test("both themes keep full-size metrics visible at minimum, default and wide widths", async t => {
  const page = await desktop(t);
  await begin(page);
  await page.evaluate(() => {
    emit("started", { filename: "one.bin", size: 16e9, ranged: true });
    emit("progress", { downloaded: 8e9, total: 16e9, speed: 12e6, eta: 667, conns: 24, errors: 0 });
  });
  await page.waitForFunction(() => document.querySelector("#pgPct").textContent === "50.0%");
  for (const [width, height] of [[900, 680], [1080, 840], [1440, 900]]) {
    await page.setViewportSize({ width, height });
    for (const theme of ["Dark", "Light"]) {
      await page.click("#theme" + theme + "Btn");
      const clipped = await page.evaluate(() =>
        [...document.querySelectorAll(".metric-value, .metric-label, .app-scroll, .segmented.full")]
          .filter(e => e.scrollWidth > e.clientWidth + 1 || parseFloat(getComputedStyle(e).fontSize) < 13)
          .map(e => e.id || e.className)
      );
      assert.deepEqual(clipped, [], theme + " " + width + ": " + clipped.join(", "));
    }
  }
});

test("a failed event subscription cannot leave an unobservable running transfer", async t => {
  const page = await desktop(t, true);
  assert.equal(await page.isDisabled("#startBtn"), true);
  assert.match(await page.textContent("#log"), /event error/);
});

test("changing source during automatic Start blocks a stale Start and its completion handler", async t => {
  const page = await desktop(t);
  await page.fill("#url", "https://files.invalid/one");
  await page.click("#startBtn");
  await page.fill("#url", "https://files.invalid/two");
  await page.press("#url", "Enter");
  await reply(page, 0, file("one.bin"));
  assert.deepEqual(await page.evaluate(() => calls.map(c => c.name)), ["probe", "probe"]);
  assert.equal(await page.isDisabled("#probeBtn"), true);
  assert.equal(await page.inputValue("#outPath"), "");
  await reply(page, 1, file("two.bin"));
  await page.click("#startBtn");
  assert.deepEqual(await page.evaluate(() => [calls[2].args.url, calls[2].args.outPath]),
    ["https://files.invalid/two", "D:\\Downloads\\two.bin"]);
});

test("the progress indicator has a name and keyboard users can see slider and switch focus", async t => {
  const page = await desktop(t);
  assert.equal(await page.getByRole("progressbar", { name: "下载进度" }).count(), 1);
  await page.focus("#connsNum");
  await page.keyboard.press("Tab");
  assert.equal(await page.evaluate(() => document.activeElement.id), "conns");
  for (const id of ["#conns", "#verify", "#insecure"]) {
    await page.focus(id);
    assert.equal(await page.$eval(id, e => getComputedStyle(e).outlineStyle), "solid");
  }
});

test("failed transfers retain the final retry count and log a shared failure message once", async t => {
  const page = await desktop(t);
  await begin(page);
  await page.evaluate(() => {
    emit("started", { filename: "one.bin", size: 1000, ranged: true });
    emit("progress", { downloaded: 0, total: 1000, speed: 0, eta: 0, conns: 0, errors: 2, state: "failed" });
    emit("finished", { ok: false, cancelled: false, message: "读取中断", errors: ["读取中断"] });
  });
  assert.equal(await page.textContent("#stErr"), "2");
  assert.equal(await page.locator("#log > div", { hasText: "读取中断" }).count(), 1);
  assert.equal(await page.textContent("#engineStatus"), "失败");
  assert.equal(await page.isEnabled("#startBtn"), true);
});

test("cancel acknowledgement waits for engine termination, even with in-flight progress", async t => {
  const page = await desktop(t);
  await begin(page);
  await reply(page, 0, null);
  await page.evaluate(() => {
    emit("started", { filename: "one.bin", size: 1000, ranged: true });
    emit("progress", { downloaded: 250, total: 1000, speed: 250, eta: 3, conns: 1, errors: 0 });
  });
  await page.click("#cancelBtn");
  assert.equal(await page.textContent("#engineStatus"), "正在取消");
  await reply(page, 1, true);
  await page.evaluate(() => emit("progress", {
    downloaded: 300, total: 1000, speed: 250, eta: 2.8, conns: 1, errors: 0, state: "downloading",
  }));
  await page.waitForFunction(() => document.querySelector("#pgPct").textContent === "30.0%");
  assert.equal(await page.textContent("#engineStatus"), "正在取消");
  assert.equal(await page.isDisabled("#cancelBtn"), true);
  assert.equal(await page.isVisible("#startBtn"), false);
  await page.evaluate(() => {
    emit("finished", { ok: false, cancelled: true, message: "已取消，未发布目标文件" });
    emit("progress", { downloaded: 400, total: 1000, speed: 200, eta: 3, conns: 1, errors: 0 });
  });
  assert.equal(await page.textContent("#engineStatus"), "已取消");
  assert.equal(await page.textContent("#pgPct"), "30.0%");
  assert.equal(await page.textContent("#stConns"), "0 / 24");
  assert.equal(await page.textContent("#stSpeed"), "0 B/s");
  await page.click("#startBtn");
  assert.deepEqual(await page.evaluate(() => calls.map(c => c.name)), ["start", "cancel", "start"]);
});

test("unknown total uses indeterminate progress and ends at the decoded size", async t => {
  const page = await desktop(t);
  await page.fill("#url", "https://files.invalid/stream");
  await page.click("#probeBtn");
  await reply(page, 0, { ...file("stream.bin"), size: null, ranged: false });
  assert.equal(await page.textContent("#fiSize"), "大小未知");
  await page.click("#startBtn");
  await page.evaluate(async () => {
    emit("started", { filename: "stream.bin", size: null, ranged: false });
    emit("progress", { downloaded: 300, total: null, speed: 150, eta: 0, conns: 1, errors: 0 });
    await new Promise(resolve => requestAnimationFrame(resolve));
  });
  assert.equal(await page.getAttribute("#progressBar", "aria-valuenow"), null);
  assert.equal(await page.textContent("#pgPct"), "--");
  assert.equal(await page.textContent("#stEta"), "--");
  assert.equal(await page.textContent("#stBytes"), "300 B");
  assert.equal(await page.textContent("#stConns"), "1 / 1");
  await page.evaluate(() => {
    emit("progress", { downloaded: 650, total: 650, speed: 200, eta: 0, conns: 0, errors: 0, state: "finishing" });
    emit("finished", { ok: true, path: "D:\\stream.bin", elapsed: 3, avg_speed: 200, message: "已核对传输结束标记" });
  });
  assert.equal(await page.textContent("#stBytes"), "650 B");
  assert.equal(await page.textContent("#fiSize"), "650 B");
  assert.equal(await page.getAttribute("#progressBar", "aria-valuenow"), "100");
});
