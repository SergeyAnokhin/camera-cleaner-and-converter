"use strict";
// camclean web UI: the zones of an epoch on the live monitor of the analysis, and a zone editor over the
// frame the program is looking at right now. The zones were drawn on ONE frame of the epoch; here the
// user sees what the analysis finds on many frames (motion, noise mask, boxes) and can correct them
// without leaving the run: the run is paused, the zones are edited, then the user chooses to continue
// with the new zones or to recompute the epoch. Nothing is written until the user chooses.
// Loaded after live.js; uses api, esc, int, fdur, toast, $, LV, SJOB, lvDraw (live.js / m2.js / app.js).

const ZE_KEY = "camclean.live.zones";
//                  line colour, name, emoji, rgb for fills
const ZE_KIND = { plausible: ["#2b9348", "здесь ходят люди или звери", "🟩", "43,147,72"], noise: ["#e8590c", "только шум (листва, небо, блики)", "🟧", "232,89,12"], clear: ["#1c9bd8", "здесь не шум: снять авто-маску", "🟦", "28,155,216"] };
const ZE_CACHE = {};          // epoch id -> { zones, camera_id, epoch, role, current, stale, at }
let ZE = null;                // the open editor

const zeOn = () => localStorage.getItem(ZE_KEY) !== "0";
const zeClone = (v) => JSON.parse(JSON.stringify(v));
const zeR = (v) => Math.round(Math.max(0, Math.min(1, v)) * 10000) / 10000;
const zeCol = (z) => (ZE_KIND[z.kind] || ZE_KIND.plausible);

// ---------- zones on the monitor ----------
// Fetched once per epoch (and again after a minute: they may have been edited on the epoch screen).
function zeEnsure(id, force) {
  if (!id) return;
  const c = ZE_CACHE[id];
  if (c && !force && Date.now() - c.at < 60000) return;
  ZE_CACHE[id] = Object.assign(c || { zones: [] }, { at: Date.now() });
  api(`/api/epoch/${id}/zones`).then((d) => {
    ZE_CACHE[id] = Object.assign(ZE_CACHE[id] || {}, d, { at: Date.now() });
    zeLegend();
    if (typeof LV !== "undefined" && LV && !LV.raf) LV.raf = requestAnimationFrame(lvDraw);
  }).catch(() => { /* the zones are an extra layer: no zones, no layer */ });
}

function zePath(g, pts, W, H) {
  g.beginPath();
  pts.forEach(([x, y], i) => (i ? g.lineTo(x * W, y * H) : g.moveTo(x * W, y * H)));
  g.closePath();
}

// 32x18 cells (1 = the centre of the cell lies in a "not noise" zone): the hatching is not drawn there,
// because the analysis lifts the automatic mask in those places.
function zeInside(poly, x, y) {
  let inside = false;
  for (let i = 0, j = poly.length - 1; i < poly.length; j = i++) {
    const a = poly[i], b = poly[j];
    if ((a[1] > y) !== (b[1] > y) && x < ((b[0] - a[0]) * (y - a[1])) / (b[1] - a[1]) + a[0]) inside = !inside;
  }
  return inside;
}
function zeClearCellsOf(zones) {
  const list = (zones || []).filter((z) => z.kind === "clear");
  if (!list.length) return null;
  const out = new Uint8Array(576);
  for (let i = 0; i < 576; i++) {
    const x = ((i % 32) + 0.5) / 32, y = (Math.floor(i / 32) + 0.5) / 18;
    if (list.some((z) => zeInside(z.points, x, y))) out[i] = 1;
  }
  return out;
}
function zeClearCells(id) {
  const c = ZE_CACHE[id];
  if (!c || !c.zones) return null;
  const key = JSON.stringify(c.zones);
  if (c.clearKey !== key) { c.clearKey = key; c.clearCells = zeClearCellsOf(c.zones); }
  return c.clearCells;
}

// Called from lvDraw: the epoch's zones under the noise mask and the motion cells.
function zeDrawMon(g, W, H, id) {
  if (!zeOn()) return;
  const c = ZE_CACHE[id];
  if (!c || !c.zones || !c.zones.length) return;
  for (const z of c.zones) {
    const k = zeCol(z);
    zePath(g, z.points, W, H);
    g.fillStyle = `rgba(${k[3]},.16)`; g.fill();
    g.setLineDash([7, 4]); g.strokeStyle = k[0]; g.lineWidth = 1.8; g.stroke(); g.setLineDash([]);
  }
}

