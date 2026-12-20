"use strict";
// camclean web UI: window "что отправлено в ИИ" (src/ailog.rs): the last questions to the models, the text and
// the picture that went out, the answer that came back, who really answered, time and cost, and a test question.
// Loaded before app.js; uses api, esc, toast of app.js. Opens by any element with data-ai="open".

let AIM = null; // { id, timer }

const aiSec = (ms) => (ms == null ? "—" : (ms / 1000).toFixed(ms < 10000 ? 1 : 0) + " с");
const aiEur = (e) => (e ? `${e < 0.01 ? e.toFixed(5) : e.toFixed(3)} €` : "0 €");
const aiState = { sending: "⏳ ждём ответ", ok: "✅ ответ получен", error: "❌ ошибка" };
const aiKind = { zones: "зоны эпохи", review: "очередь на проверку", test: "тестовый запрос" };

function aiCloseModal() {
  if (AIM) clearInterval(AIM.timer);
  AIM = null;
  document.getElementById("aimodal")?.remove();
}

async function aiRender() {
  const box = document.getElementById("aibody");
  if (!box || !AIM) return;
  let q, hist;
  try { [q, hist] = await Promise.all([api(`/api/ailog/${AIM.id ?? "last"}`).catch(() => null), api("/api/ailog?limit=12")]); }
  catch (e) { box.textContent = "❌ " + e.message; return; }
  const sending = q && q.state === "sending";
  const typical = q && hist.typical_ms[q.provider];
  const body = q
    ? `<div class="aihead"><b>${aiState[q.state] || q.state}</b> · ${esc(aiKind[q.kind] || q.kind)} · ${q.provider === "gemini" ? "☁️ Gemini" : "💻 Ollama"}</div>
       <table class="aitab">
         <tr><td>Модель в настройках</td><td><b>${esc(q.model)}</b></td></tr>
         <tr><td>Модель по ответу сервера</td><td>${q.model_seen ? `<b>${esc(q.model_seen)}</b>${q.model_differs ? ' <span class="badge warn">⚠️ не совпадает с настройками</span>' : ' <span class="badge ok">совпадает</span>'}` : sending ? "придёт с ответом" : "сервер не назвал"}</td></tr>
         <tr><td>Время</td><td>${sending ? `⏳ прошло ${q.elapsed_s ?? 0} с${typical ? `, обычно ≈ ${aiSec(typical)}` : ""}` : aiSec(q.ms)}</td></tr>
         <tr><td>Токены (вход / выход)</td><td>${q.tokens_in ?? "—"} / ${q.tokens_out ?? "—"}</td></tr>
         <tr><td>Стоимость</td><td>${q.provider === "gemini" ? (sending ? "посчитается по ответу" : aiEur(q.cost_eur)) : "0 € (на этом ПК)"}</td></tr>
       </table>
       ${q.err ? `<div class="hint">❌ ${esc(q.err)}</div>` : ""}
       <div class="aicols">
         <div><h4>📤 Что отправлено</h4>${q.has_image ? `<img class="aiimg" src="/api/ailog/${q.id}/image" alt="">` : '<div class="muted">картинка уже удалена (хранятся последние 40)</div>'}<pre>${esc(q.prompt)}</pre></div>
         <div><h4>📥 Что пришло</h4><pre>${q.response != null ? esc(q.response) : sending ? "⏳ ответа ещё нет" : "—"}</pre></div>
       </div>`
    : '<p class="muted">Запросов к ИИ ещё не было. Нажмите «Тестовый запрос» ниже.</p>';
  const list = hist.items.map((i) => `<a data-ai="pick" data-id="${i.id}" class="${q && i.id === q.id ? "sel" : ""}">${i.state === "ok" ? "✅" : i.state === "error" ? "❌" : "⏳"} ${i.provider === "gemini" ? "☁️" : "💻"} ${esc(aiKind[i.kind] || i.kind)} ${aiSec(i.ms)}</a>`).join("");
  box.innerHTML = `${body}<div class="aihist">${list}</div>
    <div class="toolbar"><button data-ai="test" data-provider="gemini" title="Картинка-заглушка без кадров архива; стоит доли цента">🧪 Тестовый запрос в Gemini</button><button data-ai="test" data-provider="ollama">🧪 Тестовый запрос в Ollama</button><span class="muted" id="aitestmsg"></span></div>
    <p class="muted">Ответ модели о самой себе («я такая-то») ненадёжен: верить стоит строке «по ответу сервера».</p>`;
  if (!sending && AIM.timer) { clearInterval(AIM.timer); AIM.timer = null; }
}

function aiOpen(id) {
  aiCloseModal();
  const m = document.createElement("div");
  m.id = "aimodal";
  m.className = "aimodal";
  m.innerHTML = '<div class="aiwin"><button class="aix" data-ai="close" title="Закрыть">✕</button><h3>🔍 Что отправлено в ИИ и что пришло</h3><div id="aibody">⏳</div></div>';
  document.body.appendChild(m);
  AIM = { id: id ?? null, timer: null };
  aiRender().then(() => {
    // while a question is on its way the window refreshes itself
    if (AIM && document.querySelector("#aibody .aihead b")?.textContent.startsWith("⏳")) AIM.timer = setInterval(aiRender, 2000);
  });
}

document.addEventListener("click", async (ev) => {
  const b = ev.target.closest("[data-ai]");
  if (!b) return;
  if (b.classList.contains("aimodal")) return;
  switch (b.dataset.ai) {
    case "open": aiOpen(b.dataset.id ? Number(b.dataset.id) : null); break;
    case "close": aiCloseModal(); break;
    case "pick": AIM.id = Number(b.dataset.id); await aiRender(); break;
    case "test": {
      const msg = document.getElementById("aitestmsg");
      b.disabled = true; msg.textContent = "⏳ отправляем…";
      const t0 = Date.now();
      const tick = setInterval(() => (msg.textContent = `⏳ ждём ответ… ${Math.round((Date.now() - t0) / 1000)} с`), 500);
      aiRender();
      if (AIM && !AIM.timer) AIM.timer = setInterval(aiRender, 2000);
      try {
        const r = await api("/api/ailog/test", { provider: b.dataset.provider });
        AIM.id = null;
        msg.textContent = `✅ отвечает: ${r.server_says || "сервер модель не назвал"} (спрашивали ${r.asked}), ${aiSec(r.ms)}, ${aiEur(r.cost_eur)}`;
      } catch (e) { msg.textContent = "❌ " + e.message; }
      finally { clearInterval(tick); b.disabled = false; }
      await aiRender(); break;
    }
  }
}, true);
document.addEventListener("keydown", (ev) => { if (ev.key === "Escape" && AIM) aiCloseModal(); });
