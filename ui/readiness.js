"use strict";
// camclean web UI: "what is not finished before the analysis" panel (a folded card on the Stages screen; the steps of the Path
// are computed by the server, src/pathway.rs, this panel only explains the details behind them).
// A <div data-readiness></div> is filled by itself (also after the screen redraws). Reads state only.
// Loaded after aistatus.js; uses api, esc, $, OV, fb, int, fday from app.js. Prefix rd*.

const RD_ZONE_ROLES = GD_ZONE_ROLES; // roles where zones change the result (guide.js)
const RD_BOGUS_DAY = Math.floor(Date.UTC(2014, 0, 1) / 86400000); // a camera clock before this is a reset clock
const rdAckGet = () => { try { return JSON.parse(localStorage.getItem("rd_ack") || "{}") || {}; } catch (e) { return {}; } };
const rdAckPut = (m) => { try { localStorage.setItem("rd_ack", JSON.stringify(m)); } catch (e) { /* storage may be blocked */ } };
let rdBusy = false;

const rdEp = (e) => `${esc(e.camera)}: ${esc(e.name || "эпоха с " + fday(e.start))} <span class="muted">· ${fday(e.start)} – ${fday(e.end)} · ${fb(e.bytes)}</span>`;

function rdChecks(st, ep) {
  const E = st.epochs || [], items = [];
  const add = (key, level, title, text, list, link, linkText) => items.push({ key, level, title, text, list: list || [], link, linkText });

  if (st.epochs_total > st.epochs_with_role) {
    const no = E.filter((e) => !e.role);
    add("norole", "bad", `🎭 Эпох без роли: ${st.epochs_total - st.epochs_with_role}`, "Эпоха без роли не анализируется вообще: её клипы останутся вне чистки.", no.map((e) => ({ t: rdEp(e), h: "#/epoch/" + e.id })), no.length ? "#/epoch/" + no[0].id : "#/epochs", no.length ? "▶ Пройти по порядку («Сохранить и дальше»)" : "");
  }
  if (!st.ffmpeg || !st.ffmpeg.ok) add("ffmpeg", "bad", "🎞️ Не найден ffmpeg", "Без него нельзя взять кадры и анализировать клипы. Укажите путь в Настройках.", [], "#/settings");
  if (OV && OV.bounds_total > OV.bounds_confirmed) add("bounds", "warn", `📍 Границ эпох не подтверждено: ${OV.bounds_total - OV.bounds_confirmed}`, "Предложенная граница может быть ложной: тогда две разные сцены попадут в один профиль шума.", [], "#/epochs");

  const noZones = E.filter((e) => e.role && RD_ZONE_ROLES.includes(e.role) && !e.zones && e.bytes >= GD_ZONE_MIN_BYTES).sort((a, b) => b.bytes - a.bytes);
  if (noZones.length) add("zones", "warn", `🗺️ Нет зон у ${noZones.length} эпох (сад, курятник, ловушки, улица)`, "Без зон программа смотрит на всю картинку: листва и небо дадут больше ложного «движения», а люди и звери в зоне дорожки считаются так же, как вне её. Нарисуйте хотя бы у самых больших (открыть эпоху → «Зоны на кадре»).", noZones.slice(0, 8).map((e) => ({ t: rdEp(e), h: "#/epoch/" + e.id })).concat(noZones.length > 8 ? [{ t: `<span class="muted">… и ещё ${noZones.length - 8}</span>` }] : []), "#/epoch/" + noZones[0].id, "▶ Пройти по порядку («Сохранить и дальше»)");

  const phantom = E.filter((e) => e.clips <= 30 && e.end - e.start >= 30);
  if (phantom.length) add("phantom", "warn", `👻 Почти пустых эпох: ${phantom.length}`, "Десятки клипов растянуты на месяцы или годы: обычно это клипы со сбитыми часами камеры. Такая эпоха ничего не даёт; её можно слить с соседней («🔗 Убрать границу» на ленте камеры).", phantom.map((e) => ({ t: `${rdEp(e)} <span class="muted">· клипов ${int(e.clips)}</span>`, h: "#/epochs/" + encodeURIComponent(e.camera) })));

  const old = E.filter((e) => e.start < RD_BOGUS_DAY && e.clips > 0);
  if (old.length) add("clock", "warn", `🕰️ Эпохи, начинающиеся до 2014 года: ${old.length}`, "Скорее всего у камеры сбились часы (дата по умолчанию). Анализу это не мешает, но длительность и даты эпохи неточны. Проверьте границу на ленте камеры.", old.map((e) => ({ t: rdEp(e), h: "#/epochs/" + encodeURIComponent(e.camera) })));

  const mt = ((OV && OV.cameras) || []).filter((c) => c.files >= 20 && c.mtime_files / c.files > 0.5);
  if (mt.length) add("mtime", "warn", `📅 Время клипов взято из даты файла: камер ${mt.length}`, "Имя файла не содержит даты, и программа взяла дату изменения файла. Если клипы копировали, она могла превратиться в дату копирования: проверьте, что периоды эпох похожи на правду.", mt.map((c) => ({ t: `${esc(c.name)} <span class="muted">· ${int(c.mtime_files)} из ${int(c.files)} клипов</span>`, h: "#/epochs/" + encodeURIComponent(c.name) })));

  if (OV && OV.last_index && Date.now() / 1000 - OV.last_index > 14 * 86400) add("index", "warn", "🔄 Индекс устарел", `Последнее чтение шары было ${fday(Math.floor(OV.last_index / 86400))}: новые клипы в анализ не попадут. Запустите «Индекс» заново (на экране «Этапы» выше).`);
  if (st.detect && st.detect.model && !st.detect.model.ok) add("yolo", "warn", "🎯 Нет модели YOLO", "Без неё блоки будут помечены «не проверено на людей», и одобрение потребует дополнительного подтверждения. Положите models/yolov8s.onnx (см. README).", [], "#/settings");

  const failed = ep ? ep.cameras.reduce((a, c) => a + c.frames_failed, 0) : 0;
  if (failed) add("frames", "info", `🖼️ Дней без кадра: ${failed}`, "Битые или недоступные клипы. На границы это почти не влияет; при желании повторите кадры («повторить дни, где кадр не вышел» в блоке «Эпохи» выше).");
  return items;
}