function zeLegend() {
  const el = document.getElementById("lv-leg");
  if (!el) return;
  const S = typeof LV !== "undefined" && LV && LV.cur, c = S && ZE_CACHE[S.epoch_id];
  const n = c && c.zones ? c.zones.length : null;
  el.innerHTML = `<span><i style="background:${ZE_KIND.plausible[0]}"></i> здесь ходят люди и звери</span><span><i style="background:${ZE_KIND.noise[0]}"></i> только шум</span><span><i style="background:${ZE_KIND.clear[0]}"></i> не шум (авто-маска снята)</span><span><i class="hatch"></i> авто-маска шума</span><span><i style="background:#ff3d9a"></i> движение</span>`
    + (n == null ? "" : `<span class="muted">${n ? `зон у эпохи: ${n}` : "у эпохи нет зон: смотрится вся картинка"}</span>`);
}

function zeToggleUi() {
  document.querySelectorAll("[data-ze=toggle]").forEach((b) => b.classList.toggle("on", zeOn()));
}

// ---------- the editor ----------
async function zeOpen() {
  const L = typeof LV !== "undefined" ? LV : null, sh = L && (L.cur || L.shots[0]);
  const j = typeof SJOB !== "undefined" ? SJOB : null;
  if (!j || !j.running) return toast("Анализ сейчас не идёт: править зоны на мониторе можно во время запуска");
  if (!["profile", "motion", "detect", "chain"].includes(j.kind)) return toast("Эта обработка зон не использует");
  if (!sh || !sh.epoch_id) return toast("Подождите первый кадр: правка берёт тот кадр, который программа смотрит сейчас");
  // Stop the work so what is on the screen stays; the clips in hand are finished and saved.
  let pausedByUs = false;
  if (!j.paused) {
    try { await api("/api/stage/pause", { on: true }); pausedByUs = true; } catch (e) { return alert(e.message); }
  }
  let d;
  try { d = await api(`/api/epoch/${sh.epoch_id}/zones`); } catch (e) {
    if (pausedByUs) api("/api/stage/pause", { on: false }).catch(() => {});
    return alert(e.message);
  }
  if (!d.analysed) {
    if (pausedByUs) api("/api/stage/pause", { on: false }).catch(() => {});
    return toast("У этой эпохи нет роли: зоны правятся на экране эпохи");
  }
  ZE_CACHE[sh.epoch_id] = Object.assign(ZE_CACHE[sh.epoch_id] || {}, d, { at: Date.now() });
  const zones = zeClone(d.zones || []);
  ZE = {
    id: sh.epoch_id, label: d.epoch || sh.epoch, camId: d.camera_id, plan: j.kind, step: j.step || "", current: d.current, stale: d.stale,
    zones, orig: JSON.stringify(zones), history: [], shots: L.shots.filter((s) => s.epoch_id === sh.epoch_id), shot: sh,
    mode: "move", kind: "plausible", draft: [], sel: -1, drag: null, phase: "edit", error: "", pausedByUs,
    showMotion: true, showAll: true, showMask: true, showBoxes: true, sharp: null, wasPausedAtStart: !!j.paused,
  };
  if (!ZE.shots.includes(sh)) ZE.shots.unshift(sh);
  const back = document.createElement("div");
  back.className = "ze-back"; back.id = "ze";
  back.innerHTML = `<div class="ze-win" role="dialog" aria-label="Правка зон">
    <div class="ze-top"><b>✏️ Зоны эпохи</b><span class="muted" id="ze-title"></span><span class="lv-sp"></span><span class="badge warn">⏸ анализ на паузе</span><button data-ze="close" title="Закрыть без изменений (Esc)">✖ Закрыть</button></div>
    <div class="ze-body">
      <div class="ze-left">
        <div class="toolbar ze-tools" id="ze-tools"></div>
        <div class="ze-stage" id="ze-stage"><canvas id="ze-cv" width="960" height="540"></canvas><svg id="ze-svg" viewBox="0 0 1000 1000" preserveAspectRatio="none"></svg><div id="ze-dots"></div></div>
        <div class="lv-strip" id="ze-strip" title="Другие кадры, которые программа смотрела в этой эпохе: зоны можно сверить по любому"></div>
        <p class="muted" id="ze-help"></p>
      </div>
      <div class="ze-right" id="ze-right"></div>
    </div></div>`;
  document.body.append(back);
  document.body.classList.add("ze-open");
  $("#ze-title").textContent = ZE.label;
  zeBuildTools();
  zeBackdrop();
  zeStrip();
  zeRender();
  zeWire($("#ze-stage"));
}

