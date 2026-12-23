"use strict";
// camclean web UI: the path of a camera. The map of cameras (home), one camera with its eight stages
// and ONE next step, the check of places, the travel kit, the AI bench. Prefix fl*.
// Loaded before app.js; uses its helpers (api, esc, $, fb, int, nf, fday, fdate, fdur, toast).

let FL = null, FC = null, flPick = null, flPL = null, flTR = null, flBrush = "walk";
const flUrl = (name, tail = "") => `/api/flow/camera/${encodeURIComponent(name)}${tail}`;
const flCam = (name, tail = "") => `#/cam/${encodeURIComponent(name)}${tail}`;
const flEur = (v) => (v == null ? "?" : v === 0 ? "0 €" : v < 0.005 ? "< 1 цента" : nf(v, 2) + " €");
/** Details live behind this letter: a click opens them, nothing else on the screen moves. */
const flInfo = (text) => `<details class="nfo"><summary title="Подробнее">i</summary><div>${text}</div></details>`;
const flRing = (p, inner, cls = "") => `<span class="ring ${cls}" style="--p:${p}"><b>${inner}</b></span>`;

// what each stage does, for the "i" letter
const FL_WHAT = {
  files: "Программа читает только имена, даты и размеры файлов. На шаре ничего не меняется.",
  frames: "По одному дневному кадру на каждый день. По ним видно, когда камеру переставили.",
  places: "Место — период, когда камера смотрела в одну точку. ∑ границы находит математика, 🤖 имя, тип и зоны предлагает ИИ, 👤 вы проверяете.",
  motion: "∑ Сначала программа учится, что здесь шумит (листва, дождь, экран), потом ищет настоящее движение в каждом клипе. Самый долгий этап: можно останавливать.",
  beings: "∑ YOLO на этом ПК смотрит кадры с движением. 🤖 Спорные кадры без людей уходят ИИ. Птицы не важны.",
  junk: "∑ Клипы без событий склеиваются в карточки, 🤖 второй взгляд ищет забытых зверей, 👤 вы решаете. Файлы двигаются только отдельной кнопкой и только в карантин.",
  film: "Таймлапс: один кадр в день. Хранится на этом ПК.",
  convert: "Оставшееся пережимается в H.265. Оригинал уходит в карантин после проверки копии.",
};
const FL_LEVEL = { math: ["∑", "математика на этом ПК"], ai: ["🤖", "искусственный интеллект"], you: ["👤", "вы"] };

// ================================================================= 🗺️ the map
async function pMap() {
  FL = await api("/api/flow");
  const C = FL.cameras.filter((c) => c.files > 0 || c.pct > 0);
  if (!FL.share.ok && !C.length) {
    view.innerHTML = `<div class="hero"><div class="scan"></div><h2>📡 Где лежат записи?</h2>
      <p>Папка, в которой у каждой камеры своя папка: на NAS, диске или карте памяти.</p>
      <div class="toolbar"><input type="text" id="fl-root" placeholder="\\\\сервер\\папка или D:\\камеры" value="${esc((OV && OV.root) || "")}" style="max-width:420px"><button class="big" data-fl="root">Подключить</button></div>
      <p class="muted" id="fl-rootres">${esc(FL.share.error || "")}</p></div>`;
    return;
  }
  const t = C.reduce((a, c) => ({ b: a.b + c.bytes, f: a.f + c.freed, o: a.o + c.open_bytes, ap: a.ap + c.approved_bytes, done: a.done + (c.next.kind === "done"), seen: a.seen + c.found }), { b: 0, f: 0, o: 0, ap: 0, done: 0, seen: 0 });
  const best = flBest(C);
  const rest = C.filter((c) => c !== best).sort((a, b) => (b.pct > 0 && b.pct < 100) - (a.pct > 0 && a.pct < 100) || a.bytes - b.bytes);
  const unread = [...FL.unread, ...FL.cameras.filter((c) => !C.includes(c)).map((c) => c.name)];
  view.innerHTML = `
    <div class="stat-row">
      <div class="stat"><b>${t.done}<i>/${C.length + unread.length}</i></b><span>камер готово</span></div>
      <div class="stat"><b>${fb(t.b)}</b><span>в архиве</span></div>
      <div class="stat hot"><b>${fb(t.f + t.ap)}</b><span>${t.f ? "освобождено" : "отобрано на выброс"}</span></div>
      <div class="stat"><b>${int(t.seen)}</b><span>людей и зверей</span></div>
      <a class="stat link" href="#/travel"><b>🧳</b><span>взять в дорогу</span></a>
    </div>
    ${best ? `<a class="lead" href="${flCam(best.name)}">
        <span class="face">${flFace(best)}</span>
        <span class="lead-b"><small>▶ ВЕДЁМ ЭТУ КАМЕРУ</small><h2>${esc(best.name)}</h2><span class="muted">${fb(best.bytes)} · ${int(best.files)} клипов</span>${flMini(best)}<span class="go">${esc(best.next.label)} →</span></span>
        ${flRing(best.pct, best.pct + "%", "xl")}</a>` : ""}
    <div class="cams">${rest.map(flCard).join("")}
      ${unread.map((n) => `<a class="cam new" href="${flCam(n)}"><span class="face"><i>📷</i></span><b>${esc(n)}</b><small>ещё не читали</small></a>`).join("")}</div>
    ${unread.length > 1 ? `<div class="toolbar"><button data-fl="readall">📂 Узнать размеры всех камер (${unread.length})</button>${flInfo("Программа прочитает имена и размеры файлов всех новых камер: так видно, какая камера маленькая и с какой удобно начать. На большом архиве это минуты.")}</div>` : ""}`;
}

