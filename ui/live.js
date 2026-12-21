"use strict";
// camclean web UI: the live view of the analysis ("Этапы"): a monitor with the picture the program looks at right now
// (noise mask, motion cells, boxes), a ticker, a filmstrip, speed and forecast, pause / stop, "continue after a restart".
// Pictures come from /api/stage/live only while this screen asks for them; "off" mode asks for nothing.
// Loaded after m2.js; uses api, esc, int, nf, pct, fdur, fclk, toast, $, KIND_LABEL, SJOB (m2.js / app.js).

const LV_MODE_KEY = "camclean.live";
const LV_W = 480, LV_H = 270;      // logical size of the monitor drawing
const LV_CLS = { quiet: ["✅", "тихо"], motion: ["🏃", "движение"], person: ["🟠", "людей"], animal: ["🟡", "зверей"], bird: ["⚪", "птиц"], unsure: ["❓", "спорных"], error: ["⚠️", "ошибок"] };
const LV_KIND = { profile: "🎚️ ПРОФИЛЬ ЭПОХИ", motion: "🏃 ДВИЖЕНИЕ", detect: "🎯 ЛЮДИ И ЗВЕРИ" };
// motion is hot magenta on purpose: orange is the colour of the «only noise» zones
const LV_COLOR = { quiet: "#5dcaa5", motion: "#ff3d9a", person: "#f0997b", animal: "#e8c13a", bird: "#a8b4c0", unsure: "#c58bf0", error: "#ee7373", info: "#7fb2ff" };
const LV_NAME = { person: "человек", cat: "кошка", dog: "собака", bird: "птица" };
const PLAN_RU = { profile: "🎚️ Профиль эпох", motion: "🏃 Движение", detect: "🎯 Люди и звери", chain: "🔗 Всё по порядку", zonescout: "🔭 Разведка зон" };
let LV = null;

const lvMode = () => localStorage.getItem(LV_MODE_KEY) || "on";
const lvReduced = () => window.matchMedia && matchMedia("(prefers-reduced-motion: reduce)").matches;
const lvClock = (secs) => { const d = new Date(Date.now() + secs * 1000), t = `${p2(d.getHours())}:${p2(d.getMinutes())}`; return d.toDateString() === new Date().toDateString() ? t : `${t} (${p2(d.getDate())}.${p2(d.getMonth() + 1)})`; };

// ---------- speed and forecast (shared with the job bar) ----------
function jobSpeed(j) {
  const rate = j.rate_recent;                       // units / s over the last 10 active minutes
  return { rate, perMin: rate == null ? null : rate * 60, eta: j.eta_secs };
}

function jobEtaHtml(j) {
  const s = jobSpeed(j);
  if (j.paused) return `⏸ на паузе`;
  if (s.perMin == null) return `считаю скорость…`;
  return `${nf(s.perMin, s.perMin < 10 ? 1 : 0)}/мин за 10 мин · осталось ≈ ${s.eta == null ? "…" : fdur(s.eta)}${s.eta ? ` · до ${lvClock(s.eta)}` : ""}`;
}

// ---------- the card "обработка прервана" ----------
function resumeCardHtml(R) {
  if (!R || !R.available) return "";
  const s = R.spec, name = PLAN_RU[s.plan] || s.plan;
  const head = R.kind === "interrupted" ? "⏯ Обработка прервана: программу закрыли или компьютер выключился" : R.kind === "stopped" ? "⏹ Обработка остановлена вами" : "⚠️ Обработка закончилась ошибкой";
  const where = s.step ? ` · шаг ${esc(s.step)}` : "";
  const prog = s.todo ? ` · на этом шаге сделано ${int(s.done)} из ${int(s.todo)} (${pct(s.done, s.todo)})` : "";
  const eps = s.epochs ? `эпох: ${s.epochs.length}` : "все эпохи с ролью";
  return `<div class="hint ${R.kind === "error" ? "bad" : "warn"} lv-resume"><b>${head}</b><br>${name}${where} · ${eps}${s.limit ? ` · пробный: по ${s.limit} клипов` : ""}${prog} · ${s.updated ? fclk(s.updated) + " " : ""}${s.error ? `<br>❌ ${esc(s.error)}` : ""}
    <div class="toolbar"><button class="primary" data-m2="resume">▶️ Продолжить с места остановки</button><button data-m2="forget" title="Убрать эту карточку; сделанное остаётся">✖ Забыть</button></div>
    <small class="muted">Готовое не пересчитывается: результат каждого клипа уже записан. Пропадут только клипы, которые обрабатывались в момент остановки.</small></div>`;
}

