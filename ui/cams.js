"use strict";
// camclean web UI: "Камеры": a traffic-light matrix "camera x step" built from the guide state
// (guide.js gdLoad: stage overview, epochs, todo epochs). Reads only; every cell is a link to the
// exact place where the next action is. Loaded before app.js; uses api, esc, int, fb, OV, view, gdLoad.
//
// Cell states: ok (done) · todo (needs you / needs a start) · part (partly done) · wait (waits for a previous step) · na (not needed)

const CM_COLS = [
  { id: "epochs", ic: "📍", name: "Эпохи", tip: "Кадры по дням взяты, границы эпох подтверждены" },
  { id: "roles", ic: "🎭", name: "Роли", tip: "У каждой эпохи выбрана роль (детская, сад, курятник…)" },
  { id: "zones", ic: "🗺️", name: "Зоны", tip: "Где ходят люди и звери: нужно для сада, курятника, ловушек и улицы" },
  { id: "motion", ic: "🏃", name: "Движение", short: "Движ.", tip: "Профиль и движение посчитаны по клипам" },
  { id: "detect", ic: "🎯", name: "Люди и звери", short: "Люди", tip: "Нейросеть проверила клипы с движением" },
  { id: "decide", ic: "👀", name: "Решено", tip: "Блоки мусора разобраны вами" },
];
const CM_ICON = { ok: "✅", todo: "⚠️", part: "⏳", wait: "·", na: "—" };

const cmCell = (state, text, href) => ({ state, text: text || "", href: href || null });

// one camera -> {cells: {col: cell}, status, next}
function cmCamera(c, S) {
  const ep = S.ep && S.ep.cameras.find((x) => x.name === c.name);
  const stEp = S.st ? S.st.epochs.filter((e) => e.camera === c.name) : [];
  const td = S.td ? S.td.epochs.filter((e) => e.camera === c.name) : [];
  const blk = OV.blocks.cameras.find((b) => b.camera === c.name);
  const cells = {};
  const enc = encodeURIComponent(c.name);

  // 📍 frames and boundaries
  if (!ep || !ep.days) cells.epochs = cmCell("na", "нет видео");
  else if (ep.todo > 0) cells.epochs = cmCell("todo", `кадров: ${int(ep.todo)}`, "#/stages");
  else if (!ep.frames_ok) cells.epochs = cmCell("todo", "нет кадров", "#/stages");
  else {
    const open = Math.max(ep.epochs - 1, 0) - ep.confirmed;
    cells.epochs = open > 0 ? cmCell("todo", `границ: ${open}`, "#/epochs/" + enc) : cmCell("ok", ep.epochs > 1 ? `${ep.epochs} эпохи` : "одна эпоха");
  }

  // 🎭 roles
  if (!ep || !ep.epochs) cells.roles = cmCell(cells.epochs.state === "na" ? "na" : "wait");
  else if (ep.with_role < ep.epochs) {
    const first = td.find((e) => !e.role);
    cells.roles = cmCell("todo", `${ep.with_role} из ${ep.epochs}`, first ? "#/epoch/" + first.id : "#/epochs/" + enc);
  } else cells.roles = cmCell("ok");

  // 🗺️ zones (only for roles where they matter and only for epochs big enough)
  const zoneEp = td.filter((e) => GD_ZONE_ROLES.includes(e.role) && e.bytes >= GD_ZONE_MIN_BYTES);
  const noZones = zoneEp.filter((e) => !e.zones);
  if (!zoneEp.length) cells.zones = cmCell(cells.roles.state === "ok" ? "na" : cells.roles.state === "na" ? "na" : "wait");
  else if (noZones.length) cells.zones = cmCell("todo", `${zoneEp.length - noZones.length} из ${zoneEp.length}`, "#/epoch/" + noZones[0].id);
  else cells.zones = cmCell("ok");

  // 🏃 profile + motion (only epochs with a role that needs analysis)
  const an = stEp.filter((e) => e.needs_analysis);
  const setupOk = ["epochs", "roles", "zones"].every((k) => ["ok", "na"].includes(cells[k].state));
  if (!an.length) cells.motion = cmCell(cells.roles.state === "ok" ? "na" : "wait");
  else {
    const okN = an.reduce((a, e) => a + e.motion.ok, 0), pend = an.reduce((a, e) => a + e.motion.pending_dense + (e.motion.stale || 0), 0);
    const noProfile = an.some((e) => !e.profile.has_profile);
    if (!pend && !noProfile) cells.motion = cmCell("ok", `${int(okN)} клипов`);
    else if (okN > 0) cells.motion = cmCell("part", `${int(okN)} из ${int(okN + pend)}`, "#/stages");
    else cells.motion = cmCell(setupOk ? "todo" : "wait", setupOk ? "запустить" : "после разметки", setupOk ? "#/stages" : null);
  }

  // 🎯 detector
  const dn = stEp.filter((e) => e.needs_analysis && e.detect && e.detect.needed);
  if (!dn.length) cells.detect = cmCell(an.length ? "na" : "wait");
  else {
    const pend = dn.reduce((a, e) => a + e.detect.pending, 0), done = dn.reduce((a, e) => a + e.detect.done, 0);
    if (cells.motion.state !== "ok") cells.detect = cmCell("wait");
    else if (!pend) cells.detect = cmCell("ok", `${int(done)} клипов`);
    else cells.detect = cmCell(done ? "part" : "todo", done ? `${int(done)} из ${int(done + pend)}` : "запустить", "#/stages");
  }

  // 👀 decisions
  if (blk && blk.blocks) cells.decide = cmCell("todo", `${int(blk.blocks)} бл. · ${fb(blk.bytes)}`, "#/camera/" + enc);
  else if (cells.motion.state === "ok" && ["ok", "na"].includes(cells.detect.state)) cells.decide = cmCell("ok", "нечего решать");
  else cells.decide = cmCell(an.length ? "wait" : "na");

  const order = CM_COLS.map((k) => k.id);
  const firstOpen = order.map((k) => ({ k, c: cells[k] })).find((x) => x.c.state === "todo" || x.c.state === "part");
  let status;
  if (!ep || !ep.days) status = { id: "novideo", ic: "🖼️", text: "только снимки" };
  else if (!setupOk) status = { id: "setup", ic: "🛠️", text: "нужна разметка" };
  else if (["todo", "part"].includes(cells.motion.state) || ["todo", "part"].includes(cells.detect.state)) status = { id: "search", ic: "⚙️", text: "готова к поиску" };
  else if (cells.decide.state === "todo") status = { id: "decide", ic: "👀", text: "ждёт вашего решения" };
  else if (an.length) status = { id: "done", ic: "✅", text: "вычищена" };
  else status = { id: "idle", ic: "💤", text: "анализ не нужен" };
  return { name: c.name, bytes: c.bytes, cells, status, next: firstOpen ? firstOpen.c : null };
}

