const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);
const MAX_ROWS = 80;

let snap = null;
/** 账号里自己的声音，启动和保存 key 后读取 */
let ownVoices = [];
let mode = "auto";
let vocab = [];
let vocabOpen = false;
const acctOpen = {};
let previewing = false;
let adding = false;
let toastTimer = 0;
// 第几次开始。句子编号每次从 1 起；换设置重启时上一次的事件可能晚到，只认这一次的
let run = 0;
const rows = new Map();
let lostCount = 0;
let lastProblem = "";

// 窗口高度分三档，和 style.css 里的两个高度保持一致：
// compact 是紧凑布局（小录音按钮，电平条嵌在输入框里），single 是只剩一行
const compact = matchMedia("(max-height: 339px)");
const single = matchMedia("(max-height: 85px)");

if (/Mac/.test(navigator.platform)) document.body.classList.add("mac");
// 区分键盘和鼠标操作，下拉框的焦点环只给键盘用户看
document.addEventListener("keydown", (e) => { if (e.key === "Tab") document.body.classList.add("kbd"); });
document.addEventListener("mousedown", () => document.body.classList.remove("kbd"));

// ---------------------------------------------------------------- 错误

function showError(msg) {
  $("error").textContent = msg || "";
  $("error").hidden = !msg;
  $("error").title = msg || "";
}
$("error").addEventListener("click", () => showError(""));

async function call(cmd, args) {
  try {
    return await invoke(cmd, args);
  } catch (e) {
    showError(String(e));
    throw e;
  }
}

// ---------------------------------------------------------------- 设置

function setValue(el, v) {
  if (document.activeElement !== el) el.value = v;
}

function fillDevices(sel, list, value, first) {
  if (document.activeElement === sel) return; // 用户正在选
  sel.replaceChildren(new Option(first, ""));
  for (const d of list) sel.add(new Option(d.name, d.id));
  if (value && !list.some((d) => d.id === value)) sel.add(new Option("已断开的设备", value));
  sel.value = value;
}

const addedVoices = (s) => s.settings.added_voices[s.settings.tts_provider] ?? [];

function render(s) {
  snap = s;
  const st = s.settings;
  fillDevices($("input"), s.inputs, st.input, "系统默认");
  fillDevices($("output"), s.outputs, st.output, "系统默认");
  fillDevices($("monitor"), s.outputs, st.monitor, "不监听");
  setValue($("monitor_volume"), Math.round(st.monitor_volume * 100));
  $("monitor_volume").hidden = !st.monitor;
  $("echo-box").hidden = !st.monitor;
  $("echo_gate").checked = st.echo_gate;

  mode = st.mode === "ptt" ? "ptt" : "auto";
  for (const b of document.querySelectorAll("#mode button")) b.setAttribute("aria-pressed", String(b.dataset.mode === mode));
  $("gate-box").hidden = mode !== "auto";
  $("max-box").hidden = mode !== "auto";
  $("ptt-box").hidden = mode !== "ptt";
  setValue($("gate"), st.gate_ms);
  setValue($("max_s"), st.max_s);
  setValue($("ptt_key"), st.ptt_key);
  $("ptt_key").classList.toggle("bad", !!s.hotkey_error);
  setValue($("say_key"), st.say_key);
  $("say_key").classList.toggle("bad", !!s.say_hotkey_error);
  $("say_key_clear").hidden = !st.say_key;

  fillVoices($("voice"), s.voices, (v) => `${v.name} · ${v.desc}`, s.voice.voice);
  fillVoices($("voice-quick"), s.voices, (v) => v.name, s.voice.voice);
  fitSelect($("voice-quick"));

  renderAdded(s);

  $("listen").hidden = !st.monitor;
  $("listen").setAttribute("aria-pressed", String(!st.monitor_muted));
  $("listen").title = st.monitor_muted ? "监听已关" : "监听中";
  $("pin").setAttribute("aria-pressed", String(st.always_on_top));
  $("pin").title = st.always_on_top ? "取消置顶" : "窗口置顶";
  $("model").replaceChildren(...s.models.map((m) => new Option(m, m)));
  $("model").value = s.voice.model;
  if (!$("chips").contains(document.activeElement)) {
    vocab = [...st.vocabulary];
    drawChips();
  }
  setValue($("proxy"), st.proxy);

  renderProvider("stt", s);
  renderProvider("tts", s);
  renderAccounts(s);
  const ta = authView(s, st.tts_provider);
  $("preview").disabled = previewing || !ta.ready;
  $("preview").title = ta.ready ? "" : ta.need;

  const missing = missingAuth(s);
  $("setup-text").textContent = missing.map((a) => a.used.map((u) => USE[u]).join("和") + a.need).join("，");
  $("setup").hidden = !missing.length;

  $("overlay").value = s.overlay_url || "";
  $("overlay").classList.toggle("bad", !!s.overlay_error);
  setValue($("port"), st.overlay_port);
  $("version").textContent = s.version ? `SayTTS v${s.version}` : "";

  setRunning(s.running || s.want);
  $("badge").hidden = !(missing.length || s.hotkey_error || s.say_hotkey_error || s.overlay_error);
  if (s.overlay_error) $("advanced").open = true;
  // 同一个问题只弹一次，用户点掉后刷新不再弹出来
  const problem = s.hotkey_error || s.say_hotkey_error || s.overlay_error || (s.want && !s.running && s.waiting) || "";
  if (problem && problem !== lastProblem) showError(problem);
  lastProblem = problem;
}

