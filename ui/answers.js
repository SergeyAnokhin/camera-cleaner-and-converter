"use strict";
// camclean web UI: "Разобрать ответы Claude" (#/bridge/answers). One feed of cards, grouped by camera and ordered by time: a boundary
// (before / after with the overlay, the measured shift, Claude's decision) or an epoch (role, name, zones over the background, share of alarms
// before -> after). A card counts as "looked at" when it was opened or ticked; "Принять просмотренное" takes only those, and the server
// asks again. Nothing is applied by itself, and before a batch the app makes a copy it can be taken back from.
// Loaded after bridge.js; uses api, esc, int, toast, view, $, fday, roleBadge, ensureRoles, AL_LIGHT, alChipOf, alPct, cfZonesSvg, EP_BUDGET, epCls, epBudgetNote.

const AN = { feed: null, viewed: new Set(), mark: {}, action: {}, skip: new Set(), busy: false, filter: "all" };
const AN_STORE = "camclean.answers.viewed";
try { (JSON.parse(localStorage.getItem(AN_STORE) || "[]")).forEach((k) => AN.viewed.add(k)); } catch (e) { /* no storage */ }
const anSave = () => { try { localStorage.setItem(AN_STORE, JSON.stringify([...AN.viewed].slice(-600))); } catch (e) { /* no storage */ } };

const AN_ACT = { keep: ["✅", "оставить границу"], merge: ["🔗", "склеить с предыдущей"], move: ["↔️", "сдвинуть дату"] };
const AN_SHIFT = { same: "камера стоит на месте", nudge: "слегка сдвинули", moved: "вид другой, сцена та же", unmatched: "совпадения нет" };
const AN_STATE = { new: "", skipped: '<span class="badge">⏭ пропущено</span>', accepted: '<span class="badge ok">✅ принято</span>', rejected: '<span class="badge">🚫 отклонено</span>' };

const anDay = (iso) => fday(Math.round(Date.parse(iso) / 864e5));
// ticked by the user, or preselected when the measure supports Claude's word
const anEffective = (c) => (AN.mark[c.key] !== undefined ? AN.mark[c.key] : c.preselect ? "accept" : null);
const anIsSkip = (c) => AN.skip.has(c.key) || c.state === "skipped";
const anOpen = () => (AN.feed ? AN.feed.cards : []);

function anView(c, on) { // looked at: the card was opened or ticked
  if (on) AN.viewed.add(c.key); else AN.viewed.delete(c.key);
  anSave();
}

function anCardState(c) {
  if (c.state === "accepted" || c.state === "rejected") return AN_STATE[c.state];
  if (AN.skip.has(c.key) || c.state === "skipped") return AN_STATE.skipped;
  const m = anEffective(c);
  if (m === "reject") return '<span class="badge bad">🚫 отклонить</span>';
  if (!AN.viewed.has(c.key)) return '<span class="badge warn">👁️ не просмотрено</span>';
  return m === "accept" ? '<span class="badge ok">✓ принять</span>' : '<span class="badge run">👁️ просмотрено</span>';
}