function cmModel(S) {
  return OV.cameras.map((c) => cmCamera(c, S));
}

let CMF = "all";
let CMV = localStorage.getItem("cm_view") || "tiles";

function cmCellHtml(col, cell) {
  const inner = `<span class="cm-i">${CM_ICON[cell.state]}</span>${cell.text ? `<small>${esc(cell.text)}</small>` : ""}`;
  const cls = `cm-c ${cell.state}`;
  return cell.href ? `<a class="${cls}" href="${cell.href}" title="${esc(col.tip)}">${inner}</a>` : `<span class="${cls}" title="${esc(col.tip)}">${inner}</span>`;
}


function cmTile(m) {
  const cam = OV.cameras.find((c) => c.name === m.name) || {};
  const img = cam.frame_day != null ? `<img loading="lazy" src="${frameUrl(cam.id, cam.frame_day)}" alt="">` : `<span class="cm-noimg">📷</span>`;
  const dots = CM_COLS.map((c) => `<span class="cm-dot ${m.cells[c.id].state}" title="${esc(c.name)}">${CM_ICON[m.cells[c.id].state]}</span>`).join("");
  return `<div class="cm-tile ${m.status.id}">
    <a class="cm-pic" href="#/epochs/${encodeURIComponent(m.name)}">${img}<span class="cm-badge ${m.status.id}">${m.status.ic} ${m.status.text}</span></a>
    <div class="cm-tb"><a href="#/epochs/${encodeURIComponent(m.name)}"><b>${esc(m.name)}</b></a> <small class="muted adv">${fb(m.bytes)}</small></div>
    <div class="cm-dots">${dots}</div>
    ${m.next && m.next.href ? `<a class="btn primary" href="${m.next.href}">Дальше →</a>` : `<span class="cm-fin">${m.status.id === "done" ? "✅ всё готово" : ""}</span>`}
  </div>`;
}