function collect(overrides = {}) {
  const ttsProvider = overrides.tts_provider ?? snap.settings.tts_provider;
  const sttProvider = overrides.stt_provider ?? snap.settings.stt_provider;
  const gcpProject = $("gcp_project") ? $("gcp_project").value.trim() : snap.settings.gcp_project;
  const gcpLocation = $("gcp_location") ? $("gcp_location").value : snap.settings.gcp_location;
  return {
    ...snap.settings,
    input: $("input").value,
    output: $("output").value,
    monitor: $("monitor").value,
    monitor_volume: Number($("monitor_volume").value) / 100,
    echo_gate: $("echo_gate").checked,
    mode,
    ptt_key: $("ptt_key").value.trim(),
    say_key: $("say_key").value.trim(),
    gate_ms: Number($("gate").value) || 500,
    max_s: Number($("max_s").value) || 10,
    tts_provider: ttsProvider,
    stt_provider: sttProvider,
    // 声音只属于当前朗读平台；换了朗读平台时，这次不改声音，用新平台上次的选择
    voices: ttsProvider !== snap.settings.tts_provider
      ? snap.settings.voices
      : { ...snap.settings.voices, [snap.settings.tts_provider]: { model: $("model").value, voice: $("voice").value } },
    vocabulary: [...vocab],
    proxy: $("proxy").value.trim(),
    overlay_port: Number($("port").value) || 7788,
    gcp_project: gcpProject,
    gcp_location: gcpLocation,
  };
}

async function save(overrides) {
  const was = snap.settings.tts_provider;
  render(await call("save_settings", { settings: collect(overrides) }));
  if (snap.settings.tts_provider !== was) {
    ownVoices = []; // 账号里的声音属于原来的平台
    render(snap);
    loadOwnVoices();
  }
}

// ---------------------------------------------------------------- 平台与账号

const USE = { stt: "转写", tts: "朗读" };

function el(tag, props = {}, ...kids) {
  const { dataset, ...rest } = props;
  const e = Object.assign(document.createElement(tag), rest);
  if (dataset) Object.assign(e.dataset, dataset);
  e.append(...kids.filter((k) => k != null));
  return e;
}
const dot = (cls) => el("span", { className: `dot ${cls}` });
const field = (...kids) => el("div", { className: "field" }, ...kids);

function toast(msg) {
  $("toast").textContent = msg;
  $("toast").classList.add("show");
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => $("toast").classList.remove("show"), 1600);
}

function authView(s, id) {
  const a = s.auth.find((x) => x.provider === id);
  const used = [];
  if (s.settings.stt_provider === id) used.push("stt");
  if (s.settings.tts_provider === id) used.push("tts");
  if (a.kind === "key") {
    return { ...a, used, status: a.ready ? ["ok", "已连接"] : ["off", "未连接"], need: `需要 ${a.name} API key`, act: "去填写" };
  }
  if (!a.signed_in) return { ...a, used, status: ["off", "未登录"], need: "需要登录 Google 账号", act: "去登录" };
  if (!a.ready) return { ...a, used, status: ["wait", "缺项目 ID"], need: "需要填写 Google Cloud 项目 ID", act: "去填写" };
  return { ...a, used, status: ["ok", "已连接"], need: "", act: "" };
}

function missingAuth(s) {
  return s.providers.map((p) => authView(s, p.id)).filter((a) => a.used.length && !a.ready);
}

/** 转写 / 朗读的平台选择和缺授权提示；只有一个平台能选时显示成文字 */
function renderProvider(kind, s) {
  const list = s.providers.filter((p) => p[kind]);
  const cur = s.settings[`${kind}_provider`];
  const curAuth = authView(s, cur);
  const host = $(`${kind}-provider`);
  if (list.length > 1) {
    const box = el("div", { className: "seg", role: "group" });
    for (const p of list) {
      const a = authView(s, p.id);
      const b = el("button", { type: "button", onclick: () => { if (p.id !== cur) save({ [`${kind}_provider`]: p.id }); } }, dot(a.status[0]), p.name);
      b.setAttribute("aria-pressed", String(cur === p.id));
      box.append(b);
    }
    host.replaceChildren(box);
  } else {
    host.replaceChildren(el("span", { className: "val" }, dot(curAuth.status[0]), curAuth.name));
  }
  const need = $(`${kind}-need`);
  need.hidden = curAuth.ready;
  if (!curAuth.ready) {
    need.querySelector(".need").textContent = curAuth.need;
    const btn = need.querySelector("button");
    btn.textContent = curAuth.act;
    btn.onclick = () => goTo(curAuth.provider);
  }
}

// 正在用的平台排前面；没在用的默认收起
function renderAccounts(s) {
  if ($("accounts").contains(document.activeElement) && document.activeElement.tagName === "INPUT") {
    for (const p of s.providers) updateAccountSummary(s, p.id);
    return;
  }
  const list = [...s.providers].sort((a, b) => authView(s, b.id).used.length - authView(s, a.id).used.length);
  $("accounts").replaceChildren(...list.map((p) => accountCard(s, p.id)));
}

function accountSummary(s, id) {
  const a = authView(s, id);
  return el("summary", {}, a.name,
    el("span", { className: "st" }, dot(a.status[0]), a.status[1], el("span", { className: "chev", textContent: "›" })));
}