function zeClose(resume) {
  if (!ZE) return;
  const z = ZE;
  ZE = null;
  const el = document.getElementById("ze");
  if (el) el.remove();
  document.body.classList.remove("ze-open");
  if (resume && z.pausedByUs) api("/api/stage/pause", { on: false }).then(() => (typeof poll === "function" ? poll() : 0)).catch(() => {});
}

const zeChanged = () => JSON.stringify(ZE.zones) !== ZE.orig;
function zePush() { ZE.history.push(JSON.stringify(ZE.zones)); if (ZE.history.length > 60) ZE.history.shift(); }
function zeUndo() {
  if (ZE.draft.length) { ZE.draft.pop(); return zeRender(); }
  if (!ZE.history.length) return;
  ZE.zones = JSON.parse(ZE.history.pop());
  ZE.sel = -1;
  zeRender();
}

// ---------- backdrop: the picture, what the analysis found on it ----------
function zeBuildTools() {
  const mk = (id, on, label, title) => `<label class="zk" title="${esc(title)}"><input type="checkbox" data-zeopt="${id}" ${on ? "checked" : ""}> ${label}</label>`;
  $("#ze-tools").innerHTML = `
    <span class="ze-grp"><button data-ze="tool" data-v="move" title="Тянуть точки и зоны">✋ Править</button><button data-ze="tool" data-v="poly" title="Новая зона по углам">⬠ Многоугольник</button><button data-ze="tool" data-v="rect" title="Новая зона прямоугольником">▭ Прямоугольник</button></span>
    <span class="ze-grp" id="ze-kinds"><label class="zk"><input type="radio" name="zekind" value="plausible" checked> <i style="background:${ZE_KIND.plausible[0]}"></i> ходят</label><label class="zk"><input type="radio" name="zekind" value="noise"> <i style="background:${ZE_KIND.noise[0]}"></i> шум</label><label class="zk" title="Если авто-маска (штриховка) закрыла место, где на самом деле ходят, нарисуйте здесь зону: в ней штриховка снимется, и движение будет считаться"><input type="radio" name="zekind" value="clear"> <i style="background:${ZE_KIND.clear[0]}"></i> не шум</label></span>
    <span class="ze-grp">${mk("showMotion", true, "🏃 движение", "Клетки, где программа увидела движение вне маски")}${mk("showAll", true, "🔥 со всех кадров", "Сложить движение со всех кадров этой эпохи, что сейчас на ленте: сразу видно, где шум повторяется")}${mk("showMask", true, "▨ авто-маска", "Штриховка: клетки, которые программа сама посчитала шумом")}${mk("showBoxes", true, "📦 рамки", "Рамки YOLO на кадре")}${mk("sharp", false, "🔍 чёткий кадр дня", "Заменить кадр клипа более чётким кадром дня из кэша")}</span>`;
  zeToolUi();
}

function zeToolUi() {
  document.querySelectorAll("#ze-tools [data-ze=tool]").forEach((b) => b.classList.toggle("on", b.dataset.v === ZE.mode));
  const k = $("#ze-kinds"); if (k) k.style.visibility = ZE.mode === "move" ? "hidden" : "visible";
  const st = $("#ze-stage"); if (st) st.dataset.mode = ZE.mode;
  const h = { move: "Потяните точку — сдвинется угол. Бледная точка на ребре добавляет угол. Двойной щелчок по точке убирает её. За заливку можно сдвинуть зону целиком.", poly: "Кликайте по углам. Enter или клик у первой точки замкнёт зону; Backspace убирает последнюю точку; Esc отменяет.", rect: "Зажмите кнопку мыши и тяните: появится прямоугольная зона." }[ZE.mode];
  const e = $("#ze-help"); if (e) e.textContent = h;
}

