// photoflow 桌面版前端逻辑。
//
// 和 Python 版同样的规矩：
//   - 界面不自己动文件，只拼一条命令行交给 __cli 模式去跑；
//   - 先预演、拿到「清单指纹」之后才允许执行；执行时把指纹带回去，
//     中间目录变了 CLI 会拒绝执行；
//   - 改了任何输入，之前那次预演立刻作废，执行按钮变灰。

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const TITLE = { new: "建批次", ingest: "从卡分发", archive: "归档", doctor: "体检" };

const S = {
  root: "",
  batch: "",
  dirs: {},
  areaNames: {},
  defaultDirs: {},
  configPath: "",
};

// 每个页签最近一次预演时的「输入指纹」和拿到的清单指纹
const previewed = { new: null, ingest: null, archive: null };
const tokens = { new: null, ingest: null, archive: null };

let busy = false;
let activeRun = null;

const $ = (id) => document.getElementById(id);

// ---------------------------------------------------------------- 输入

function currentSig() {
  return JSON.stringify([
    $("root").value.trim(),
    $("batch").value.trim(),
    $("src").value.trim(),
    $("dedupe").checked,
    $("verify").checked,
  ]);
}

function argsFor(name) {
  const batch = $("batch").value.trim();
  if (name === "doctor") return [];

  if (!batch) {
    toast("先去上方「当前批次」填一个，例如 2026-11-26-梧桐山");
    return null;
  }
  if (name === "new" || name === "archive") return [batch];

  if (name === "ingest") {
    const src = $("src").value.trim().replace(/^"|"$/g, "");
    if (!src) {
      toast("先填源目录（相机卡的 DCIM，或者已经拷到本机的目录）");
      return null;
    }
    const args = [src, batch];
    if ($("dedupe").checked) args.push("--dedupe");
    if ($("verify").checked) args.push("--verify");
    return args;
  }
  return null;
}

function invalidate(name) {
  previewed[name] = null;
  tokens[name] = null;
  const btn = document.querySelector(`[data-apply="${name}"]`);
  if (btn) btn.disabled = true;
}

function invalidateAll() {
  ["new", "ingest", "archive"].forEach(invalidate);
}

// ---------------------------------------------------------------- 输出

function appendLine(name, text) {
  const el = $("out-" + name);
  if (!el) return;
  el.textContent += text + "\n";
  // 上万行的时候别把内存吃满：只留最后 20 万字符
  if (el.textContent.length > 200000) {
    el.textContent = el.textContent.slice(-150000);
  }
  el.scrollTop = el.scrollHeight;
}

function setBar(name, pct) {
  const el = $("bar-" + name);
  if (el) el.style.width = Math.max(0, Math.min(100, pct)) + "%";
}

function status(text) {
  $("status").textContent = text;
}

function toast(text) {
  status(text);
  $("settings-hint").textContent = "";
}

function settingsHint(text, kind) {
  const el = $("settings-hint");
  el.textContent = text;
  el.className = "hint-line" + (kind ? " " + kind : "");
}

// ---------------------------------------------------------------- 问题面板

const problems = [];

function isProblemLine(text) {
  const t = text.trimStart();
  return t.startsWith("ERR") || t.startsWith("WARN");
}

function addProblem(run, text, level) {
  const msg = String(text).trim();
  if (!msg) return;
  const lvl = level || (msg.trimStart().startsWith("ERR") ? "err" : "warn");
  problems.unshift({
    time: new Date().toLocaleTimeString(),
    run: run || "界面",
    level: lvl,
    text: msg,
  });
  if (problems.length > 200) problems.pop();
  renderProblems();
}

function renderProblems() {
  const btn = $("error-toggle");
  const list = $("error-list");
  $("error-count").textContent = problems.length;
  btn.hidden = problems.length === 0;
  list.innerHTML = "";
  if (!problems.length) {
    const d = document.createElement("div");
    d.className = "error-empty";
    d.textContent = "还没有记录到错误或警告。";
    list.appendChild(d);
    return;
  }
  for (const p of problems) {
    const item = document.createElement("div");
    item.className = "error-item";
    const meta = document.createElement("div");
    meta.className = "error-meta";
    const tag = document.createElement("span");
    tag.className = "error-tag " + p.level;
    tag.textContent = p.level === "err" ? "ERR" : "WARN";
    const who = document.createElement("span");
    who.textContent = `${TITLE[p.run] || p.run} · ${p.time}`;
    meta.append(tag, who);
    const body = document.createElement("div");
    body.className = "error-text";
    body.textContent = p.text;
    item.append(meta, body);
    list.appendChild(item);
  }
}

function maybeNotify(name, apply, res) {
  const focused = document.hasFocus() && !document.hidden;
  const important = res.cancelled || res.code !== 0;
  if (focused && !important) return;
  let body;
  if (res.cancelled) {
    body = `${TITLE[name] || name} 已取消`;
  } else if (name === "doctor") {
    body = res.code === 0 ? "体检完成" : `体检结束，退出码 ${res.code}`;
  } else if (res.code === 0) {
    body = apply ? `${TITLE[name] || name} 完成` : `${TITLE[name] || name} 预演完成`;
  } else if (res.code === 1) {
    body = "完成，但有失败项";
  } else {
    body = `结束，退出码 ${res.code}`;
  }
  invoke("notify", { title: "photoflow · " + (TITLE[name] || name), body }).catch(() => {});
}

// ---------------------------------------------------------------- 跑命令

