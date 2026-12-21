"use strict";
// camclean web UI: the share of alarms of an epoch (stage D) and the card of the stage "Разведка зон" (stage C).
//
// "Alarm share" = the share of the sampled daytime clips of an epoch in which something moved inside the counted cells.
// The counted cells are the cells of the 32x18 grid that lie in a "plausible" zone (all of them when there is none),
// outside the "noise" zones and outside the corners of the frame; a clip fires when the biggest group of connected moving
// cells is as big as the calm threshold of the blocks. The server sends the small maps of the scouted clips and the numbers
// of the rule (src/alarm.rs), so the page counts the same thing by itself while a zone is being dragged: no request per move.
// Loaded after m2.js, before zedit.js and app.js; uses api, esc, int, nf, fdur, toast, $, SJOB, KIND_LABEL, jDone, jTodo,
// m2UnitsHtml, roleBadge, ensureRoles (m2.js / app.js).

const AL = { cache: {}, scout: null, sel: null };
const AL_LIGHT = { green: ["🟢", "ok"], yellow: ["🟡", "warn"], red: ["🔴", "bad"], bad: ["⛔", "bad"], none: ["⚪", ""] };
const AL_TEXT = { green: "в норме", yellow: "много срабатываний", red: "шумно: сузить зону или это дорога / улица", bad: "зона не годится", none: "нет данных" };
const alPct = (s) => `${Math.round(s * 100)} %`;

// ---------- the rule (the same few lines as src/alarm.rs) ----------
function alB64(s) {
  const raw = atob(s), u = new Uint8Array(raw.length);
  for (let i = 0; i < raw.length; i++) u[i] = raw.charCodeAt(i);
  return u;
}
function alInside(poly, x, y) {
  let inside = false;
  for (let i = 0, j = poly.length - 1; i < poly.length; j = i++) {
    const a = poly[i], b = poly[j];
    if ((a[1] > y) !== (b[1] > y) && x < ((b[0] - a[0]) * (y - a[1])) / (b[1] - a[1]) + a[0]) inside = !inside;
  }
  return inside;
}
// cells that count for these zones
function alCounted(zones, r) {
  const [gw, gh] = r.grid, plaus = [], noise = [];
  for (const z of zones || []) {
    if (!z.points || z.points.length < 3) continue;
    if (z.kind === "plausible") plaus.push(z.points); else if (z.kind === "noise") noise.push(z.points);
  }
  const out = new Uint8Array(gw * gh);
  for (let i = 0; i < gw * gh; i++) {
    const x = ((i % gw) + 0.5) / gw, y = (Math.floor(i / gw) + 0.5) / gh;
    const corner = (x < r.corner_w || x > 1 - r.corner_w) && (y < r.corner_h || y > 1 - r.corner_h);
    out[i] = !corner && (!plaus.length || plaus.some((p) => alInside(p, x, y))) && !noise.some((p) => alInside(p, x, y)) ? 1 : 0;
  }
  return out;
}
function alFires(map, counted, r) {
  const [gw, gh] = r.grid, n = gw * gh, hit = new Uint8Array(n), seen = new Uint8Array(n);
  for (let i = 0; i < n; i++) hit[i] = counted[i] && map[i] >= r.active_min ? 1 : 0;
  let best = 0;
  for (let s = 0; s < n; s++) {
    if (!hit[s] || seen[s]) continue;
    seen[s] = 1;
    const st = [s];
    let size = 0;
    while (st.length) {
      const c = st.pop(), x = c % gw;
      size++;
      const nb = [];
      if (x > 0) nb.push(c - 1);
      if (x + 1 < gw) nb.push(c + 1);
      if (c >= gw) nb.push(c - gw);
      if (c + gw < n) nb.push(c + gw);
      for (const q of nb) if (hit[q] && !seen[q]) { seen[q] = 1; st.push(q); }
    }
    if (size > best) best = size;
  }
  return best >= r.min_cells;
}
function alLight(s, r) { return s <= r.green_max ? "green" : s <= r.yellow_max ? "yellow" : s <= r.bad_min ? "red" : "bad"; }
// {share, light, fired, clips} for these zones; share is null when there are too few clips
function alShare(p, zones) {
  const r = p.rule;
  if (p.maps.length < r.min_clips) return { share: null, light: "none", fired: 0, clips: p.maps.length };
  const counted = alCounted(zones, r);
  const fired = p.maps.filter((m) => alFires(m, counted, r)).length, share = fired / p.maps.length;
  return { share, light: alLight(share, r), fired, clips: p.maps.length };
}

