"use strict";
// camclean web UI: the guide "Путь": ten steps from the archive index to the H.265 pass.
// The state of the steps is computed by the server (src/pathway.rs, GET /api/path) from the database and the files;
// this file draws the strip on top of every screen, the scheme on Home, and sends "Перейти" / "Пропустить".
// It also keeps the small "walks" that the save bars of the epoch, settings and converter screens use
// ("💾 Сохранить и дальше": the next epoch without a role, without zones, next camera with open boundaries, next quality).
// Loaded before app.js; uses its helpers (api, esc, int, fb, nf, toast, view, $, OV, currentRoute).
// All globals here are prefixed gd / GD / pt / PT so they do not clash with m2..m6.

const GD = { S: null, at: 0 };
const PT = { S: null, at: 0, busy: false, timer: 0 };

const gdSum = (a, f) => a.reduce((x, y) => x + (Number(f(y)) || 0), 0);

// roles where zones change the result, and the smallest epoch worth drawing them for (also used by readiness.js)
const GD_ZONE_ROLES = ["garden", "coop", "trap", "street"];
const GD_ZONE_MIN_BYTES = 1073741824;

// ================================================================ the Path (server state)
// status → icon and word: the state is never shown by colour alone
const PT_ST = {
  done: ["✅", "готово"],
  working: ["⏳", "в работе"],
  you: ["👤", "ждёт вас"],
  claude: ["🟣", "ждёт Claude"],
  todo: ["▶️", "можно начать"],
  blocked: ["🔒", "заблокировано"],
  skipped: ["⏭️", "пропущено"],
};
const PT_SHORT = { index: "Индекс", frames: "Кадры и границы", eyes: "Проверка глазами", claude_bounds: "Claude: границы", answers_bounds: "Ответы: границы", scout: "Разведка зон", claude_zones: "Claude: зоны", answers_zones: "Ответы: зоны", cleanup: "Чистка", convert: "Пережатие" };

async function ptLoad(force) {
  if (!force && PT.S && Date.now() - PT.at < 4000) return PT.S;
  PT.S = await api("/api/path");
  PT.at = Date.now();
  return PT.S;
}

const ptCur = (S) => (S && S.current ? S.steps[S.current - 1] : null);
const ptStatus = (s) => { const [ic, w] = PT_ST[s.status] || PT_ST.todo; return `<span class="pt-st st-${s.status}"><span aria-hidden="true">${ic}</span> ${w}</span>`; };
// the label of the main button: answers are "разобрать", the rest is "перейти"
const ptGoLabel = (s) => (s.id.startsWith("answers_") && s.status === "you" ? "Разобрать ▶" : "Перейти ▶");

function ptPromptHtml(s) {
  if (!s.prompt) return "";
  return `<div class="pt-prompt"><span class="muted">Вставьте в чат Claude Code:</span> <code>${esc(s.prompt.line)}</code> <button type="button" data-pt="copy" data-id="${esc(s.prompt.id)}">📋 Копировать</button></div>`;
}

// inline = the hint sits next to the button (Home); in the strip it takes its own line
function ptSkipHtml(s, inline = true) {
  if (!s.skippable) return "";
  return `<button type="button" data-pt="skip" data-id="${s.id}" title="${esc(s.skip_hint)}">⏭️ Пропустить</button>${inline ? `<span class="pt-skiphint muted">${esc(s.skip_hint)}</span>` : ""}`;
}

function ptSkippedHtml(S) {
  const sk = S.steps.filter((s) => s.skipped);
  if (!sk.length) return "";
  return `<details class="pt-skipped"><summary>⏭️ Пропущено: ${sk.length}</summary><ul>${sk.map((s) => `<li>${s.ic} ${esc(PT_SHORT[s.id])} <span class="muted">${s.own_skip ? "" : "(вместе с «" + esc(PT_SHORT[s.skipped_by]) + "»)"}</span> ${s.own_skip ? `<button type="button" data-pt="unskip" data-id="${s.id}">↩️ Вернуть</button>` : ""}</li>`).join("")}</ul></details>`;
}