// ---------- the cards ----------
function anBoundaryBody(c) {
  const pic = (n, cap) => (n ? `<figure><img src="/api/exchange/${c.package}/pic/${n}" alt="" loading="lazy"><figcaption>${cap}</figcaption></figure>` : "");
  const s = c.shift, sim = c.similarity || {};
  const shift = s ? `<b>${AN_SHIFT[s.kind] || esc(s.kind)}</b>: сдвиг ${s.pct} % ширины (вправо ${s.dx} %, вниз ${s.dy} %), поворот ${s.rot}°${s.temporary ? " · картинка изменилась, а камера стоит" : ""}` : '<span class="muted">сдвиг не измерен</span>';
  const ep = (e) => (e ? `${e.role ? roleBadge(e.role) : '<span class="badge">без роли</span>'} <small class="muted">${esc(e.from)} → ${esc(e.to)}, ${int(e.days)} дн.</small>` : "");
  const [ic, word] = AN_ACT[c.action] || ["", c.action];
  const act = c.action === "move" ? `${ic} ${word} → <b>${anDay(c.move_to)}</b> <small class="muted">(можно между ${anDay(c.move_window[0])} и ${anDay(c.move_window[1])})</small>` : `${ic} ${word}`;
  const sel = AN.action[c.key] || "";
  return `<div class="an-pics">${pic(c.pics.before, `до: ${c.before ? anDay(c.before.date) : ""}${c.before && c.before.mode !== "color" ? " · " + c.before.mode : ""}`)}${pic(c.pics.after, `после: ${c.after ? anDay(c.after.date) : ""}${c.after && c.after.mode !== "color" ? " · " + c.after.mode : ""}`)}${pic(c.pics.ghost, "наложение: красный — до, голубой — после")}</div>
    <div class="an-facts"><p>📐 ${shift}</p>
      <p class="muted">Сходство по краям: ${sim.windows_across != null ? Math.round(sim.windows_across * 100) + " %" : "—"} (внутри окон обычно ${sim.inside_windows != null ? Math.round(sim.inside_windows * 100) + " %" : "—"}).</p>
      <p>🤖 <b>Claude:</b> ${act}<br><span title="${esc(c.cause_text || "")}">${esc(c.cause_text || c.cause)}</span> · уверенность <b>${Math.round(c.confidence * 100)} %</b></p>
      ${c.note ? `<p class="an-note">«${esc(c.note)}»</p>` : ""}
      <p class="muted">До границы: ${ep(c.epoch_before)}<br>После: ${ep(c.epoch_after)}</p>
      ${c.action !== "keep" || sel ? `<label class="muted">Моё решение: <select data-an-act="${c.key}"><option value="">как у Claude (${esc(word)})</option>${c.action !== "keep" ? '<option value="keep"' + (sel === "keep" ? " selected" : "") + ">оставить границу</option>" : ""}${c.action !== "merge" ? '<option value="merge"' + (sel === "merge" ? " selected" : "") + ">склеить с предыдущей</option>" : ""}</select></label>` : ""}</div>`;
}

function anEpochBody(c) {
  const z = c.zones || [];
  const bg = c.bg ? `<div class="an-frame"><img src="/api/exchange/${c.package}/pic/${c.bg}" alt="" loading="lazy">${z.length ? cfZonesSvg(z, false) : ""}</div>` : '<div class="an-frame muted">нет кадра</div>';
  const b = c.alarm_before, a = c.alarm_after;
  const alarm = z.length ? `<p>🚦 Срабатывания: ${b && b.share != null ? alChipOf(b) + " → " : ""}${a && a.share != null ? alChipOf(a) : '<span class="muted">нет данных разведки</span>'}${c.expected_alarm != null ? ` <small class="muted">· Claude ожидал ≈ ${alPct(c.expected_alarm)}</small>` : ""}</p>` : "";
  const cur = c.current || {};
  return `${bg}<div class="an-facts">
      <p>🎭 ${c.role ? roleBadge(c.role) : '<span class="muted">роль не названа</span>'}${cur.role && cur.role !== c.role ? ` <small class="muted">сейчас: ${roleBadge(cur.role)}</small>` : ""}</p>
      <p>🏷️ ${esc(c.name) || '<span class="muted">без названия</span>'}${cur.name && cur.name !== c.name ? ` <small class="muted">сейчас: «${esc(cur.name)}»</small>` : ""}</p>
      <p>🗺️ Зон: <b>${z.length}</b>${z.length ? ` <small class="muted"><i class="an-dot" style="background:${CF_KIND.plausible}"></i> ходят <i class="an-dot" style="background:${CF_KIND.noise}"></i> шум</small>` : ""}</p>${alarm}
      ${c.warn ? `<p class="hint warn">⚠️ ${esc(c.warn)}. Зоны всё равно можно принять, но лучше сузить до дорожки.</p>` : ""}
      ${c.note ? `<p class="an-note">«${esc(c.note)}»</p>` : ""}</div>`;
}

function anCard(c) {
  const m = anEffective(c), done = c.state === "accepted" || c.state === "rejected";
  const head = c.kind === "boundary"
    ? `📍 граница с ${anDay(c.date)} · ${(AN_ACT[c.action] || ["", ""])[0]} ${(AN_ACT[c.action] || ["", c.action])[1]}${c.action === "move" ? " → " + anDay(c.move_to) : ""}`
    : `🗺️ эпоха с ${anDay(c.date)} · ${c.role ? esc((roleOf(c.role) || {}).label || c.role) : "без роли"}${c.name ? ", " + esc(c.name) : ""}`;
  return `<details class="an-card ${m === "accept" ? "yes" : m === "reject" ? "no" : ""} ${AN.viewed.has(c.key) ? "seen" : ""} ${done ? "done" : ""}" data-key="${esc(c.key)}">
    <summary><span class="an-h">${head}</span>${c.kind === "boundary" ? `<span class="an-conf">${Math.round(c.confidence * 100)} %</span>` : ""}<span class="an-st" data-st="${esc(c.key)}">${anCardState(c)}</span>
      ${done ? "" : `<span class="an-mk"><button type="button" data-an="yes" data-key="${esc(c.key)}" class="${m === "accept" ? "on" : ""}" title="Принять (отметить)">✓</button><button type="button" data-an="no" data-key="${esc(c.key)}" class="${m === "reject" ? "on" : ""}" title="Отклонить">✕</button></span>`}</summary>
    <div class="an-body">${c.kind === "boundary" ? anBoundaryBody(c) : anEpochBody(c)}
      ${done ? "" : `<div class="toolbar"><button class="primary" data-an="one" data-key="${esc(c.key)}">✅ Принять эту</button><button data-an="skip" data-key="${esc(c.key)}">⏭ Пропустить</button></div>`}</div></details>`;
}