function zeBackdrop() {
  const cv = $("#ze-cv"); if (!cv || !ZE) return;
  const g = cv.getContext("2d"), W = cv.width, H = cv.height, sh = ZE.shot;
  g.fillStyle = "#0b1116"; g.fillRect(0, 0, W, H);
  g.imageSmoothingEnabled = true;
  const im = ZE.sharp;
  if (im && im.complete && im.naturalWidth) g.drawImage(im, 0, 0, W, H); else g.drawImage(sh.cv, 0, 0, W, H);
  const cw = W / 32, ch = H / 18, prof = sh.kind === "profile";
  if (ZE.showMask && sh.maskA) {
    const clr = zeClearCellsOf(ZE.zones);                     // the unsaved edit is shown at once
    for (let i = 0; i < 576; i++) {
      const v = sh.maskA[i]; if (v < 40 || (clr && clr[i])) continue;
      const x = (i % 32) * cw, y = Math.floor(i / 32) * ch, k = v / 255;
      g.fillStyle = prof ? `rgba(80,140,255,${0.45 * k})` : `rgba(140,160,180,${0.34 * k})`; g.fillRect(x, y, cw, ch);
      g.strokeStyle = prof ? `rgba(160,200,255,${0.6 * k})` : `rgba(200,215,230,${0.3 * k})`; g.lineWidth = 1;
      g.beginPath(); g.moveTo(x, y + ch); g.lineTo(x + cw, y); g.stroke();
    }
  }
  if (ZE.showMotion) {
    let map = sh.mapA;
    if (ZE.showAll) {
      map = new Uint8Array(576);
      for (const s of ZE.shots) if (s.mapA) for (let i = 0; i < 576; i++) if (s.mapA[i] > map[i]) map[i] = s.mapA[i];
    }
    if (map) for (let i = 0; i < 576; i++) {
      const v = map[i]; if (v < 25) continue;
      g.fillStyle = `rgba(255,45,150,${Math.min(0.62, (v / 255) * 1.2)})`;
      g.fillRect((i % 32) * cw + 1, Math.floor(i / 32) * ch + 1, cw - 2, ch - 2);
    }
  }
  if (ZE.showBoxes) for (const b of sh.boxes || []) {
    g.strokeStyle = b.counted ? "#f0997b" : "#8fa1b3"; g.lineWidth = b.counted ? 3 : 1.5;
    g.strokeRect(b.x0 * W, b.y0 * H, (b.x1 - b.x0) * W, (b.y1 - b.y0) * H);
    g.font = "13px Consolas, monospace"; g.fillStyle = g.strokeStyle; g.fillText(`${LV_NAME[b.cls] || b.cls} ${nf(b.conf, 2)}`, b.x0 * W + 3, Math.max(12, b.y0 * H - 4));
  }
}

function zeSharp(on) {
  if (!on) { ZE.sharp = null; return zeBackdrop(); }
  const day = Math.floor(ZE.shot.ts / 86400), im = new Image();
  im.onload = () => { if (ZE && ZE.sharp === im) zeBackdrop(); };
  im.onerror = () => { if (ZE && ZE.sharp === im) { ZE.sharp = null; const c = document.querySelector("[data-zeopt=sharp]"); if (c) c.checked = false; toast("Чёткого кадра для этого дня в кэше нет"); } };
  ZE.sharp = im;
  im.src = `/api/frame/${ZE.camId}/${day}`;
}

function zeStrip() {
  const el = $("#ze-strip"); if (!el) return;
  el.innerHTML = "";
  ZE.shots.forEach((sh, i) => {
    const c = document.createElement("canvas"); c.width = 160; c.height = 90; c.className = "lv-th" + (sh === ZE.shot ? " sel" : "");
    c.style.setProperty("--c", LV_COLOR[sh.cls] || LV_COLOR.info);
    c.title = `${sh.ts ? ftime(sh.ts) : ""} · ${sh.note}`; c.dataset.zeshot = i;
    c.getContext("2d").drawImage(sh.cv, 0, 0, 160, 90);
    el.append(c);
  });
}