/** One camera at a time: the one already begun, else a small one that has something to learn from. */
function flBest(C) {
  const open = C.filter((c) => c.next.kind !== "done");
  const begun = open.filter((c) => c.stops.slice(1).some((s) => s.pct > 0)).sort((a, b) => b.pct - a.pct || a.bytes - b.bytes);
  return begun[0] || open.filter((c) => c.files >= 50).sort((a, b) => a.bytes - b.bytes)[0] || open[0] || null;
}
const flFace = (c) => (c.face != null ? `<img loading="lazy" src="/api/frame/${c.id}/${c.face}" alt="">` : "<i>📷</i>");
const flMini = (c) => `<span class="mini">${c.stops.map((s) => `<i class="${s.state}" title="${esc(s.title)}: ${s.pct} %" style="--p:${s.pct}">${s.icon}</i>`).join("")}</span>`;
function flCard(c) {
  return `<a class="cam ${c.next.kind === "done" ? "done" : ""}" href="${flCam(c.name)}"><span class="face">${flFace(c)}<em>${c.pct}%</em></span>
    <b>${esc(c.name)}</b><small>${fb(c.bytes)}${c.next.kind === "open" ? " · 👤 ждёт вас" : ""}</small>${flMini(c)}</a>`;
}

// ================================================================= one camera
async function pCam(arg) {
  const [name, sub] = arg.split("/");
  if (sub === "places") return pPlaces(name);
  FC = null;
  try { FC = await api(flUrl(name)); } catch (e) { /* not read yet */ }
  if (!FC) {
    view.innerHTML = `<p class="crumb"><a href="#/">🗺️ Камеры</a></p><div class="hero"><div class="scan"></div><h2>📷 ${esc(name)}</h2><p>Эту камеру программа ещё не видела.</p><button class="big" data-fl="run" data-cam="${esc(name)}">▶ Начать</button></div>`;
    return;
  }
  if (!flPick || flPick.cam !== name) flPick = { cam: name, stage: null };
  flDraw();
}

const flMine = () => MJOB && MJOB.running && MJOB.kind === "camera" && MJOB.extra && FC && MJOB.extra.camera === FC.name;
const flBusy = () => (MJOB && MJOB.running) || (SJOB && SJOB.running) || (JOB && JOB.running) || (EJOB && EJOB.running) || (CJOB && CJOB.running) || (AJOB && AJOB.running);

function flDraw() {
  const c = FC, n = c.next, cur = flPick.stage || (c.stops.some((s) => s.id === n.id) ? n.id : "junk");
  view.innerHTML = `
    <p class="crumb"><a href="#/">🗺️ Камеры</a> / <b>${esc(c.name)}</b></p>
    <div class="deckhead">
      <div class="face hud">${flFace(c)}<div class="scan"></div><span class="tl">${esc(c.name)}</span><span class="br">${fdate(c.first)} – ${fdate(c.last)}</span></div>
      <div class="now" id="fl-now">${flNow()}</div>
    </div>
    <div class="way">${c.stops.map((s, i) => `<button class="stop ${s.state} ${s.id === n.id ? "cur" : ""} ${s.id === cur ? "sel" : ""} ${s.optional ? "opt" : ""}" data-fl="stage" data-id="${s.id}">
        ${i ? '<u></u>' : ""}${flRing(s.pct, s.state === "done" ? "✓" : s.icon)}<b>${s.title}</b><small>${esc(s.sub)}</small></button>`).join("")}</div>
    <div class="pane" id="fl-pane">${flPane(cur)}</div>
    ${flPacksHtml(c.packs.filter((p) => p.state !== "done" && p.state !== "dropped"), c.keys)}`;
}