async function start(name, apply) {
  if (busy) {
    status("上一个操作还没跑完");
    return;
  }
  if (name !== "doctor" && batchNameParts($("batch").value.trim()).length > 1) {
    status("当前批次名像两段拼接，请先从下拉重新选择");
    return;
  }
  const args = argsFor(name);
  if (args === null) return;

  if (apply) {
    if (previewed[name] !== currentSig() || !tokens[name]) {
      status("输入改过了，或者还没有预演过。请先点「预演」看清清单。");
      return;
    }
    // 必须 await：Tauri 的 dialog 插件把 window.confirm 换成了 async 版本，
    // 不 await 拿到的只是一个 Promise（永远为真），弹窗还没点就已经开跑了。
    const ok = await window.confirm(
      `即将真正执行「${TITLE[name]}」，这会改动照片库里的文件。\n\n` +
      `只执行刚才预演确认过的那份清单；如果这期间目录里多了、少了或者有文件被改动，` +
      `程序会停下来要求重新预演。\n\n确定继续？`
    );
    if (!ok) return;
  }

  const token = apply ? tokens[name] : null;

  // 预演清屏重来；执行接在预演输出后面，保留上下文
  const out = $("out-" + name);
  if (!apply) {
    out.textContent = "> photoflow " + name + " " + args.join(" ") + "\n\n";
  } else {
    out.textContent += "\n> photoflow " + name + " " + args.join(" ") + " --apply\n\n";
  }

  busy = true;
  activeRun = name;
  setBar(name, 0);
  document.querySelectorAll("[data-preview], [data-apply]").forEach((b) => (b.disabled = true));
  $("cancel-run").hidden = false;
  $("cancel-run").disabled = false;
  status("运行中…");

  const req = {
    cmd: name,
    args,
    root: $("root").value.trim(),
    apply,
    expect_plan: token,
  };

  try {
    const res = await invoke("run_command", { req });
    maybeNotify(name, apply, res);
    if (res.cancelled) {
      invalidate(name);
      setBar(name, 0);
      appendLine(name, "\n… 已取消。已完成的复制/移动不会回滚；未完成的临时文件会在下次重跑时清理。");
      status("已取消");
      refreshStatus();
      return;
    }
    if (!apply && name !== "doctor") {
      if (res.code === 0 && res.token) {
        previewed[name] = currentSig();
        tokens[name] = res.token;
        const btn = document.querySelector(`[data-apply="${name}"]`);
        if (btn) btn.disabled = false;
        setBar(name, 100);
        status("预演完成 —— 看清清单后点「执行」");
      } else {
        invalidate(name);
        status(
          res.code === 0
            ? "预演完成，但没有拿到清单指纹，请重试"
            : res.code === 1
              ? "预演结束，有失败项，请看控制台"
              : `预演结束，退出码 ${res.code}`
        );
      }
    } else if (name === "doctor") {
      setBar(name, 100);
      status(res.code === 0 ? "体检完成" : `体检结束，退出码 ${res.code}`);
    } else {
      // 执行过一次之后，指纹就作废了，要重新预演
      invalidate(name);
      status(
        res.code === 0
          ? "完成"
          : res.code === 1
            ? "完成，但有失败项，请看控制台"
            : `结束，退出码 ${res.code}`
      );
    }
    refreshStatus();
    if (name === "new") refreshBatches();
  } catch (e) {
    appendLine(name, "启动失败：" + e);
    addProblem(name, "启动失败：" + e, "err");
    invoke("notify", {
      title: "photoflow · " + (TITLE[name] || name),
      body: "启动失败：" + e,
    }).catch(() => {});
    status("结束");
  } finally {
    busy = false;
    activeRun = null;
    $("cancel-run").hidden = true;
    document.querySelectorAll("[data-preview], [data-apply]").forEach((b) => {
      b.disabled = b.hasAttribute("data-apply");
    });
    // 执行按钮的可用性由 previewed 决定
    ["new", "ingest", "archive"].forEach((n) => {
      const btn = document.querySelector(`[data-apply="${n}"]`);
      if (btn) btn.disabled = !(previewed[n] === currentSig() && tokens[n]);
    });
  }
}

// ---------------------------------------------------------------- 批次与状态

let batchTimer = null;

let batchNames = [];

/// 当前批次的下拉菜单：列出全部批次，不受输入框里已有内容影响。
function renderBatchMenu() {
  const box = $("batch-menu-list");
  box.innerHTML = "";
  if (!batchNames.length) {
    const d = document.createElement("div");
    d.className = "combo-empty";
    d.textContent = $("root").value.trim() ? "（没有批次）" : "（先填照片库根目录）";
    box.appendChild(d);
    return;
  }
  for (const n of batchNames) {
    const b = document.createElement("button");
    b.type = "button";
    b.className = "combo-item";
    b.textContent = n;
    b.title = n;
    b.addEventListener("click", () => {
      $("batch").value = n;
      // 走一遍真正的 input 事件：输入框上的所有联动（状态标签、看板、按钮样式）
      // 都会照常触发。只改 value 不派发事件，下拉选完这些都不会刷新。
      $("batch").dispatchEvent(new Event("input", { bubbles: true }));
    });
    box.appendChild(b);
  }
}

function openBatchMenu() {
  renderBatchMenu();
  $("batch-menu-list").hidden = false;
  // 打开时顺带重读一次：别让刚建好/刚导入的批次因为缓存而看不到
  refreshBatches();
}