// ---------- loading ----------
async function alLoad(id, force) {
  const c = AL.cache[id];
  if (c && !force && Date.now() - c.at < 30000) return c.d;
  const d = await api(`/api/epoch/${id}/alarm`);
  d.maps = d.maps.map(alB64);
  AL.cache[id] = { at: Date.now(), d };
  return d;
}

// ---------- what is drawn ----------
// a badge from a server summary {share, light, text, clips}
function alChip(a, extra) {
  if (!a || a.share == null) return "";
  const [ic, cls] = AL_LIGHT[a.light] || AL_LIGHT.none;
  return `<span class="badge ${cls}" title="Доля клипов эпохи, в которых зона «сработала» (${a.fired} из ${a.clips}): ${esc(AL_TEXT[a.light] || "")}. Цель — не больше 15 %.">${ic} срабатываний ${alPct(a.share)}${extra || ""}</span>`;
}
const alChipOf = (s) => (s.share == null ? '<span class="badge">⚪ нет данных</span>' : `<span class="badge ${AL_LIGHT[s.light][1]}">${AL_LIGHT[s.light][0]} ${alPct(s.share)}</span>`);

function alBar(s, r) {
  const w = s.share == null ? 0 : Math.round(s.share * 100);
  return `<div class="al-bar" title="Отметки: 15 % — цель, 33 % — шумно, 66 % — зона не годится"><i class="${s.light}" style="width:${w}%"></i><b style="left:${r.green_max * 100}%"></b><b style="left:${r.yellow_max * 100}%"></b><b style="left:${r.bad_min * 100}%"></b></div>`;
}

// the box with the live count; `saved` = the zones as they are stored (the "before"), `zones` = the ones in the editor
function alHtml(p, zones, saved) {
  const r = p.rule;
  if (p.maps.length < r.min_clips) {
    return `<b>🚦 Доля срабатываний</b> <span class="muted">— нет данных${p.maps.length ? ` (клипов ${p.maps.length}, нужно хотя бы ${r.min_clips})` : ""}.</span>
      <p class="muted">Её считает этап «🔭 Разведка зон» по дневным клипам эпохи; после него доля пересчитывается мгновенно при любой правке зон. <a href="#/stages">🧭 Этапы</a></p>`;
  }
  const now = alShare(p, saved), aft = alShare(p, zones), free = alShare(p, []);
  const changed = JSON.stringify(zones) !== JSON.stringify(saved);
  const main = changed ? aft : now;
  return `<b>🚦 Доля срабатываний</b> <span class="muted">по ${p.maps.length} дневным клипам эпохи; цель — не больше ${Math.round(r.target * 100)} %</span>
    <div class="al-line">${changed ? `до: ${alChipOf(now)} <span class="muted">→</span> после: ${alChipOf(aft)}` : `сейчас: ${alChipOf(now)}`}
      <span class="muted">· без зон: ${alChipOf(free)}</span></div>
    ${alBar(main, r)}
    <div class="${main.light === "green" ? "muted" : main.light === "yellow" ? "al-note warn" : "al-note bad"}">${AL_LIGHT[main.light][0]} ${esc(AL_TEXT[main.light])}${main.fired ? ` (${main.fired} из ${main.clips} клипов)` : ""}</div>`;
}