/** The only helper of the program: what is going on, or the one thing to do. */
function flNow() {
  const c = FC, n = c.next, j = MJOB;
  if (flMine()) {
    const el = Math.max(1, Date.now() / 1000 - j.started), p = j.todo ? Math.min(100, (100 * j.done) / j.todo) : 0;
    const left = j.unit_secs && j.todo > j.done ? ((j.todo - j.done) * j.unit_secs) / Math.max(1, j.workers) : null;
    return `<small class="live">● РАБОТАЕТ</small><h2>${esc(j.step || "Готовлюсь")}</h2>
      <div class="beam"><i style="width:${p}%"></i></div>
      <p>${j.todo ? `<b>${int(j.done)}</b> из ${int(j.todo)}` : "считаю…"}${left ? ` · осталось ≈ ${fdur(left)}` : ` · идёт ${fdur(el)}`}${j.share_waiting ? " · ⏳ жду шару" : ""}</p>
      <div class="toolbar"><button data-fl="stop" ${j.stopping ? "disabled" : ""}>${j.stopping ? "Останавливаю…" : "⏸ Прервать"}</button><span class="muted">Можно закрыть: всё сохраняется</span></div>${flNotes(j.notes)}`;
  }
  const busy = flBusy();
  const err = c.run && c.run.error ? `<p class="err">❌ ${esc(c.run.error)}</p>` : "";
  const btn = n.kind === "auto" ? `<button class="big" data-fl="run" data-cam="${esc(c.name)}" ${busy ? "disabled" : ""}>▶ ${esc(n.label)}</button>`
    : n.kind === "open" ? `<a class="big" href="${n.id === "places" ? flCam(c.name, "/places") : `#/deck/${encodeURIComponent(c.name)}`}">👤 ${esc(n.label)} →</a>`
    : n.kind === "move" ? `<button class="big" data-fl="move" data-cam="${esc(c.name)}" ${busy ? "disabled" : ""}>🗄️ ${esc(n.label)}</button>`
    : `<a class="big ok" href="#/">✅ К следующей камере →</a>`;
  return `<small>${n.kind === "done" ? "ГОТОВО" : "СЕЙЧАС"}</small><h2>${esc(n.kind === "done" ? "Камера разобрана" : n.label)}</h2><p>${esc(n.why)}</p>${err}
    <div class="toolbar">${btn}${busy ? '<span class="muted">⏳ занято другой работой</span>' : ""}</div>${flNotes(c.run && c.run.notes)}`;
}
/** Only what the rest of the screen does not say already. */
const flNotes = (list, n = (list || []).filter((x) => !/^(👤|📦)/.test(x))) => (n.length ? `<ul class="log">${n.slice(-4).map((x) => `<li>${esc(x)}</li>`).join("")}</ul>` : "");

function flPane(id) {
  const c = FC, s = c.stops.find((x) => x.id === id);
  const lv = s.levels.split(",").map((l) => `<span class="lv" title="${FL_LEVEL[l][1]}">${FL_LEVEL[l][0]}</span>`).join("");
  const open = { places: [flCam(c.name, "/places"), "📍 Открыть места"], beings: [`#/findings`, "🦊 Смотреть находки"], junk: [`#/deck/${encodeURIComponent(c.name)}`, "🎯 Карточки"], convert: ["#/convert", "🎞️ Конвертер"], files: [`#/camera/${encodeURIComponent(c.name)}`, "📊 По дням"], frames: [`#/epochs/${encodeURIComponent(c.name)}`, "🖼️ Лента кадров"], motion: null, film: null }[id];
  const redo = { frames: "взять кадры заново", places: "сбросить имена и зоны, найти границы заново", motion: "посчитать движение заново", beings: "искать заново", junk: "снять свои решения" }[id];
  const lock = s.state === "locked";
  const facts = {
    beings: `<div class="facts"><span><b>${int(c.found)}</b> найдено</span><span><b>${int(c.unsure)}</b> спорных</span></div>`,
    junk: `<div class="facts"><span><b>${fb(c.open_bytes)}</b> ждёт решения</span><span><b>${fb(c.approved_bytes)}</b> одобрено</span><span><b>${fb(c.freed)}</b> в карантине и удалено</span></div>`,
    film: `<div class="films">${c.films_list.map(flFilm).join("") || '<p class="muted">Фильма ещё нет</p>'}</div>`,
  }[id] || "";
  return `<div class="pane-h"><h3>${s.icon} ${s.title}</h3>${lv}${flInfo(FL_WHAT[id])}<span class="sp"></span>
      ${open && !lock ? `<a class="btn" href="${open[0]}">${open[1]}</a>` : ""}
      ${id === "film" && !lock ? `<button data-fl="film" data-hd="0" ${flBusy() ? "disabled" : ""}>🎬 Черновик</button><button data-fl="film" data-hd="1" ${flBusy() ? "disabled" : ""} title="Кадры 720p берутся из самих записей: дольше">🎬 HD</button>` : id === "files" ? `<button data-fl="refresh" ${flBusy() ? "disabled" : ""}>🔄 Прочитать новые</button>` : ""}
      ${["places", "beings", "junk"].includes(id) && !lock ? `<button data-fl="pack" data-kind="${{ places: "scenes", beings: "clips", junk: "blocks" }[id]}" ${flBusy() ? "disabled" : ""} title="Кадры и задание для Gemini, OpenRouter или Claude Code">📦 Спросить ИИ</button>` : ""}
      ${redo && s.pct > 0 ? `<button class="ghost" data-fl="redo" data-id="${id}" data-text="${redo}" ${flBusy() ? "disabled" : ""}>↻ Переделать</button>` : ""}</div>
    ${lock ? '<p class="muted">🔒 Откроется после предыдущих этапов</p>' : facts}`;
}