function closeBatchMenu() {
  $("batch-menu-list").hidden = true;
}

async function refreshBatches() {
  const root = $("root").value.trim();
  if (!root) {
    batchNames = [];
    renderPreviewBatches([]);
    updateBatchState();
    if (!$("batch-menu-list").hidden) renderBatchMenu();
    return;
  }
  try {
    const names = await invoke("list_batches", { root });
    batchNames = names;
    renderPreviewBatches(names);
    updateBatchState();
    if (!$("batch-menu-list").hidden) renderBatchMenu();
  } catch (e) {
    status("读批次失败：" + e);
    batchNames = [];
    renderPreviewBatches([]);
    updateBatchState();
    if (!$("batch-menu-list").hidden) renderBatchMenu();
  }
}

function updateRootHint() {
  const root = $("root").value.trim();
  const el = $("root-hint");
  if (!root) {
    el.textContent = "";
    el.className = "hint";
    return;
  }
  el.textContent = " · 检查中…";
  el.className = "hint";
}

/// 顶部实时显示根目录是否可用：不存在 / 不是目录 / 缺 RAW / 可用。
async function refreshRootStatus() {
  const root = $("root").value.trim();
  const el = $("root-hint");
  if (!root) {
    el.textContent = "";
    el.className = "hint";
    return;
  }
  try {
    const s = await invoke("root_status", { root });
    el.textContent = s.message ? " · " + s.message : "";
    el.className =
      "hint " +
      (s.state === "ok" ? "ok" : s.state === "no_raw" ? "warn" : s.state === "empty" ? "" : "err");
  } catch (e) {
    el.textContent = " · 检查失败：" + e;
    el.className = "hint err";
  }
}

/// 一个名字里出现多段 `YYYY-M-D-`，说明是两个批次名被拼在一起了。
function batchNameParts(name) {
  const s = (name || "").trim();
  if (!s) return [];
  const re = /\d{4}-\d{1,2}-\d{1,2}-/g;
  const starts = [];
  let m;
  while ((m = re.exec(s)) !== null) {
    starts.push(m.index);
    if (starts.length > 10) break;
  }
  if (starts.length < 2) return [s];
  const parts = [];
  for (let i = 0; i < starts.length; i++) {
    parts.push(s.slice(starts[i], i + 1 < starts.length ? starts[i + 1] : s.length));
  }
  return parts;
}

let batchWarningActive = false;
let batchSaveTimer = null;

function showBatchWarning(parts, cleared = false) {
  batchWarningActive = true;
  const chip = $("batch-state");
  chip.hidden = false;
  chip.textContent = cleared ? "名字像两段拼接，请重选" : "名字像两段拼接";
  chip.className = "state-chip err";
  chip.title = "可能是：" + parts.join(" / ") + "，请从下拉重新选择一个";
  status(
    cleared
      ? `检测到保存的批次名像两段拼接（${parts.join(" / ")}），已清空，请从下拉重新选择`
      : `批次名像两段拼接（${parts.join(" / ")}），请只保留一个；这个值不会被执行或保存`
  );
}

function persistBatch() {
  clearTimeout(batchSaveTimer);
  batchSaveTimer = setTimeout(async () => {
    const v = $("batch").value.trim();
    // 拼接出来的坏值不落盘，免得下次打开又恢复
    if (batchNameParts(v).length > 1) return;
    try {
      await invoke("set_batch", { batch: v });
    } catch (e) {
      status("保存当前批次失败：" + e);
    }
  }, 600);
}

/// 当前批次是否存在，决定「新建…」按钮和标签的样式。
function updateBatchState() {
  const name = $("batch").value.trim();
  const chip = $("batch-state");
  const btn = $("new-batch-open");
  const parts = batchNameParts(name);
  if (parts.length > 1) {
    showBatchWarning(parts);
    return;
  }
  if (!name) {
    if (batchWarningActive) return;
    chip.hidden = true;
    btn.classList.remove("needs-create");
    $("new-pop-title").textContent = "建一个批次";
    $("new-pop-note").textContent =
      "批次名用上方「当前批次」，格式 YYYY-MM-DD-地点。这里按这个名字一次建好 RAW、原图、成品、归档四个同名目录。";
    return;
  }
  const exists = batchNames.includes(name);
  chip.hidden = false;
  chip.textContent = exists ? "已存在" : "未创建";
  chip.className = "state-chip " + (exists ? "ok" : "warn");
  btn.classList.toggle("needs-create", !exists);
  $("new-pop-title").textContent = exists ? "批次已存在" : "新建批次";
  $("new-pop-note").textContent = exists
    ? "这个批次的目录已经存在；执行只会补齐缺失的目录，不会覆盖或移动任何文件。"
    : "这个批次还没有目录，预演后执行即可建齐 RAW、原图、成品、归档四个目录。";
}

function openNewPop() {
  updateBatchState();
  $("new-pop").hidden = false;
}

function closeNewPop() {
  $("new-pop").hidden = true;
}

function onInputsChanged() {
  invalidateAll();
  updateBatchLabels();
}

function updateBatchLabels() {
  const b = $("batch").value.trim() || "（还没填）";
  $("new-batch").textContent = b;
  $("arc-batch").textContent = b;
}

// ---------------------------------------------------------------- 设置页

