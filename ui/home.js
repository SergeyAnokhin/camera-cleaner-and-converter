"use strict";
// camclean web UI: "Главная" = the Path (the scheme of ten steps, the current step big, what waits for you)
// and "Чистка" (the blocks of junk that wait for a yes, the quarantine link).
// The state comes from the server (guide.js: ptLoad, ptStatus, ptGo); this file changes nothing on the share and nothing in the data.
// Loaded before app.js; uses api, esc, int, fb, pct, totals, OV, view, $, m2Top of app.js / m2.js.

function hmNode(s, cur) {
  const [ic, w] = PT_ST[s.status] || PT_ST.todo;
  return `<li class="pt-node st-${s.status} ${cur ? "cur" : ""}"><button type="button" data-pt="go" data-id="${s.id}" ${cur ? 'aria-current="step"' : ""} aria-label="Шаг ${s.n}: ${esc(PT_SHORT[s.id])}, ${w}">
    <span class="pt-num">${s.n}</span><span class="pt-ic" aria-hidden="true">${ic}</span><b>${esc(PT_SHORT[s.id])}</b><small>${w}</small></button></li>`;
}

function hmScheme(S) {
  return `<ol class="pt-scheme" aria-label="Схема Пути">${S.steps.map((s) => hmNode(s, S.current === s.n)).join("")}</ol>`;
}

function hmCurrent(S) {
  const s = ptCur(S);
  if (!s) {
    return `<div class="hm-next ok"><div class="hm-big">🏁</div><div class="hm-body">
      <div class="hm-eyebrow">Все шаги Пути готовы</div>
      <h3>Дальше — раз в месяц</h3>
      <p class="hm-why">Новые записи разбираются по тем же правилам, без повторной настройки.</p>
      <div class="toolbar"><a class="btn primary" href="#/monthly">📅 Открыть «Раз в месяц»</a></div>${ptSkippedHtml(S)}</div></div>`;
  }
  return `<div class="hm-next"><div class="hm-big" aria-hidden="true">${s.ic}</div><div class="hm-body">
    <div class="hm-eyebrow">Шаг ${s.n} из ${S.total}</div>
    <h3>${esc(s.title)}</h3>
    <p class="hm-status">${ptStatus(s)} <span>${esc(s.reason)}</span></p>
    <p class="hm-why">${esc(s.why)}</p>
    ${ptPromptHtml(s)}
    <div class="toolbar"><button type="button" class="primary hm-go" data-pt="go" data-id="${s.id}">${ptGoLabel(s)}</button>${ptSkipHtml(s)}</div>
    ${ptSkippedHtml(S)}</div></div>`;
}

// what else waits for the user (not the current step: that one is big above), at most three
function hmWaiting(S) {
  const cur = ptCur(S);
  const items = S.steps.filter((s) => (!cur || s.id !== cur.id) && (s.status === "you" || s.status === "claude" || s.status === "working"));
  if (!items.length) return `<p class="muted">✅ Больше ничего не ждёт.</p>`;
  return `<div class="hm-wait">${items.slice(0, 3).map((s) => `<a class="hm-w" href="${esc(s.hash)}" data-pt="go" data-id="${s.id}"><span class="hm-wi" aria-hidden="true">${s.ic}</span><b>${esc(PT_SHORT[s.id])}</b><span>${ptStatus(s)}</span><small class="muted">${esc(s.reason)}</small></a>`).join("")}</div>${items.length > 3 ? `<p class="muted">… и ещё ${items.length - 3}: они на схеме выше.</p>` : ""}`;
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

async function pHome() {
  view.innerHTML = `<h2>🏠 Путь</h2><p class="muted">Читаю состояние…</p>`;
  const S = await ptLoad(true);
  let R = null;
  try { R = await api("/api/stage/resume"); } catch (e) { /* optional */ }
  const feed = OV.cameras.length ? await hmFeed() : "";
  view.innerHTML = `
    <h2>🏠 Путь</h2>
    ${resumeCardHtml(R)}
    ${hmScheme(S)}
    ${hmCurrent(S)}
    <h3>👤 Ждёт вас</h3>
    ${hmWaiting(S)}
    ${OV.cameras.length ? `<details class="hm-more"><summary>🏁 Итог и что сделано</summary>${hmFunnel()}<h3>🕘 Что сделано</h3>${feed}</details>` : ""}`;
  ptRenderBar();
}

// "Чистка": the blocks of junk, then the way to the quarantine (the junk goes there, nothing is erased at once)
async function pDecide() {
  const b = OV.blocks;
  view.innerHTML = `
    <h2>🧹 Чистка</h2>
    <p class="sub">Блоки мусора ждут вашего «да» или «нет». Сначала самые тяжёлые: они освобождают больше места.</p>
    <div class="hm-fun-one">${b.proposed.blocks ? `<b>${int(b.proposed.blocks)}</b> блоков · ${fb(b.proposed.bytes)} можно освободить` : `<span class="muted">Блоков, которые ждут решения, нет.</span>`}
      ${b.quarantine.batches ? ` · <a href="#/quarantine">🗑️ Корзина: ${int(b.quarantine.batches)} ${b.quarantine.batches === 1 ? "пакет" : "пакетов"}</a>` : ` · <a href="#/quarantine">🗑️ Корзина</a>`}</div>
    <h3>🗂️ Блоки мусора</h3>
    <div id="topblocks"><p class="muted">Загрузка…</p></div>`;
  if (b.proposed.blocks || b.quarantine.batches) m2Top("topblocks", null, 10).catch(() => {});
  else $("#topblocks").innerHTML = '<p class="muted">Пока нет. Блоки появятся после анализа: откройте <a href="#/">Путь</a> и нажмите «Перейти ▶».</p>';
}