const flFilm = (f) => `<figure class="film"><video controls preload="metadata" src="/api/film/${f.id}#t=0.5"></video><figcaption><b>${esc(f.title)}</b><small>${int(f.frames)} кадров · ${fb(f.bytes)} · снят за ${fdur(f.secs || 0)}</small><button class="ghost" data-fl="filmdel" data-id="${f.id}" title="Удалить фильм">🗑️</button></figcaption></figure>`;

// ---------------------------------------------------------------- packs: who answers
const FL_PACK = { scenes: "📍 имена и зоны мест", clips: "🦊 спорные клипы", blocks: "🗂️ второй взгляд на мусор" };
const FL_EX = { claude: "Claude Code", gemini: "Gemini", openrouter: "OpenRouter" };

function flPacksHtml(list, keys = {}) {
  if (!list.length) return "";
  const by = (p, ex, ic) => `<button data-fl="ask" data-id="${p.id}" data-ex="${ex}" ${keys[ex] ? `disabled title="${esc(keys[ex])}"` : ""}>${ic} ${FL_EX[ex]} <i>${keys[ex] ? "нет ключа" : flEur((p.est || {})[ex])}</i></button>`;
  return `<h3>📦 Ждут ответа ИИ ${flInfo("Пакет — папка с картинками и готовым заданием. Кадры с людьми в него не попадают: их отсеивает YOLO на этом ПК. Отвечает любой: Gemini и OpenRouter — по кнопке, Claude Code — вставьте строку в чат на этом ПК. Ответ программа подхватит сама за 15 секунд.")}</h3>
    <div class="packs">${list.map((p) => {
      return `<div class="pack"><div><b>${FL_PACK[p.kind] || p.kind}</b><small>${esc(p.camera)} · ${int(p.images)} картинок${p.locked ? ` · 🔒 ${int(p.locked)} остались на ПК` : ""}</small>${p.error ? `<small class="err">${esc(p.error)}</small>` : ""}</div>
        <button data-fl="say" data-say="${esc(p.say)}">📋 Claude Code <i>по подписке</i></button>
        ${by(p, "gemini", "☁️")}${by(p, "openrouter", "🌐")}</div>`;
    }).join("")}</div>`;
}

// ================================================================= 📍 places
const PL_COLS = "ABCDEFGHIJ", PL_ROWS = 6;

async function pPlaces(name) {
  const d = await api(flUrl(name, "/places"));
  let packs = [], keys = {};
  try { const c = await api(flUrl(name)); keys = c.keys; packs = c.packs.filter((p) => p.kind === "scenes" && p.state === "ready"); } catch (e) { /* optional */ }
  flPL = { name, cam: d.camera.id, roles: d.roles, dirty: false, items: d.epochs.map((e) => {
    const ai = !e.ok && e.ai ? e.ai : null;
    const has = e.walk.length || e.noise.length;
    return { id: e.id, start: e.start, end: e.end, clips: e.clips, bytes: e.bytes, samples: e.samples || [], ok: e.ok, ai: e.ai, first: e.idx === 0,
      day: (e.ai && e.ai.day) || (e.samples || [])[Math.floor((e.samples || []).length / 2)] || e.start,
      name: e.name || (ai && ai.name) || "", role: e.role || (ai && ai.role) || "", same: !!(ai && ai.same && e.idx > 0),
      walk: new Set(has ? e.walk : (ai && ai.walk) || []), noise: new Set(has ? e.noise : (ai && ai.noise) || []), touched: !has && !!ai, open: !e.ok };
  }) };
  view.innerHTML = `<p class="crumb"><a href="#/">🗺️ Камеры</a> / <a href="${flCam(name)}">${esc(name)}</a> / <b>📍 Места</b></p>
    <div class="pane-h"><h2>Где стояла камера</h2>${flInfo("Каждая карточка — период с одним видом. Проверьте тип места и зоны. <b>Зелёное</b> — здесь может пройти человек или зверь. <b>Красное</b> — шум: листва, экран, дорога. Если зон нет, программа смотрит на весь кадр. Рисуйте мышью прямо по картинке; повторный щелчок стирает.")}<span class="sp"></span>
      <span class="brush"><button data-fl="brush" data-b="walk" class="${flBrush === "walk" ? "on" : ""}">🟩 ходят</button><button data-fl="brush" data-b="noise" class="${flBrush === "noise" ? "on" : ""}">🟥 шум</button></span></div>
    ${flPacksHtml(packs, keys)}
    <div id="fl-places">${flPL.items.map(plCard).join("")}</div>
    <div class="savebar"><button class="big" data-fl="plsave">✅ Всё верно</button><span class="muted" id="fl-plinfo"></span></div>`;
  plInfo();
}