async function saveSettings() {
  if (batchNameParts($("batch").value.trim()).length > 1) {
    settingsHint("当前批次名像两段拼接，请先改成一个完整的批次名再保存。", "err");
    return;
  }
  const dirs = {
    raw: $("dir-raw").value.trim(),
    jpg: $("dir-jpg").value.trim(),
    ed: $("dir-ed").value.trim(),
    arc: $("dir-arc").value.trim(),
    vid: $("dir-vid").value.trim(),
  };
  try {
    await invoke("save_settings", {
      root: $("root").value.trim(),
      batch: $("batch").value.trim(),
      dirs,
      strict: $("strict-mode").checked,
    });
    settingsHint("已保存。", "ok");
    status("目录设置已保存");
    invalidateAll();
    refreshBatches();
    refreshRootStatus();
    refreshStatus();
  } catch (e) {
    settingsHint(String(e), "err");
  }
}

function resetDirs() {
  $("dir-raw").value = S.defaultDirs.raw || "04_RAW原图";
  $("dir-jpg").value = S.defaultDirs.jpg || "05_JPG图";
  $("dir-ed").value = S.defaultDirs.ed || "03_缓存-调色ed";
  $("dir-arc").value = S.defaultDirs.arc || "99_图库/原图JPG归档";
  $("dir-vid").value = S.defaultDirs.vid || "02-视频";
  settingsHint("已恢复默认值，点「保存」才会生效。", "");
}

async function openConfigDir() {
  const p = S.configPath || "";
  const dir = p.replace(/[\\/][^\\/]*$/, "");
  try {
    await invoke("open_path", { path: dir || p });
  } catch (e) {
    settingsHint("打不开：" + e, "err");
  }
}

// ---------------------------------------------------------------- 批次预览

const PREVIEW = { batch: "", view: null, filter: "all", loading: false, mode: "list", selected: null };

const PREVIEW_DIRS = [
  { key: "raw", label: "RAW 目录", short: "RAW" },
  { key: "jpg", label: "原图目录", short: "原图" },
  { key: "ed", label: "成品目录", short: "成品" },
  { key: "arc", label: "归档目录", short: "归档" },
  { key: "vid", label: "视频目录", short: "视频" },
];

/// 每个目录最多渲染多少行。后端已经按 2000 条截断，这里再收一道，
/// 免得一个几千张的批次往 DOM 里塞几万个节点把界面拖住。
const PREVIEW_RENDER_MAX = 500;

function fmtSize(n) {
  if (!n) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let v = n;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i += 1;
  }
  return (i === 0 ? v : v.toFixed(v >= 10 ? 0 : 1)) + " " + units[i];
}

function dirOfPath(p) {
  const i = Math.max(p.lastIndexOf("\\"), p.lastIndexOf("/"));
  return i > 0 ? p.slice(0, i) : p;
}

function renderPreviewBatches(names) {
  const box = $("preview-batches");
  const scrollTop = box.scrollTop;
  box.innerHTML = "";
  if (!names.length) {
    const d = document.createElement("div");
    d.className = "preview-empty";
    d.textContent = $("root").value.trim() ? "（这个库里还没有批次）" : "（先填照片库根目录）";
    box.appendChild(d);
    return;
  }
  for (const n of names) {
    const b = document.createElement("button");
    b.type = "button";
    b.className = "preview-batch" + (n === PREVIEW.batch ? " active" : "");
    b.textContent = n;
    b.title = n;
    b.addEventListener("click", () => loadPreview(n));
    box.appendChild(b);
  }
  box.scrollTop = scrollTop;
}

function clearPreview() {
  PREVIEW.batch = "";
  PREVIEW.view = null;
  PREVIEW.filter = "all";
  clearQueuedThumbs();
  clearSelection();
  $("preview-title").textContent = "还没选批次";
  $("preview-filter").innerHTML = "";
  const list = $("preview-list");
  list.innerHTML = "";
  const d = document.createElement("div");
  d.className = "preview-empty";
  d.textContent = "在左边选一个批次。";
  list.appendChild(d);
}

async function loadPreview(name, quiet = false) {
  const root = $("root").value.trim();
  if (!root) {
    if (!quiet) status("先填照片库根目录");
    return;
  }
  // 自动刷新时不和正在进行的读取抢；手动选择永远以最后一次为准
  if (quiet && PREVIEW.loading) return;
  PREVIEW.loading = true;
  PREVIEW.batch = name;
  if (!quiet) {
    document
      .querySelectorAll(".preview-batch")
      .forEach((b) => b.classList.toggle("active", b.textContent === name));
    $("preview-title").textContent = name + " · 读取中…";
  }
  try {
    const view = await invoke("list_batch", { root, batch: name });
    if (PREVIEW.batch !== name) return;
    PREVIEW.view = view;
    if (!quiet) PREVIEW.filter = "all";
    renderPreview();
  } catch (e) {
    if (!quiet) {
      PREVIEW.view = null;
      $("preview-title").textContent = name;
      $("preview-filter").innerHTML = "";
      const list = $("preview-list");
      list.innerHTML = "";
      const d = document.createElement("div");
      d.className = "preview-empty";
      d.textContent = "读取失败：" + e;
      list.appendChild(d);
    }
  } finally {
    PREVIEW.loading = false;
  }
}

const thumbCache = new Map();
const thumbFailed = new Set();
const thumbPending = new Set();
const thumbVisible = new Set();
const thumbQueue = [];
let thumbActive = 0;
/// 只加载当前可见区域上下各 160px 内的缩略图，绝不一次铺满整个列表。
const THUMB_MARGIN = 160;
/// 同时最多开 4 个缩略图子进程；每张完成就立刻显示，不等一整批。
const THUMB_CONCURRENCY = 4;
let thumbRaf = 0;