// ---------- skeleton and updates ----------
function lvSkeleton() {
  return `<div class="lv" id="lv">
    <div class="lv-head"><b id="lv-title">…</b><span id="lv-state" class="badge run">идёт</span><span class="lv-sp"></span>
      <span class="lv-modes" title="Показ: новая картинка каждые 1,5 с. Реже: кадры с движением раз в 2 с, тихие — изредка (раз в 15 с). Выкл: только цифры. Реже и Выкл легче для ПК">
        <button data-lv="on">🎬 Показ</button><button data-lv="slow">🐢 Реже</button><button data-lv="off">⏸ Выкл</button></span>
      <button data-ze="toggle" class="on" title="Показать на мониторе зоны эпохи: зелёные — где ходят люди и звери, оранжевые — только шум">🗺️ Зоны</button>
      <button id="lv-edit" data-ze="edit" title="Поставит анализ на паузу и откроет зоны эпохи на кадре, который смотрит программа: их можно поправить и продолжить либо пересчитать эпоху">✏️ Править зоны</button>
      <button id="lv-pause" data-m2="m2pause" data-on="1">⏸ Пауза</button><button id="lv-stop" data-m2="m2stop" title="Обрывает текущие клипы; они будут взяты заново при продолжении">⏹ Остановить сразу</button></div>
    <div id="lv-steps" class="lv-steps"></div>
    <div class="lv-grid">
      <div class="lv-left"><div class="lv-screen"><canvas id="lv-cv" width="960" height="540"></canvas>
        <div class="lv-hud" id="lv-hud"></div><div class="lv-stamp" id="lv-stamp"></div><div class="lv-off" id="lv-off">показ выключен — только цифры</div></div>
        <div class="lv-leg" id="lv-leg"></div>
        <div class="lv-strip" id="lv-strip"></div>
        <div class="lv-ticker mono" id="lv-ticker"><div class="muted">Лента появится после первых клипов…</div></div></div>
      <div class="lv-side">
        <div class="lv-top">
          <div class="lv-ring-wrap"><svg viewBox="0 0 120 120" class="lv-ring"><circle cx="60" cy="60" r="50" class="lv-ring-bg"/><circle cx="60" cy="60" r="50" class="lv-ring-fg" id="lv-ringfg" stroke-dasharray="0 314"/></svg>
            <div class="lv-ring-t"><b id="lv-pct">0%</b><small id="lv-cnt">0 из 0</small></div></div>
          <div class="lv-stats" id="lv-stats"></div></div>
        <div class="lv-notes" id="lv-notes"></div>
        <div class="lv-zoom" id="lv-zoom"><div class="lv-zh"><b>🔬 ЗУМ ×5 · БЫЛО ⇄ СТАЛО</b><span id="lv-zst">жду движение…</span></div>
          <div class="lv-zscreen"><canvas id="lv-zcv" width="640" height="360"></canvas><div class="lv-zlab" id="lv-zlab"></div><div class="lv-zempty" id="lv-zempty">нет движения в последнем кадре: увеличивать нечего</div><div class="lv-zinfo" id="lv-zinfo"></div></div></div>
        <svg viewBox="0 0 200 36" class="lv-spark" id="lv-spark" preserveAspectRatio="none"></svg>
        <div class="lv-counters" id="lv-counters"></div>
      </div></div>
    <div id="lv-units"></div></div>`;
}

function lvState() {
  const cv = $("#lv-cv");
  return { cv, g: cv.getContext("2d"), seq: 0, cur: null, prev: null, shots: [], hold: 0, raf: 0, timer: 0, reduced: lvReduced(), counters: {}, ticks: 0 };
}