function updateAccountSummary(s, id) {
  const d = $(`acct-${id}`);
  if (d) d.querySelector("summary").replaceWith(accountSummary(s, id));
}

function accountCard(s, id) {
  const a = authView(s, id);
  const d = el("details", { className: "group acct", id: `acct-${id}` });
  d.open = acctOpen[id] ?? (a.used.length > 0);
  d.addEventListener("toggle", () => (acctOpen[id] = d.open));
  d.append(accountSummary(s, id), ...(a.kind === "key" ? keyRows(a) : googleRows(a, s.settings)));
  return d;
}

function keyRows(a) {
  const input = el("input", {
    id: `key-${a.provider}`,
    type: "password",
    autocomplete: "off",
    spellcheck: false,
    dataset: { next: "" },
    placeholder: { saved: "已保存", env: `使用环境变量 ${a.key_env}` }[a.source] || `粘贴 ${a.name} API key`,
  });
  if (!a.source) input.classList.add("bad");
  const saveBtn = el("button", {
    type: "button",
    textContent: "保存",
    className: a.source ? "" : "primary",
    hidden: a.source === "saved",
    onclick: async () => {
      const key = input.value.trim();
      if (!key) return input.focus();
      await call("set_api_key", { provider: a.provider, key });
      input.value = "";
      showError("");
      input.blur();
      await refresh();
      loadOwnVoices();
      toast(`已保存 ${a.name} API key`);
    },
  });
  input.addEventListener("input", () => {
    if (a.source === "saved") saveBtn.hidden = !input.value.trim();
  });
  input.addEventListener("keydown", (e) => {
    if (e.key === "Enter") saveBtn.click();
  });
  const clearBtn = a.source === "saved" ? el("button", {
    type: "button",
    textContent: "清除",
    onclick: async () => {
      await call("clear_api_key", { provider: a.provider });
      refresh();
    },
  }) : null;
  return [field(el("label", { htmlFor: input.id, textContent: "API key" }), input, saveBtn, clearBtn)];
}

function googleRows(a, st) {
  if (!a.signed_in) {
    // 本机还没有 gcloud 登录时也显示：点了会提示先运行哪条命令
    const b = el("button", { type: "button", className: "primary", textContent: "用 gcloud 登录", dataset: { next: "" } });
    b.onclick = async () => {
      b.disabled = true;
      b.textContent = "正在读取 gcloud 登录…";
      try {
        const next = await call("google_login_gcloud");
        showError("");
        render(next);
        const p = $("gcp_project");
        if (p && !next.settings.gcp_project.trim()) p.focus();
      } catch {
        b.disabled = false;
        b.textContent = "用 gcloud 登录";
      }
    };
    return [field(el("span", { className: "name", textContent: "账号" }), el("span", { className: "val muted", textContent: "未登录" }), b)];
  }
  const logout = el("button", {
    type: "button",
    textContent: "退出",
    onclick: async () => {
      try {
        await call("google_logout");
      } finally {
        refresh();
      }
    },
  });
  const proj = el("input", { id: "gcp_project", placeholder: "例：my-project-123", spellcheck: false, value: st.gcp_project });
  if (!st.gcp_project.trim()) {
    proj.classList.add("bad");
    proj.dataset.next = "";
  }
  proj.addEventListener("input", () => proj.classList.toggle("bad", !proj.value.trim()));
  proj.addEventListener("change", () => save());
  proj.addEventListener("keydown", (e) => { if (e.key === "Enter") proj.blur(); });

  const loc = el("select", { id: "gcp_location", onchange: () => save() },
    ...[["us", "美国"], ["eu", "欧洲"], ["global", "全球"]].map(([v, t]) => new Option(t, v)));
  loc.value = st.gcp_location;
  return [
    field(el("span", { className: "name", textContent: "账号" }), el("span", { className: "val", textContent: "已用 gcloud 登录" }), logout),
    field(el("label", { htmlFor: "gcp_project", textContent: "项目 ID" }), proj),
    field(el("label", { htmlFor: "gcp_location", textContent: "区域" }), loc),
  ];
}

function goTo(id) {
  const d = $(`acct-${id}`);
  if (!d) return;
  d.open = true;
  acctOpen[id] = true;
  const sheet = $("sheet");
  const r = d.getBoundingClientRect();
  const sr = sheet.getBoundingClientRect();
  sheet.scrollTo({ top: sheet.scrollTop + r.top - sr.top - (sheet.clientHeight - r.height) / 2, behavior: "smooth" });
  d.classList.remove("flash");
  void d.offsetWidth;
  d.classList.add("flash");
  setTimeout(() => d.querySelector("[data-next]")?.focus({ preventScroll: true }), 350);
}

// ---------------------------------------------------------------- 专有名词
// 一条一个标签。回车、逗号、顿号提交；粘贴一串会按分隔符拆开；点标签可以改；空输入框按退格删最后一个。
const MAX_TERMS = 100;
const MAX_CHARS = 32;
const FOLD_TERMS = 12;
const VOCAB_SPLIT = /[,，、;；\n\t]+/;

$("chips").addEventListener("click", (e) => {
  if (e.target.id === "chips") $("term-in")?.focus();
});