function assetUrl(p) {
  const convert = window.__TAURI__ && window.__TAURI__.core && window.__TAURI__.core.convertFileSrc;
  return convert ? convert(p) : p;
}

function showThumb(box, url) {
  box.innerHTML = "";
  const img = document.createElement("img");
  img.src = url;
  img.alt = "";
  img.loading = "lazy";
  img.addEventListener("error", () => showThumbFallback(box), { once: true });
  box.appendChild(img);
}

function showThumbFallback(box) {
  box.innerHTML = "";
  const s = document.createElement("span");
  s.className = "thumb-fallback";
  s.textContent = "无缩略图";
  box.appendChild(s);
}

/// 已缓存的直接显示；没缓存/没失败的保持空占位，等滚动窗口轮到它。
function hydrateThumb(box, path) {
  if (thumbCache.has(path)) showThumb(box, thumbCache.get(path));
  else if (thumbFailed.has(path)) showThumbFallback(box);
}

function scheduleThumbWindow() {
  if (thumbRaf) return;
  thumbRaf = requestAnimationFrame(() => {
    thumbRaf = 0;
    updateThumbWindow();
  });
}

function thumbBoxesFor(path) {
  return Array.from(document.querySelectorAll(".thumb-box")).filter(
    (b) => b.dataset.path === path
  );
}

function clearQueuedThumbs() {
  for (const p of thumbQueue) thumbPending.delete(p);
  thumbQueue.length = 0;
  thumbVisible.clear();
}

function pruneThumbQueue() {
  for (let i = thumbQueue.length - 1; i >= 0; i--) {
    if (!thumbVisible.has(thumbQueue[i])) {
      thumbPending.delete(thumbQueue[i]);
      thumbQueue.splice(i, 1);
    }
  }
}

function updateThumbWindow() {
  const list = $("preview-list");
  if (!list || PREVIEW.mode !== "grid" || list.clientHeight === 0 || list.offsetParent === null) {
    thumbVisible.clear();
    pruneThumbQueue();
    return;
  }
  const lr = list.getBoundingClientRect();
  const top = lr.top - THUMB_MARGIN;
  const bottom = lr.bottom + THUMB_MARGIN;
  thumbVisible.clear();
  const need = [];
  for (const box of document.querySelectorAll(".thumb-box")) {
    if (!box.isConnected) continue;
    const path = box.dataset.path;
    const r = box.getBoundingClientRect();
    if (r.bottom < top || r.top > bottom) continue;
    thumbVisible.add(path);
    if (thumbCache.has(path)) {
      showThumb(box, thumbCache.get(path));
      continue;
    }
    if (thumbFailed.has(path)) {
      showThumbFallback(box);
      continue;
    }
    if (!thumbPending.has(path)) need.push(path);
  }
  for (const p of need) {
    thumbPending.add(p);
    thumbQueue.push(p);
  }
  pumpThumbs();
}

function pumpThumbs() {
  while (thumbActive < THUMB_CONCURRENCY && thumbQueue.length) {
    const path = thumbQueue.shift();
    if (!thumbVisible.has(path)) {
      thumbPending.delete(path);
      continue;
    }
    thumbActive += 1;
    loadOneThumb(path);
  }
}

function markThumbFailed(path) {
  thumbFailed.add(path);
  thumbBoxesFor(path).forEach(showThumbFallback);
}

function loadOneThumb(path) {
  invoke("thumbnails", { paths: [path], size: 200 })
    .then((list) => {
      const item = list && list[0];
      if (!item || !item.cache) {
        markThumbFailed(path);
        return;
      }
      const url = assetUrl(item.cache);
      thumbCache.set(path, url);
      thumbBoxesFor(path).forEach((b) => showThumb(b, url));
    })
    .catch(() => {
      // 子进程整体崩溃/启动失败：只影响这一张，GUI 不受影响
      markThumbFailed(path);
    })
    .finally(() => {
      thumbActive -= 1;
      thumbPending.delete(path);
      pumpThumbs();
    });
}

function selectFile(f, tag, el) {
  PREVIEW.selected = { ...f, tag };
  document
    .querySelectorAll(".file-row.selected, .thumb-card.selected")
    .forEach((x) => x.classList.remove("selected"));
  if (el) el.classList.add("selected");
  $("pd-name").textContent = f.name;
  $("pd-meta").textContent =
    fmtSize(f.size) + (f.date ? " · " + f.date : "") + " · " + tag;
  $("pd-path").textContent = f.path;
  $("pd-path").title = f.path;
  $("preview-detail").hidden = false;
}

function clearSelection() {
  PREVIEW.selected = null;
  document
    .querySelectorAll(".file-row.selected, .thumb-card.selected")
    .forEach((x) => x.classList.remove("selected"));
  $("preview-detail").hidden = true;
}

async function openFile(path) {
  try {
    await invoke("open_path", { path });
  } catch (e) {
    status("打不开：" + e);
  }
}

async function openSelectedFile() {
  if (PREVIEW.selected) await openFile(PREVIEW.selected.path);
}

async function revealSelectedFile() {
  if (!PREVIEW.selected) return;
  try {
    await invoke("reveal_path", { path: PREVIEW.selected.path });
  } catch (e) {
    status("打不开：" + e);
  }
}