// called from renderStagesM2 on every poll while the analysis runs
function liveRender(box, j) {
  if (!box.querySelector("#lv")) {
    box.innerHTML = lvSkeleton();
    LV = lvState();
    lvDraw(performance.now());
    lvModeUi();
    if (typeof zeToggleUi === "function") { zeToggleUi(); zeLegend(); }
    lvPoll(LV);
    lvZoomDraw(LV);
    lvZoomLoop(LV);
  }
  lvUpdate(j);
}

function lvUpdate(j) {
  const L = LV; if (!L) return;
  const el = (id) => document.getElementById(id);
  // the monitor is for the analysis; AI and other jobs on the same line get just the numbers and the table
  document.getElementById("lv").classList.toggle("lv-plain", !["profile", "motion", "detect", "chain"].includes(j.kind));
  const eb = document.getElementById("lv-edit"); if (eb) eb.disabled = !!j.stopping;
  const ch = j.step ? j.step.match(/^(\d+)\/(\d+)/) : null;
  el("lv-title").textContent = `${KIND_LABEL[j.kind] || j.kind}${j.step ? " · " + j.step.replace(/^\d+\/\d+ · /, "") : ""}`;
  const st = el("lv-state");
  st.className = "badge " + (j.paused ? "warn" : "run");
  st.textContent = j.stopping ? "останавливаю…" : j.paused ? (j.pause_why === "schedule" ? "⏸ по расписанию" : "⏸ на паузе") : j.share_waiting ? "⏳ жду шару" : "идёт";
  const pb = el("lv-pause"); pb.dataset.on = j.paused ? "0" : "1"; pb.textContent = j.paused ? "▶️ Продолжить" : "⏸ Пауза"; pb.disabled = !!j.stopping;
  el("lv-stop").disabled = !!j.stopping; el("lv-stop").textContent = j.stopping ? "Останавливаю…" : "⏹ Остановить сразу";
  // ring
  const p = jTodo(j) ? Math.min(1, jDone(j) / jTodo(j)) : 0;
  el("lv-ringfg").setAttribute("stroke-dasharray", `${(p * 314).toFixed(1)} 314`);
  el("lv-pct").textContent = `${Math.floor(p * 100)}%`;
  el("lv-cnt").textContent = `${int(jDone(j))} из ${int(jTodo(j))}`;
  el("lv-cnt").title = jBeforeNote(j);
  // numbers
  const s = jobSpeed(j);
  let total = j.eta_secs;
  const plan = j.extra && j.extra.plan, steps = (j.extra && j.extra.steps) || [];
  if (ch && plan && total != null) {
    const keys = ["profile", "motion", "detect", "blocks"];
    for (let i = Number(ch[1]); i < keys.length; i++) total += Number(plan[keys[i]]) || 0;
  }
  const cell = (v, l) => `<div><b>${v}</b><span>${l}</span></div>`;
  el("lv-stats").innerHTML = [
    cell(j.paused ? "⏸" : j.eta_secs == null ? "…" : "≈ " + fdur(j.eta_secs), ch ? "осталось на шаге" : "осталось"),
    cell(j.paused || j.eta_secs == null ? "—" : lvClock(j.eta_secs), ch ? "шаг закончится" : "закончит"),
    ch ? cell(j.paused || total == null ? "—" : "≈ " + fdur(total), "до конца всех шагов") : cell(s.perMin == null ? "…" : nf(s.perMin, s.perMin < 10 ? 1 : 0) + "/мин", "скорость за 10 мин"),
    cell(fdur(j.active_secs || 0), "работает (без пауз)"),
  ].join("");
  el("lv-notes").innerHTML = (ch ? `<div class="lv-wide muted">скорость за 10 мин: <b>${s.perMin == null ? "…" : nf(s.perMin, 1) + "/мин"}</b> · потоков ${j.workers}</div>` : `<div class="lv-wide muted">потоков ${j.workers}${j.failed ? ` · не читаются: ${int(j.failed)}` : ""}</div>`) + (j.before ? `<div class="lv-wide muted">✅ раньше уже сделано: <b>${int(j.before)}</b> (не пересчитывается) · в этом запуске: <b>${int(j.done)}</b> из ${int(j.todo)}</div>` : "");
  // little chart
  const h = j.speed_hist || [], mx = Math.max(1, ...h);
  el("lv-spark").innerHTML = h.length < 2 ? "" : `<polyline points="${h.map((v, i) => `${((i / (h.length - 1)) * 198 + 1).toFixed(1)},${(34 - (v / mx) * 30).toFixed(1)}`).join(" ")}" fill="none" stroke="var(--lv-accent)" stroke-width="1.6" vector-effect="non-scaling-stroke"/>`;
  // steps of the chain
  el("lv-steps").innerHTML = ch ? steps.map((name, i) => {
    const n = i + 1, cur = n === Number(ch[1]), done = n < Number(ch[1]);
    return `<span class="lv-step ${done ? "done" : cur ? "cur" : ""}">${done ? "✅" : cur ? "⏳" : "▫️"} ${n}. ${esc(name)}${cur && jTodo(j) ? ` ${Math.floor(p * 100)}%` : ""}</span>`;
  }).join('<span class="lv-sa">→</span>') : "";
  // per-epoch bars (cheap: a small table, nothing animated lives in it)
  el("lv-units").innerHTML = (j.share_waiting ? `<div class="hint warn">⏳ Шара не отвечает: жду её возвращения (потоков в ожидании: ${j.share_waiting}). Ничего не потеряно.</div>` : "") +
    (j.paused ? `<div class="hint">⏸ Новые клипы не берутся; те, что были в работе, дочищаются и записываются. Дальше можно спокойно закрыть программу или выключить ПК: после запуска появится карточка «Продолжить».</div>` : "") +
    `<details ${j.units.length <= 6 ? "open" : ""} class="lv-units"><summary>Эпохи: ${j.units.filter((u) => u.state === "done").length} из ${j.units.length} готово</summary>${m2UnitsHtml(j)}</details>`;
  lvCountersUi();
}