function ptDots(S) {
  return `<span class="pt-dots" role="list" aria-label="Шаги Пути">${S.steps.map((s) => `<button type="button" role="listitem" class="pt-dot st-${s.status} ${S.current === s.n ? "cur" : ""}" data-pt="go" data-id="${s.id}" title="${s.n}. ${esc(PT_SHORT[s.id])}: ${(PT_ST[s.status] || [])[1] || ""}" aria-label="Шаг ${s.n}: ${esc(PT_SHORT[s.id])}, ${(PT_ST[s.status] || [])[1] || ""}">${(PT_ST[s.status] || [])[0] || ""}</button>`).join("")}</span>`;
}

// ---- the strip on top of every screen but Home
function ptRenderBar() {
  const bar = document.getElementById("pathbar");
  if (!bar) return;
  const S = PT.S, page = currentRoute().page;
  if (!S || page === "overview" || page === "") { bar.innerHTML = ""; bar.className = ""; return; }
  const s = ptCur(S);
  bar.className = "on";
  if (!s) {
    bar.innerHTML = `<div class="pb-main"><span class="pb-n">🧭 Путь пройден</span><b>🏁 Все шаги готовы</b>${S.skipped ? ptSkippedHtml(S) : ""}<a class="btn" href="#/monthly">📅 Раз в месяц</a></div>`;
    return;
  }
  const open = bar.dataset.why === s.id;
  bar.innerHTML = `<div class="pb-main">
      <span class="pb-n">🧭 Шаг ${s.n} из ${S.total}</span>
      <b class="pb-t">${s.ic} ${esc(s.title)}</b>
      ${ptStatus(s)}<span class="pb-r muted">${esc(s.reason)}</span>
      <span class="pb-act"><button type="button" class="primary" data-pt="go" data-id="${s.id}">${ptGoLabel(s)}</button>${ptSkipHtml(s, false)}<button type="button" data-pt="why" data-id="${s.id}" aria-expanded="${open}">ℹ️ Что это и зачем</button></span>
      ${ptDots(S)}
    </div>
    ${s.skippable ? `<div class="pb-sub muted">⏭️ Пропустить: ${esc(s.skip_hint)}</div>` : ""}
    ${open ? `<div class="pb-why">${esc(s.why)}</div>` : ""}
    ${ptPromptHtml(s)}${ptSkippedHtml(S)}`;
}

// ---- "Перейти ▶": the exact screen, camera or card of the step
function ptGo(id) {
  const s = PT.S && PT.S.steps.find((x) => x.id === id);
  if (!s) return;
  gdNavigate({ hash: s.hash, focus: s.focus || null });
}

async function ptSkip(id, undo) {
  if (PT.busy) return;
  PT.busy = true;
  try {
    PT.S = await api(undo ? "/api/path/unskip" : "/api/path/skip", { step: id });
    PT.at = Date.now();
    const s = PT.S.steps.find((x) => x.id === id);
    toast(undo ? `↩️ Вернул в Путь: ${PT_SHORT[id]}` : `⏭️ Пропущено: ${PT_SHORT[id]}. ${s && s.skip_hint ? s.skip_hint + " " : ""}Вернуть можно в строке «Пропущено».`);
    ptRenderBar();
    if (currentRoute().page === "overview") pHome();
  } catch (e) { toast("❌ " + e.message); } finally { PT.busy = false; }
}

document.addEventListener("click", async (e) => {
  const b = e.target.closest("[data-pt]");
  if (!b) return;
  e.preventDefault();
  const id = b.dataset.id;
  switch (b.dataset.pt) {
    case "go": await ptLoad(false); ptGo(id); break;
    case "skip": await ptSkip(id, false); break;
    case "unskip": await ptSkip(id, true); break;
    case "why": {
      const bar = document.getElementById("pathbar");
      if (bar) { bar.dataset.why = bar.dataset.why === id ? "" : id; ptRenderBar(); const nb = bar.querySelector('[data-pt="why"]'); if (nb) nb.focus(); }
      break;
    }
    case "copy": {
      const s = PT.S && PT.S.steps.find((x) => x.prompt && x.prompt.id === id);
      if (s) { try { await navigator.clipboard.writeText(s.prompt.line); toast("📋 Скопировано: вставьте в чат Claude Code"); } catch (er) { toast("Не удалось скопировать: выделите строку вручную"); } }
      break;
    }
  }
});

// the state is cheap to compute, but an answer of Claude arrives as a file: look again from time to time
async function ptRefresh() {
  try { await ptLoad(true); ptRenderBar(); } catch (e) { /* the guide is optional */ }
}
clearInterval(PT.timer);
PT.timer = setInterval(() => { if (!document.hidden) ptRefresh(); }, 8000);