// ---------- zones: drawing and the list ----------
function zeRender() {
  if (!ZE) return;
  const pts = (p) => p.map(([x, y]) => `${x * 1000},${y * 1000}`).join(" ");
  const poly = (z, i, draft) => `<polygon ${draft ? "" : `data-zi="${i}"`} points="${pts(z.points)}" fill="${zeCol(z)[0]}" fill-opacity="${draft ? 0.14 : i === ZE.sel ? 0.42 : 0.27}" stroke="${zeCol(z)[0]}" stroke-width="${i === ZE.sel ? 3.2 : 2}" vector-effect="non-scaling-stroke" ${draft ? 'stroke-dasharray="6 4"' : ""}/>`;
  const dk = { kind: ZE.kind };
  let svg = ZE.zones.map((z, i) => poly(z, i, false)).join("");
  if (ZE.draft.length) {
    svg += ZE.mode === "rect" ? poly({ kind: ZE.kind, points: ZE.draft }, -1, true) : `<polyline points="${pts(ZE.draft)}" fill="none" stroke="${zeCol(dk)[0]}" stroke-width="2" vector-effect="non-scaling-stroke" stroke-dasharray="6 4"/>`;
  }
  $("#ze-svg").innerHTML = svg;
  let dots = "";
  if (ZE.mode === "move") {
    ZE.zones.forEach((z, zi) => {
      const col = zeCol(z)[0], n = z.points.length;
      z.points.forEach((p, pi) => {
        const q = z.points[(pi + 1) % n];
        dots += `<i class="ze-mid" data-z="${zi}" data-p="${pi}" style="left:${((p[0] + q[0]) / 2) * 100}%;top:${((p[1] + q[1]) / 2) * 100}%;border-color:${col}" title="Добавить угол"></i>`;
      });
      z.points.forEach((p, pi) => (dots += `<i class="ze-dot" data-z="${zi}" data-p="${pi}" style="left:${p[0] * 100}%;top:${p[1] * 100}%;background:${col}" title="Потянуть; двойной щелчок — убрать"></i>`));
    });
  } else if (ZE.mode === "poly") {
    dots = ZE.draft.map((p, i) => `<i class="ze-dot ${i === 0 ? "first" : ""}" style="left:${p[0] * 100}%;top:${p[1] * 100}%;background:${zeCol(dk)[0]}"></i>`).join("");
  }
  $("#ze-dots").innerHTML = dots;
  zeRight();
}

function zeRight() {
  const box = $("#ze-right"); if (!box) return;
  if (ZE.phase === "choose" || ZE.phase === "busy") return zeChoose(box);
  const list = ZE.zones.length
    ? ZE.zones.map((z, i) => `<div class="zitem ${i === ZE.sel ? "sel" : ""}" data-zesel="${i}"><i style="background:${zeCol(z)[0]}"></i><span>${zeCol(z)[2]} ${zeCol(z)[1]} <small class="muted">(${z.points.length} точек)</small></span><button data-ze="kind" data-i="${i}" title="Сменить вид зоны">⇄</button><button data-ze="del" data-i="${i}" title="Удалить зону">🗑</button></div>`).join("") + `<button data-ze="clear">🧹 Удалить все зоны</button>`
    : '<p class="muted">Зон нет: программа смотрит всю картинку целиком. Нарисуйте зону — выберите «⬠ Многоугольник» или «▭ Прямоугольник».</p>';
  const ch = zeChanged();
  box.innerHTML = `<b>Зоны эпохи</b>
    <p class="muted">${ZE_KIND.plausible[2]} — где ходят люди и звери, ${ZE_KIND.noise[2]} — где только шум. Движение в оранжевых зонах не считается. ${ZE_KIND.clear[2]} — «здесь не шум»: снимает штриховку авто-маски там, где она закрыла нужное место. Зоны общие для всей эпохи.</p>
    <div class="al-box" id="ze-alarm"></div>
    <div id="ze-list">${list}</div>
    <div class="toolbar"><button data-ze="undo" ${ZE.history.length || ZE.draft.length ? "" : "disabled"}>↩️ Отменить шаг</button><button data-ze="reset" ${ch ? "" : "disabled"} title="Вернуть зоны, как они были при открытии">↺ Как было</button></div>
    <div class="ze-apply"><button class="primary" data-ze="apply" ${ch ? "" : "disabled"}>✅ Применить изменения…</button>
      <small class="muted">${ch ? "Дальше вы выберете: продолжить с новыми зонами или пересчитать эпоху. Пока не выберете, ничего не записывается." : "Пока ничего не изменено."}</small></div>
    <p class="muted ze-note">🔎 В этой эпохе уже посчитано клипов: <b>${int(ZE.current)}</b>${ZE.stale ? `, ещё ${int(ZE.stale)} устарело (посчитаны с другими зонами)` : ""}.</p>`;
  alPaint($("#ze-alarm"), ZE.id, ZE.zones, JSON.parse(ZE.orig));
}