function lvCountersUi() {
  const L = LV; if (!L) return;
  const c = L.counters, el = document.getElementById("lv-counters"); if (!el) return;
  const parts = Object.keys(LV_CLS).filter((k) => c[k]).map((k) => `<span class="lv-chip" style="--c:${LV_COLOR[k]}">${LV_CLS[k][0]} ${LV_CLS[k][1]} <b>${int(c[k])}</b></span>`);
  el.innerHTML = parts.join("");
}

function lvModeUi() {
  const m = lvMode();
  document.querySelectorAll("[data-lv]").forEach((b) => b.classList.toggle("on", b.dataset.lv === m));
  const off = document.getElementById("lv-off"); if (off) off.style.display = m === "off" ? "flex" : "none";
}

// ---------- polling ----------
async function lvPoll(me) {
  clearTimeout(me.timer);
  if (LV !== me || !document.getElementById("lv-cv")) return;     // the screen was left or the run ended
  const mode = lvMode();
  if (mode === "off" || document.hidden) { me.timer = setTimeout(() => lvPoll(me), 2500); return; }
  try {
    const d = await api(`/api/stage/live?since=${me.seq}&slow=${mode === "slow" ? 1 : 0}`);
    if (LV === me) lvIngest(me, d);
  } catch (e) { /* server restarting */ }
  me.timer = setTimeout(() => lvPoll(me), mode === "slow" ? 4000 : 1000);
}

function lvIngest(L, d) {
  L.seq = Math.max(L.seq, d.seq);
  L.counters = d.counters || {};
  const tk = document.getElementById("lv-ticker");
  if (tk && d.events.length) {
    if (!L.ticks) tk.innerHTML = "";
    for (const e of d.events) {
      const row = document.createElement("div");
      row.className = "lv-ev";
      row.style.setProperty("--c", LV_COLOR[e.cls] || LV_COLOR.info);
      row.innerHTML = `<span class="lv-t">${fclk(e.at)}</span> ${esc(e.text)}`;
      tk.prepend(row);
      L.ticks++;
    }
    while (tk.children.length > 14) tk.lastChild.remove();
  }
  if (d.shots.length) {
    for (const sh of d.shots) { lvDecode(sh); L.shots.unshift(sh); }
    L.shots = L.shots.slice(0, 8);
    lvStrip();
    const newest = d.shots[d.shots.length - 1];
    if (Date.now() > L.hold) lvShow(newest);
  }
  lvCountersUi();
}