// ---------- the screen ----------
function anCounts() {
  const cards = anOpen().filter((c) => !anIsSkip(c));
  const seen = cards.filter((c) => AN.viewed.has(c.key));
  const take = seen.filter((c) => anEffective(c) === "accept");
  const merges = take.filter((c) => c.kind === "boundary" && (AN.action[c.key] || c.action) === "merge").length;
  return { all: cards.length, seen: seen.length, take, merges, reject: seen.filter((c) => anEffective(c) === "reject").length, skip: anOpen().filter(anIsSkip).length };
}

function anHead() {
  const f = AN.feed, k = anCounts(), n = f.now.epochs;
  const after = n - k.merges;
  const cls = epCls(k.merges ? after : n);
  $("#anhead").innerHTML = `
    <div class="kpis an-kpis">
      <div class="kpi ${epCls(n)}"><b>${int(n)}</b><span>📍 эпох сейчас</span><em>ориентир ${EP_BUDGET}${k.merges ? ` · после принятия <b class="${cls}">${int(after)}</b>` : ""}</em></div>
      <div class="kpi"><b>${int(f.now.zones)}</b><span>🗺️ зон</span><em>у ${int(f.now.with_zones)} эпох</em></div>
      <div class="kpi"><b>${int(f.now.confirmed)}</b><span>✅ подтверждено границ</span></div>
      <div class="kpi"><b>${k.seen} / ${k.all}</b><span>👁️ просмотрено</span><em>${k.take.length} к принятию${k.reject ? `, ${k.reject} к отклонению` : ""}</em></div>
    </div>
    ${epBudgetNote(n, "Эпох всего") ? `<div class="hint ${epCls(n)}">${epBudgetNote(n, "Эпох всего")}. Автоматически ничего не склеивается.</div>` : ""}
    <div class="toolbar decide an-bar">
      <button class="primary" data-an="batch" ${k.take.length || k.reject ? "" : "disabled"} title="Берёт только те карточки, которые вы открыли или отметили, и не отклонённые">✅ Принять просмотренное (${k.take.length})</button>
      <button data-an="openall" title="Открыть все по порядку: каждая откроется и станет «просмотренной»">👁️ Открыть все</button>
      <label class="muted"><select id="an-filter"><option value="all">все карточки</option><option value="unseen" ${AN.filter === "unseen" ? "selected" : ""}>только не просмотренные</option><option value="boundary" ${AN.filter === "boundary" ? "selected" : ""}>только границы</option><option value="epoch" ${AN.filter === "epoch" ? "selected" : ""}>только эпохи</option></select></label>
      ${k.skip ? `<span class="muted">⏭ пропущено: ${k.skip}</span>` : ""}
    </div>`;
}

function anLast() {
  const b = AN.feed.last_batch;
  if (!b) return "";
  const s = b.summary || {};
  return `<div class="hint an-last">📦 <b>Последняя пачка</b> (${ftime(b.at)}): склеено ${s.merged || 0}, сдвинуто ${s.moved || 0}, зон ${s.zones || 0}, пропущено ${s.skipped || 0}. Эпох: ${b.before.epochs} → <b>${b.after.epochs}</b>.
    ${b.backup ? `<button data-an="rollback" data-batch="${b.id}">↩️ Откатить пачку</button>` : '<span class="muted">(ничего не меняла)</span>'}</div>`;
}

