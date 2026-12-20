"use strict";
// camclean web UI: "Главная" (what to do next, four phases, what waits for you, the result)
// and "Решить" (everything that waits for a yes / no). Reads the guide state (guide.js: gdLoad, gdCompute,
// gdStepTarget, gdNavigate, gdShow, gdSkipAdd); changes nothing on the share and nothing in the data.
// Loaded before app.js; uses api, esc, int, fb, pct, kpi, totals, OV, view, $, m2Top of app.js / m2.js.

// six guide phases collapse into four words the user keeps in mind
const HM_PHASES = [
  { id: "cams", ic: "📷", name: "Камеры", hint: "описать один раз", from: ["A", "B"] },
  { id: "find", ic: "⚙️", name: "Поиск", hint: "машина работает сама", from: ["C"] },
  { id: "decide", ic: "👀", name: "Решение", hint: "вы смотрите кадры", from: ["D"], href: "#/decide" },
  { id: "pack", ic: "🎞️", name: "Пережатие", hint: "после чистки", from: ["E"] },
];

function hmPhaseRows(G) {
  return HM_PHASES.map((p) => {
    const ph = G.phases.filter((x) => p.from.includes(x.id));
    const doneN = ph.reduce((a, x) => a + x.doneN, 0), total = ph.reduce((a, x) => a + x.total, 0);
    return { ...p, doneN, total, current: ph.some((x) => x.current), done: total > 0 && doneN === total };
  });
}

function hmNextCard(G) {
  const s = G.cur;
  if (!s) {
    return `<div class="hm-next ok"><div class="hm-big">🏁</div><div class="hm-body">
      <div class="hm-eyebrow">Основной путь пройден</div>
      <h3>Всё готово. Дальше — раз в месяц</h3>
      <p class="hm-why">Новые записи разбираются по тем же правилам, без повторной настройки.</p>
      <div class="toolbar"><a class="btn primary" href="#/monthly">📅 Открыть «Раз в месяц»</a></div></div></div>`;
  }
  const phase = G.phases.find((p) => p.id === s.ph);
  return `<div class="hm-next"><div class="hm-big">${s.ic}</div><div class="hm-body">
    <div class="hm-eyebrow">Дальше по порядку${phase ? ` · ${phase.ic} ${esc(phase.name)}` : ""} · ⏱ ${esc(s.time)}</div>
    <h3>${esc(s.t)}</h3>
    <p class="hm-why">${s.why}</p>
    ${s.noteText ? `<p class="hm-note">${esc(s.noteText)}</p>` : ""}
    <div class="toolbar">
      <button class="primary hm-go" data-hm="go" data-id="${s.id}">Начать →</button>
      ${s.spots && s.spots.length ? `<button data-hm="show" data-id="${s.id}">👉 Показать, куда нажимать</button>` : ""}
      <button data-hm="skip" data-id="${s.id}" title="Отложить этот шаг: вернётесь к нему позже">⏭ Не сейчас</button>
    </div></div></div>`;
}

function hmWaiting(S, pk) {
  const b = OV.blocks, items = [];
  const got = (pk || []).filter((p) => p.state === "answered");
  if (got.length) items.push({ ic: "📥", n: int(got.length), what: got.length === 1 ? "ответ Claude Code ждёт разбора" : "ответов Claude Code ждут разбора", extra: "посмотреть и принять в черновики", href: "#/bridge" });
  if (S) {
    const cq = cfQueue(S);
    if (cq.length) items.push({ ic: "✅", n: int(cq.length), what: "пунктов разметки ждут вашего «да»", extra: "границы, роли, зоны: ИИ предлагает, вы подтверждаете", href: "#/confirm" });
    const m = cmModel(S).filter((x) => x.status.id === "setup");
    if (m.length) items.push({ ic: "🛠️", n: int(m.length), what: m.length === 1 ? "камере нужна разметка" : "камерам нужна разметка", extra: "эпохи, роли или зоны", href: "#/cameras" });
  }
  if (b.proposed.blocks) items.push({ ic: "🗂️", n: int(b.proposed.blocks), what: "блоков мусора ждут вашего решения", extra: `${fb(b.proposed.bytes)} можно освободить`, href: "#/decide" });
  if (b.findings.unsure) items.push({ ic: "❓", n: int(b.findings.unsure), what: "спорных клипов: человек или зверь?", extra: "детектор не уверен", href: "#/findings" });
  if (!items.length) return `<p class="muted">✅ Сейчас от вас ничего не требуется.</p>`;
  return `<div class="hm-wait">${items.map((x) => `<a class="hm-w" href="${x.href}"><span class="hm-wi">${x.ic}</span><b>${x.n}</b><span>${x.what}</span><small class="muted">${x.extra}</small></a>`).join("")}</div>`;
}