// ---------- pictures ----------
function lvB64(b) { const s = atob(b || ""), a = new Uint8Array(s.length); for (let i = 0; i < s.length; i++) a[i] = s.charCodeAt(i); return a; }

function lvDecode(sh) {
  const raw = lvB64(sh.img), n = sh.w * sh.h, rgba = new Uint8ClampedArray(n * 4);
  for (let i = 0; i < n; i++) { rgba[i * 4] = raw[i * 3]; rgba[i * 4 + 1] = raw[i * 3 + 1]; rgba[i * 4 + 2] = raw[i * 3 + 2]; rgba[i * 4 + 3] = 255; }
  const cv = document.createElement("canvas"); cv.width = sh.w; cv.height = sh.h;
  cv.getContext("2d").putImageData(new ImageData(rgba, sh.w, sh.h), 0, 0);
  sh.cv = cv; sh.mapA = sh.map ? lvB64(sh.map) : null; sh.maskA = sh.mask ? lvB64(sh.mask) : null;
  sh.img = sh.map = sh.mask = "";
  if (sh.zoom) lvZoomPrep(sh.zoom);
}

// ---------- the zoom window: the place that changed most, "was" / "became" flipping every half second ----------
const LV_ZOOM_MS = 500;

function lvZoomPrep(z) {
  const w = z.pw, h = z.ph, n = w * h, A = lvB64(z.a), B = lvB64(z.b);
  const mk = (raw) => {
    const c = document.createElement("canvas"); c.width = w; c.height = h;
    const rgba = new Uint8ClampedArray(n * 4);
    for (let i = 0; i < n; i++) { rgba[i * 4] = raw[i * 3]; rgba[i * 4 + 1] = raw[i * 3 + 1]; rgba[i * 4 + 2] = raw[i * 3 + 2]; rgba[i * 4 + 3] = 255; }
    c.getContext("2d").putImageData(new ImageData(rgba, w, h), 0, 0);
    return c;
  };
  z.cvA = mk(A); z.cvB = mk(B);
  // What really differs: judged per block (a sharp picture has grain, single pixels lie), so the same code
  // serves the small piece (1 px blocks) and the sharp one cut from the video (5 px blocks).
  const bs = Math.max(1, Math.round(w / 64)), bw = Math.ceil(w / bs), bh = Math.ceil(h / bs), thr = bs > 1 ? 14 : 20;
  const mkTint = (col) => { const c = document.createElement("canvas"); c.width = w; c.height = h; const g = c.getContext("2d"); g.fillStyle = col; return [c, g]; };
  const [tA, gA] = mkTint("rgba(79,216,255,.22)"), [tB, gB] = mkTint("rgba(255,61,154,.34)");
  let blocks = 0, x0 = bw, y0 = bh, x1 = -1, y1 = -1;
  for (let by = 0; by < bh; by++) for (let bx = 0; bx < bw; bx++) {
    let s = 0, c = 0;
    for (let y = by * bs; y < Math.min(h, by * bs + bs); y++) for (let x = bx * bs; x < Math.min(w, bx * bs + bs); x++) {
      const i = (y * w + x) * 3;
      s += Math.abs(A[i] - B[i]) + Math.abs(A[i + 1] - B[i + 1]) + Math.abs(A[i + 2] - B[i + 2]); c += 3;
    }
    if (s / c > thr) {
      blocks++;
      gA.fillRect(bx * bs, by * bs, bs, bs); gB.fillRect(bx * bs, by * bs, bs, bs);
      if (bx < x0) x0 = bx; if (bx > x1) x1 = bx; if (by < y0) y0 = by; if (by > y1) y1 = by;
    }
  }
  z.tintA = tA; z.tintB = tB; z.changed = blocks * bs * bs; z.share = blocks / (bw * bh);
  z.box = blocks ? [x0 * bs, y0 * bs, Math.min(w, (x1 + 1) * bs), Math.min(h, (y1 + 1) * bs)] : null;
  z.a = z.b = "";
}