function plCard(p, i) {
  const ai = p.ai;
  const cells = [];
  for (let r = 1; r <= PL_ROWS; r++) for (const c of PL_COLS) { const k = c + r; cells.push(`<i data-cell="${k}" class="${p.walk.has(k) ? "w" : p.noise.has(k) ? "n" : ""}"></i>`); }
  return `<div class="place ${p.ok ? "ok" : ""} ${p.same ? "same" : ""}" data-pl="${i}">
    <div class="pic"><img src="/api/frame/${flPL.cam}/${p.day}" alt=""><div class="cells">${cells.join("")}</div></div>
    <div class="pl-b">
      <div class="pl-h"><small>${fday(p.start)} – ${fday(p.end)} · ${int(p.clips)} клипов · ${fb(p.bytes)}</small>${p.ok ? '<span class="badge ok">✓ проверено</span>' : ai ? `<span class="badge run" title="${esc(ai.note || "")}">🤖 ${FL_EX[ai.by] || esc(ai.by || "")}${ai.conf != null ? " " + nf(ai.conf * 100) + "%" : ""}</span>` : ""}</div>
      ${p.first ? "" : `<label class="tgl"><input type="checkbox" data-plsame ${p.same ? "checked" : ""}> 🔗 то же место, что выше</label>`}
      <div class="pl-f"><input type="text" data-plname value="${esc(p.name)}" placeholder="Название места">
      <div class="chips">${flPL.roles.map((r) => `<button data-plrole="${r.id}" class="${p.role === r.id ? "on" : ""}" title="${esc(r.text)}">${r.emoji} ${esc(r.label)}</button>`).join("")}</div>
      <div class="days">${[...new Set(p.samples)].slice(0, 5).map((d) => `<img data-plday="${d}" class="${d === p.day ? "on" : ""}" title="${fday(d)}" src="/api/frame/${flPL.cam}/${d}">`).join("")}</div></div>
    </div></div>`;
}
const plOf = (el) => { const b = el.closest("[data-pl]"); return b && flPL ? flPL.items[Number(b.dataset.pl)] : null; };
function plInfo() {
  const need = flPL.items.filter((p) => !p.same && !p.role).length, el = $("#fl-plinfo");
  if (el) el.textContent = need ? `выберите тип: осталось ${need}` : `мест: ${flPL.items.filter((p) => !p.same).length}`;
  const b = $('[data-fl="plsave"]'); if (b) b.disabled = need > 0;
}
function plPaint(cell, p, erase) {
  const k = cell.dataset.cell, set = p[flBrush], other = p[flBrush === "walk" ? "noise" : "walk"];
  other.delete(k); erase ? set.delete(k) : set.add(k);
  cell.className = p.walk.has(k) ? "w" : p.noise.has(k) ? "n" : "";
  p.touched = true; flPL.dirty = true;
}
let plDrag = null;
document.addEventListener("pointerdown", (e) => {
  const cell = e.target.closest && e.target.closest("[data-cell]"), p = cell && plOf(cell);
  if (!p) return;
  e.preventDefault();
  plDrag = { p, erase: p[flBrush].has(cell.dataset.cell) };
  plPaint(cell, p, plDrag.erase);
});
document.addEventListener("pointermove", (e) => {
  if (!plDrag) return;
  const cell = (document.elementFromPoint(e.clientX, e.clientY) || document.body).closest("[data-cell]");
  if (cell && plOf(cell) === plDrag.p) plPaint(cell, plDrag.p, plDrag.erase);
});
document.addEventListener("pointerup", () => (plDrag = null));
document.addEventListener("input", (e) => { if (e.target.matches("[data-plname]")) { plOf(e.target).name = e.target.value; flPL.dirty = true; } });
document.addEventListener("change", (e) => {
  if (e.target.matches("[data-plsame]")) { const p = plOf(e.target); p.same = e.target.checked; flPL.dirty = true; e.target.closest(".place").classList.toggle("same", p.same); plInfo(); }
  if (e.target.matches("[data-trcam]")) { e.target.checked ? flTR.pick.add(e.target.dataset.trcam) : flTR.pick.delete(e.target.dataset.trcam); trSum(); }
  if (e.target.matches("#tr-dst")) { flTR.dst = e.target.value; trSum(); }
});