function addTerms(text) {
  let added = 0;
  for (let t of text.split(VOCAB_SPLIT)) {
    t = t.trim().slice(0, MAX_CHARS);
    if (!t) continue;
    const i = vocab.findIndex((x) => x.toLowerCase() === t.toLowerCase());
    if (i >= 0) { flashChip(i); continue; }
    if (vocab.length >= MAX_TERMS) break;
    vocab.push(t);
    added++;
  }
  return added;
}

function drawChips(focusInput) {
  const box = $("chips");
  const n = vocab.length;
  const folded = !vocabOpen && n > FOLD_TERMS;
  const kids = vocab.slice(0, folded ? FOLD_TERMS : n).map((t, i) => vocabChip(t, i));
  if (folded) {
    kids.push(el("button", { type: "button", className: "chip more", textContent: `还有 ${n - FOLD_TERMS} 个`, onclick: () => { vocabOpen = true; drawChips(true); } }));
  }
  const full = n >= MAX_TERMS;
  const input = el("input", {
    id: "term-in",
    className: "term-in",
    spellcheck: false,
    maxLength: MAX_CHARS,
    disabled: full,
    placeholder: full ? "已满 100 个" : n ? "添加" : "例：弹幕，舰长",
  });
  input.addEventListener("keydown", (e) => {
    if ((e.key === "Enter" || e.key === "," || e.key === "，" || e.key === "、") && !e.isComposing) {
      e.preventDefault();
      const added = addTerms(input.value);
      if (added || input.value.trim()) {
        input.value = "";
        drawChips(true);
        if (added) save();
      }
    } else if (e.key === "Backspace" && !input.value && n) {
      e.preventDefault();
      const last = [...box.querySelectorAll(".chip:not(.more)")].pop();
      if (last?.classList.contains("armed")) {
        vocab.pop();
        drawChips(true);
        save();
      } else {
        last?.classList.add("armed");
      }
    }
  });
  input.addEventListener("input", () => box.querySelector(".armed")?.classList.remove("armed"));
  input.addEventListener("paste", (e) => {
    const text = e.clipboardData.getData("text");
    if (!VOCAB_SPLIT.test(text)) return;
    e.preventDefault();
    const k = addTerms(text);
    drawChips(true);
    if (k) {
      save();
      toast(`添加了 ${k} 个专有名词`);
    }
  });
  input.addEventListener("blur", () => {
    if (input.value.trim()) {
      const added = addTerms(input.value);
      drawChips();
      if (added) save();
    }
  });
  kids.push(input);
  if (n >= 80) kids.push(el("span", { className: "count", textContent: `${n} / ${MAX_TERMS}` }));
  box.replaceChildren(...kids);
  if (focusInput) input.focus();
}

function vocabChip(t, i) {
  const c = el("span", { className: "chip", title: "点击修改" },
    el("span", { className: "t", textContent: t }),
    el("button", {
      type: "button",
      className: "x",
      ariaLabel: `删除 ${t}`,
      textContent: "×",
      onclick: (e) => {
        e.stopPropagation();
        vocab.splice(i, 1);
        drawChips();
        save();
      },
    }));
  c.addEventListener("click", () => editChip(c, i));
  return c;
}

// 点标签原地改；改空等于删除
function editChip(c, i) {
  const input = el("input", { className: "chip-edit", value: vocab[i], maxLength: MAX_CHARS, spellcheck: false });
  input.style.width = `${Math.max(2, vocab[i].length) + 2}em`;
  const done = (keep) => {
    if (input.dataset.done) return;
    input.dataset.done = "1";
    let changed = false;
    if (keep) {
      const v = input.value.trim();
      if (!v) {
        vocab.splice(i, 1);
        changed = true;
      } else if (v !== vocab[i]) {
        const dup = vocab.findIndex((x, idx) => idx !== i && x.toLowerCase() === v.toLowerCase());
        if (dup >= 0) {
          vocab.splice(i, 1);
          flashChip(dup > i ? dup - 1 : dup);
          changed = true;
        } else {
          vocab[i] = v;
          changed = true;
        }
      }
    }
    drawChips();
    if (changed) save();
  };
  input.addEventListener("keydown", (e) => {
    if (e.key === "Enter" && !e.isComposing) { e.preventDefault(); done(true); }
    if (e.key === "Escape") { e.stopPropagation(); done(false); }
  });
  input.addEventListener("input", () => (input.style.width = `${Math.max(2, input.value.length) + 2}em`));
  input.addEventListener("blur", () => done(true));
  c.replaceWith(input);
  input.select();
}

function flashChip(i) {
  requestAnimationFrame(() => {
    const c = $("chips").querySelectorAll(".chip:not(.more)")[i];
    if (!c) return;
    c.classList.remove("dup");
    void c.offsetWidth;
    c.classList.add("dup");
  });
}

async function refresh() {
  render(await call("snapshot"));
}

/** 我的声音和添加的声音在前，预置声音在后。选中的声音还没读到时先放一个占位，免得保存时丢掉选择。 */
function fillVoices(sel, presets, label, current) {
  const group = (name, opts) => {
    const g = document.createElement("optgroup");
    g.label = name;
    g.append(...opts);
    return g;
  };
  const groups = [];
  if (ownVoices.length) groups.push(group("我的声音", ownVoices.map((v) => new Option(v.name, v.id))));
  const added = snap ? addedVoices(snap).filter((v) => !ownVoices.some((o) => o.id === v.id)) : [];
  if (added.length) groups.push(group("添加的声音", added.map((v) => new Option(v.name, v.id))));
  groups.push(group("预置声音", presets.map((v) => Object.assign(new Option(label(v), v.id), { title: v.desc }))));
  const known = [...ownVoices, ...added, ...presets].some((v) => v.id === current);
  sel.replaceChildren(...(known ? [] : [new Option("我的声音", current)]), ...groups);
  sel.value = current;
}

