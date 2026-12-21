"use strict";
// camclean web UI: "Подтвердить" (#/confirm). Instead of filling epochs in by hand the user is walked through a queue:
// a big frame, what the AI proposes (role, name, zones drawn on the frame) and four buttons: accept, correct, skip, reject.
// AI answers are only DRAFTS (table epoch_drafts): nothing changes in an epoch until the user presses "Принять".
// Boundaries of epochs go through the same flow (before / after frames: "новая эпоха" or "та же").
// Loaded before app.js; uses api, esc, int, fb, fday, toast, view, $, ROLES, ensureRoles, roleOf, frameUrl, gdLoad, GD_ZONE_ROLES, GD_ZONE_MIN_BYTES.

const CF = { total: 0, skipped: new Set(), cur: null, gen: { running: false, stop: false, done: 0, todo: 0, err: "" }, asking: new Map() };
const CF_KIND = { plausible: "#2b9348", noise: "#e8590c", clear: "#1c9bd8" };

// the queue of things that wait for a yes: boundaries first, then roles, then zones
function cfQueue(S) {
  if (!S || !S.td || !S.ep) return [];
  const withFrames = new Set(S.ep.cameras.filter((c) => c.frames_ok > 0).map((c) => c.name));
  const out = [];
  for (const e of S.td.epochs) {
    if (!withFrames.has(e.camera)) continue;
    if (!e.confirmed) out.push({ ...e, type: "boundary", key: "b" + e.id });
  }
  for (const e of S.td.epochs) {
    if (!withFrames.has(e.camera)) continue;
    if (!e.role) out.push({ ...e, type: "role", key: "r" + e.id });
    else if (GD_ZONE_ROLES.includes(e.role) && e.bytes >= GD_ZONE_MIN_BYTES && !e.zones) out.push({ ...e, type: "zones", key: "z" + e.id });
  }
  return out;
}

// ask the AI about one epoch (the answer is saved on the server as a draft); one question per epoch at a time
function cfAsk(id) {
  if (CF.asking.has(id)) return CF.asking.get(id);
  const p = api(`/api/epoch/${id}/zones/suggest`, { provider: "auto", save: true }).finally(() => CF.asking.delete(id));
  CF.asking.set(id, p);
  return p;
}

async function cfGenerateAll() {
  const g = CF.gen;
  if (g.running) return;
  const S = await gdLoad(true, ["td", "ep"]);
  const todo = cfQueue(S).filter((q) => q.type !== "boundary" && !q.draft);
  const ids = [...new Set(todo.map((q) => q.id))];
  Object.assign(g, { running: true, stop: false, done: 0, todo: ids.length, err: "" });
  cfShell();
  let fails = 0;
  for (const id of ids) {
    if (g.stop) break;
    try { await cfAsk(id); fails = 0; g.done++; } catch (e) {
      fails++; g.err = e.message;
      if (fails >= 3) { g.err = "три ошибки подряд, останавливаюсь: " + e.message; break; }
    }
    cfShell();
    if (CF.cur && CF.cur.item.id === id && CF.cur.waiting) cfOpen(CF.cur.item);
  }
  g.running = false;
  cfShell();
  await cfRefresh();
}

async function cfRefresh() {
  const S = await gdLoad(true, ["td", "ep"]);
  const q = cfQueue(S).filter((x) => !CF.skipped.has(x.key));
  if (!CF.cur || !q.find((x) => x.key === CF.cur.item.key)) {
    if (q.length) await cfOpen(q[0]); else { CF.cur = null; cfShell(); }
  } else cfShell();
}

// ---------------------------------------------------------------- screens
const cfZonesSvg = (zones, dashed) => `<svg class="cf-svg" viewBox="0 0 1000 1000" preserveAspectRatio="none">${(zones || []).map((z) => `<polygon points="${z.points.map((p) => `${p[0] * 1000},${p[1] * 1000}`).join(" ")}" fill="${CF_KIND[z.kind] || "#888"}" fill-opacity="${dashed ? 0.3 : 0.4}" stroke="${CF_KIND[z.kind] || "#888"}" stroke-width="3" vector-effect="non-scaling-stroke" ${dashed ? 'stroke-dasharray="8 5"' : ""}/>`).join("")}</svg>`;