async function plSave() {
  const items = flPL.items.map((p) => ({ id: p.id, same: p.same, name: p.name, role: p.role, ...(p.touched ? { walk: [...p.walk], noise: [...p.noise] } : {}) }));
  await api(flUrl(flPL.name, "/places"), { items });
  flPL.dirty = false;
  toast("✅ места сохранены");
  location.hash = flCam(flPL.name);
}

// ================================================================= 🧳 the travel kit
const TR_SIZES = [32, 64, 128, 256, 512, 1000];
async function pTravel() {
  const gib = (flTR && flTR.gib) || 128;
  const d = await api(`/api/travel?gib=${gib * 0.9}`);
  flTR = { gib, d, dst: (flTR && flTR.dst) || "E:\\камеры", pick: new Set(d.cameras.filter((c) => c.take).map((c) => c.name)) };
  const max = Math.max(...d.cameras.map((c) => c.bytes), 1);
  view.innerHTML = `<p class="crumb"><a href="#/">🗺️ Камеры</a> / <b>🧳 В дорогу</b></p>
    <div class="pane-h"><h2>Что взять с собой</h2>${flInfo("Маленькие камеры берутся первыми: так в дороге можно пройти весь путь несколько раз и отладить методику. Копия — это только чтение: на шаре ничего не меняется. Потом в Настройках укажите папку на диске вместо шары.")}</div>
    <div class="chips sizes">${TR_SIZES.map((g) => `<button data-fl="trsize" data-g="${g}" class="${g === gib ? "on" : ""}">${g >= 1000 ? "1 ТБ" : g + " ГБ"}</button>`).join("")}</div>
    ${d.cameras.length ? `<div class="trlist">${d.cameras.map((c) => `<label><input type="checkbox" data-trcam="${esc(c.name)}" ${c.take ? "checked" : ""}><b>${esc(c.name)}</b><span class="meter"><i style="width:${(100 * c.bytes) / max}%"></i></span><span>${fb(c.bytes)}</span><small>${int(c.files)} клипов</small></label>`).join("")}</div>
    <div class="pane"><div class="pane-h"><h3 id="tr-sum"></h3><span class="sp"></span><input type="text" id="tr-dst" value="${esc(flTR.dst)}" style="max-width:240px" title="Куда копировать"><button data-fl="trcopy">📋 Скопировать команды</button></div><pre id="tr-cmd"></pre></div>`
    : '<div class="hint">Сначала узнайте размеры камер: 🗺️ Камеры → «Узнать размеры всех камер».</div>'}`;
  trSum();
}
function trSum() {
  const L = flTR.d.cameras.filter((c) => flTR.pick.has(c.name)), b = L.reduce((a, c) => a + c.bytes, 0), el = $("#tr-sum");
  if (!el) return;
  const over = b > flTR.gib * 1e9 * 0.98;
  el.innerHTML = `${over ? "⚠️ " : "🧳 "}${L.length} камер · ${fb(b)}${over ? " — не поместится" : ""}`;
  const root = flTR.d.root.replace(/[\\/]+$/, "");
  $("#tr-cmd").textContent = L.map((c) => `robocopy "${root}\\${c.name}" "${flTR.dst.replace(/[\\/]+$/, "")}\\${c.name}" /E /COPY:DAT /DCOPY:T /R:2 /W:5 /MT:8`).join("\n");
}