// ---------------------------------------------------------------- 按链接添加的声音

function voiceError(msg) {
  $("voice-error").firstElementChild.textContent = msg;
  $("voice-error").hidden = !msg;
}

function renderAdded(s) {
  const can = s.providers.find((p) => p.id === s.settings.tts_provider).add_voice;
  $("add-voice").hidden = !can;
  if (!can) voiceError("");
  $("voice-add").disabled = adding || !authView(s, s.settings.tts_provider).ready;
  const list = addedVoices(s);
  $("added-box").hidden = !list.length;
  $("added").replaceChildren(...list.map((v) =>
    el("span", { className: "chip" },
      el("span", { className: "t", textContent: v.name }),
      el("button", { type: "button", className: "x", ariaLabel: `删除 ${v.name}`, textContent: "×", onclick: () => removeVoice(v.id) }))));
}

/** 改添加的声音列表，同时选中 `current`，然后保存。 */
function saveAdded(list, current) {
  const st = snap.settings;
  st.added_voices = { ...st.added_voices, [st.tts_provider]: list };
  fillVoices($("voice"), snap.voices, (v) => `${v.name} · ${v.desc}`, current);
  return save();
}

function removeVoice(id) {
  const current = snap.voice.voice;
  // 删掉正在用的声音时换回默认声音；自己账号里的声音删了记录也还能选
  const gone = current === id && !ownVoices.some((v) => v.id === id);
  saveAdded(addedVoices(snap).filter((v) => v.id !== id), gone ? snap.voices[0].id : current);
}

$("add-voice").addEventListener("submit", async (e) => {
  e.preventDefault();
  const input = $("voice-link").value.trim();
  if (!input || adding || $("voice-add").disabled) return;
  const provider = snap.settings.tts_provider;
  adding = true;
  $("voice-add").disabled = true;
  voiceError("");
  try {
    const v = await invoke("find_voice", { input });
    if (snap.settings.tts_provider !== provider) return; // 查的时候换了平台
    const list = addedVoices(snap);
    const listed = [...list, ...ownVoices, ...snap.voices].some((x) => x.id === v.id);
    await saveAdded(listed ? list : [...list, v], v.id);
    $("voice-link").value = "";
    toast(listed ? `列表里已经有“${v.name}”，已选中` : `已添加并选中“${v.name}”`);
  } catch (err) {
    voiceError(String(err));
  } finally {
    adding = false;
    render(snap);
  }
});
$("voice-link").addEventListener("input", () => voiceError(""));

// 原生下拉框按最长的选项定宽；顶栏里只按当前选中的名字定宽
const measure = document.createElement("canvas").getContext("2d");
function fitSelect(sel) {
  const opt = sel.selectedOptions[0];
  if (!opt) return;
  measure.font = getComputedStyle(sel).font;
  sel.style.width = `${Math.ceil(measure.measureText(opt.textContent).width) + 2}px`;
}

async function loadOwnVoices() {
  try {
    ownVoices = await invoke("account_voices");
  } catch {
    return; // 没有 key 或网络不通：只显示预置声音
  }
  if (snap) render(snap);
}

for (const id of ["input", "output", "monitor", "monitor_volume", "echo_gate", "voice", "model", "gate", "max_s", "proxy", "port"]) {
  $(id).addEventListener("change", () => save());
}
$("voice-quick").addEventListener("change", () => {
  fitSelect($("voice-quick"));
  $("voice").value = $("voice-quick").value;
  save();
});

$("listen").addEventListener("click", () => {
  snap.settings.monitor_muted = !snap.settings.monitor_muted;
  save();
});

$("pin").addEventListener("click", () => {
  snap.settings.always_on_top = !snap.settings.always_on_top;
  save();
});

for (const b of document.querySelectorAll("#mode button")) {
  b.addEventListener("click", () => {
    mode = b.dataset.mode;
    save();
  });
}

// 点一下按键框，再按想用的键（可以带修饰键）；录键期间暂停全局拦截
function bindKeyInput(el, { clearable = false } = {}) {
  const hint = el.placeholder;
  el.addEventListener("focus", () => {
    el.placeholder = "请按键…";
    invoke("set_hotkeys_paused", { paused: true }).catch(() => {});
  });
  el.addEventListener("blur", () => {
    el.placeholder = hint;
    invoke("set_hotkeys_paused", { paused: false }).catch(() => {});
  });
  el.addEventListener("keydown", (e) => {
    if (e.key === "Tab") return;
    e.preventDefault();
    if (e.key === "Escape") {
      e.stopPropagation();
      el.blur();
      return;
    }
    if (clearable && !e.metaKey && !e.ctrlKey && !e.altKey && !e.shiftKey && (e.key === "Backspace" || e.key === "Delete")) {
      el.value = "";
      el.blur();
      save();
      return;
    }
    if (["Shift", "Control", "Alt", "Meta"].includes(e.key)) return;
    const parts = [];
    if (e.metaKey) parts.push("Cmd");
    if (e.ctrlKey) parts.push("Ctrl");
    if (e.altKey) parts.push("Alt");
    if (e.shiftKey) parts.push("Shift");
    parts.push(e.code);
    el.value = parts.join("+");
    el.blur();
    save();
  });
}

