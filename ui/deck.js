"use strict";
// camclean web UI: the deck. One card = one block of clips where nothing happened; the user throws it
// to the left (keep) or to the right (junk). A decision is saved at once and can be undone; files do
// not move here. Prefix dk*.

const DK_TAG = { person: "человек", child: "ребёнок", cat: "кошка", dog: "собака", fox: "лиса", marten: "куница", rat: "крыса", hedgehog: "ёж", mouse: "мышь", other_animal: "другой зверь", bird: "птица", hens: "куры", insect: "насекомое", web: "паутина", rain: "дождь", snow: "снег", wind: "ветер", light: "свет", shadow: "тени", car: "машина", work: "работы", play: "игра", empty: "пусто" };
const DK_KIND = { wind: "🌬️ ветер и тени", calm: "😴 тишина", static: "😴 тишина", small: "😴 тишина", empty: "🚪 пустая комната", coop: "🐔 куры", whole: "📼 вся эпоха", broken: "💔 битые файлы" };
let DK = null;

async function pDeck(camera) {
  const d = await api("/api/deck" + (camera ? `?camera=${encodeURIComponent(camera)}` : ""));
  DK = { d, camera, i: 0, undo: (DK && DK.camera === camera && DK.undo) || [], why: false };
  dkDraw();
}
const dkCard = () => DK.d.cards[DK.i];

function dkDraw() {
  const d = DK.d, c = dkCard(), all = d.open + d.done, p = all ? (100 * d.done) / all : 100;
  const back = DK.camera ? `<a href="${flCam(DK.camera)}">${esc(DK.camera)}</a>` : `<a href="#/">🗺️ Камеры</a>`;
  const head = `<p class="crumb">${back} / <b>🎯 Карточки</b></p>
    <div class="score"><span><b>${int(d.done)}</b>/${int(all)}</span><div class="beam"><i style="width:${p}%"></i></div><span class="hot">🗑️ <b>${fb(d.approved_bytes)}</b></span>${DK.undo.length ? '<button class="ghost" data-dk="undo" title="Backspace">↶ Отменить</button>' : ""}</div>`;
  if (!c) {
    view.innerHTML = head + (d.open ? '<div class="hint">Загружаю ещё…</div>' : `<div class="hero"><div class="scan"></div><h2>${d.done ? "🏁 Колода разобрана" : "🎯 Карточек нет"}</h2><p>${d.done ? `Отобрано на выброс: ${fb(d.approved_bytes)}` : "Карточки появятся, когда камера пройдёт этап «Мусор»"}</p><a class="big" href="${DK.camera ? flCam(DK.camera) : "#/"}">Дальше →</a></div>`);
    if (d.open) pDeck(DK.camera);
    return;
  }
  const ai = c.ai, warn = c.risk === "needs_detect" || c.pending > 0;
  const op = ai ? { junk: ["🗑️", "мусор", "ok"], keep: ["💎", "оставить", "warn"], unsure: ["❓", "не уверен", ""] }[ai.verdict] || ["🤖", ai.verdict, ""] : null;
  view.innerHTML = `${head}
    <div class="dcard" id="dk-card">
      <div class="dk-h"><div><h2>${esc(c.place || c.camera)}</h2><small>${esc(c.camera)} · ${period(c.t0, c.t1)}${DK_KIND[c.kind] ? ` · <b>${DK_KIND[c.kind]}</b>` : ""}</small></div>
        <div class="dk-n"><b>${fb(c.bytes)}</b><small>${int(c.clips)} клипов</small></div>
        ${flInfo(`<b>Почему мусор:</b> ${esc(c.reason)}. ${BLOCK_KIND[c.kind] ? `Вид: ${BLOCK_KIND[c.kind]}. ` : ""}Показаны самые подвижные моменты и ещё несколько равномерно по времени.${c.keep ? ` Из этого периода уже оставлено клипов: ${int(c.keep)}.` : ""} <a href="#/block/${c.id}">Все клипы →</a>`)}</div>
      ${op ? `<div class="op ${op[2]}">🤖 ${op[0]} <b>${op[1]}</b>${ai.conf != null ? ` ${nf(ai.conf * 100)}%` : ""}${ai.caption ? ` · ${esc(ai.caption)}` : ""}${(ai.tags || []).map((t) => `<i>${esc(DK_TAG[t] || t)}</i>`).join("")}${ai.locked ? `<i title="Эти кадры ИИ не показаны: на них может быть человек">🔒 ${int(ai.locked)}</i>` : ""}</div>` : ""}
      ${warn ? '<div class="op bad">⚠️ Поиск людей и зверей здесь ещё не закончен</div>' : ""}
      <div class="shots">${c.moments.map((m, k) => `<figure class="clip ${m.marked ? "keep" : ""} ${["person", "animal"].includes(m.verdict) ? "seen" : ""}" data-clip="${esc(m.path)}" data-cam="${c.camera_id}">
        <div class="shot"><img src="/api/thumb?cam=${c.camera_id}&p=${encodeURIComponent(m.path)}&t=${m.t.toFixed(1)}" alt=""></div>
        <button data-m2="play" title="Смотреть">▶</button><button class="star" data-dk="mark" data-k="${k}" title="Оставить этот клип">${m.marked ? "💎" : "◇"}</button><small>${ftime(m.ts).slice(0, 5)} ${fclk(m.ts)}</small></figure>`).join("")}</div>
      <div class="dk-b">${DK.why ? `<span class="why">Почему оставить?</span>${d.reasons.map((r) => `<button data-dk="why" data-r="${r.id}">${esc(r.label)}</button>`).join("")}<button class="ghost" data-dk="nowhy">✕</button>`
        : `<button class="big keep" data-dk="keep"><kbd>←</kbd> 💎 Оставить</button><button class="ghost" data-dk="later"><kbd>↓</kbd> Не знаю</button><button class="big junk" data-dk="junk">🗑️ ${c.marked ? `Мусор, кроме ${c.marked} 💎` : "Мусор"} <kbd>→</kbd></button>`}</div>
    </div>`;
}