// One frame of the window. `L.zphase`: 0 = was, 1 = became. Drawn at 5x with hard pixels, overlay in crisp lines.
function lvZoomDraw(L) {
  const cv = document.getElementById("lv-zcv"); if (!cv) return;
  const z = L.zoom, empty = document.getElementById("lv-zempty"), lab = document.getElementById("lv-zlab"), info = document.getElementById("lv-zinfo"), st = document.getElementById("lv-zst");
  const g = cv.getContext("2d"), W = cv.width, H = cv.height;
  if (!z || !z.cvA) {
    g.fillStyle = "#05080b"; g.fillRect(0, 0, W, H);
    empty.style.display = "flex"; lab.style.display = "none"; info.innerHTML = ""; st.textContent = L.cur ? "тихо" : "жду движение…";
    return;
  }
  empty.style.display = "none"; lab.style.display = "";
  const now = L.zphase === 1, k = W / z.pw;
  g.imageSmoothingEnabled = false;
  g.drawImage(now ? z.cvB : z.cvA, 0, 0, W, H);
  // the changed pixels, softly tinted: «was» cold blue, «became» hot magenta (the picture stays readable underneath)
  g.drawImage(now ? z.tintB : z.tintA, 0, 0, W, H);
  if (z.box) {
    const [a, b, c, d] = z.box, p = 2, x = a * k - p, y = b * k - p, w = (c - a) * k + 2 * p, h = (d - b) * k + 2 * p, s = Math.min(18, w / 3, h / 3);
    g.strokeStyle = now ? "#ff3d9a" : "#4fd8ff"; g.lineWidth = 3; g.setLineDash([]);
    g.beginPath();
    g.moveTo(x, y + s); g.lineTo(x, y); g.lineTo(x + s, y); g.moveTo(x + w - s, y); g.lineTo(x + w, y); g.lineTo(x + w, y + s);
    g.moveTo(x, y + h - s); g.lineTo(x, y + h); g.lineTo(x + s, y + h); g.moveTo(x + w - s, y + h); g.lineTo(x + w, y + h); g.lineTo(x + w, y + h - s);
    g.stroke();
  }
  lab.textContent = now ? "СТАЛО ▶" : "◀ БЫЛО";
  lab.style.setProperty("--c", now ? "#ff3d9a" : "#4fd8ff");
  info.innerHTML = `<span>Δ ${int(z.changed)} пикс. · ${nf(z.share * 100, 0)} % куска</span><span>x${Math.round(z.x * 320)} y${Math.round(z.y * 180)}</span>`;
  const sh = L.cur; st.textContent = sh ? `${sh.camera} · ${sh.ts ? ftime(sh.ts) : ""}` : "";
}

function lvZoomLoop(me) {
  clearTimeout(me.ztimer);
  if (LV !== me || !document.getElementById("lv-zcv")) return;
  if (me.zoom && !document.hidden) {
    me.zphase = me.zphase ? 0 : 1;
    lvZoomDraw(me);
    const box = document.getElementById("lv-zoom");
    if (box && !me.reduced) { box.classList.remove("glitch"); void box.offsetWidth; box.classList.add("glitch"); }
  }
  me.ztimer = setTimeout(() => lvZoomLoop(me), LV_ZOOM_MS);
}

function lvStrip() {
  const el = document.getElementById("lv-strip"); if (!el || !LV) return;
  el.innerHTML = "";
  LV.shots.forEach((sh, i) => {
    const c = document.createElement("canvas"); c.width = 160; c.height = 90; c.className = "lv-th";
    c.style.setProperty("--c", LV_COLOR[sh.cls] || LV_COLOR.info);
    c.title = `${sh.camera} · ${sh.note}`; c.dataset.lvshot = i;
    c.getContext("2d").drawImage(sh.cv, 0, 0, 160, 90);
    el.append(c);
  });
}