bindKeyInput($("ptt_key"));
bindKeyInput($("say_key"), { clearable: true });
$("say_key_clear").addEventListener("click", () => {
  $("say_key").value = "";
  save();
});

$("copy").addEventListener("click", async () => {
  const el = $("overlay");
  if (!el.value) return;
  el.select();
  try {
    await navigator.clipboard.writeText(el.value);
  } catch {
    document.execCommand("copy");
  }
  const b = $("copy");
  b.textContent = "已复制";
  setTimeout(() => (b.textContent = "复制"), 1200);
});

// ---------------------------------------------------------------- 设置面板

function openSettings(focusKey) {
  $("home").hidden = true;
  $("settings").hidden = false;
  $("sheet").scrollTop = 0;
  const need = focusKey && snap && missingAuth(snap)[0];
  if (need) {
    requestAnimationFrame(() => goTo(need.provider));
  } else {
    $("close-settings").focus();
  }
}

function closeSettings() {
  $("settings").hidden = true;
  $("home").hidden = false;
  $("open-settings").focus();
}

$("open-settings").addEventListener("click", () => openSettings(false));
$("setup-go").addEventListener("click", () => openSettings(true));
$("close-settings").addEventListener("click", closeSettings);
document.addEventListener("keydown", (e) => {
  // 按键框在录键、或标签在原地修改时 Esc 不关闭设置页
  if (e.key !== "Escape" || $("settings").hidden || document.activeElement?.classList.contains("key") || document.activeElement?.classList.contains("chip-edit")) return;
  closeSettings();
});

$("preview").addEventListener("click", async () => {
  const b = $("preview");
  previewing = true;
  b.disabled = true;
  try {
    await call("preview", { voice: { model: $("model").value, voice: $("voice").value } });
  } finally {
    previewing = false;
    b.disabled = !snap || !authView(snap, snap.settings.tts_provider).ready;
  }
});

// ---------------------------------------------------------------- 开始 / 停止

// 开着麦克风时按钮变成停止图标，周围的电平随说话起伏，不另外显示连接状态：
// 转写连不上时音频会先攒着，连上后再送；真丢了句子会在列表里报出来
function setRunning(on) {
  const label = on ? "停止" : "开始";
  $("run-label").textContent = label;
  $("run").setAttribute("aria-label", label);
  $("run").title = label;
  $("run").classList.toggle("on", on);
  $("stage").classList.toggle("on", on);
  if (!on) {
    resetMeter();
    setInterim("");
    updateRows();
  }
}

$("run").addEventListener("click", async () => {
  const b = $("run");
  b.disabled = true;
  try {
    if (b.classList.contains("on")) {
      await call("stop");
    } else if (snap && missingAuth(snap).length) {
      openSettings(true);
    } else {
      showError("");
      await call("start");
    }
  } finally {
    b.disabled = false;
    refresh();
  }
});

let saying = false;
async function submitSay() {
  if (saying) return;
  const text = $("say").value.trim();
  if (!text) return;
  saying = true;
  try {
    await call("say", { text });
    if ($("say").value.trim() === text) $("say").value = "";
  } finally {
    saying = false;
  }
}

$("say-form").addEventListener("submit", (e) => {
  e.preventDefault();
  submitSay();
});

// ---------------------------------------------------------------- 事件

// 电平表（参考 HeitingTUI）：一排固定的竖条，整体随当前响度伸缩，安静时缩到最短。
// 每根柱子各自小幅起伏，中间的比两端长；变大立刻跟上，变小平滑回落。
// 送去识别时用强调色，否则用灰色。
const BAR = 3;
const GAP = 3;
const LOUD_RANGE = 24; // 比近期响度低这么多 dB 时柱子最短
const HEADROOM = 2; // 近期响度离最长柱子留的余量，让重音能顶上去
const GAIN_RISE = 0.3; // s，参考响度追上更响声音的时间常数
const GAIN_FALL = 3; // dB/s，参考响度回落速度
const FLOOR_RISE = 2; // dB/s，底噪估计爬升速度
const NOISE_GATE = 6; // 高出底噪不到这么多 dB 的声音不画
const MIN_SPAN = 18; // 参考响度至少高出底噪这么多 dB
const CONTRAST = 1.8;
const RELEASE = 0.08; // s，回落时间常数
const JITTER_EVERY = 0.09; // s
const JITTER_EASE = 0.04; // s

const vis = {
  ref: -30, floor: -60, db: -120, envelope: 0, speaking: false,
  last: 0, lastLevel: 0, nextPick: 0, jitter: [], targets: [], raf: 0,
};

function meter(level, threshold, speaking) {
  const now = performance.now();
  const dt = vis.lastLevel ? Math.min((now - vis.lastLevel) / 1000, 0.2) : 0.06;
  vis.lastLevel = now;
  vis.speaking = speaking;
  const db = 20 * Math.log10(Math.max(level, 1) / 32768);
  vis.floor = db < vis.floor ? db : vis.floor + FLOOR_RISE * dt;
  vis.floor = Math.min(Math.max(vis.floor, -70), -MIN_SPAN);
  if (db > vis.ref) vis.ref += (db - vis.ref) * (1 - Math.exp(-dt / GAIN_RISE));
  else vis.ref -= GAIN_FALL * dt;
  vis.ref = Math.min(Math.max(vis.ref, vis.floor + MIN_SPAN, -50), 0);
  vis.db = db;
  startMeter();
}