function anStats() {
  const s = AN.feed.stats, t = s.total;
  if (!t || t.accepted + t.changed + t.rejected + t.skipped === 0) return "";
  const rows = (list) => list.map((r) => `<tr><td>${esc(r.name)}</td><td class="n">${r.accepted}</td><td class="n">${r.changed}</td><td class="n">${r.rejected}</td><td class="n">${r.skipped}</td></tr>`).join("");
  return `<details class="adv"><summary class="muted">📊 Как вы отвечали Claude: принято ${t.accepted}, изменено ${t.changed}, отклонено ${t.rejected}, пропущено ${t.skipped}</summary>
    <table><tr><th>По уверенности</th><th class="n">принято</th><th class="n">изменено</th><th class="n">отклонено</th><th class="n">пропущено</th></tr>${rows(s.by_confidence)}</table>
    <table><tr><th>По причине</th><th class="n">принято</th><th class="n">изменено</th><th class="n">отклонено</th><th class="n">пропущено</th></tr>${rows(s.by_cause)}</table>
    <p class="muted">Это только статистика: «доверять уверенным ответам автоматически» не включается, пока не накопится достаточно решений.</p></details>`;
}

function anList() {
  const f = AN.feed;
  const wasOpen = [...document.querySelectorAll(".an-card[open]")].map((d) => d.dataset.key);
  const want = (c) => AN.filter === "all" || (AN.filter === "unseen" ? !AN.viewed.has(c.key) : c.kind === AN.filter);
  const cards = f.cards.filter(want);
  let html = "";
  if (!f.cards.length && !f.decided.length) {
    html = `<div class="hm-next ok"><div class="hm-big">📭</div><div class="hm-body"><h3>Ответов на разбор нет</h3><p class="hm-why">Когда Claude Code запишет <span class="mono">result.json</span> в папку пакета, карточки появятся здесь. Пакеты готовятся на экране <a href="#/bridge">🤝 Claude Code</a>.</p></div></div>`;
  } else if (!cards.length) {
    html = `<p class="muted">По этому фильтру карточек нет.</p>`;
  } else {
    const by = new Map();
    cards.forEach((c) => { if (!by.has(c.camera)) by.set(c.camera, []); by.get(c.camera).push(c); });
    html = [...by].map(([cam, list]) => `<section class="an-cam"><h3>📷 ${esc(cam)} <span class="muted">· карточек: ${list.length}</span></h3>${list.map(anCard).join("")}</section>`).join("");
  }
  if (f.decided.length) html += `<details class="adv"><summary class="muted">Уже разобрано: ${f.decided.length}</summary>${f.decided.map(anCard).join("")}</details>`;
  $("#anlist").innerHTML = html;
  wasOpen.forEach((k) => { const el = document.querySelector(`.an-card[data-key="${CSS.escape(k)}"]`); if (el) el.open = true; });
}

function anNeed() {
  const need = AN.feed.need || [];
  const bad = (AN.feed.problems || []).map((p) => `<div class="hint bad">❌ Ответ не прочитан: пакет <code>${esc(p.package)}</code> — ${esc(p.why)}. Попросите Claude Code записать <code>result.json</code> заново по инструкции из <code>task.md</code>.</div>`).join("");
  $("#anneed").innerHTML = bad + need.map((n) => `<div class="hint warn">🖼️ Claude просит ещё кадры по <b>${n.dates}</b> ${n.dates === 1 ? "дате" : "датам"} (камеры: ${n.cameras.map(esc).join(", ")}). <button class="primary" data-an="more" data-pkg="${esc(n.package)}">📤 Собрать второй пакет</button></div>`).join("");
}

async function anLoad(keepOpen) {
  const open = keepOpen ? [...document.querySelectorAll(".an-card[open]")].map((d) => d.dataset.key) : [];
  AN.feed = await api("/api/claude/feed");
  // forget marks of cards that are no longer in the feed
  const keys = new Set(AN.feed.cards.map((c) => c.key));
  for (const k of Object.keys(AN.mark)) if (!keys.has(k)) delete AN.mark[k];
  for (const k of [...AN.skip]) if (!keys.has(k)) AN.skip.delete(k);
  anHead(); anNeed(); $("#anlast").innerHTML = anLast() + anStats(); anList();
  open.forEach((k) => { const el = document.querySelector(`.an-card[data-key="${CSS.escape(k)}"]`); if (el) el.open = true; });
}