function lvShow(sh) {
  const L = LV; if (!L || !sh) return;
  L.prev = L.cur; L.cur = sh; sh.t0 = performance.now();
  L.zoom = sh.zoom || null; L.zphase = 0; lvZoomDraw(L);
  if (typeof zeEnsure === "function") { zeEnsure(sh.epoch_id); zeLegend(); }
  const hud = document.getElementById("lv-hud"), stamp = document.getElementById("lv-stamp");
  if (hud) hud.innerHTML = `<b>${LV_KIND[sh.kind] || sh.kind}</b><br>${esc(sh.camera)} · ${esc(sh.epoch.replace(sh.camera + " · ", ""))}<br>${sh.ts ? ftime(sh.ts) : esc(clipTail(sh.clip))}`;
  if (stamp) { stamp.textContent = sh.verdict; stamp.style.setProperty("--c", LV_COLOR[sh.cls] || LV_COLOR.info); stamp.classList.remove("in"); void stamp.offsetWidth; stamp.classList.add("in"); }
  if (!L.raf) L.raf = requestAnimationFrame(lvDraw);
}

const clipTail = (p) => String(p || "").split(/[\\/]/).slice(-2).join("/");
const lvRand = (i) => ((Math.imul(i + 1, 2654435761) >>> 0) % 10007) / 10007;
const clamp01 = (x) => Math.max(0, Math.min(1, x));