function cfShell() {
  const box = $("#cfbox");
  if (!box) return;
  const g = CF.gen;
  const S = GD.S, all = cfQueue(S), left = all.filter((x) => !CF.skipped.has(x.key));
  const done = Math.max(CF.total - left.length, 0);
  const toDraft = new Set(all.filter((q) => q.type !== "boundary" && !q.draft).map((q) => q.id)).size;
  $("#cfhead").innerHTML = `
    <div class="cf-prog"><b>${done}</b> из ${CF.total} <span class="muted">· осталось ${left.length}${CF.skipped.size ? `, отложено ${CF.skipped.size}` : ""}</span>
      <div class="meter"><i style="width:${CF.total ? (100 * done) / CF.total : 0}%"></i></div></div>
    <div class="toolbar">
      ${g.running ? `<span class="badge run">🤖 ИИ готовит черновики: ${g.done}/${g.todo}</span><button data-cf="genstop">⏹ Остановить</button>`
        : toDraft ? `<button data-cf="genall" title="ИИ по одному кадру предложит роль, название и зоны. Ничего не применяется без вашего «Принять».">🤖 Подготовить черновики для остальных (${toDraft})</button>` : ""}
      ${CF.skipped.size ? `<button data-cf="unskip">↺ Вернуть отложенные</button>` : ""}
    </div>${g.err ? `<div class="hint warn">⚠️ ${esc(g.err)}</div>` : ""}`;
  if (!left.length && !CF.cur) {
    $("#cfcard").innerHTML = `<div class="hm-next ok"><div class="hm-big">🏁</div><div class="hm-body"><h3>Всё подтверждено</h3>
      <p class="hm-why">Эпохи размечены. Дальше — поиск мусора: <a href="#/">на Главной</a> ждёт следующий шаг.</p>
      <div class="toolbar"><a class="btn primary" href="#/">🏠 На Главную</a> <a class="btn" href="#/cameras">📷 Камеры</a></div></div></div>`;
  }
}

async function cfOpen(item) {
  CF.cur = { item, waiting: false, detail: null, err: "" };
  $("#cfcard").innerHTML = `<div class="cf-card"><p class="muted">Загружаю кадр…</p></div>`;
  try {
    if (item.type === "boundary") return await cfOpenBoundary(item);
    let d = await api("/api/epoch/" + item.id);
    let e = d.epoch;
    if (!e.draft) {
      CF.cur.waiting = true; CF.cur.detail = d;
      cfRenderRole(item, d, e);
      try { await cfAsk(item.id); } catch (er) { CF.cur.err = er.message; }
      if (!CF.cur || CF.cur.item.key !== item.key) return; // the user moved on
      CF.cur.waiting = false;
      d = await api("/api/epoch/" + item.id); e = d.epoch;
    }
    CF.cur.detail = d;
    cfRenderRole(item, d, e);
  } catch (er) {
    $("#cfcard").innerHTML = `<div class="hint bad">❌ ${esc(er.message)}</div>`;
  }
  cfShell();
}

function cfFrameDay(d, e) {
  const ok = d.frames.filter((f) => !f.weak), list = ok.length ? ok : d.frames;
  return list.length ? list[Math.floor(list.length / 2)].day : null;
}

// "before → after": the share of alarms with the epoch's own zones and with the draft's (counted by the app from the scouting maps)
function cfAlarmHtml(e, dr) {
  const a = dr.alarm_after, b = e.alarm;
  if (!a || a.share == null) return `<p class="muted cf-alarm">🚦 Доля срабатываний: нет данных. Её считает этап «🔭 Разведка зон» (<a href="#/stages">Этапы</a>).${dr.expected_alarm != null ? ` По оценке Claude ≈ ${alPct(dr.expected_alarm)}.` : ""}</p>`;
  const [ic, cls] = AL_LIGHT[a.light] || AL_LIGHT.none;
  return `<div class="cf-alarm"><b>🚦 Срабатывания:</b> ${b && b.share != null && (e.zones || []).length ? `${alPct(b.share)} → ` : ""}<span class="badge ${cls}">${ic} ${alPct(a.share)}</span> <span class="muted">${esc(AL_TEXT[a.light])}; цель ≤ 15 %${dr.expected_alarm != null ? `; Claude ожидал ≈ ${alPct(dr.expected_alarm)}` : ""}</span>
    ${a.light === "red" || a.light === "bad" ? '<br><small class="muted">Зона слишком широкая или это улица / листва: откройте «✏️ Поправить» и сузьте её до дорожки.</small>' : ""}</div>`;
}