// What happens after "apply": the run reads zones once at its start, so it is restarted either way.
function zeChoose(box) {
  const busy = ZE.phase === "busy", cur = ZE.current, plan = ZE.plan;
  const nz = ZE.zones.length, was = JSON.parse(ZE.orig).length;
  const rate = SJOB && SJOB.rate_recent, redoEta = plan === "motion" && rate ? ` Примерно ≈ ${fdur(cur / rate)}.` : "";
  let opts = "";
  if (plan === "detect") {
    opts = `<p class="hint warn">Этап «Люди и звери» читает результаты движения, а они зависят от зон. После правки движение этой эпохи нужно посчитать заново (этап «Движение» или «Всё по порядку»).</p>`;
  } else if (plan === "profile") {
    opts = `<button class="primary" data-ze="go" data-how="continue" ${busy ? "disabled" : ""}>▶️ Применить и продолжить</button><small class="muted">Профиль эпох зоны не использует: они сохранятся и будут работать на этапах «Движение» и «Люди и звери».</small>`;
  } else if (!cur) {
    opts = `<button class="primary" data-ze="go" data-how="continue" ${busy ? "disabled" : ""}>▶️ Применить и продолжить</button><small class="muted">В этой эпохе пока ничего не посчитано: новые зоны возьмут все её клипы.</small>`;
  } else {
    opts = `<button class="primary" data-ze="go" data-how="continue" ${busy ? "disabled" : ""}>▶️ Продолжить с новыми зонами</button><small class="muted">Дальше берутся только клипы, которые ещё не смотрели. Уже посчитанные <b>${int(cur)}</b> останутся со старыми зонами (будут помечены «устарело»): позже их можно пересчитать.</small>
      <button data-ze="go" data-how="redo" ${busy ? "disabled" : ""}>🔁 Эпоху заново</button><small class="muted">Новые зоны применятся ко всем клипам эпохи: <b>${int(cur)}</b> уже посчитанных пересчитаются.${redoEta} Остальные эпохи запуска пойдут после.</small>`;
  }
  box.innerHTML = `<b>${busy ? "⏳ Применяю…" : "Что дальше?"}</b>
    <p>Зон было: <b>${was}</b>, стало: <b>${nz}</b>. Запуск придётся перезапустить: он читает зоны один раз, при старте. Сделанное не пропадёт, каждый клип уже записан.</p>
    ${ZE.error ? `<div class="hint bad">❌ ${esc(ZE.error)}</div>` : ""}
    <div class="ze-opts">${opts}
      <button data-ze="go" data-how="stop" ${busy ? "disabled" : ""}>💾 Только сохранить зоны и остановить запуск</button><small class="muted">Продолжите сами позже с экрана «Этапы».</small>
      <button data-ze="back" ${busy ? "disabled" : ""}>← Вернуться к правке</button></div>`;
}

async function zeApply(how) {
  ZE.phase = "busy"; ZE.error = ""; zeRight();
  const id = ZE.id, zones = ZE.zones;
  try {
    await api(`/api/epoch/${id}`, { zones });
    ZE_CACHE[id] = Object.assign(ZE_CACHE[id] || {}, { zones: zeClone(zones), at: Date.now() });
    if (how === "stop") await api("/api/stage/stop", {});
    else await api("/api/stage/restart", { how });
    toast(how === "stop" ? "💾 Зоны сохранены, запуск остановлен" : how === "redo" ? "🔁 Зоны сохранены, эпоха считается заново" : "▶️ Зоны сохранены, запуск продолжается");
    zeClose(false);
    zeEnsure(id, true);
    if (typeof lastRunning !== "undefined") lastRunning = true;
    if (typeof poll === "function") await poll();
  } catch (err) {
    if (!ZE) return;
    ZE.phase = "choose"; ZE.error = err.message; zeRight();
  }
}