function cmBody(rows) {
  if (CMV === "tiles") return `<div class="cm-tiles">${rows.map(cmTile).join("") || '<p class="muted">В этом списке никого нет.</p>'}</div>
    <div class="cm-legend">Кружки под кадром: ${CM_COLS.map((c) => `${c.ic} ${c.name}`).join(" · ")}. ✅ готово · ⚠️ нужно вас · ⏳ частично.</div>`;
  return `<div class="cm-legend">✅ готово · ⚠️ нужно вас · ⏳ частично · <span class="muted">·</span> ждёт предыдущий шаг · — не нужно. Нажмите на ⚠️ — откроется нужное место.</div>
    <div class="cm-wrap"><table class="cm">
      <tr><th>Камера</th>${CM_COLS.map((c) => `<th class="cm-h" title="${esc(c.tip)}">${c.ic}<br>${c.short || c.name}</th>`).join("")}<th></th></tr>
      ${rows.map((m) => `<tr>
        <td class="cm-n"><a href="#/epochs/${encodeURIComponent(m.name)}"><b>${esc(m.name)}</b></a><br><span class="cm-st ${m.status.id}">${m.status.ic} ${m.status.text}</span> <small class="muted adv">${fb(m.bytes)}</small></td>
        ${CM_COLS.map((c) => `<td>${cmCellHtml(c, m.cells[c.id])}</td>`).join("")}
        <td>${m.next && m.next.href ? `<a class="btn primary" href="${m.next.href}">Дальше →</a>` : ""}</td></tr>`).join("") || `<tr><td colspan="8" class="muted">В этом списке никого нет.</td></tr>`}
    </table></div>`;
}

function cmRender(model) {
  const withVideo = model.filter((m) => m.status.id !== "novideo");
  const noVideo = model.filter((m) => m.status.id === "novideo");
  const cnt = (id) => withVideo.filter((m) => m.status.id === id).length;
  const need = withVideo.filter((m) => ["setup", "search", "decide"].includes(m.status.id)).length;
  const rows = withVideo.filter((m) => CMF === "all" || (CMF === "need" && ["setup", "search", "decide"].includes(m.status.id)) || (CMF === "done" && m.status.id === "done"));
  const chip = (id, label) => `<button class="chip ${CMF === id ? "on" : ""}" data-cm="${id}">${label}</button>`;
  return `
    <div class="cm-sum">
      <div class="cm-big"><b>${cnt("done")}</b><span> из ${withVideo.length} камер вычищены</span></div>
      <div class="cm-parts">🛠️ разметка: <b>${cnt("setup")}</b> · ⚙️ поиск: <b>${cnt("search")}</b> · 👀 решение: <b>${cnt("decide")}</b></div>
    </div>
    <div class="chips">${chip("all", `Все (${withVideo.length})`)}${chip("need", `Нужно что-то сделать (${need})`)}${chip("done", `Вычищены (${cnt("done")})`)}</div>
    <div class="chips cm-view"><button class="chip ${CMV === "tiles" ? "on" : ""}" data-cmv="tiles">🖼️ Плитки</button><button class="chip ${CMV === "table" ? "on" : ""}" data-cmv="table">📋 Таблица</button></div>
    ${cmBody(rows)}
    ${noVideo.length ? `<p class="muted adv">🖼️ Без видео (только снимки): ${noVideo.map((m) => esc(m.name)).join(", ")}.</p>` : ""}`;
}

async function pCams() {
  view.innerHTML = `<h2>📷 Камеры</h2><p class="muted">Читаю состояние камер…</p>`;
  const S = await gdLoad(true);
  const model = cmModel(S);
  view.innerHTML = `
    <h2>📷 Камеры</h2>
    <p class="sub">Что сделано по каждой камере и что осталось. <a href="#/epochs">Эпохи и кадры подробно →</a></p>
    ${cfQueue(S).length ? `<div class="hint warn">✅ <b>${cfQueue(S).length}</b> пунктов разметки ждут подтверждения. <a class="btn primary" href="#/confirm">Подтверждать подряд →</a></div>` : ""}
    <div id="cmbox"></div>`;
  const box = $("#cmbox");
  box.innerHTML = cmRender(model);
  box._model = model;
}

document.addEventListener("click", (e) => {
  const v = e.target.closest("[data-cmv]");
  if (v) {
    CMV = v.dataset.cmv; localStorage.setItem("cm_view", CMV);
    const box = $("#cmbox"); if (box && box._model) box.innerHTML = cmRender(box._model);
    return;
  }
  const b = e.target.closest("[data-cm]");
  if (!b) return;
  CMF = b.dataset.cm;
  const box = $("#cmbox");
  if (box && box._model) box.innerHTML = cmRender(box._model);
});