function cfRenderRole(item, d, e) {
  const dr = e.draft, cam = d.camera, day = cfFrameDay(d, e);
  const role = (CF.cur && CF.cur.role !== undefined ? CF.cur.role : null) ?? (e.role || (dr && dr.role) || "");
  const wantZones = GD_ZONE_ROLES.includes(role);
  const zones = dr && dr.zones.length ? dr.zones : e.zones;
  const waiting = CF.cur && CF.cur.waiting;
  const why = item.type === "zones" ? "Нужны зоны: где ходят люди и звери, а где только шум" : "Нужна роль: от неё зависит, как чистить эту камеру";
  $("#cfcard").innerHTML = `<div class="cf-card" data-key="${item.key}">
    <div class="cf-top"><b>📷 ${esc(cam.name)}</b> · эпоха с ${fday(e.start)} · ${fb(e.bytes)} <span class="badge">${item.type === "zones" ? "🗺️ зоны" : "🎭 роль"}</span></div>
    <div class="cf-main">
      <div class="cf-frame">${day != null ? `<img src="${frameUrl(cam.id, day)}?big=1" alt="" draggable="false">${wantZones ? cfZonesSvg(zones, !!dr) : ""}` : `<div class="muted" style="padding:40px">Нет кадра</div>`}
        ${waiting ? `<div class="cf-wait">🤖 ИИ смотрит на кадр…<br><small>на этом ПК до минуты</small></div>` : ""}</div>
      <div class="cf-side">
        <p class="muted">${why}.</p>
        ${dr ? `<div class="hint">🤖 <b>Черновик</b> (${esc(dr.source)}): ${esc(dr.note || "")}. ИИ может ошибаться: проверьте по кадру.</div>` : CF.cur.err ? `<div class="hint warn">⚠️ ИИ не ответил: ${esc(CF.cur.err)}<br>Выберите роль сами или откройте «✏️ Поправить».</div>` : ""}
        <label class="row"><span>🎭 Роль</span><select id="cf-role"><option value="">— выберите —</option>${ROLES.map((r) => `<option value="${r.id}" ${r.id === role ? "selected" : ""}>${r.emoji} ${r.label}</option>`).join("")}</select>
          <small>${esc(roleOf(role).text || "")}</small></label>
        <label class="row"><span>🏷️ Название</span><input type="text" id="cf-name" maxlength="60" value="${esc(CF.cur.name !== undefined ? CF.cur.name : e.name || (dr && dr.name) || "")}" placeholder="например: двор, вид на грядки"></label>
        ${wantZones && dr && dr.zones.length ? cfAlarmHtml(e, dr) : ""}
        ${wantZones ? `<p class="cf-leg"><i style="background:${CF_KIND.plausible}"></i> ходят люди или звери &nbsp; <i style="background:${CF_KIND.noise}"></i> только шум${zones.length ? ` · зон: ${zones.length}` : ' · <span class="muted">зон пока нет</span>'}</p>` : ""}
      </div></div>
    <div class="toolbar cf-btns">
      <button class="primary" data-cf="accept" ${waiting ? "disabled" : ""}>✅ Принять <kbd>Y</kbd></button>
      <a class="btn" href="#/epoch/${e.id}" title="Открыть полный экран эпохи: рисовать и править зоны">✏️ Поправить <kbd>E</kbd></a>
      <button data-cf="skip">⏭ Позже <kbd>S</kbd></button>
      ${dr ? `<button data-cf="reject" title="Выбросить черновик, эпоха не меняется">🚫 Отклонить черновик <kbd>X</kbd></button>` : `<button data-cf="retry" ${waiting ? "disabled" : ""}>🤖 Спросить ИИ ещё раз</button>`}
    </div></div>`;
  const sel = $("#cf-role");
  if (sel) sel.addEventListener("change", () => { CF.cur.role = sel.value; CF.cur.name = $("#cf-name").value; cfRenderRole(item, d, e); });
}

async function cfOpenBoundary(item) {
  const d = await api(`/api/epochs/camera/${encodeURIComponent(item.camera)}/around?day=${item.start}&n=1`);
  const days = d.days, a = days.filter((x) => !x.after).pop(), b = days.find((x) => x.after);
  const cam = (await api("/api/epoch/" + item.id)).camera;
  CF.cur.detail = { cam, a, b };
  const pic = (x, cap) => x ? `<figure><img src="${frameUrl(cam.id, x.day)}?big=1" alt="" draggable="false"><figcaption>${cap}: ${fday(x.day)}${x.ir ? " · ИК" : ""}</figcaption></figure>` : `<figure class="muted">нет кадра</figure>`;
  $("#cfcard").innerHTML = `<div class="cf-card" data-key="${item.key}">
    <div class="cf-top"><b>📷 ${esc(item.camera)}</b> · граница эпох: ${fday(item.start)} <span class="badge">📍 граница</span></div>
    <p>Это <b>другое место или ракурс</b> (камеру переставили, повернули)? Или та же сцена: просто люди, туман, смена света?</p>
    <div class="cf-pair">${pic(a, "до")}<span class="hm-arr">→</span>${pic(b, "после")}</div>
    ${b && b.adj != null ? `<p class="muted">Сходство с предыдущим днём: <b>${Math.round(b.adj * 100)} %</b> (чем меньше, тем вероятнее, что сцена другая).</p>` : ""}
    <div class="toolbar cf-btns">
      <button class="primary" data-cf="bconfirm">✅ Да, новая эпоха <kbd>Y</kbd></button>
      <button data-cf="bmerge">🔗 Нет, та же сцена <kbd>X</kbd></button>
      <button data-cf="skip">⏭ Позже <kbd>S</kbd></button></div></div>`;
  cfShell();
}