// at once on a change of the screen (the data is cached), so the old strip does not hang over the new screen while it loads
window.addEventListener("hashchange", () => { ptRenderBar(); ptTabs(); });

// the tabs of the "Разобрать" screen (packages, answers, drafts): one place for three screens of the bridge
function ptTabs() {
  const el = document.getElementById("pathtabs");
  if (!el) return;
  const page = currentRoute().page, arg = currentRoute().arg;
  if (page !== "bridge" && page !== "confirm") { el.innerHTML = ""; return; }
  const cur = page === "confirm" ? "confirm" : arg === "answers" ? "answers" : "pack";
  const t = (id, href, label) => `<a class="chip ${cur === id ? "on" : ""}" href="${href}" ${cur === id ? 'aria-current="page"' : ""}>${label}</a>`;
  el.innerHTML = `<div class="chips pt-tabs">${t("answers", "#/bridge/answers", "📥 Ответы Claude")}${t("pack", "#/bridge", "📤 Пакеты")}${t("confirm", "#/confirm", "✅ Черновики")}</div>`;
}

// ================================================================ walks (the save bars of the epoch screens)
// state shared with cams.js and confirm.js
async function gdLoad(force, only) {
  const g = (p) => api(p).catch(() => null);
  if (only && GD.S) {
    const URL = { st: "/api/stage/overview", ep: "/api/epochs", ai: "/api/ai/overview", cv: "/api/convert/overview", mn: "/api/monthly/state", se: "/api/settings", q: "/api/quarantine", td: "/api/epochs/todo" };
    await Promise.all(only.map(async (k) => { GD.S[k] = await g(URL[k]); }));
    GD.at = Date.now();
    return GD.S;
  }
  if (!force && GD.S && Date.now() - GD.at < 20000) return GD.S;
  const [st, ep, ai, cv, mn, se, q, cvj, td] = await Promise.all([g("/api/stage/overview"), g("/api/epochs"), g("/api/ai/overview"), g("/api/convert/overview"), g("/api/monthly/state"), g("/api/settings"), g("/api/quarantine"), g("/api/convert/journal?limit=1&state=dry"), g("/api/epochs/todo")]);
  GD.S = { st, ep, ai, cv, mn, se, q, cvj, td };
  GD.at = Date.now();
  return GD.S;
}

// "Пропустить" of one place (an epoch, a camera): stored in the browser. Key: "e:<epoch id>", "b:<camera>", "z:<epoch id>", "q:<epoch id>".
const gdSkipsGet = () => { try { const m = JSON.parse(localStorage.getItem("gd_skips") || "{}"); return m && typeof m === "object" ? m : {}; } catch (e) { return {}; } };
const gdSkipsPut = (m) => { try { localStorage.setItem("gd_skips", JSON.stringify(m)); } catch (e) { /* storage may be blocked */ } };
function gdSkipAdd(key, info) { const m = gdSkipsGet(); m[key] = { ...info, at: Date.now() }; gdSkipsPut(m); }
function gdSkipDel(key) { const m = gdSkipsGet(); delete m[key]; gdSkipsPut(m); }

// Walks: lists of places to visit (every camera, every epoch). `null` = data not loaded yet.
const GD_ITEMS = {
  bounds: (S) => (S.ep ? S.ep.cameras.filter((c) => c.frames_ok > 0 && c.epochs > 1).map((c) => ({ key: "b:" + c.name, label: `${c.name}: границы эпох`, hash: "#/epochs/" + encodeURIComponent(c.name), pending: c.confirmed < c.epochs - 1 })) : null),
  roles: (S) => {
    if (!S.ep || !S.td) return null;
    const ok = new Set(S.ep.cameras.filter((c) => c.frames_ok > 0).map((c) => c.name));
    return S.td.epochs.filter((e) => ok.has(e.camera)).map((e) => ({ key: "e:" + e.id, label: `${e.camera}: ${e.name || "эпоха " + (e.idx + 1)} (с ${fday(e.start)})`, hash: "#/epoch/" + e.id, pending: !e.role }));
  },
  zones: (S) => {
    if (!S.ep || !S.td) return null;
    const ok = new Set(S.ep.cameras.filter((c) => c.frames_ok > 0).map((c) => c.name));
    return S.td.epochs.filter((e) => ok.has(e.camera) && GD_ZONE_ROLES.includes(e.role) && e.bytes >= GD_ZONE_MIN_BYTES)
      .map((e) => ({ key: "z:" + e.id, label: `${e.camera}: ${e.name || "эпоха " + (e.idx + 1)}, зоны (с ${fday(e.start)})`, hash: "#/epoch/" + e.id, focus: "#zbox", pending: !e.zones }));
  },
  cqual: (S) => (S.cv ? S.cv.cameras.flatMap((c) => c.epochs.map((e) => ({ key: "q:" + e.id, label: `${c.name}: качество «${e.name || "эпоха " + fday(e.start)}»`, hash: "#/convert", focus: `.cvq[data-ep="${e.id}"]`, pending: !e.quality.enabled }))) : null),
};