// ================================================================= 🤖 the AI bench
async function pBench() {
  const d = await api("/api/packs"), s = d.score || [];
  const wait = d.packs.filter((p) => p.state === "ready" || p.state === "building");
  view.innerHTML = `<h2>🤖 ИИ-стенд ${flInfo("Один и тот же пакет можно дать нескольким исполнителям. «Совпало» — доля ответов, с которыми вы согласились. Так видно, кто работает лучше за меньшие деньги.")}</h2>
    <div class="stat-row"><div class="stat"><b>${flEur(d.spent_eur)}</b><span>потрачено из ${nf(d.budget_eur, 0)} €</span></div><div class="stat"><b>${wait.length}</b><span>пакетов ждут ответа</span></div>
</div>
    <div class="pane"><div class="pane-h"><h3>Кто отвечает сам</h3>${flInfo("Выбранный ИИ автопилот спрашивает без вас, в пределах бюджета. «Никто» — пакеты просто ждут: отвечаете кнопкой или через Claude Code.")}<span class="sp"></span>
      <div class="chips">${[["gemini", "☁️ Gemini"], ["openrouter", "🌐 OpenRouter"], ["none", "✋ никто"]].map(([id, t]) => { const on = d.cloud === "on" && d.executor !== "none" ? d.executor === id : id === "none"; return `<button data-fl="exec" data-ex="${id}" class="${on ? "on" : ""}" ${d.keys[id] ? `title="${esc(d.keys[id])}"` : ""}>${t}${d.keys[id] ? " · нет ключа" : ""}</button>`; }).join("")}</div></div></div>
    ${s.length ? `<table><tr><th>Кто</th><th>Задача</th><th class="n">Ответов</th><th>Совпало с вами</th><th class="n">Стоимость</th><th class="n">Секунд на пакет</th></tr>
      ${s.map((x) => `<tr><td><b>${FL_EX[x.executor] || esc(x.executor)}</b> <small class="muted">${esc(x.model || "")}</small></td><td>${FL_PACK[x.kind] || esc(x.kind)}</td><td class="n">${int(x.items)}</td><td>${x.judged ? `<span class="meter"><i style="width:${(100 * x.agree) / x.judged}%"></i></span> ${int(x.agree)}/${int(x.judged)}` : '<span class="muted">ещё нет ваших решений</span>'}</td><td class="n">${flEur(x.cost_eur)}</td><td class="n">${x.ms ? nf(x.ms / 1000 / Math.max(1, x.packs || 1), 0) : "—"}</td></tr>`).join("")}</table>` : '<div class="hint">Ответов пока нет. Пакеты готовит автопилот камеры на этапах «Места», «Люди и звери» и «Мусор».</div>'}
    ${wait.length ? `<div class="toolbar"><button class="primary" data-fl="say" data-say="${esc(d.say_all)}">📋 Все пакеты — в один чат Claude Code</button><button data-fl="poll">🔄 Проверить ответы</button></div>` : ""}
    ${flPacksHtml(wait, d.keys)}`;
}

// ================================================================= 🏆 trophies, 🔧 workshop
async function pTrophies() {
  const [f, n] = await Promise.all([api("/api/films"), api("/api/findings?limit=24&trophies=1").catch(() => null)]);
  const L = (n && (n.items || n.findings)) || [];
  view.innerHTML = `<h2>🏆 Трофеи</h2>
    <h3>🎬 Фильмы</h3><div class="films">${f.films.map(flFilm).join("") || '<p class="muted">Первый фильм появится, когда камера пройдёт этап «Фильм».</p>'}</div>
    <h3>🦊 Звери и люди <a class="btn" href="#/findings">все →</a></h3>
    <div class="shots">${L.slice(0, 24).map((x) => { const d = x.det || x; const cam = x.camera_id ?? x.cam, p = x.path ?? x.p; return `<figure class="clip" data-clip="${esc(p)}" data-cam="${cam}"><div class="shot"><img loading="lazy" src="/api/thumb?cam=${cam}&p=${encodeURIComponent(p)}&t=${frameAt(x)}"></div><button data-m2="play" title="Смотреть">▶</button><small>${esc(detText(d) || "")}</small></figure>`; }).join("") || '<p class="muted">Пока никого.</p>'}</div>`;
}

const FL_TOOLS = [["#/overview", "📊", "Обзор архива"], ["#/epochs", "📍", "Эпохи вручную"], ["#/stages", "🧪", "Этапы вручную"], ["#/findings", "🦊", "Все находки"], ["#/quarantine", "🗄️", "Карантин"], ["#/convert", "🎞️", "Конвертер"], ["#/monthly", "📅", "Раз в месяц"], ["#/learn", "🧠", "Обучение порогов"], ["#/ai", "🤖", "ИИ-стенд"]];
function pWorkshop() {
  view.innerHTML = `<h2>🔧 Мастерская</h2><p class="sub">Тонкая работа вручную. Для обычного пути это не нужно.</p><div class="tools">${FL_TOOLS.map((t) => `<a href="${t[0]}"><b>${t[1]}</b>${t[2]}</a>`).join("")}</div>`;
}

// ================================================================= live refresh and clicks
async function flTick(route) {
  const nav = $("#navlive"); if (nav) nav.textContent = MJOB && MJOB.running && MJOB.kind === "camera" ? "●" : "";
  if (route.page !== "cam" || !FC || /\/places$/.test(route.arg)) return;
  const mine = flMine(), el = $("#fl-now");
  if (el && mine) el.innerHTML = flNow();
  // stage rings follow the work, but not on every tick
  if (mine && (!FC.at || Date.now() - FC.at > 6000)) { const n = FC.name; const c = await api(flUrl(n)); c.at = Date.now(); if (currentRoute().page === "cam" && FC && FC.name === n) { FC = c; flDraw(); } }
}