// ---------- pointer work on the picture ----------
function zeWire(stage) {
  const rel = (ev) => { const r = stage.getBoundingClientRect(); return [zeR((ev.clientX - r.left) / r.width), zeR((ev.clientY - r.top) / r.height)]; };
  const px = (a, b) => { const r = stage.getBoundingClientRect(); return Math.hypot((a[0] - b[0]) * r.width, (a[1] - b[1]) * r.height); };
  stage.addEventListener("pointerdown", (ev) => {
    if (!ZE || ev.button !== 0 || ZE.phase !== "edit") return;
    const p = rel(ev);
    if (ZE.mode === "move") {
      const dot = ev.target.closest(".ze-dot"), mid = ev.target.closest(".ze-mid"), pg = ev.target.closest("polygon[data-zi]");
      if (dot) { ZE.drag = { t: "pt", z: +dot.dataset.z, p: +dot.dataset.p, fresh: true }; ZE.sel = +dot.dataset.z; }
      else if (mid) {
        zePush();
        const z = +mid.dataset.z, i = +mid.dataset.p + 1;
        ZE.zones[z].points.splice(i, 0, p);
        ZE.drag = { t: "pt", z, p: i }; ZE.sel = z; zeRender();
      } else if (pg) { const z = +pg.dataset.zi; ZE.sel = z; ZE.drag = { t: "zone", z, from: p, orig: zeClone(ZE.zones[z].points), fresh: true }; zeRender(); }
      else { ZE.sel = -1; zeRender(); return; }
    } else if (ZE.mode === "poly") {
      const d = ZE.draft;
      if (d.length >= 3 && px(p, d[0]) < 14) return zeCloseDraft();
      d.push(p); zeRender(); return;
    } else if (ZE.mode === "rect") {
      ZE.drag = { t: "rect", from: p }; ZE.draft = [p, p, p, p];
    }
    stage.setPointerCapture(ev.pointerId); ev.preventDefault();
  });
  stage.addEventListener("pointermove", (ev) => {
    const D = ZE && ZE.drag; if (!D) return;
    const p = rel(ev);
    if (D.fresh) { zePush(); D.fresh = false; }     // one undo step per real move, not per click
    if (D.t === "pt") ZE.zones[D.z].points[D.p] = p;
    else if (D.t === "rect") ZE.draft = [D.from, [p[0], D.from[1]], p, [D.from[0], p[1]]];
    else if (D.t === "zone") {
      const xs = D.orig.map((q) => q[0]), ys = D.orig.map((q) => q[1]);
      const dx = Math.max(-Math.min(...xs), Math.min(1 - Math.max(...xs), p[0] - D.from[0])), dy = Math.max(-Math.min(...ys), Math.min(1 - Math.max(...ys), p[1] - D.from[1]));
      ZE.zones[D.z].points = D.orig.map((q) => [zeR(q[0] + dx), zeR(q[1] + dy)]);
    }
    zeRender();
  });
  const up = () => {
    const D = ZE && ZE.drag; if (!D) return;
    ZE.drag = null;
    if (D.t === "rect") {
      const [a, , c] = ZE.draft;
      if (Math.abs(c[0] - a[0]) > 0.01 && Math.abs(c[1] - a[1]) > 0.01) zeCloseDraft(); else { ZE.draft = []; zeRender(); }
    } else zeRender();
  };
  stage.addEventListener("pointerup", up);
  stage.addEventListener("pointercancel", up);
  // the pointer is captured by the stage, so a double click does not name the dot: find the nearest one
  const nearest = (ev) => {
    const p = rel(ev); let best = null, bd = 16;
    ZE.zones.forEach((z, zi) => z.points.forEach((q, pi) => { const d = px(p, q); if (d < bd) { bd = d; best = [zi, pi]; } }));
    return best;
  };
  stage.addEventListener("dblclick", (ev) => {
    if (!ZE || ZE.mode !== "move" || ZE.phase !== "edit") return;
    const n = nearest(ev); if (n) zeDropPoint(n[0], n[1]);
  });
  stage.addEventListener("contextmenu", (ev) => {
    if (!ZE || ZE.mode !== "move" || ZE.phase !== "edit") return;
    const n = nearest(ev); if (n) { ev.preventDefault(); zeDropPoint(n[0], n[1]); }
  });
}

function zeDropPoint(z, p) {
  const pts = ZE.zones[z] && ZE.zones[z].points;
  if (!pts) return;
  if (pts.length <= 3) return toast("В зоне должно остаться хотя бы 3 точки: удалите зону целиком, если она не нужна");
  zePush();
  pts.splice(p, 1); zeRender();
}

