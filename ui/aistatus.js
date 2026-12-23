"use strict";
// camclean web UI: "is the AI ready?" panel (green ticks for YOLO, Ollama model, Gemini key).
// Any <div data-aistatus></div> on a screen is filled by itself (also after the screen redraws).
// Uses api, esc, $ from app.js. Prefix ais*.

const AIS_ICON = { ok: "✅", warn: "🟡", bad: "❌", off: "⚪" };
let aisBusy = false, aisLast = null;

function aisRow(ic, title, st, extra) {
  return `<div class="ais-row ${st.state}"><span class="ais-ic">${AIS_ICON[st.state] || "❔"}</span><div><b>${ic} ${title}</b><br><span class="muted">${esc(st.text)}</span>${extra || ""}</div></div>`;
}

function aisHtml(d) {
  const g = d.gemini, o = d.ollama;
  const modes = { dry: "🧪 сухой прогон", on: "☁️ включено", off: "выключено" };
  const gx = `<br><span class="muted">🔑 ключ: ${g.key_ok ? "✅ найден" : "❌ не найден"} (${esc(g.key_source)}) · режим: ${modes[g.mode] || esc(g.mode)} · модель ${esc(g.model)} · потолок ${esc(g.budget_eur)} €</span>
    <br><button data-ais="gcheck" ${g.key_ok ? "" : "disabled"} title="Спрашивает у Google только описание модели: кадры не отправляются, денег не стоит">🔍 Проверить, что Google принимает ключ</button> <span id="ais-gres" class="muted"></span>`;
  const ox = o.state === "bad" && o.vision && o.vision.length ? `<br><span class="muted">Уже установлены модели со зрением: ${o.vision.map((m) => `<span class="mono">${esc(m)}</span>`).join(", ")}</span>` : "";
  const all = [d.yolo.state, d.megadetector.state, o.state, g.state].filter((s) => s !== "off");
  const head = all.every((s) => s === "ok") ? "🟢 Всё готово" : all.includes("bad") ? "🔴 Есть что настроить" : "🟡 Работает, есть замечания";
  return `<div class="card ais"><div class="ais-h"><b>🚦 Готовность нейросетей</b> <span class="badge ${all.includes("bad") ? "bad" : all.every((s) => s === "ok") ? "ok" : "warn"}">${head}</span>
      <button data-ais="refresh" title="Проверить заново">🔄</button></div>
    ${aisRow("🎯", "YOLO: люди и звери (на этом ПК)", d.yolo, `<br><span class="muted mono">${esc(d.yolo.path)}</span>`)}
    ${aisRow("🐾", "MegaDetector: звери (на этом ПК)", d.megadetector, `<br><span class="muted mono">${esc(d.megadetector.path)}</span>`)}
    ${aisRow("🖥️", `Ollama: ${esc(o.model || "")}`, o, ox)}
    ${aisRow("☁️", "Gemini (облако)", g, gx)}</div>`;
}

async function aisFill(force) {
  const els = [...document.querySelectorAll("[data-aistatus]")];
  if (!els.length || aisBusy) return;
  aisBusy = true;
  try {
    if (!aisLast || force) {
      els.forEach((el) => { if (!el.firstChild) el.innerHTML = `<div class="card muted">🚦 Проверяю нейросети…</div>`; });
      aisLast = await api("/api/ai/status");
      aisLast.at = Date.now();
    }
    for (const el of document.querySelectorAll("[data-aistatus]")) el.innerHTML = aisHtml(aisLast);
  } catch (e) {
    document.querySelectorAll("[data-aistatus]").forEach((el) => (el.innerHTML = `<div class="hint bad">❌ не удалось проверить нейросети: ${esc(e.message)}</div>`));
  } finally { aisBusy = false; }
}

// a panel appears after a screen is drawn: fill it (the answer is cached for a few seconds)
let aisTimer = 0;
new MutationObserver(() => {
  if (!document.querySelector("[data-aistatus]:empty")) return;
  clearTimeout(aisTimer);
  aisTimer = setTimeout(() => { if (aisLast && Date.now() - aisLast.at > 20000) aisLast = null; aisFill(false); }, 50);
}).observe(document.getElementById("view"), { childList: true, subtree: true });

document.addEventListener("click", async (e) => {
  const b = e.target.closest("[data-ais]");
  if (b) {
    if (b.dataset.ais === "refresh") { aisLast = null; await aisFill(true); }
    if (b.dataset.ais === "gcheck") {
      const out = $("#ais-gres");
      out.textContent = "⏳ спрашиваю у Google…";
      try { const r = await api("/api/ai/check", { what: "gemini" }); out.textContent = (r.ok ? "✅ " : "❌ ") + r.text; } catch (err) { out.textContent = "❌ " + err.message; }
    }
    return;
  }
  // after saving AI settings or pressing a check button on the settings screen, re-read the status
  const s = e.target.closest('[data-m4="aisave"], [data-m4="check"]');
  if (s) setTimeout(() => { aisLast = null; aisFill(true); }, 1800);
}, true);