async function copySelectedPath() {
  if (!PREVIEW.selected) return;
  const text = PREVIEW.selected.path;
  try {
    await navigator.clipboard.writeText(text);
  } catch {
    const ta = document.createElement("textarea");
    ta.value = text;
    document.body.appendChild(ta);
    ta.select();
    document.execCommand("copy");
    ta.remove();
  }
  status("已复制路径");
}

function appendFileRow(list, tag, f, selectedPath) {
  const row = document.createElement("div");
  row.className = "file-row";
  row.title = f.path + "\n双击打开文件";
  if (selectedPath && f.path === selectedPath) row.classList.add("selected");

  const t = document.createElement("span");
  t.className = "file-tag";
  t.textContent = f.kind === "video" ? "视频" : tag;

  const nm = document.createElement("span");
  nm.className = "file-name";
  nm.textContent = f.name;

  const meta = document.createElement("span");
  meta.className = "file-meta";
  meta.textContent = fmtSize(f.size) + (f.date ? " · " + f.date : "");

  row.append(t, nm, meta);
  row.addEventListener("click", () => selectFile(f, tag, row));
  row.addEventListener("dblclick", () => openFile(f.path));
  list.appendChild(row);
}

function appendThumbCard(list, tag, f, selectedPath) {
  const card = document.createElement("div");
  card.className = "thumb-card";
  card.title = f.path + "\n双击打开文件";
  if (selectedPath && f.path === selectedPath) card.classList.add("selected");

  const box = document.createElement("div");
  box.className = "thumb-box";
  box.dataset.path = f.path;

  const nm = document.createElement("div");
  nm.className = "thumb-name";
  nm.textContent = f.name;
  const meta = document.createElement("div");
  meta.className = "thumb-meta";
  meta.textContent =
    (f.kind === "video" ? "视频 · " : tag + " · ") +
    fmtSize(f.size) +
    (f.date ? " · " + f.date : "");

  card.append(box, nm, meta);
  card.addEventListener("click", () => selectFile(f, tag, card));
  card.addEventListener("dblclick", () => openFile(f.path));
  list.appendChild(card);
}

function renderPreview() {
  const v = PREVIEW.view;
  const chips = $("preview-filter");
  const list = $("preview-list");
  const scrollTop = list.scrollTop;
  clearQueuedThumbs();
  const selectedPath = PREVIEW.selected ? PREVIEW.selected.path : null;
  chips.innerHTML = "";
  list.innerHTML = "";
  if (!v) {
    clearSelection();
    return;
  }

  const counts = {};
  let all = 0;
  for (const d of PREVIEW_DIRS) {
    counts[d.key] = v[d.key].total;
    all += v[d.key].total;
  }

  const addChip = (key, label) => {
    const b = document.createElement("button");
    b.type = "button";
    b.className = "chip" + (PREVIEW.filter === key ? " active" : "");
    b.textContent = label;
    b.addEventListener("click", () => {
      PREVIEW.filter = key;
      renderPreview();
    });
    chips.appendChild(b);
  };
  addChip("all", "全部 " + all);
  for (const d of PREVIEW_DIRS) addChip(d.key, d.short + " " + counts[d.key]);

  $("preview-title").textContent = v.batch;
  let selectedStillThere = false;

  for (const d of PREVIEW_DIRS) {
    if (PREVIEW.filter !== "all" && PREVIEW.filter !== d.key) continue;
    const dv = v[d.key];

    const head = document.createElement("div");
    head.className = "preview-group";
    const b = document.createElement("b");
    b.textContent = d.label;
    const n = document.createElement("span");
    n.textContent = dv.total ? dv.total + " 个文件" : "（空）";
    head.append(b, n);
    if (dv.truncated) {
      const cut = document.createElement("span");
      cut.className = "cut";
      cut.textContent = "仅显示前 " + dv.files.length + " 个，共 " + dv.total + " 个";
      head.appendChild(cut);
    }
    list.appendChild(head);

    if (!dv.files.length) continue;
    const rows = dv.files.slice(0, PREVIEW_RENDER_MAX);
    const container = document.createElement("div");
    if (PREVIEW.mode === "grid") container.className = "preview-grid";
    for (const f of rows) {
      if (PREVIEW.mode === "grid") appendThumbCard(container, d.short, f, selectedPath);
      else appendFileRow(container, d.short, f, selectedPath);
      if (selectedPath && f.path === selectedPath) selectedStillThere = true;
    }
    list.appendChild(container);
    if (PREVIEW.mode === "grid") {
      container
        .querySelectorAll(".thumb-box")
        .forEach((box) => hydrateThumb(box, box.dataset.path));
      scheduleThumbWindow();
    }
    if (dv.files.length > rows.length) {
      const more = document.createElement("div");
      more.className = "preview-empty";
      more.textContent =
        "只渲染前 " + rows.length + " 行，共 " + dv.total + " 个；可以先清理目录或看别的目录。";
      list.appendChild(more);
    }
  }
  if (selectedPath && !selectedStillThere) clearSelection();
  list.scrollTop = scrollTop;
}

function setPreviewMode(mode) {
  PREVIEW.mode = mode;
  $("preview-mode-list").classList.toggle("active", mode === "list");
  $("preview-mode-grid").classList.toggle("active", mode === "grid");
  renderPreview();
}

// ---------------------------------------------------------------- 批次看板

let statusTimer = null;

function setStat(key, n, bytes) {
  $("stat-" + key).textContent = n;
  if (bytes !== undefined) {
    const sub = $("stat-" + key + "-sub");
    if (sub) sub.textContent = fmtSize(bytes);
  }
}