function lvDraw(ts) {
  const L = LV; if (!L || !L.cv.isConnected) return;
  L.raf = 0;
  const g = L.g, W = LV_W, H = LV_H, S = L.cur;
  g.setTransform(L.cv.width / W, 0, 0, L.cv.height / H, 0, 0);     // the code below draws in 480x270, the canvas is sharper
  g.fillStyle = "#0b1116"; g.fillRect(0, 0, W, H);
  if (!S) {
    g.strokeStyle = "rgba(93,202,165,.18)"; g.lineWidth = 1;
    for (let x = 0; x <= W; x += 40) { g.beginPath(); g.moveTo(x, 0); g.lineTo(x, H); g.stroke(); }
    for (let y = 0; y <= H; y += 30) { g.beginPath(); g.moveTo(0, y); g.lineTo(W, y); g.stroke(); }
    g.fillStyle = "#5dcaa5"; g.font = "14px Consolas, monospace"; g.textAlign = "center";
    g.fillText("ожидаю первый кадр…", W / 2, H / 2); g.textAlign = "left";
    return;
  }
  const t = L.reduced ? 1e6 : ts - S.t0;
  const scanP = clamp01(t / 650), sy = Math.round(scanP * H);
  g.imageSmoothingEnabled = true;
  if (L.prev && scanP < 1) g.drawImage(L.prev.cv, 0, 0, W, H);
  g.save(); g.beginPath(); g.rect(0, 0, W, sy); g.clip(); g.drawImage(S.cv, 0, 0, W, H); g.restore();
  if (scanP < 1) { g.fillStyle = "rgba(93,202,165,.14)"; g.fillRect(0, Math.max(0, sy - 26), W, 25); g.fillStyle = "rgba(93,202,165,.95)"; g.fillRect(0, sy - 1, W, 2); }
  const cw = W / 32, chh = H / 18;
  if (typeof zeDrawMon === "function") zeDrawMon(g, W, H, S.epoch_id);      // the epoch's zones, under the mask and the cells
  // noise mask: dim hatched cells (profile: the cells that kept moving, drawn in blue)
  if (S.maskA) {
    const a = clamp01((t - 450) / 400), prof = S.kind === "profile";
    const clr = typeof zeClearCells === "function" && !prof ? zeClearCells(S.epoch_id) : null;     // "not noise" zones: no hatching there
    for (let i = 0; i < 576; i++) {
      const v = S.maskA[i]; if (v < 40 || (clr && clr[i])) continue;
      const x = (i % 32) * cw, y = Math.floor(i / 32) * chh, k = (v / 255) * a;
      g.fillStyle = prof ? `rgba(80,140,255,${0.5 * k})` : `rgba(140,160,180,${0.38 * k})`; g.fillRect(x, y, cw, chh);
      g.strokeStyle = prof ? `rgba(160,200,255,${0.6 * k})` : `rgba(200,215,230,${0.35 * k})`; g.lineWidth = 1;
      g.beginPath(); g.moveTo(x, y + chh); g.lineTo(x + cw, y); g.stroke();
    }
  }
  // motion cells appear one by one
  if (S.mapA) {
    const p = clamp01((t - 800) / 700);
    for (let i = 0; i < 576; i++) {
      const v = S.mapA[i]; if (v < 25 || lvRand(i) > p) continue;
      const x = (i % 32) * cw, y = Math.floor(i / 32) * chh;
      g.fillStyle = `rgba(255,45,150,${Math.min(0.62, (v / 255) * 1.2)})`; g.fillRect(x + 1, y + 1, cw - 2, chh - 2);
    }
  }
  // the piece magnified in the zoom window: a bracket frame with a label
  if (S.zoom) {
    const z = S.zoom, zx = z.x * W, zy = z.y * H, zw = z.w * W, zh = z.h * H;
    g.strokeStyle = "rgba(255,255,255,.85)"; g.lineWidth = 1.5; g.setLineDash([4, 3]); g.strokeRect(zx, zy, zw, zh); g.setLineDash([]);
    g.fillStyle = "rgba(255,255,255,.92)"; g.font = "10px Consolas, monospace"; g.fillText("ZOOM ×5", zx + 2, zy > 12 ? zy - 3 : zy + zh + 10);
  }
  // boxes: brackets grow from the centre, then the label
  const bp = clamp01((t - 1200) / 450);
  if (bp > 0) for (const b of S.boxes || []) {
    const col = b.counted ? LV_COLOR[b.cls === "person" ? "person" : b.cls === "bird" ? "bird" : "animal"] : "#8fa1b3";
    const cx = ((b.x0 + b.x1) / 2) * W, cy = ((b.y0 + b.y1) / 2) * H;
    const x0 = cx + (b.x0 * W - cx) * bp, x1 = cx + (b.x1 * W - cx) * bp, y0 = cy + (b.y0 * H - cy) * bp, y1 = cy + (b.y1 * H - cy) * bp;
    const k = Math.min(16, (x1 - x0) / 3, (y1 - y0) / 3);
    g.strokeStyle = col; g.lineWidth = b.counted ? 2.5 : 1.5; g.globalAlpha = 0.4 + 0.6 * bp;
    g.beginPath();
    g.moveTo(x0, y0 + k); g.lineTo(x0, y0); g.lineTo(x0 + k, y0); g.moveTo(x1 - k, y0); g.lineTo(x1, y0); g.lineTo(x1, y0 + k);
    g.moveTo(x0, y1 - k); g.lineTo(x0, y1); g.lineTo(x0 + k, y1); g.moveTo(x1 - k, y1); g.lineTo(x1, y1); g.lineTo(x1, y1 - k);
    g.stroke();
    if (bp > 0.6) {
      const label = `${LV_NAME[b.cls] || b.cls} ${nf(b.conf, 2)}`;
      g.font = "12px Consolas, monospace"; const w = g.measureText(label).width + 8, ly = y0 > 18 ? y0 - 16 : y1 + 2;
      g.fillStyle = col; g.fillRect(x0, ly, w, 15); g.fillStyle = "#0b1116"; g.fillText(label, x0 + 4, ly + 11.5);
    }
    g.globalAlpha = 1;
  }
  // reticle
  g.strokeStyle = "rgba(93,202,165,.5)"; g.lineWidth = 1;
  for (const [x, y, dx, dy] of [[6, 6, 1, 1], [W - 6, 6, -1, 1], [6, H - 6, 1, -1], [W - 6, H - 6, -1, -1]]) { g.beginPath(); g.moveTo(x, y + 14 * dy); g.lineTo(x, y); g.lineTo(x + 14 * dx, y); g.stroke(); }
  if (t < 1800) L.raf = requestAnimationFrame(lvDraw);
}

// ---------- clicks ----------
document.addEventListener("click", (e) => {
  const m = e.target.closest("[data-lv]");
  if (m) {
    localStorage.setItem(LV_MODE_KEY, m.dataset.lv); lvModeUi();
    if (LV && m.dataset.lv !== "off") lvPoll(LV);
    return;
  }
  const th = e.target.closest("[data-lvshot]");
  if (th && LV) { LV.hold = Date.now() + 12000; lvShow(LV.shots[Number(th.dataset.lvshot)]); }
});