function zeCloseDraft() {
  if (ZE.draft.length < 3) return;
  zePush();
  ZE.zones.push({ kind: ZE.kind, points: ZE.draft.map(([x, y]) => [zeR(x), zeR(y)]) });
  ZE.sel = ZE.zones.length - 1; ZE.draft = []; ZE.drag = null;
  if (ZE.mode === "rect") ZE.mode = "move";
  zeToolUi(); zeRender();
}

// ---------- clicks and keys ----------
document.addEventListener("click", (e) => {
  const t = e.target.closest("[data-ze]");
  if (t) {
    const a = t.dataset.ze;
    if (a === "toggle") { localStorage.setItem(ZE_KEY, zeOn() ? "0" : "1"); zeToggleUi(); if (typeof LV !== "undefined" && LV && !LV.raf) LV.raf = requestAnimationFrame(lvDraw); return; }
    if (a === "edit") return zeOpen();
    if (!ZE) return;
    switch (a) {
      case "close": if (ZE.phase === "busy") break; if (!zeChanged() || confirm("Закрыть правку? Изменения зон не сохранены.")) zeClose(true); break;
      case "tool": ZE.mode = t.dataset.v; ZE.draft = []; ZE.drag = null; zeToolUi(); zeRender(); break;
      case "undo": zeUndo(); break;
      case "reset": zePush(); ZE.zones = JSON.parse(ZE.orig); ZE.sel = -1; ZE.draft = []; zeRender(); break;
      case "del": zePush(); ZE.zones.splice(+t.dataset.i, 1); ZE.sel = -1; zeRender(); break;
      case "kind": { zePush(); const z = ZE.zones[+t.dataset.i]; z.kind = { plausible: "noise", noise: "clear", clear: "plausible" }[z.kind] || "plausible"; zeRender(); break; }
      case "clear": if (ZE.zones.length && confirm("Убрать все зоны эпохи из правки? (Пока вы не нажмёте «Применить», ничего не записывается.)")) { zePush(); ZE.zones = []; ZE.sel = -1; zeRender(); } break;
      case "apply": if (zeChanged()) { ZE.phase = "choose"; ZE.error = ""; zeRight(); } break;
      case "back": ZE.phase = "edit"; ZE.error = ""; zeRight(); break;
      case "go": zeApply(t.dataset.how); break;
    }
    return;
  }
  if (!ZE) return;
  const th = e.target.closest("[data-zeshot]");
  if (th) { ZE.shot = ZE.shots[+th.dataset.zeshot]; if (ZE.sharp) zeSharp(true); else zeBackdrop(); zeStrip(); return; }
  const it = e.target.closest("[data-zesel]");
  if (it && !e.target.closest("button")) { ZE.sel = +it.dataset.zesel; zeRender(); return; }
  if (e.target.id === "ze" && ZE.phase === "edit" && !zeChanged()) zeClose(true);     // a click on the dim area closes only when nothing is lost
});

document.addEventListener("change", (e) => {
  if (!ZE) return;
  const o = e.target.closest("[data-zeopt]");
  if (o) { const k = o.dataset.zeopt; if (k === "sharp") zeSharp(o.checked); else { ZE[k] = o.checked; zeBackdrop(); } return; }
  if (e.target.name === "zekind") ZE.kind = e.target.value;
});

document.addEventListener("keydown", (e) => {
  if (!ZE) return;
  if (e.key === "Escape") {
    e.preventDefault();
    if (ZE.draft.length) { ZE.draft = []; ZE.drag = null; zeRender(); }
    else if (ZE.phase === "choose") { ZE.phase = "edit"; zeRight(); }
    else if (ZE.phase === "edit" && (!zeChanged() || confirm("Закрыть правку? Изменения зон не сохранены."))) zeClose(true);
  } else if (ZE.phase === "edit" && ZE.mode === "poly" && e.key === "Enter") { e.preventDefault(); zeCloseDraft(); }
  else if (ZE.phase === "edit" && ZE.mode === "poly" && e.key === "Backspace" && ZE.draft.length) { e.preventDefault(); ZE.draft.pop(); zeRender(); }
  else if (ZE.phase === "edit" && (e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "z") { e.preventDefault(); zeUndo(); }
});