async function pAnswers() {
  await ensureRoles();
  view.innerHTML = `<h2>📥 Разобрать ответы Claude</h2>
    <p class="sub">Одна лента: по каждой границе и эпохе видно «было → станет». Откройте карточку или отметьте ✓/✕, потом «Принять просмотренное». Перед пачкой программа делает копию, пачку можно откатить. <a href="#/bridge">← к пакетам</a></p>
    <div id="anneed"></div><div id="anhead"><p class="muted">Читаю ответы…</p></div><div id="anlast"></div><div id="anlist"></div>`;
  try { await anLoad(false); } catch (er) { $("#anhead").innerHTML = `<div class="hint bad">❌ Не удалось прочитать ответы: ${esc(er.message)}</div>`; }
}

// ---------- applying ----------
const anItem = (c, mark) => ({ package: c.package, kind: c.kind, id: c.id, mark, viewed: AN.viewed.has(c.key), action: AN.action[c.key] || "" });

async function anSend(items, label) {
  if (AN.busy) return;
  AN.busy = true;
  try {
    const r = await api("/api/claude/apply", { items });
    items.forEach((i) => { const k = `${i.kind}:${i.package}:${i.id}`; delete AN.mark[k]; AN.skip.delete(k); });
    await anLoad(false);
    anResult(r, label);
  } catch (er) { toast("❌ " + er.message); } finally { AN.busy = false; }
}

async function anBatch() {
  const k = anCounts(), cards = anOpen();
  const items = [
    ...k.take.map((c) => anItem(c, "accept")),
    ...cards.filter((c) => AN.viewed.has(c.key) && anEffective(c) === "reject" && !anIsSkip(c)).map((c) => anItem(c, "reject")),
    ...cards.filter((c) => AN.skip.has(c.key)).map((c) => anItem(c, "skip")),
  ];
  if (!items.length) { toast("Нечего принимать: откройте карточки или отметьте ✓"); return; }
  const t = (kind, act) => k.take.filter((c) => c.kind === kind && (kind === "epoch" || (AN.action[c.key] || c.action) === act)).length;
  const zones = k.take.filter((c) => c.kind === "epoch" && c.zones.length).length;
  const msg = `Применить пачку?\n\nСклеить границ: ${t("boundary", "merge")}\nСдвинуть дат: ${t("boundary", "move")}\nОставить границ: ${t("boundary", "keep")}\nЭпох с ролью или названием: ${t("epoch")} (зон у ${zones})\nОтклонить: ${k.reject}\nПропустить: ${k.skip}\n\nПеред этим программа сделает копию, пачку можно откатить.`;
  if (!confirm(msg)) return;
  await anSend(items, "пачка");
}

function anResult(r, label) {
  const s = r.summary, a = r.after, b = r.before;
  const bits = [`склеено ${s.merged}`, `сдвинуто ${s.moved}`, `зон применено ${s.zones}`];
  if (s.kept) bits.push(`оставлено ${s.kept}`);
  if (s.roles) bits.push(`ролей и названий ${s.roles}`);
  bits.push(`пропущено ${s.skipped}`);
  if (s.rejected) bits.push(`отклонено ${s.rejected}`);
  const light = (x) => Object.entries(x.alarm || {}).filter(([l]) => l !== "none").map(([l, n]) => `${(AL_LIGHT[l] || AL_LIGHT.none)[0]} ${n}`).join(" ") || "нет данных";
  const list = (title, xs, cls) => (xs.length ? `<div class="hint ${cls}"><b>${title}</b><ul>${xs.map((x) => `<li>${esc(typeof x === "string" ? x : x.why)}</li>`).join("")}</ul></div>` : "");
  $("#anresult")?.remove();
  const box = document.createElement("div");
  box.id = "anresult";
  box.className = "hint ok an-result";
  box.innerHTML = `<h4>📦 Пачка применена</h4><p>${bits.join(", ")}.</p>
    <p>📍 Эпох: <b>${b.epochs}</b> → <b class="${epCls(a.epochs)}">${a.epochs}</b> · 🗺️ зон: ${b.zones} → <b>${a.zones}</b> · ✅ подтверждено границ: ${b.confirmed} → <b>${a.confirmed}</b> · 🚦 срабатывания: ${light(b)} → <b>${light(a)}</b></p>
    ${list("⚠️ Обратите внимание", r.warnings, "warn")}${list("🚫 Не применено", r.refused, "warn")}${list("❌ Не удалось", r.failed, "bad")}
    ${r.can_rollback ? `<div class="toolbar"><button data-an="rollback" data-batch="${r.batch}">↩️ Откатить пачку</button><span class="muted">Копия: ${esc(r.backup)}</span></div>` : ""}`;
  $("#anneed").before(box);
  box.scrollIntoView({ block: "start", behavior: "smooth" });
  if (r.recount.length) anRecountDialog(r.recount);
}

