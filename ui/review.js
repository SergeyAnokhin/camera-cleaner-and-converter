"use strict";
// camclean web UI: queue "На проверку ИИ" (src/review.rs): odd clips put aside with one frame each,
// to be run through Gemini from here or looked at by Claude in a chat (cache/review/queue.json).
// Loaded before app.js; uses api, esc, ftime, toast, roleBadge, view, $ of app.js / m2.js.

let RVSTATE = "new";
const RV_SRC = { gemini: ["☁️", "Gemini", "#1971c2"], ollama: ["💻", "Ollama", "#868e96"], claude: ["🟣", "Claude", "#9c36b5"] };

const rvBoxes = (it) => {
  const boxes = [];
  if (it.box) boxes.push({ b: it.box, label: "детектор", color: "#e8590c", dashed: true });
  for (const a of it.analyses) {
    const [, name, color] = RV_SRC[a.source] || ["", a.source, "#444"];
    for (const x of a.boxes) boxes.push({ b: [x.x0, x.y0, x.x1, x.y1], label: `${name}: ${x.label}`, color });
  }
  return boxes.map((o) => `<i class="rvbox${o.dashed ? " dashed" : ""}" style="left:${o.b[0] * 100}%;top:${o.b[1] * 100}%;width:${(o.b[2] - o.b[0]) * 100}%;height:${(o.b[3] - o.b[1]) * 100}%;border-color:${o.color}"><b style="background:${o.color}">${esc(o.label)}</b></i>`).join("");
};

const rvAnalysis = (a) => {
  const [icon, name] = RV_SRC[a.source] || ["🤖", a.source];
  return `<div class="rvan">${icon} <b>${esc(name)}</b>: ${esc(a.cls_ru)}${a.species ? ` (${esc(a.species)})` : ""} ${Math.round(a.conf * 100)} %${a.unusual ? " ⭐ необычное" : ""}${a.description ? `<br><span class="muted">${esc(a.description)}</span>` : ""}</div>`;
};

function rvCard(it) {
  const gem = it.analyses.some((a) => a.source === "gemini");
  return `<div class="rvcard" data-id="${it.id}">
    <div class="rvimg"><img loading="lazy" src="/api/review/frame/${it.id}" alt="">${rvBoxes(it)}</div>
    <div class="rvbody">
      <div><b>${esc(it.camera)}</b> ${it.role ? roleBadge(it.role) : ""} <span class="muted">${ftime(it.ts)}, сек. ${Math.round(it.t)}</span></div>
      <div>${it.reasons.map((r) => `<span class="badge warn">${esc(r.ru)}</span>`).join(" ")}</div>
      <div class="muted">${esc(it.detail)}</div>
      <div class="muted">${it.may_leave ? "☁️ кадр можно отправлять в облако и показывать Claude" : `🔒 только на этом ПК: ${esc(it.leave_note || "")}`}</div>
      ${it.analyses.map(rvAnalysis).join("")}
      <div class="toolbar">
        ${it.state === "new" ? `${it.may_leave ? `<button data-rv="gemini" data-id="${it.id}"${gem ? " disabled" : ""}>☁️ Gemini</button>` : ""}<button data-rv="ollama" data-id="${it.id}" title="Локально, около 5 минут на кадр">💻 Ollama</button><button data-rv="dismiss" data-id="${it.id}">✖️ Не нужно</button>` : `<button data-rv="reopen" data-id="${it.id}">↩️ Вернуть в очередь</button>`}
      </div>
    </div></div>`;
}