function resetMeter() {
  cancelAnimationFrame(vis.raf);
  Object.assign(vis, { ref: -30, floor: -60, db: -120, envelope: 0, speaking: false, last: 0, lastLevel: 0, raf: 0 });
}

function startMeter() {
  if (vis.raf) return;
  vis.last = performance.now();
  vis.raf = requestAnimationFrame(stepMeter);
}

function stepMeter(now) {
  vis.raf = 0;
  const dt = Math.min((now - vis.last) / 1000, 0.2);
  vis.last = now;

  const top = vis.ref + HEADROOM;
  const bottom = Math.max(top - LOUD_RANGE, vis.floor + NOISE_GATE);
  const target = Math.pow(Math.min(Math.max((vis.db - bottom) / (top - bottom), 0), 1), CONTRAST);
  // 电平事件断了（比如停止或卡顿）就当静音
  const fresh = now - vis.lastLevel < 300;
  const env = fresh ? target : 0;
  vis.envelope = env >= vis.envelope ? env : env + (vis.envelope - env) * Math.exp(-dt / RELEASE);
  if (vis.envelope < 0.005) vis.envelope = 0;

  if ((vis.nextPick -= dt) <= 0) {
    for (let i = 0; i < vis.targets.length; i++) vis.targets[i] = Math.random();
    vis.nextPick = JITTER_EVERY;
  }
  const ease = 1 - Math.exp(-dt / JITTER_EASE);
  for (let i = 0; i < vis.jitter.length; i++) vis.jitter[i] += (vis.targets[i] - vis.jitter[i]) * ease;

  drawMeter();
  if (vis.envelope > 0 || fresh) vis.raf = requestAnimationFrame(stepMeter);
}

function drawMeter() {
  const c = $("meter");
  const dpr = window.devicePixelRatio || 1;
  const w = c.clientWidth;
  const h = c.clientHeight;
  if (c.width !== Math.round(w * dpr) || c.height !== Math.round(h * dpr)) {
    c.width = Math.round(w * dpr);
    c.height = Math.round(h * dpr);
  }
  const g = c.getContext("2d");
  g.setTransform(dpr, 0, 0, dpr, 0, 0);
  g.clearRect(0, 0, w, h);

  // 柱子从按钮两侧向外排开，靠近按钮的长，越往外越短
  const btn = $("run");
  const cx = w / 2;
  // 迷你窗口里电平条单独放在输入框右端，从中间向两边排开
  const inner = compact.matches ? GAP / 2 : btn.offsetWidth / 2 + 14;
  const m = Math.max(1, Math.floor((cx - inner + GAP) / (BAR + GAP)));
  if (vis.jitter.length !== m * 2) {
    vis.jitter = Array.from({ length: m * 2 }, Math.random);
    vis.targets = Array.from({ length: m * 2 }, Math.random);
  }
  const mid = h / 2;
  const css = getComputedStyle(document.documentElement);
  g.fillStyle = css.getPropertyValue(vis.speaking ? "--accent" : "--faint");
  g.globalAlpha = vis.speaking ? 1 : 0.8;
  g.beginPath();
  for (let side = 0; side < 2; side++) {
    for (let k = 0; k < m; k++) {
      const u = m > 1 ? k / (m - 1) : 0; // 贴着按钮 0，最外 1
      const shape = 0.15 + 0.85 * Math.pow(Math.cos((u * Math.PI) / 2), 1.5);
      const v = vis.envelope * shape * (0.35 + 0.65 * vis.jitter[side * m + k]);
      const bh = BAR + v * (h - BAR);
      const off = inner + k * (BAR + GAP);
      const x = side ? cx + off : cx - off - BAR;
      g.roundRect(x, mid - bh / 2, BAR, bh, BAR / 2);
    }
  }
  g.fill();
  g.globalAlpha = 1;
  btn.style.setProperty("--lvl", vis.envelope.toFixed(3));
}

window.addEventListener("resize", drawMeter);
requestAnimationFrame(drawMeter); // 没开始时也画出一排最短的柱子

// 正在说的话：显示在记录底部；记录区放不下一行时，输入框空着就显示在输入框里
const SAY_HINT = $("say").placeholder;
function setInterim(text) {
  $("interim").textContent = text;
  const live = !!text && $("scroller").clientHeight < 28;
  $("say").placeholder = live ? text : SAY_HINT;
  $("say").classList.toggle("live", live);
}

function row(id, text) {
  const k = `${run}:${id}`;
  let li = rows.get(k);
  if (!li) {
    li = newRow(k, text);
    li.dataset.run = run;
    li.dataset.id = id;
  }
  return li;
}

function newRow(k, text) {
  const li = document.createElement("li");
  const t = document.createElement("span");
  t.className = "text";
  t.textContent = text;
  const tag = document.createElement("span");
  tag.className = "tag";
  const skip = document.createElement("button");
  skip.className = "skip";
  skip.type = "button";
  skip.title = skip.ariaLabel = "停止这一句";
  skip.innerHTML = '<svg viewBox="0 0 24 24" width="10" height="10" fill="currentColor"><rect x="4" y="4" width="16" height="16" rx="3"/></svg>';
  skip.addEventListener("click", () => call("skip_speech", { run: Number(li.dataset.run), id: Number(li.dataset.id) }));
  li.append(t, tag, skip);
  follow(() => $("log").append(li));
  rows.set(k, li);
  while (rows.size > MAX_ROWS) {
    const [old, el] = rows.entries().next().value;
    el.remove();
    rows.delete(old);
  }
  updateRows();
  return li;
}