// «Пересчитать движение и блоки сейчас» / «позже»: only on the user's word
function anRecountDialog(ids) {
  const back = document.createElement("div");
  back.className = "aimodal es-back";
  back.innerHTML = `<div class="es-win" role="dialog" aria-label="Пересчёт после зон">
    <h3>🗺️ Зоны от Claude применены: эпох ${ids.length}</h3>
    <p>Чтобы движение и блоки мусора учли новые зоны, их нужно пересчитать. Это идёт на этом ПК и может занять время; можно запустить сейчас или позже кнопкой «Пересчитать» на экране <a href="#/learn">🧠 Обучение</a>.</p>
    <div class="toolbar"><button class="primary" id="an-now">▶️ Пересчитать движение и блоки сейчас</button><button id="an-later">Позже</button><span class="muted" id="an-rmsg"></span></div></div>`;
  document.body.appendChild(back);
  const close = () => back.remove();
  back.querySelector("#an-later").addEventListener("click", () => { close(); toast("⏳ Пересчёт отложен: записи ждут кнопки «Пересчитать»"); });
  back.querySelector("#an-now").addEventListener("click", async () => {
    const msg = back.querySelector("#an-rmsg");
    try { await api("/api/claude/recount", { epoch_ids: ids }); close(); toast("▶️ Пересчёт запущен, ход виден в полосе задач"); } catch (er) { msg.textContent = "❌ " + er.message; }
  });
}

// ---------- events ----------
document.addEventListener("click", async (e) => {
  const b = e.target.closest("[data-an]");
  if (!b || !$("#anlist")) return;
  const act = b.dataset.an, card = AN.feed && AN.feed.cards.find((c) => c.key === b.dataset.key);
  try {
    switch (act) {
      case "yes": case "no": {
        e.preventDefault(); e.stopPropagation();
        if (!card) return;
        const want = act === "yes" ? "accept" : "reject";
        AN.skip.delete(card.key);
        if (anEffective(card) === want && AN.mark[card.key] !== undefined) delete AN.mark[card.key]; else AN.mark[card.key] = want;
        anView(card, true);
        anHead(); anList();
        break;
      }
      case "skip": if (card) { AN.skip.add(card.key); delete AN.mark[card.key]; anView(card, true); anHead(); anList(); } break;
      case "one": {
        if (!card) return;
        anView(card, true);
        if (!confirm(`Принять эту карточку?\n\nПеред этим программа сделает копию, её можно откатить.`)) return;
        await anSend([anItem(card, "accept")], "карточка");
        break;
      }
      case "batch": await anBatch(); break;
      case "openall": document.querySelectorAll(".an-card:not([open])").forEach((d) => { d.open = true; }); break;
      case "more": {
        b.disabled = true;
        await api("/api/exchange/create", { kind: "boundaries_more", parent: b.dataset.pkg });
        toast("📤 Пакет второго круга готов"); location.hash = "#/bridge";
        break;
      }
      case "rollback": {
        let r = await api("/api/claude/rollback", { batch: +b.dataset.batch });
        if (r.needs_force) {
          if (!confirm(r.message + "\n\nВсё равно откатить?")) return;
          r = await api("/api/claude/rollback", { batch: +b.dataset.batch, force: true });
        } else if (!confirm("Откатить пачку?")) { return; }
        toast(`↩️ Пачка откатана. Эпох: ${r.before.epochs} → ${r.after.epochs}`);
        $("#anresult")?.remove();
        await anLoad(false);
        break;
      }
    }
  } catch (er) { toast("❌ " + er.message); b.disabled = false; }
});

// a card is "looked at" when it is opened
document.addEventListener("toggle", (e) => {
  const d = e.target;
  if (!d.classList || !d.classList.contains("an-card") || !AN.feed || !d.open) return;
  const c = AN.feed.cards.find((x) => x.key === d.dataset.key);
  if (!c || AN.viewed.has(c.key)) return;
  anView(c, true);
  d.classList.add("seen");
  const st = d.querySelector("[data-st]");
  if (st) st.innerHTML = anCardState(c);
  anHead();
}, true);

document.addEventListener("change", (e) => {
  if (e.target.id === "an-filter") { AN.filter = e.target.value; anList(); return; }
  const s = e.target.closest("[data-an-act]");
  if (s && AN.feed) { AN.action[s.dataset.anAct] = s.value; if (!s.value) delete AN.action[s.dataset.anAct]; anHead(); }
});