async function dkDecide(action, reason) {
  const c = dkCard(), el = $("#dk-card");
  if (!c || DK.busy) return;
  if (action === "approve" && (c.risk === "needs_detect" || c.pending > 0) && !confirm("Здесь ещё не везде искали людей и зверей. Всё равно в мусор?")) return;
  DK.busy = true;
  try {
    await api(`/api/block/${c.id}/decide`, { action: action === "approve" && c.marked ? "approve_except" : action, reason });
    el.classList.add(action === "approve" ? "out-r" : action === "later" ? "out-d" : "out-l");
    DK.undo.push(c.id);
    DK.why = false;
    if (action !== "later") { DK.d.open--; DK.d.done++; DK.d.open_bytes -= c.bytes; }
    if (action === "approve") { DK.d.approved++; DK.d.approved_bytes += c.bytes; }
    await new Promise((r) => setTimeout(r, 180));
    DK.i++;
    // postponed cards come again at the end of the pile
    if (action === "later") DK.d.cards.push({ ...c, again: (c.again || 0) + 1 });
    if (action === "later" && DK.d.cards.slice(DK.i).every((x) => x.again)) { toast("Остались только отложенные карточки"); }
    dkDraw();
  } finally { DK.busy = false; }
}

async function dkAct(a, b) {
  const c = dkCard();
  if (a === "junk") return dkDecide("approve");
  if (a === "keep") { DK.why = true; return dkDraw(); }
  if (a === "nowhy") { DK.why = false; return dkDraw(); }
  if (a === "why") return dkDecide("reject", b.dataset.r);
  if (a === "later") return dkDecide("later");
  if (a === "undo") { const id = DK.undo.pop(); if (id == null) return; await api(`/api/block/${id}/decide`, { action: "undo" }); toast("↶ решение снято"); const u = DK.undo; await pDeck(DK.camera); DK.undo = u; const i = DK.d.cards.findIndex((x) => x.id === id); if (i > 0) DK.d.cards.unshift(DK.d.cards.splice(i, 1)[0]); return dkDraw(); }
  if (a === "mark") { const m = c.moments[Number(b.dataset.k)]; m.marked = !m.marked; await api(`/api/block/${c.id}/mark`, { path: m.path, on: m.marked }); c.marked += m.marked ? 1 : -1; return dkDraw(); }
}
document.addEventListener("click", async (e) => {
  const b = e.target.closest("[data-dk]");
  if (!b || !DK) return;
  try { await dkAct(b.dataset.dk, b); } catch (err) { alert(err.message); }
});
document.addEventListener("keydown", async (e) => {
  if (currentRoute().page !== "deck" || !DK || !dkCard() || e.target.closest("input, textarea, select") || e.repeat) return;
  const a = DK.why ? { Escape: "nowhy" }[e.key] : { ArrowLeft: "keep", ArrowRight: "junk", ArrowDown: "later", Backspace: "undo" }[e.key];
  if (!a) return;
  e.preventDefault();
  try { await dkAct(a); } catch (err) { alert(err.message); }
});