async function pReview() {
  const d = await api(`/api/review?state=${RVSTATE}&limit=60`);
  const n = (k) => (d.counts && d.counts[k]) || 0;
  const todoGem = d.items.filter((i) => i.state === "new" && i.may_leave && !i.analyses.some((a) => a.source === "gemini"));
  view.innerHTML = `
    <h2>🔎 На проверку ИИ</h2>
    <p class="sub">Странные клипы, которые программа отложила: вид зверя неизвестен детектору, ночные пятна, спорные ответы ИИ.</p>
    <div class="hint">💡 <b>Что здесь.</b> У каждого — один кадр. Его можно прогнать через <b>Gemini</b> (кнопкой; только если эпохе можно в облако: не детская, не комнаты без разрешения, не люди) или <b>Ollama</b> на этом ПК, а ещё попросить <b>Claude в чате</b>: нажмите «Выгрузить для чата» и скажите ему «разбери очередь на проверку ИИ». Ответ — класс, вид, описание и рамки на кадре. Уверенный ответ «домашняя птица» (куры) без странностей убирает клип во вкладку «Отложены». Ничего не удаляется и не меняется: это только подсказки к вашему решению.</div>
    <div class="toolbar">
      <button class="${RVSTATE === "new" ? "primary" : ""}" data-rv="tab" data-state="new">Ждут проверки (${n("new")})</button>
      <button class="${RVSTATE === "dismissed" ? "primary" : ""}" data-rv="tab" data-state="dismissed">Отложены (${n("dismissed")})</button>
      <span class="sep"></span>
      <button data-rv="all" ${todoGem.length ? "" : "disabled"} title="Только те, что можно отправлять в облако и ещё не прогонялись">☁️ Прогнать через Gemini (${todoGem.length})</button>
      <button data-ai="open" title="Последние запросы к моделям: что отправлено, что пришло, сколько стоило">🔍 Что отправлено в ИИ</button>
      <button data-rv="export" title="Сделает кадры и queue.json в папке cache/review">📁 Выгрузить для чата</button>
      <span class="muted" id="rvmsg">${d.added ? `добавлено новых: ${d.added}` : ""}</span>
    </div>
    <div id="rvlist">${d.items.length ? d.items.map(rvCard).join("") : `<p class="muted">${RVSTATE === "new" ? "Очередь пуста. Она заполняется по итогам этапов «Люди и звери» и «ИИ для спорного»." : "Ничего не отложено."}</p>`}</div>`;
  $("#rvlist").parentElement.onclick = rvClick;
}

async function rvClick(ev) {
  const b = ev.target.closest("[data-rv]");
  if (!b || b.disabled) return;
  const msg = $("#rvmsg"), id = Number(b.dataset.id);
  const run = async (ids, provider) => {
    const r = await api("/api/review/analyze", { ids, provider });
    return r.results;
  };
  try {
    switch (b.dataset.rv) {
      case "tab": RVSTATE = b.dataset.state; await pReview(); break;
      case "dismiss": await api(`/api/review/${id}/state`, { state: "dismissed" }); await pReview(); break;
      case "reopen": await api(`/api/review/${id}/state`, { state: "new" }); await pReview(); break;
      case "gemini": case "ollama": {
        b.disabled = true; msg.textContent = b.dataset.rv === "ollama" ? "⏳ Ollama смотрит кадр (около 5 минут)…" : "⏳ Gemini смотрит кадр…";
        const [r] = await run([id], b.dataset.rv);
        toast(r.ok ? "✅ готово" : "⚠️ " + r.text); await pReview(); break;
      }
      case "all": {
        const ids = [...document.querySelectorAll(".rvcard")].map((c) => Number(c.dataset.id)).filter((i) => !document.querySelector(`.rvcard[data-id="${i}"] [data-rv=gemini][disabled]`) && document.querySelector(`.rvcard[data-id="${i}"] [data-rv=gemini]`));
        let ok = 0, fail = 0;
        for (let k = 0; k < ids.length; k += 10) {
          msg.textContent = `⏳ Gemini: ${k} из ${ids.length}…`;
          for (const r of await run(ids.slice(k, k + 10), "gemini")) r.ok ? ok++ : fail++;
        }
        toast(`☁️ готово: ${ok}${fail ? `, не вышло: ${fail}` : ""}`); await pReview(); break;
      }
      case "export": {
        let r, made = 0;
        do { msg.textContent = `⏳ кадры для чата… ${made}`; r = await api("/api/review/export", {}); made += r.made; } while (r.left > 0 && r.made > 0);
        msg.innerHTML = `✅ готово: <span class="mono">${esc(r.manifest)}</span>. Скажите Claude: «разбери очередь на проверку ИИ в cache/review».${r.errors.length ? ` ⚠️ кадров не вышло: ${r.errors.length}` : ""}`;
        break;
      }
    }
  } catch (e) { if (msg) msg.textContent = "❌ " + e.message; b.disabled = false; }
}