// paints the box into `el`; async only the first time (the maps are loaded once per epoch)
async function alPaint(el, id, zones, saved) {
  if (!el || !id) return;
  const c = AL.cache[id];
  let p = c && Date.now() - c.at < 300000 ? c.d : null;
  if (!p) {
    el.innerHTML = '<span class="muted">🚦 Считаю срабатывания…</span>';
    try { p = await alLoad(id, true); } catch (e) { el.innerHTML = `<span class="muted">🚦 Доля срабатываний недоступна: ${esc(e.message)}</span>`; return; }
  }
  if (!el.isConnected) return;
  el.innerHTML = alHtml(p, zones, saved) + alPicsHtml(p);
}

// the four pictures of the scouting evidence, switchable over the frame on the epoch screen
const AL_PICS = [["frame", "кадр"], ["overlay.jpg", "наложение"], ["noise.png", "шум"], ["walk.png", "ходьба"], ["bg.jpg", "фон"]];
function alPicsHtml(p) {
  if (!p.pictures || !p.evidence || typeof EP === "undefined" || !EP || !$("#zimg")) return "";
  const e = p.evidence;
  return `<div class="toolbar al-pics"><span class="muted" title="Измерено по ${e.clips_used} клипам${e.stale ? ", но границы эпохи с тех пор менялись: запустите разведку заново" : ""}">🔬 Улики разведки:</span>
    ${AL_PICS.map(([k, t]) => `<button data-alpic="${k}" class="${(EP.pic || "frame") === k ? "on" : ""}">${t}</button>`).join("")}
    <span class="muted">красное — шум, зелёное — где ходят${e.stale ? " · ⚠️ устарело" : ""}</span></div>`;
}

document.addEventListener("click", (ev) => {
  const b = ev.target.closest("[data-alpic]");
  if (!b || typeof EP === "undefined" || !EP) return;
  const img = $("#zimg");
  if (!img) return;
  const k = b.dataset.alpic;
  EP.pic = k;
  img.src = k === "frame" ? frameUrl(EP.camId, EP.frameDay) : `/api/epoch/${EP.id}/evidence/${k}?t=${Date.now()}`;
  document.querySelectorAll("[data-alpic]").forEach((x) => x.classList.toggle("on", x.dataset.alpic === k));
});

// ---------- the card "Разведка зон" on the stages screen ----------
async function renderStagesScout(first) {
  const box = $("#zsbox");
  if (!box) return;
  const j = typeof SJOB !== "undefined" ? SJOB : null;
  if (j && j.running) {
    box.dataset.mode = "run";
    box.innerHTML = j.kind === "zonescout"
      ? `<div class="hint">⏳ <b>Идёт разведка зон:</b> клипов ${int(jDone(j))} из ${int(jTodo(j))}. Ход, пауза и остановка — в полосе вверху и в окне анализа ниже; результат пишется после каждого клипа.</div>${j.units && j.units.length ? m2UnitsHtml(j) : ""}`
      : `<p class="muted">⏳ Идёт «${esc(KIND_LABEL[j.kind] || j.kind)}»: разведку зон можно запустить после него.</p>`;
    return;
  }
  if (!first && box.dataset.mode === "pick") return;
  let d;
  try { d = await api("/api/zones/scout"); } catch (e) { box.innerHTML = `<div class="hint bad">❌ ${esc(e.message)}</div>`; return; }
  await ensureRoles();
  AL.scout = d;
  box.dataset.mode = "pick";
  if (!AL.sel) AL.sel = new Set(d.epochs.filter((e) => e.default && !(e.evidence && !e.evidence.stale)).map((e) => e.id));
  AL.sel = new Set([...AL.sel].filter((id) => d.epochs.some((e) => e.id === id)));
  alScoutPaint();
}