function mark(li, cls, tag) {
  li.className = cls;
  li.querySelector(".tag").textContent = tag;
  updateRows();
}

const isActive = (li) => li.className === "busy" || li.className === "play";

// 有读完的句子才需要「清空」
function updateRows() {
  $("clear").hidden = ![...rows.values()].some((li) => !isActive(li));
  updateEmpty();
}

// 还没有任何句子时录音按钮居中；第一句出来后沉到底部，把空间让给列表。
// 不用 View Transitions 做动画：过渡期间页面显示的是截下来的旧画面，
// 窗口在后台时动画走不完，界面会一直停在旧画面上，新句子和状态都不再显示
function updateEmpty() {
  $("home").classList.toggle("empty", !rows.size && !$("interim").textContent);
}

// 清空读完、停止、失败的句子；还在合成或播放的留着
$("clear").addEventListener("click", () => {
  for (const [k, li] of rows) {
    if (isActive(li)) continue;
    li.remove();
    rows.delete(k);
  }
  updateRows();
});

// 用户停在底部时，新内容进来就跟着滚；往上翻看时不打扰
function follow(change) {
  const el = $("scroller");
  const atBottom = el.scrollHeight - el.scrollTop - el.clientHeight < 24;
  change();
  if (atBottom) el.scrollTop = el.scrollHeight;
}

function onEvent(ev) {
  // 朗读部分重新打开：句子编号从 1 重新开始
  if (ev.type === "started") {
    if (ev.run <= run) return;
    run = ev.run;
    // 上一次没读完的句子不会再有结果
    for (const li of rows.values()) if (isActive(li)) mark(li, "stop", "已停止");
    return;
  }
  if (ev.run !== run) return;
  switch (ev.type) {
    case "listening":
      setRunning(true);
      if (lastProblem) { showError(""); lastProblem = ""; } // 设备恢复了
      break;
    case "interim":
      follow(() => setInterim(ev.text));
      updateEmpty();
      break;
    case "final":
      setInterim("");
      break;
    case "added":
      mark(row(ev.id, ev.text), "busy", "合成中");
      break;
    case "playing":
      mark(row(ev.id, ev.text), "play", "播放中");
      break;
    case "done": {
      const li = rows.get(`${run}:${ev.id}`);
      if (li && li.className !== "fail") mark(li, "done", "");
      break;
    }
    case "failed": {
      const li = rows.get(`${run}:${ev.id}`);
      if (!li) break;
      mark(li, "fail", "失败");
      const text = li.querySelector(".text").textContent;
      const why = document.createElement("span");
      why.className = "why";
      why.textContent = ev.error;
      li.querySelector(".text").append(why);
      const retry = document.createElement("button");
      retry.className = "small retry";
      retry.type = "button";
      retry.textContent = "重试";
      retry.addEventListener("click", () => call("say", { text }).then(() => retry.remove()));
      li.insertBefore(retry, li.querySelector(".tag"));
      break;
    }
    case "stopped": {
      const li = rows.get(`${run}:${ev.id}`);
      if (li) mark(li, "stop", "已停止");
      break;
    }
    case "cleared":
      for (const li of rows.values()) if (isActive(li)) mark(li, "stop", "已停止");
      break;
    case "level":
      meter(ev.level, ev.threshold, ev.speaking);
      break;
    case "lost":
      mark(newRow(`lost:${++lostCount}`, `一句话没转写出来（${(ev.ms / 1000).toFixed(1)} 秒），转写服务一直连不上`), "lost", "已丢失");
      break;
    case "device_lost":
      lastProblem = `设备断开，正在重新打开：${ev.message}`; // 重新打开后自动消失
      showError(lastProblem);
      break;
    case "error":
      showError(ev.message);
      break;
  }
}

listen("pipeline", (e) => onEvent(e.payload));
// 全局快捷发送：窗口不在焦点也能把输入框里的文字发出去朗读
listen("say-shortcut", () => submitSay());
// 设备断开后后台自动重开，状态变了就刷新
listen("state", refresh);

// 插拔设备后回到窗口时刷新列表
window.addEventListener("focus", refresh);

// ---------------------------------------------------------------- 窗口大小

// 拖矮窗口时记录区保持贴底：留下的是最新的几句，而不是最早的
let stick = true;
$("scroller").addEventListener("scroll", () => {
  const el = $("scroller");
  stick = el.scrollHeight - el.scrollTop - el.clientHeight < 24;
});
new ResizeObserver(() => {
  const el = $("scroller");
  if (stick) el.scrollTop = el.scrollHeight;
  setInterim($("interim").textContent);
}).observe($("scroller"));

compact.addEventListener("change", drawMeter);
single.addEventListener("change", () => {
  if (single.matches && !$("settings").hidden) closeSettings(); // 一行放不下设置页
  if (single.matches) $("say").focus();
});
// 矮窗口切回来就能直接打字
window.addEventListener("focus", () => {
  if (compact.matches && $("settings").hidden) $("say").focus();
});

refresh().then(loadOwnVoices);