const GD_WALKS = [
  { id: "bounds", ic: "📍", t: "Границы эпох", pages: ["epochs"], done: (S, O) => (O.bounds_total === 0 ? O.frames_ok > 0 : O.bounds_confirmed >= O.bounds_total) },
  { id: "roles", ic: "🎭", t: "Роли эпох", pages: ["epoch", "epochs"], done: (S) => { const C = ((S.ep && S.ep.cameras) || []).filter((c) => c.epochs > 0); return C.length > 0 && C.every((c) => c.with_role >= c.epochs); } },
  { id: "zones", ic: "🗺️", t: "Зоны", pages: ["epoch", "epochs"], done: (S) => { const it = GD_ITEMS.zones(S); return !!it && it.every((i) => !i.pending); } },
  { id: "cqual", ic: "🎚️", t: "Качество пережатия", pages: ["convert"], done: (S) => { const C = (S.cv && S.cv.cameras) || []; return C.some((c) => c.epochs.some((e) => e.quality.enabled)); } },
];

function gdCompute(S) {
  const O = OV, skips = gdSkipsGet();
  let changed = false;
  const steps = GD_WALKS.map((s) => {
    let done = false, items = null;
    try { done = !!s.done(S, O); } catch (e) { /* state not loaded: treat as not done */ }
    try { items = GD_ITEMS[s.id](S); } catch (e) { items = null; }
    let pend = [], live = [];
    if (items) {
      const open = new Set(items.filter((i) => i.pending).map((i) => i.key));
      // an item that is filled in (or gone) no longer needs its deferral
      for (const k of Object.keys(skips)) if (skips[k].kind === "item" && skips[k].step === s.id && !open.has(k)) { delete skips[k]; changed = true; }
      pend = items.filter((i) => i.pending);
      live = pend.filter((i) => !skips[i.key]);
    }
    const deferred = !done && !!items && pend.length > 0 && live.length === 0;
    return { ...s, isDone: done, items, pend, live, deferred };
  });
  if (changed) gdSkipsPut(skips);
  const deferred = Object.entries(skips).filter(([, v]) => v.kind === "item").map(([key, v]) => ({ key, ...v })).sort((a, b) => a.at - b.at);
  return { steps, deferred };
}

// "Отложено" list (the places skipped with «⏭ Пропустить»): shown on the epochs screen, with a way back
function gdDeferredHtml() {
  const G = GD.S ? gdCompute(GD.S) : null;
  if (!G || !G.deferred.length) return "";
  return `<details class="hint warn gd-defer"><summary><b>⏭️ Отложено: ${G.deferred.length}</b></summary>
    <ul class="gd-dl">${G.deferred.map((d) => `<li><b>${esc(d.t)}</b> <button data-gd="goto" data-key="${esc(d.key)}">Открыть</button> <button data-gd="unskip" data-key="${esc(d.key)}">↩️ Вернуть</button></li>`).join("")}</ul>
    <div class="toolbar"><button data-gd="unskipall">↩️ Вернуть всё</button></div></details>`;
}

function gdNavigate(tg) {
  GD.focus = tg.focus || null;
  GD.tries = 0;
  GD.top = !tg.focus;
  if (location.hash !== tg.hash) location.hash = tg.hash;
  else gdApplyFocus();
}

function gdApplyFocus() {
  if (GD.top) { GD.top = false; window.scrollTo(0, 0); }
  if (!GD.focus) return;
  const el = document.querySelector(GD.focus);
  if (!el) { // the screen may still be loading (an epoch screen fetches its data first): look again for a few seconds
    if ((GD.tries = (GD.tries || 0) + 1) <= 16) setTimeout(gdApplyFocus, 250);
    return;
  }
  GD.focus = null;
  const card = el.closest(".epcard") || el;
  if (card.tagName === "DETAILS") card.open = true;
  card.scrollIntoView({ block: "center", behavior: "smooth" });
  card.classList.add("gd-flash");
  setTimeout(() => card.classList.remove("gd-flash"), 2600);
}