async function flClick(b) {
  const a = b.dataset.fl, cam = b.dataset.cam || (FC && FC.name);
  switch (a) {
    case "root": {
      const root = $("#fl-root").value, r = await api("/api/check-root?path=" + encodeURIComponent(root));
      if (!r.ok) { $("#fl-rootres").textContent = "❌ " + r.error; return; }
      await api("/api/settings", { root }); toast(`✅ камер: ${r.cameras.length}`); return render();
    }
    case "readall": await api("/api/index/start", { cameras: [...FL.unread, ...FL.cameras.filter((c) => !c.files).map((c) => c.name)] }); lastRunning = true; return poll();
    case "run": flPick = { cam, stage: null }; await api(flUrl(cam, "/start"), {}); lastRunning = true; await poll(); return render();
    case "refresh": await api(flUrl(cam, "/start"), { refresh: true }); lastRunning = true; await poll(); return render();
    case "stop": await api("/api/flow/stop", {}); return poll();
    case "stage": flPick.stage = b.dataset.id; return flDraw();
    case "move":
      if (!confirm(`Перенести одобренное (${fb(FC.approved_bytes)}) в карантин на шаре?\n\nФайлы не удаляются: их можно вернуть.`)) return;
      await api("/api/blocks/move", { camera: cam }); lastRunning = true; toast("🗄️ перенос начат"); return poll();
    case "redo": {
      if (!confirm(`«${FC.stops.find((s) => s.id === b.dataset.id).title}»: ${b.dataset.text}?\n\nФайлы на шаре не меняются. Копия ваших решений сохранится.`)) return;
      const r = await api(flUrl(cam, "/redo"), { stage: b.dataset.id }); toast("↻ " + r.text); flPick.stage = null; return render();
    }
    case "film": await api(flUrl(cam, "/film"), { hd: b.dataset.hd === "1" }); lastRunning = true; toast("🎬 снимаю"); return poll();
    case "filmdel": if (!confirm("Удалить этот фильм с ПК?")) return; await api(`/api/film/${b.dataset.id}/delete`, {}); return render();
    case "pack": await api(flUrl(cam, "/pack"), { kind: b.dataset.kind }); lastRunning = true; toast("📦 готовлю кадры"); return poll();
    case "say": await flCopy(b.dataset.say); return toast("📋 Скопировано. Вставьте в чат Claude Code на этом ПК; ответ появится здесь сам");
    case "ask": {
      b.disabled = true; const t = b.innerHTML; b.textContent = "⏳ думает…";
      try { const r = await api(`/api/pack/${b.dataset.id}/ask`, { executor: b.dataset.ex }); toast(`🤖 ответов: ${r.answered}`); await render(); } finally { b.disabled = false; b.innerHTML = t; }
      return;
    }
    case "exec": await api("/api/ai/settings", b.dataset.ex === "none" ? { executor: "none" } : { executor: b.dataset.ex, cloud: "on" }); return render();
    case "poll": { const r = await api("/api/packs/poll", {}); toast(r.new ? `✅ новых ответов: ${r.new}` : "Ответов пока нет"); return render(); }
    case "brush": flBrush = b.dataset.b; document.querySelectorAll('[data-fl="brush"]').forEach((x) => x.classList.toggle("on", x === b)); return;
    case "plsave": return plSave();
    case "trsize": flTR.gib = Number(b.dataset.g); return pTravel();
    case "trcopy": await flCopy($("#tr-cmd").textContent); return toast("📋 Команды скопированы: вставьте в PowerShell");
  }
}
async function flCopy(t) {
  try { await navigator.clipboard.writeText(t); } catch (e) { const x = document.createElement("textarea"); x.value = t; document.body.append(x); x.select(); document.execCommand("copy"); x.remove(); }
}
document.addEventListener("click", async (e) => {
  const role = e.target.closest("[data-plrole]"), day = e.target.closest("[data-plday]");
  if (role) { const p = plOf(role); p.role = role.dataset.plrole; flPL.dirty = true; role.parentElement.querySelectorAll("button").forEach((x) => x.classList.toggle("on", x === role)); return plInfo(); }
  if (day) { const p = plOf(day); p.day = Number(day.dataset.plday); day.closest(".place").querySelector(".pic img").src = day.src; day.parentElement.querySelectorAll("img").forEach((x) => x.classList.toggle("on", x === day)); return; }
  // one open "i" at a time
  document.querySelectorAll("details.nfo[open]").forEach((d) => { if (!d.contains(e.target)) d.open = false; });
  const b = e.target.closest("[data-fl]");
  if (!b || b.disabled) return;
  try { await flClick(b); } catch (err) { alert(err.message); }
});
window.addEventListener("beforeunload", (e) => { if (flPL && flPL.dirty && /\/places$/.test(currentRoute().arg)) e.preventDefault(); });