// ---------------------------------------------------------------- actions
async function cfNext() {
  const S = await gdLoad(true, ["td", "ep"]);
  const q = cfQueue(S).filter((x) => !CF.skipped.has(x.key));
  if (q.length) await cfOpen(q[0]); else { CF.cur = null; $("#cfcard").innerHTML = ""; cfShell(); }
}

async function cfAccept() {
  const c = CF.cur;
  if (!c || c.waiting) return;
  const { item } = c, d = c.detail, e = d.epoch, dr = e.draft;
  const role = $("#cf-role").value;
  if (!role) { toast("🎭 Выберите роль"); return; }
  const body = { role, name: $("#cf-name").value };
  if (GD_ZONE_ROLES.includes(role) && (dr && dr.zones.length)) body.zones = dr.zones;
  if (dr) body.draft_applied = true;
  const r = await api("/api/epoch/" + item.id, body);
  if (r.ok === false) { toast("❌ " + r.error); return; }
  toast("✅ Принято");
  await cfNext();
}

async function cfBoundary(act) {
  const c = CF.cur;
  if (!c) return;
  const r = await api(`/api/epoch/${c.item.id}/${act}`, {});
  if (r.ok === false) { toast("❌ " + r.error); return; }
  toast(act === "confirm" ? "✅ Граница подтверждена" : "🔗 Эпохи объединены");
  await cfNext();
}

document.addEventListener("click", async (e) => {
  const b = e.target.closest("[data-cf]");
  if (!b) return;
  e.preventDefault();
  try {
    switch (b.dataset.cf) {
      case "accept": await cfAccept(); break;
      case "bconfirm": await cfBoundary("confirm"); break;
      case "bmerge": await cfBoundary("merge"); break;
      case "skip": if (CF.cur) { CF.skipped.add(CF.cur.item.key); await cfNext(); } break;
      case "unskip": CF.skipped.clear(); await cfNext(); break;
      case "reject": if (CF.cur) { await api(`/api/epoch/${CF.cur.item.id}/draft/clear`, {}); toast("🚫 Черновик выброшен"); await cfOpen(CF.cur.item); } break;
      case "retry": if (CF.cur) { await cfOpen(CF.cur.item); } break;
      case "genall": await cfGenerateAll(); break;
      case "genstop": CF.gen.stop = true; break;
    }
  } catch (er) { toast("❌ " + er.message); }
});

document.addEventListener("keydown", (e) => {
  if (currentRoute().page !== "confirm" || e.ctrlKey || e.metaKey || e.altKey) return;
  if (/^(INPUT|TEXTAREA|SELECT)$/.test((e.target.tagName || ""))) return;
  const k = e.key.toLowerCase(), c = CF.cur;
  if (!c) return;
  const press = (sel) => { const el = $(sel); if (el && !el.disabled) el.click(); };
  if (k === "y") press(c.item.type === "boundary" ? '[data-cf="bconfirm"]' : '[data-cf="accept"]');
  else if (k === "s") press('[data-cf="skip"]');
  else if (k === "x") press(c.item.type === "boundary" ? '[data-cf="bmerge"]' : '[data-cf="reject"]');
  else if (k === "e" && c.item.type !== "boundary") location.hash = "#/epoch/" + c.item.id;
});

async function pConfirm() {
  await ensureRoles();
  view.innerHTML = `<h2>✅ Подтвердить разметку</h2><p class="muted">Читаю очередь…</p>`;
  const S = await gdLoad(true, ["td", "ep"]);
  CF.skipped.clear();
  const q = cfQueue(S);
  CF.total = q.length;
  view.innerHTML = `
    <h2>✅ Подтвердить разметку</h2>
    <p class="sub">Вам не нужно ничего заполнять: ИИ предлагает, вы отвечаете. Клавиши: <kbd>Y</kbd> принять · <kbd>E</kbd> поправить · <kbd>S</kbd> позже · <kbd>X</kbd> отклонить.</p>
    <div id="cfbox"><div id="cfhead"></div><div id="cfcard"></div></div>`;
  cfShell();
  if (q.length) await cfOpen(q[0]);
}