// which walk and item the current screen (or the pressed button) belongs to
function gdCtx(G, btn) {
  const R = currentRoute(), byId = (id) => G.steps.find((s) => s.id === id) || null;
  if (btn && btn.dataset.step) return { step: byId(btn.dataset.step), key: btn.dataset.key || null };
  if (R.page === "epoch") {
    // an epoch without a role belongs to the roles walk; one with a role but without zones, to the zones walk
    const id = R.arg.split("/")[0], rs = byId("roles"), zs = byId("zones");
    const r = rs && rs.items && rs.items.find((x) => x.key === "e:" + id), z = zs && zs.items && zs.items.find((x) => x.key === "z:" + id);
    if (!(r && r.pending) && z && z.pending) return { step: zs, key: "z:" + id };
    return { step: rs, key: "e:" + id };
  }
  if (R.page === "epochs" && R.arg) return { step: byId("bounds"), key: "b:" + R.arg };
  const cur = G.steps.find((s) => !s.isDone && !s.deferred);
  return { step: cur && cur.pages.includes(R.page) ? cur : null, key: null };
}

// the next place after the context: open items of the same walk (cyclic), then the next walk with open items
function gdNext(S, G, ctx) {
  const { step, key } = ctx, skips = gdSkipsGet();
  if (step && step.items && step.items.length) {
    const it = step.items, n = it.length, i0 = key ? it.findIndex((x) => x.key === key) : -1;
    for (let k = 1; k <= n; k++) {
      const x = it[(i0 + k + n) % n];
      if (x.key !== key && x.pending && !skips[x.key]) return { hash: x.hash, focus: x.focus || null, label: x.label, kind: "item", left: step.live.filter((y) => y.key !== key && y.key !== x.key).length };
    }
  }
  const si = step ? G.steps.indexOf(step) : -1;
  const cand = G.steps.filter((s) => s.items && s.live.length && (!step || s.id !== step.id));
  for (const s of [...cand.filter((s) => G.steps.indexOf(s) > si), ...cand.filter((s) => G.steps.indexOf(s) <= si)]) {
    const it = s.live[0];
    if (it) return { hash: it.hash, focus: it.focus || null, label: `${s.ic} ${s.t}`, kind: "step", step: s };
  }
  return null;
}

// what each "💾 Сохранить и дальше" saves first (true = saved, false = stay here)
const GD_SAVERS = {
  epoch: () => saveEpoch(false),
  settings: () => saveSettings(),
  ai: async () => { await aiSave(); return true; },
  cvset: () => cvSettingsSave(),
  cvq: (b) => cvQualitySave(Number(b.dataset.id)),
};