function resetStatus() {
  for (const k of ["jpg", "ed", "arc", "pending", "raw", "vid"]) {
    $("stat-" + k).textContent = "—";
  }
  for (const k of ["jpg", "ed", "arc", "raw"]) {
    $("stat-" + k + "-sub").textContent = "";
  }
  $("stat-pending-card").classList.remove("warn");
}

async function refreshStatus() {
  const root = $("root").value.trim();
  const batch = $("batch").value.trim();
  $("status-batch").textContent = batch || "（还没填）";
  if (!root || !batch) {
    resetStatus();
    $("status-note").textContent = "先在上方填照片库根目录和批次。";
    return;
  }
  try {
    const s = await invoke("batch_status", { root, batch });
    setStat("jpg", s.jpg, s.jpg_bytes);
    setStat("ed", s.ed, s.ed_bytes);
    setStat("arc", s.arc, s.arc_bytes);
    setStat("pending", s.pending);
    setStat("raw", s.raw, s.raw_bytes);
    setStat("vid", s.vid);
    $("stat-pending-card").classList.toggle("warn", s.pending > 0);

    const parts = [];
    if (s.jpg === 0 && s.raw === 0 && s.ed === 0 && s.arc === 0) {
      parts.push("这个批次还没有文件。下一步：到「从卡分发」把卡里的照片导进来。");
    } else if (s.ed === 0) {
      parts.push("下一步：选片修图，导出成品（文件名加 -ed）到成品目录，然后到「归档」页签。");
    } else if (s.pending > 0) {
      parts.push(`下一步：到「归档」页签归档，还有 ${s.pending} 张已修未归档。`);
    } else {
      parts.push("已修照片的原图都已归档。");
    }
    if (s.unedited > 0) parts.push(`原图目录还有 ${s.unedited} 张未修，继续在相册里可见。`);
    if (s.jpg === 0 && s.raw > 0) parts.push("只有 RAW、没有原图：相册时间线看的是原图目录。");
    if (s.ed_other > 0) parts.push(`成品目录另有 ${s.ed_other} 个认不出的文件，见「体检」。`);
    $("status-note").textContent = parts.join(" ");
  } catch (e) {
    resetStatus();
    $("status-note").textContent = "读取失败：" + e;
  }
}

function scheduleStatus() {
  clearTimeout(statusTimer);
  statusTimer = setTimeout(refreshStatus, 400);
}

function activeTab() {
  const t = document.querySelector(".tab.active");
  return t ? t.dataset.tab : "";
}

/// 自动检测：批次列表/当前看板/正在看的预览，都定期重读一次。
async function autoRefresh() {
  // 命令正在跑的时候别去抢磁盘；跑完会由完成回调刷新
  if (document.hidden || busy) return;
  await refreshBatches();
  const tab = activeTab();
  if (tab === "status") {
    await refreshStatus();
  } else if (tab === "preview" && PREVIEW.batch) {
    await loadPreview(PREVIEW.batch, true);
  }
}

// ---------------------------------------------------------------- 启动