function rdHtml(items) {
  const ack = rdAckGet(), shown = items.filter((i) => !ack[i.key]), hidden = items.length - shown.length;
  const bad = shown.filter((i) => i.level === "bad").length;
  const head = !shown.length ? "🟢 Всё подготовлено: можно запускать анализ" : bad ? `🔴 Не готово к анализу: ${bad} важных замечаний` : `🟡 Анализ можно запускать, но есть замечания: ${shown.length}`;
  const ic = { bad: "❌", warn: "🟡", info: "ℹ️" };
  return `<div class="card ais"><div class="ais-h"><b>🔎 Что не доделано перед анализом</b> <span class="badge ${bad ? "bad" : shown.length ? "warn" : "ok"}">${head}</span> <button data-rd="refresh" title="Проверить заново">🔄</button></div>
    ${shown.map((i) => `<div class="ais-row ${i.level === "info" ? "" : i.level}"><span class="ais-ic">${ic[i.level]}</span><div style="flex:1"><b>${i.title}</b><br><span class="muted">${i.text}</span>
      ${i.list.length ? `<details><summary class="muted">показать, что именно</summary><ul class="gd-dl">${i.list.map((x) => `<li>${x.t}${x.h ? ` <a class="btn" href="${x.h}">Открыть →</a>` : ""}</li>`).join("")}</ul></details>` : ""}
      <div class="toolbar">${i.link ? `<a class="btn" href="${i.link}">${i.linkText || "Перейти"}</a>` : ""}${i.level === "bad" ? "" : `<button data-rd="ack" data-key="${i.key}" title="Не показывать это замечание (вернуть можно ниже)">Не важно, скрыть</button>`}</div></div></div>`).join("")}
    ${hidden ? `<p class="muted">Скрыто замечаний: ${hidden}. <button data-rd="unack">показать снова</button></p>` : ""}</div>`;
}

async function rdFill() {
  const els = [...document.querySelectorAll("[data-readiness]")];
  if (!els.length || rdBusy) return;
  rdBusy = true;
  try {
    els.forEach((el) => { if (!el.firstChild) el.innerHTML = `<div class="card muted">🔎 Проверяю, всё ли готово к анализу…</div>`; });
    const [st, ep] = await Promise.all([api("/api/stage/overview"), api("/api/epochs").catch(() => null)]);
    const items = rdChecks(st, ep);
    document.querySelectorAll("[data-readiness]").forEach((el) => { el.innerHTML = rdHtml(items); el._items = items; });
  } catch (e) {
    document.querySelectorAll("[data-readiness]").forEach((el) => (el.innerHTML = `<div class="hint bad">❌ не удалось проверить готовность: ${esc(e.message)}</div>`));
  } finally { rdBusy = false; }
}

let rdTimer = 0;
new MutationObserver(() => {
  if (!document.querySelector("[data-readiness]:empty")) return;
  clearTimeout(rdTimer);
  rdTimer = setTimeout(rdFill, 50);
}).observe(document.getElementById("view"), { childList: true, subtree: true });

document.addEventListener("click", (e) => {
  const b = e.target.closest("[data-rd]");
  if (!b) return;
  const el = b.closest("[data-readiness]");
  if (b.dataset.rd === "refresh") { document.querySelectorAll("[data-readiness]").forEach((x) => (x.innerHTML = "")); return; }
  const m = rdAckGet();
  if (b.dataset.rd === "ack") m[b.dataset.key] = 1; else if (b.dataset.rd === "unack") { rdAckPut({}); }
  if (b.dataset.rd === "ack") rdAckPut(m);
  if (el && el._items) document.querySelectorAll("[data-readiness]").forEach((x) => { x.innerHTML = rdHtml(el._items); x._items = el._items; });
});