let gdBusy = false;
async function gdFlow(b, skip) {
  if (gdBusy) return;
  gdBusy = true;
  document.body.classList.add("gd-busy");
  try {
    const route = currentRoute();
    if (skip && route.page === "epoch" && EP && EP.dirty && !confirm("Несохранённые правки этой эпохи пропадут. Всё равно пропустить?")) return;
    // on an epoch screen the walk (roles or zones) is decided by what was missing BEFORE saving: giving the epoch a role must not switch the walk
    const pre = route.page === "epoch" && GD.S ? gdCtx(gdCompute(GD.S), b) : null;
    if (!skip && b.dataset.save) {
      let ok = false;
      try { ok = (await GD_SAVERS[b.dataset.save](b)) !== false; } catch (err) { alert(err.message); }
      if (!ok) return;
    }
    const S = await gdLoad(true, ["ep", "td", "se"]);
    if (route.page === "convert" && typeof CV !== "undefined" && CV) S.cv = CV; // the converter screen has just reloaded it
    let G = gdCompute(S);
    const ctx = pre && pre.step ? { step: G.steps.find((s) => s.id === pre.step.id) || null, key: pre.key } : gdCtx(G, b), item = ctx.key && ctx.step && ctx.step.items ? ctx.step.items.find((x) => x.key === ctx.key) : null;
    if (skip) {
      if (!ctx.step) { toast("ℹ️ Здесь нечего пропускать."); return; }
      if (ctx.key && item) gdSkipAdd(ctx.key, { kind: "item", step: ctx.step.id, t: item.label, hash: item.hash, focus: item.focus || null });
      else { toast("ℹ️ Здесь нечего пропускать."); return; }
      G = gdCompute(S);
    } else if (!ctx.key && ctx.step && !ctx.step.isDone) {
      toast(`ℹ️ Сохранено. «${ctx.step.t}» ещё не закончено: откройте следующее место или нажмите «⏭ Пропустить».`);
      return;
    }
    const tg = gdNext(S, G, ctx), left = G.deferred.length;
    const stillOpen = !skip && item && item.pending ? ` Эта запись осталась незаполненной: она вернётся позже (или «⏭ Пропустить»).` : "";
    if (!tg) {
      toast(`🏁 Здесь всё пройдено${left ? `, отложено: ${left} (список на экране «Эпохи»)` : ""}. Дальше смотрите на Путь.${stillOpen}`);
      GD.top = true; location.hash = "#/";
      return;
    }
    toast(`${skip ? "⏭ Отложено. " : "✅ "}${tg.kind === "item" ? `Дальше: ${tg.label}${tg.left ? ` (ещё ${tg.left} после неё)` : ""}.` : `Здесь всё. Следующее: ${tg.label}.`}${stillOpen}`);
    gdNavigate(tg);
  } finally { gdBusy = false; document.body.classList.remove("gd-busy"); }
}

// "дальше: …" preview next to the buttons
function gdHints() {
  const els = document.querySelectorAll("[data-gdhint]");
  if (!els.length || !GD.S) return;
  const G = gdCompute(GD.S);
  for (const el of els) {
    let t = "";
    try {
      const nx = gdNext(GD.S, G, gdCtx(G, el));
      t = nx ? (nx.kind === "item" ? `➡️ дальше: ${nx.label}${nx.left ? ` · ещё ${nx.left}` : ""}` : `➡️ дальше: ${nx.label}`) : "🏁 дальше: всё пройдено";
    } catch (e) { t = ""; }
    el.textContent = t;
  }
}

async function gdRefresh() { if (gdBusy) return; try { await gdLoad(true, ["ep", "td", "se"]); gdHints(); await ptRefresh(); } catch (e) { /* guide is optional */ } }

/** Buttons for a save bar: save and go to the next open place; defer this one. o = {save, step, key, id, primary, label} */
function gdFlowBtns(o) {
  const at = (o.step ? ` data-step="${o.step}"` : "") + (o.key ? ` data-key="${esc(o.key)}"` : "") + (o.id != null ? ` data-id="${o.id}"` : "");
  return `<button class="${o.primary ? "primary" : ""}" data-gd="flow" ${o.save ? `data-save="${o.save}"` : ""}${at} title="${o.save ? "Сохранить и открыть следующее незаполненное место" : "Открыть следующее незаполненное место"}">${o.label || "💾 Сохранить и дальше →"}</button><button data-gd="skip"${at} title="Не заполнять сейчас: отложить и перейти дальше. Список отложенного на экране «Эпохи».">${o.skipLabel || "⏭ Пропустить"}</button>`;
}

// called by app.js after every render()
async function gdAfterRender() {
  gdApplyFocus();
  ptTabs();
  // the strip must not wait for the slow state of the walks
  ptLoad(false).then(ptRenderBar).catch(() => { /* the guide is optional */ });
  try {
    await gdLoad(false);
    gdHints();
    gdApplyFocus();
  } catch (e) { /* guide is optional */ }
}

// ---------------------------------------------------------------- events of the walks
document.addEventListener("click", async (e) => {
  const b = e.target.closest("[data-gd]");
  if (!b) return;
  e.preventDefault();
  switch (b.dataset.gd) {
    case "flow": await gdFlow(b, false); break;
    case "skip": await gdFlow(b, true); break;
    case "unskip": case "unskipall": {
      if (b.dataset.gd === "unskipall") gdSkipsPut({}); else gdSkipDel(b.dataset.key);
      toast("↩️ Вернул в список");
      if (currentRoute().page === "epochs" && !currentRoute().arg) render();
      break;
    }
    case "goto": { const d = gdSkipsGet()[b.dataset.key]; if (d && d.hash) gdNavigate({ hash: d.hash, focus: d.focus || null }); break; }
  }
}, true);