async function boot() {
  // 子进程输出 → 控制台
  await listen("pf-line", (ev) => {
    if (activeRun) appendLine(activeRun, ev.payload);
    if (isProblemLine(ev.payload)) addProblem(activeRun || "输出", ev.payload);
  });
  await listen("pf-progress", (ev) => {
    const { done, total, label, unit } = ev.payload;
    if (!activeRun) return;
    const pct = total > 0 ? (done / total) * 100 : 0;
    setBar(activeRun, pct);
    const amount =
      unit === "B" ? `${fmtSize(done)} / ${fmtSize(total)}` : `${done}/${total}`;
    status(`${label} ${amount}（${Math.round(pct)}%）`);
  });

  // 页签切换
  document.querySelectorAll(".tab").forEach((tab) => {
    tab.addEventListener("click", () => {
      document.querySelectorAll(".tab").forEach((t) => t.classList.remove("active"));
      document.querySelectorAll(".panel").forEach((p) => p.classList.remove("active"));
      tab.classList.add("active");
      $("panel-" + tab.dataset.tab).classList.add("active");
      const name = tab.dataset.tab;
      if (name === "status") refreshStatus();
      if (name === "preview") {
        refreshBatches();
        if (PREVIEW.batch) loadPreview(PREVIEW.batch, true);
        scheduleThumbWindow();
      }
    });
  });

  // 按钮
  document.querySelectorAll("[data-preview]").forEach((b) => {
    b.addEventListener("click", () => start(b.dataset.preview, false));
  });
  document.querySelectorAll("[data-apply]").forEach((b) => {
    b.addEventListener("click", () => start(b.dataset.apply, true));
  });

  // 顶部输入
  $("root").addEventListener("input", () => {
    onInputsChanged();
    updateRootHint();
    clearPreview();
    closeBatchMenu();
    scheduleStatus();
    clearTimeout(batchTimer);
    batchTimer = setTimeout(() => {
      refreshBatches();
      refreshRootStatus();
    }, 500);
  });
  $("batch").addEventListener("input", () => {
    batchWarningActive = false;
    closeBatchMenu();
    onInputsChanged();
    updateBatchState();
    scheduleStatus();
    persistBatch();
  });
  // 聚焦时全选：避免在旧批次名后面接着输入，变成两个名字拼在一起
  $("batch").addEventListener("focus", () => $("batch").select());
  $("src").addEventListener("input", onInputsChanged);
  $("dedupe").addEventListener("change", onInputsChanged);
  $("verify").addEventListener("change", onInputsChanged);
  $("new-batch-open").addEventListener("click", (ev) => {
    ev.stopPropagation();
    if ($("new-pop").hidden) openNewPop();
    else closeNewPop();
  });
  $("new-close").addEventListener("click", closeNewPop);
  $("new-pop").addEventListener("click", (ev) => ev.stopPropagation());
  $("preview-list").addEventListener("scroll", scheduleThumbWindow, { passive: true });
  window.addEventListener("resize", scheduleThumbWindow);
  $("preview-mode-list").addEventListener("click", () => setPreviewMode("list"));
  $("preview-mode-grid").addEventListener("click", () => setPreviewMode("grid"));
  $("pd-open").addEventListener("click", openSelectedFile);
  $("pd-reveal").addEventListener("click", revealSelectedFile);
  $("pd-copy").addEventListener("click", copySelectedPath);
  $("cancel-run").addEventListener("click", async () => {
    $("cancel-run").disabled = true;
    status("正在取消…");
    try {
      const ok = await invoke("cancel_run");
      if (!ok) status("没有正在运行的任务");
    } catch (e) {
      status("取消失败：" + e);
    }
  });
  $("error-toggle").addEventListener("click", () => {
    $("error-panel").hidden = !$("error-panel").hidden;
  });
  $("error-close").addEventListener("click", () => {
    $("error-panel").hidden = true;
  });
  $("error-clear").addEventListener("click", () => {
    problems.length = 0;
    renderProblems();
  });
  document.addEventListener("click", closeNewPop);
  document.addEventListener("keydown", (ev) => {
    if (ev.key === "Escape") {
      closeNewPop();
      $("error-panel").hidden = true;
    }
    if (
      ev.key === "Enter" &&
      activeTab() === "preview" &&
      PREVIEW.selected &&
      !["INPUT", "TEXTAREA", "SELECT", "BUTTON"].includes(ev.target.tagName)
    ) {
      ev.preventDefault();
      openSelectedFile();
    }
  });
  $("batch-menu").addEventListener("click", (ev) => {
    ev.stopPropagation();
    if ($("batch-menu-list").hidden) openBatchMenu();
    else closeBatchMenu();
  });
  $("batch-menu-list").addEventListener("click", (ev) => ev.stopPropagation());
  document.addEventListener("click", closeBatchMenu);
  // 程序自动检测：窗口回到前台、以及每 15 秒检查一次；隐藏时不跑
  window.addEventListener("focus", autoRefresh);
  document.addEventListener("visibilitychange", () => {
    if (!document.hidden) autoRefresh();
  });
  setInterval(autoRefresh, 15000);
  document.addEventListener("keydown", (ev) => {
    if (ev.key === "Escape") closeBatchMenu();
  });

  // 浏览 / 打开
  $("pick-root").addEventListener("click", async () => {
    const p = await invoke("pick_directory", { title: "选择照片库根目录" });
    if (p) {
      $("root").value = p;
      onInputsChanged();
      refreshBatches();
      refreshRootStatus();
    }
  });
  $("open-root").addEventListener("click", async () => {
    const p = $("root").value.trim();
    if (!p) return;
    try {
      await invoke("open_path", { path: p });
    } catch (e) {
      status("打不开：" + e);
    }
  });
  $("pick-src").addEventListener("click", async () => {
    const p = await invoke("pick_directory", { title: "选择相机存储卡或已拷到本机的目录" });
    if (p) {
      $("src").value = p;
      onInputsChanged();
    }
  });

  // 设置页
  $("save-settings").addEventListener("click", saveSettings);
  $("reset-dirs").addEventListener("click", resetDirs);
  $("open-config").addEventListener("click", openConfigDir);

  // 载入状态
  const st = await invoke("get_state");
  S.root = st.root;
  S.batch = st.batch;
  S.dirs = st.dirs;
  S.areaNames = st.area_names;
  S.defaultDirs = st.default_dirs;
  S.configPath = st.config_path;

  $("root").value = st.root || "";
  const savedBatch = st.batch || "";
  const savedParts = batchNameParts(savedBatch);
  if (savedParts.length > 1) {
    $("batch").value = "";
    showBatchWarning(savedParts, true);
    // 顺手把配置里的坏值清掉，下次打开不再出现
    invoke("set_batch", { batch: "" }).catch(() => {});
  } else {
    $("batch").value = savedBatch;
  }
  $("dir-raw").value = st.dirs.raw || "";
  $("dir-jpg").value = st.dirs.jpg || "";
  $("dir-ed").value = st.dirs.ed || "";
  $("dir-arc").value = st.dirs.arc || "";
  $("dir-vid").value = st.dirs.vid || "";
  $("strict-mode").checked = !!st.strict;
  $("config-path").textContent = "配置文件：" + st.config_path;
  if (st.config_error) {
    settingsHint(st.config_error + "（已拒绝覆盖，请先修好或删掉配置文件）", "err");
    addProblem("配置", st.config_error, "err");
  }

  updateBatchLabels();
  updateRootHint();
  await refreshBatches();
  await refreshRootStatus();
  const b0 = $("batch").value.trim();
  if (b0 && $("root").value.trim()) {
    await loadPreview(b0);
  }
  await refreshStatus();
  renderProblems();
  status(
    batchWarningActive
      ? "请从下拉重新选择批次（原保存值像两段拼接）"
      : "就绪"
  );
}

boot().catch((e) => {
  status("界面初始化失败：" + e);
});