function alScoutPaint() {
  const box = $("#zsbox"), d = AL.scout;
  if (!box || !d) return;
  if (!d.epochs.length) { box.innerHTML = '<p class="muted">Эпох с видео пока нет: сначала этапы «Индекс» и «Эпохи».</p>'; return; }
  const rows = d.epochs.map((e) => {
    const ev = e.evidence;
    const st = ev ? `✅ клипов ${ev.clips_used}${ev.yolo_used ? `, YOLO ${ev.yolo_points}` : ""}${ev.stale ? ' <span class="badge warn" title="Границы эпохи менялись после разведки">устарело</span>' : ""}${e.pictures ? "" : ' <span class="badge warn" title="Картинки не собраны: нужны кадры эпохи">нет картинок</span>'}`
      : e.clips ? `⏳ клипов ${e.clips} из ${d.clips_per_epoch}` : '<span class="muted">не запускалась</span>';
    return `<tr><td><input type="checkbox" data-alsel="${e.id}" ${AL.sel.has(e.id) ? "checked" : ""}></td>
      <td><b>${esc(e.camera)}</b><br><small class="muted">${esc(e.label.split(" · ").slice(1).join(" · "))}</small></td>
      <td>${e.role ? roleBadge(e.role) : '<span class="badge warn">без роли</span>'}</td>
      <td class="n">${e.zones ? `${e.zones}` : '<span class="muted">нет</span>'}</td><td>${st}</td><td>${alChip(e.alarm) || '<span class="muted">—</span>'}</td></tr>`;
  }).join("");
  const n = AL.sel.size, secs = n * d.epoch_secs;
  box.innerHTML = `<p class="muted">Вместо одного кадра программа берёт до ${d.clips_per_epoch} дневных клипов эпохи (по 20 с), находит <b>постоянный шум</b> и <b>где ходят</b>, и строит картинки для рисования зон. Шара только читается; можно остановить и продолжить (результат пишется после каждого клипа).</p>
    <table><tr><th><input type="checkbox" id="alall" title="Выбрать все / снять все"></th><th>Камера и эпоха</th><th>Роль</th><th class="n">Зон</th><th>Улики</th><th title="Доля клипов, в которых зона «сработала»">Срабатывания</th></tr>${rows}</table>
    <div class="toolbar"><button class="primary" data-al="scout" ${n ? "" : "disabled"}>▶️ Разведка выбранных (${n})</button>
      <button data-al="seltodo" title="Оставить галочки только у эпох без зон и без свежих улик">☑️ Только без улик</button>
      <span class="muted">⏳ прогноз: ≈ ${n ? fdur(secs) : "—"} (≈ ${nf(d.epoch_secs, 0)} с на эпоху), 0 €, облако не используется</span></div>`;
  const all = $("#alall");
  if (all) { all.checked = AL.sel.size >= d.epochs.length; all.indeterminate = AL.sel.size > 0 && AL.sel.size < d.epochs.length; }
}

document.addEventListener("change", (ev) => {
  const c = ev.target.closest("[data-alsel]");
  if (c) { const id = +c.dataset.alsel; if (c.checked) AL.sel.add(id); else AL.sel.delete(id); alScoutPaint(); return; }
  if (ev.target.id === "alall" && AL.scout) { AL.sel = ev.target.checked ? new Set(AL.scout.epochs.map((e) => e.id)) : new Set(); alScoutPaint(); }
});

document.addEventListener("click", async (ev) => {
  const b = ev.target.closest("[data-al]");
  if (!b) return;
  ev.preventDefault();
  try {
    if (b.dataset.al === "seltodo" && AL.scout) {
      AL.sel = new Set(AL.scout.epochs.filter((e) => !e.zones && !(e.evidence && !e.evidence.stale)).map((e) => e.id));
      alScoutPaint();
    } else if (b.dataset.al === "scout") {
      b.disabled = true;
      await api("/api/stage/zonescout/start", { epochs: [...AL.sel] });
      if (typeof lastRunning !== "undefined") lastRunning = true;
      toast("🔭 Разведка зон запущена");
      if (typeof poll === "function") await poll();
    }
  } catch (e) { alert(e.message); b.disabled = false; }
});