function hmFunnel() {
  const b = OV.blocks, t = totals();
  const gone = b.purged.bytes, moved = b.quarantine.bytes + b.purged.bytes;
  const found = b.proposed.bytes + b.rejected.bytes + moved;
  const steps = [
    { ic: "💾", name: "Весь архив", bytes: t.bytes, note: `${int(OV.cameras.length)} камер` },
    { ic: "🗑️", name: "Найдено мусора", bytes: found, note: found ? `${pct(found, t.bytes)} архива` : "пока не искали" },
    { ic: "✅", name: "Одобрено вами", bytes: moved, note: moved ? "перенесено в карантин или удалено" : "пока ничего" },
    { ic: "🧹", name: "Освобождено насовсем", bytes: gone, note: gone ? "удалено из карантина" : "карантин ещё не очищен" },
  ];
  return `<div class="hm-fun">${steps.map((s) => `<div class="hm-fr"><span class="hm-fl">${s.ic} ${s.name}</span>
    <span class="hm-fbar"><i style="width:${s.bytes ? Math.max(2, Math.min(100, (100 * s.bytes) / Math.max(1, t.bytes))) : 0}%"></i></span>
    <span class="hm-fv"><b>${s.bytes ? fb(s.bytes) : "—"}</b><small class="muted">${s.note}</small></span></div>`).join("")}</div>`;
}

async function hmFeed() {
  let ev = [];
  try { ev = (await api("/api/events?limit=8")).events; } catch (e) { return ""; }
  if (!ev.length) return `<p class="muted">Пока ничего не сделано: события появятся здесь.</p>`;
  return `<ul class="hm-feed">${ev.map((e) => `<li><span class="hm-fi">${e.ic}</span><span class="hm-ft">${esc(e.text)}</span><small class="muted">${ftime(e.at)}</small></li>`).join("")}</ul>`;
}

async function hmPackages() { try { return (await api("/api/exchange/list")).packages; } catch (e) { return []; } }

async function pHome() {
  view.innerHTML = `<h2>🏠 Главная</h2><p class="muted">Читаю состояние программы…</p>`;
  const S = await gdLoad(true), G = gdCompute(S), pk = await hmPackages(), feed = await hmFeed();
  let R = null;
  try { R = await api("/api/stage/resume"); } catch (e) { /* optional */ }
  const rows = hmPhaseRows(G);
  view.innerHTML = `
    <h2>🏠 Главная</h2>
    ${resumeCardHtml(R)}
    ${hmNextCard(G)}
    <div class="hm-phases">${rows.map((p, i) => `${i ? '<span class="hm-arr">→</span>' : ""}<${p.href ? `a href="${p.href}"` : "div"} class="hm-ph ${p.done ? "done" : ""} ${p.current ? "cur" : ""}">
      <i class="gd-ring hm-ring" style="--p:${p.total ? (100 * p.doneN) / p.total : 0}"><b>${p.done ? "✅" : p.ic}</b></i>
      <span class="hm-pn">${p.name}</span><small class="muted">${p.hint}</small><small class="adv muted">${p.doneN} из ${p.total}</small></${p.href ? "a" : "div"}>`).join("")}</div>
    <h3>👀 Ждёт вас</h3>
    ${OV.cameras.length ? hmWaiting(S, pk) : `<p class="muted">Сначала нужно проиндексировать архив.</p>`}
    <h3>🏁 Итог</h3>
    ${OV.cameras.length ? hmFunnel() : ""}
    <h3>🕘 Что сделано</h3>
    ${feed}
    <p class="adv"><a href="#/archive">🗺️ Карта архива (подробные числа)</a> · <a href="#/guide">🧭 Весь маршрут (${G.doneN} из ${G.total})</a></p>`;
}

async function pDecide() {
  const b = OV.blocks;
  view.innerHTML = `
    <h2>👀 Решить</h2>
    <p class="sub">Всё, что ждёт вашего «да» или «нет». Сначала самые тяжёлые блоки: они освобождают больше места.</p>
    ${OV.cameras.length ? hmWaiting() : ""}
    <h3>🗂️ Блоки мусора</h3>
    <div id="topblocks"><p class="muted">Загрузка…</p></div>`;
  if (b.proposed.blocks || b.quarantine.batches) m2Top("topblocks", null, 10).catch(() => {});
  else $("#topblocks").innerHTML = '<p class="muted">Пока нет. Блоки появятся после шага «Поиск»: <a href="#/">вернуться на Главную</a>.</p>';
}

document.addEventListener("click", async (e) => {
  const b = e.target.closest("[data-hm]");
  if (!b) return;
  e.preventDefault();
  const id = b.dataset.id;
  if (b.dataset.hm === "show") { await gdShow(id); return; }
  const S = await gdLoad(false), G = gdCompute(S), st = G.steps.find((x) => x.id === id);
  if (!st) return;
  if (b.dataset.hm === "go") {
    if (["bounds", "roles", "zones"].includes(st.id)) { location.hash = "#/confirm"; return; }
    const tg = await gdStepTarget(st, S);
    if (tg) gdNavigate(tg); else location.hash = st.fallback || "#/stages";
  } else if (b.dataset.hm === "skip") {
    gdSkipAdd("s:" + st.id, { kind: "step", step: st.id, t: `${st.ic} ${st.t}` });
    toast("⏭ Отложено: найдёте в 🧭 Гиде, блок «Отложено».");
    pHome();
  }
});
