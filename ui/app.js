"use strict";
// camclean web UI (M0 + M1): overview, stages, camera details, epochs, settings (guide: guide.js). M2 screens are in m2.js, M3 (findings) in m3.js. No dependencies.

const $ = (s, r = document) => r.querySelector(s);
const view = $("#view");
const esc = (s) => String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));

async function api(path, body) {
  const opt = body === undefined ? {} : { method: "POST", headers: { "X-Camclean": "1", "Content-Type": "application/json" }, body: JSON.stringify(body) };
  const r = await fetch(path, opt);
  const j = await r.json().catch(() => ({}));
  if (!r.ok) throw new Error(j.error || r.statusText);
  return j;
}

// ---------- formatting ----------
const GIB = 1073741824, MIB = 1048576;
const nf = (n, d = 0) => Number(n).toLocaleString("ru-RU", { minimumFractionDigits: d, maximumFractionDigits: d });
const int = (n) => nf(n);
function fb(b) {
  if (b >= 1024 * GIB) return nf(b / (1024 * GIB), 2) + " ТиБ";
  if (b >= GIB) return nf(b / GIB, b >= 100 * GIB ? 0 : 1) + " ГиБ";
  if (b >= MIB) return nf(b / MIB, 0) + " МиБ";
  return nf(b / 1024, 0) + " КиБ";
}
const pct = (a, b) => (b > 0 ? nf((100 * a) / b, a / b < 0.1 ? 1 : 0) + " %" : "—");
const p2 = (n) => String(n).padStart(2, "0");
function fdate(ts) {
  if (ts == null) return "—";
  const d = new Date(ts * 1000);
  return `${p2(d.getUTCDate())}.${p2(d.getUTCMonth() + 1)}.${d.getUTCFullYear()}`;
}
const fday = (day) => fdate(day * 86400);
function ftime(ts) {
  if (!ts) return "—";
  const d = new Date(ts * 1000);
  return `${p2(d.getDate())}.${p2(d.getMonth() + 1)}.${d.getFullYear()} ${p2(d.getHours())}:${p2(d.getMinutes())}`;
}
function fdur(s) {
  s = Math.round(s);
  if (s < 60) return s + " с";
  if (s < 3600) return Math.floor(s / 60) + " мин " + (s % 60) + " с";
  const h = s / 3600;
  return h < 48 ? nf(h, 1) + " ч" : nf(h / 24, 1) + " сут";
}
function daysFromCivil(y, m, d) {
  return Math.floor(Date.UTC(y, m - 1, d) / 86400000);
}

const STATE = {
  new: ["не проиндексирована", ""],
  scanning: ["идёт чтение…", "run"],
  queued: ["в очереди", ""],
  done: ["✅ актуально", "ok"],
  incomplete: ["⚠️ были ошибки чтения", "warn"],
  interrupted: ["⏸️ прервано", "warn"],
  error: ["❌ ошибка", "bad"],
};
const badge = (s) => `<span class="badge ${(STATE[s] || ["", ""])[1]}">${(STATE[s] || [s])[0]}</span>`;

// ---------- charts (inline SVG) ----------
const PALETTE = ["#2f6fed", "#e8590c", "#2b9348", "#9c36b5", "#d6a000", "#0aa2c0", "#d6336c", "#5c940d", "#7048e8"];
const OTHER = "#8b9bad";

function barChart(items, { height = 150, fmt = fb, unitW = 0 } = {}) {
  if (!items.length) return '<p class="muted">нет данных</p>';
  const max = Math.max(...items.map((i) => i.v), 1);
  const bw = unitW || Math.max(6, Math.min(34, Math.floor(900 / items.length)));
  const w = items.length * bw + 10, top = 16, bot = 28;
  const every = Math.ceil(items.length / Math.floor(w / 46) || 1);
  let g = "";
  items.forEach((it, i) => {
    const h = Math.max(it.v > 0 ? 1 : 0, ((height - top) * it.v) / max);
    const x = 5 + i * bw;
    g += `<rect class="bar" x="${x + 1}" y="${height - h}" width="${bw - 2}" height="${h}" rx="2"><title>${esc(it.label)}: ${fmt(it.v)}${it.extra ? " · " + esc(it.extra) : ""}</title></rect>`;
    if (i % every === 0) g += `<text x="${x + bw / 2}" y="${height + 14}" text-anchor="middle">${esc(it.short ?? it.label)}</text>`;
  });
  g += `<text x="2" y="10">${fmt(max)}</text>`;
  return `<svg viewBox="0 0 ${w} ${height + bot}" width="100%" style="max-width:${Math.max(w, 320)}px">${g}</svg>`;
}

function heatmap(days) {
  // days: [[day, clips, bytes]]
  if (!days.length) return "";
  const sorted = days.map((d) => d[2]).sort((a, b) => a - b);
  const cap = sorted[Math.floor(sorted.length * 0.97)] || 1;
  const byDay = new Map(days.map((d) => [d[0], d]));
  const y0 = new Date(days[0][0] * 86400000).getUTCFullYear(), y1 = new Date(days[days.length - 1][0] * 86400000).getUTCFullYear();
  const cell = 12, gap = 2, left = 26, MONTHS = ["янв", "фев", "мар", "апр", "май", "июн", "июл", "авг", "сен", "окт", "ноя", "дек"];
  let out = "";
  for (let y = y1; y >= y0; y--) {
    const jan1 = daysFromCivil(y, 1, 1), n = daysFromCivil(y + 1, 1, 1) - jan1, off = (jan1 + 3) % 7;
    let tot = 0, g = "";
    for (let i = 0; i < n; i++) {
      const day = jan1 + i, rec = byDay.get(day), col = Math.floor((i + off) / 7), row = (day + 3) % 7;
      const x = left + col * (cell + gap), yy = 14 + row * (cell + gap);
      if (rec) {
        tot += rec[2];
        const lv = rec[2] <= 0 ? 0 : Math.min(4, 1 + Math.floor(3.999 * Math.sqrt(rec[2] / cap)));
        g += `<rect x="${x}" y="${yy}" width="${cell}" height="${cell}" rx="2" fill="var(--heat${lv})" data-day="${day}"><title>${fday(day)}: ${int(rec[1])} клипов, ${fb(rec[2])}</title></rect>`;
      } else {
        g += `<rect x="${x}" y="${yy}" width="${cell}" height="${cell}" rx="2" fill="none" stroke="var(--line)" stroke-width=".5"/>`;
      }
    }
    for (let m = 1; m <= 12; m++) {
      const i = daysFromCivil(y, m, 1) - jan1;
      g += `<text x="${left + Math.floor((i + off) / 7) * (cell + gap)}" y="10">${MONTHS[m - 1]}</text>`;
    }
    ["Пн", "Ср", "Пт"].forEach((t, k) => (g += `<text x="0" y="${14 + k * 2 * (cell + gap) + 10}">${t}</text>`));
    const w = left + 54 * (cell + gap);
    out += `<div style="margin:8px 0 2px"><b>${y}</b> <span class="muted">— ${fb(tot)}</span></div><svg class="heat" viewBox="0 0 ${w} ${14 + 7 * (cell + gap)}" width="100%" style="max-width:${w}px">${g}</svg>`;
  }
  return out;
}

function hoursChart(hours, h = 110) {
  const full = Array.from({ length: 24 }, (_, i) => ({ label: `${p2(i)}:00`, short: p2(i), v: 0, extra: "" }));
  for (const [hr, clips, bytes] of hours) {
    full[hr].v = bytes;
    full[hr].extra = `${int(clips)} клипов`;
  }
  return barChart(full, { height: h, unitW: 26 });
}

// ---------- state ----------
let OV = null, JOB = null, lastRunning = false, pollTimer = null;

async function loadOverview() {
  OV = await api("/api/overview");
  return OV;
}

function totals(cams = OV.cameras) {
  const t = { files: 0, bytes: 0, dense_bytes: 0, dense_clips: 0, night_bytes: 0, mtime: 0, first: null, last: null };
  for (const c of cams) {
    t.files += c.files; t.bytes += c.bytes; t.dense_bytes += c.dense_bytes; t.dense_clips += c.dense_clips;
    t.night_bytes += c.night_bytes; t.mtime += c.mtime_files;
    if (c.first_ts != null) t.first = t.first == null ? c.first_ts : Math.min(t.first, c.first_ts);
    if (c.last_ts != null) t.last = t.last == null ? c.last_ts : Math.max(t.last, c.last_ts);
  }
  return t;
}

const kpi = (v, label, extra = "", cls = "") => `<div class="kpi ${cls}"><b>${v}</b><span>${label}</span>${extra ? `<em>${extra}</em>` : ""}</div>`;

// ---------- job bar ----------
// The bar is a link to the screen where the running job can be watched.
function renderJobBar() {
  renderJobBarBody();
  const bar = $("#jobbar"), on = bar.classList.contains("on");
  const to = on ? jobBarTarget() : "";
  bar.dataset.to = to;
  bar.title = on ? "Нажмите на панель, чтобы открыть экран процесса" : "";
}

document.addEventListener("click", (e) => {
  const bar = e.target.closest("#jobbar");
  if (!bar || !bar.dataset.to || e.target.closest("button, a")) return;
  if (location.hash !== bar.dataset.to) location.hash = bar.dataset.to;
});

function renderJobBarBody() {
  const el = $("#jobbar");
  const m6 = m6JobBar();
  if (m6) { el.className = "on"; el.innerHTML = m6; return; }
  const m2 = m2JobBar();
  if (m2) { el.className = "on"; el.innerHTML = m2; return; }
  if (EJOB && EJOB.running) {
    const el_s = Math.max(1, Date.now() / 1000 - EJOB.started), rate = EJOB.done / el_s, left = EJOB.todo - EJOB.done;
    el.className = "on";
    el.innerHTML = `<b>📍 Эпохи</b><span>кадров: ${int(EJOB.done)} / ${int(EJOB.todo)} (${pct(EJOB.done, EJOB.todo)})${EJOB.share_waiting ? " · ⏳ жду шару" : ""}</span>
      <div class="bar"><i style="width:${EJOB.todo ? (100 * EJOB.done) / EJOB.todo : 0}%"></i></div>
      <span>${nf(rate * 60, 0)} кадров/мин · осталось ≈ ${rate > 0 ? fdur(left / rate) : "…"}</span>
      <button data-act="epstop" ${EJOB.stopping ? "disabled" : ""}>${EJOB.stopping ? "Останавливаю…" : "⏹ Остановить"}</button>`;
    return;
  }
  if (!JOB || !JOB.running) { el.className = ""; el.innerHTML = ""; return; }
  const cams = JOB.cameras, done = cams.filter((c) => !["queued", "scanning"].includes(c.state)).length;
  const cur = cams.filter((c) => c.state === "scanning");
  const files = cams.reduce((a, c) => a + c.files, 0), bytes = cams.reduce((a, c) => a + c.bytes, 0);
  const elapsed = Math.max(1, Date.now() / 1000 - JOB.started);
  el.className = "on";
  el.innerHTML = `<b>📂 Индекс</b><span>камер: ${done}/${cams.length}${cur.length ? " · сейчас: " + cur.map((c) => esc(c.name)).join(", ") : ""}</span>
    <div class="bar"><i style="width:${cams.length ? (100 * done) / cams.length : 0}%"></i></div>
    <span>${int(files)} клипов · ${fb(bytes)} · ${int(files / elapsed)} клипов/с</span>
    <button data-act="stop" ${JOB.stopping ? "disabled" : ""}>${JOB.stopping ? "Останавливаю…" : "⏹ Остановить"}</button>`;
}

async function poll() {
  clearTimeout(pollTimer);
  try {
    [JOB, EJOB] = await Promise.all([api("/api/job"), api("/api/epochs/job")]);
    await m2Poll();
    await m6Poll();
    const running = JOB.running || EJOB.running || SJOB.running || AJOB.running || m6Running();
    renderJobBar();
    const route = currentRoute();
    if (route.page === "stages") {
      if (JOB.running) renderStagesLive();
      if (EJOB.running) renderStagesEpochs();
      if (SJOB.running) { renderStagesScout(false); renderStagesM2(false); renderStagesAi(false); }
    }
    if (route.page === "quarantine" && AJOB.running) await pQuarantine();
    await m6Tick(route);
    if (lastRunning && !running && route.page !== "epoch") await render(); // finished: refresh numbers
    lastRunning = running;
  } catch (e) { /* server restarting */ }
  pollTimer = setTimeout(poll, lastRunning ? 1000 : 5000);
}

// ---------- routing ----------
function currentRoute() {
  const h = decodeURIComponent(location.hash.replace(/^#\/?/, ""));
  const [page, ...rest] = h.split("/");
  return { page: page || "overview", arg: rest.join("/") };
}

async function render() {
  const { page, arg } = currentRoute();
  document.querySelectorAll("nav a[data-nav]").forEach((a) => a.classList.toggle("active", a.dataset.nav === (page === "overview" ? "" : page === "camera" ? "archive" : page === "epoch" || page === "epochs" ? "epochs" : page === "confirm" ? "bridge" : page === "block" ? "decide" : page)));
  try {
    await loadOverview();
    const pages = { overview: pHome, cameras: pCams, confirm: pConfirm, bridge: pBridge, archive: pOverview, decide: pDecide, stages: pStages, camera: pCamera, block: pBlock, quarantine: pQuarantine, findings: pFindings, review: pReview, epochs: (a) => (a ? pTimeline(a) : pEpochs()), epoch: pEpoch, learn: pLearn, convert: pConvert, monthly: pMonthly, guide: () => { location.hash = "#/"; }, settings: pSettings };
    await (pages[page] || pOverview)(arg);
    if (page === "archive" && OV.cameras.length) m6OverviewNote();
    uxNavSync();
    gdAfterRender();
  } catch (e) {
    view.innerHTML = `<div class="hint bad">❌ ${esc(e.message)}</div>`;
  }
}

// ---------- pages ----------
async function pOverview() {
  const cams = OV.cameras, t = totals();
  if (!cams.length) {
    view.innerHTML = `<h2>📊 Карта архива</h2><div class="hint">📂 Архив ещё не проиндексирован. Откройте <a href="#/stages">🧭 Этапы</a> и запустите «Индекс» — программа только прочитает список файлов на шаре (ничего не меняет), около 10 минут на весь архив.</div>`;
    return;
  }
  const workers = OV.workers, estAll = (t.files * 1.5) / workers, estDense = (t.dense_clips * 1.5) / workers;
  const max = Math.max(...cams.map((c) => c.bytes), 1);
  const top3 = cams.slice(0, 3).reduce((a, c) => a + c.bytes, 0);
  const issues = [];
  if (t.mtime) issues.push(`⚠️ У ${int(t.mtime)} клипов время не удалось прочитать из имени — взято время файла (оно может быть неточным: например, после пережатия).`);
  const bad = cams.filter((c) => c.state === "incomplete" || c.state === "error");
  if (bad.length) issues.push(`⚠️ Камеры с ошибками чтения: ${bad.map((c) => esc(c.name)).join(", ")}. Числа по ним неполные; ничего не помечено как «пропавшее».`);
  view.innerHTML = `
    <h2>📊 Карта архива</h2>
    <p class="sub">Шара: <span class="mono">${esc(OV.root)}</span> · индекс от ${OV.last_index ? ftime(OV.last_index) : "—"}</p>
    <div class="hint">💡 Это карта архива до анализа: где лежит объём и где клипов особенно много в час (там чаще всего пустые записи). Решения об удалении принимаются на экране блока (сначала самые тяжёлые — они в списке ниже); числа помогают понять, с чего начинать.</div>
    ${issues.map((i) => `<div class="hint warn">${i}</div>`).join("")}
    <div class="kpis">
      ${kpi(fb(t.bytes), "💾 весь архив (видео)", `${int(cams.length)} камер`)}
      ${kpi(int(t.files), "🎞️ клипов", `средний клип ${fb(t.bytes / Math.max(t.files, 1))}`)}
      ${kpi(t.first ? fdate(t.first) + " – " + fdate(t.last) : "—", "📅 период записей", t.first ? fdur(t.last - t.first) : "")}
      ${kpi(fb(t.dense_bytes), "🔁 плотные часы", `${pct(t.dense_bytes, t.bytes)} объёма: часы, где ≥ ${OV.dense_clips} клипов`)}
      ${kpi(pct(t.night_bytes, t.bytes), "🌙 ночью (20–07)", fb(t.night_bytes))}
      ${kpi(pct(top3, t.bytes), "🏆 три крупнейшие камеры", cams.slice(0, 3).map((c) => esc(c.name)).join(", "))}
      ${kpi("≈ " + fdur(estAll), "⏳ анализ всех клипов", `оценка 1,5 с на клип (по замеру), потоков: ${workers}`)}
      ${kpi("≈ " + fdur(estDense), "⏳ анализ только плотных часов", `${int(t.dense_clips)} клипов`)}
      ${kpi(OV.bounds_total ? `${int(OV.bounds_confirmed)} / ${int(OV.bounds_total)}` : "—", "📍 границ эпох подтверждено", OV.frames_ok ? `кадров: ${int(OV.frames_ok)} · <a href="#/epochs">открыть эпохи</a>` : `<a href="#/stages">запустите этап «Эпохи»</a>`, OV.bounds_total ? "" : "dim")}
      ${kpi(OV.blocks.proposed.blocks ? fb(OV.blocks.proposed.bytes) : "—", "🗑️ предложено к удалению", OV.blocks.proposed.blocks ? `${pct(OV.blocks.proposed.bytes, t.bytes)} архива · ${int(OV.blocks.proposed.blocks)} блоков, ${int(OV.blocks.proposed.clips)} клипов` : "появится после этапа «Блоки»", OV.blocks.proposed.blocks ? "" : "dim")}
      ${kpi(OV.blocks.findings.checked ? int(OV.blocks.findings.people + OV.blocks.findings.animals) : "—", "🦊 находок (люди и звери)", OV.blocks.findings.checked ? `людей ${int(OV.blocks.findings.people)} · зверей ${int(OV.blocks.findings.animals)} · ❓ ${int(OV.blocks.findings.unsure)} · <a href="#/findings">открыть</a>` : "появятся после этапа «Люди и звери»", OV.blocks.findings.checked ? "" : "dim")}
      ${kpi(OV.blocks.quarantine.batches || OV.blocks.purged.batches ? fb(OV.blocks.quarantine.bytes + OV.blocks.purged.bytes) : "—", "✅ одобрено / освобождено", OV.blocks.quarantine.batches || OV.blocks.purged.batches ? `в карантине ${fb(OV.blocks.quarantine.bytes)} · удалено ${fb(OV.blocks.purged.bytes)} · <a href="#/quarantine">карантин</a>` : "решений пока нет", OV.blocks.quarantine.batches || OV.blocks.purged.batches ? "" : "dim")}
    </div>
    <h3>🗂️ Самые тяжёлые блоки к решению</h3>
    <div id="topblocks"><p class="muted">Загрузка…</p></div>
    ${t.ep > EP_BUDGET ? `<div class="hint ${epCls(t.ep)}">${epBudgetNote(t.ep, "Эпох всего")}. Автоматически ничего не склеивается: откройте камеру с самым большим числом эпох и уберите слабые границы, либо разберём вместе в «🤝 Claude Code».</div>` : ""}
    <h3>📷 Камеры</h3>
    <table>
      <tr><th>Камера</th><th class="n">Объём</th><th></th><th class="n">Клипов</th><th>Период</th><th class="n" title="Доля объёма в часах, где ≥ ${OV.dense_clips} клипов: либо непрерывная запись (статика), либо шторм ложных срабатываний">Плотные часы</th><th class="n">Ночью</th><th class="n" title="Предложено к удалению (блоки, ждущие решения)">К удалению</th><th>Индекс</th></tr>
      ${cams.map((c) => `<tr class="click" data-go="#/camera/${encodeURIComponent(c.name)}">
        <td><b>${esc(c.name)}</b>${c.other_files ? ` <span class="badge" title="Не видео: снимки и пр. В индекс клипов не входят">🖼 ${int(c.other_files)} · ${fb(c.other_bytes)}</span>` : ""}${c.mtime_files ? ` <span title="Время части клипов взято из даты файла" class="badge warn">⏱ ${int(c.mtime_files)}</span>` : ""}</td>
        <td class="n">${fb(c.bytes)}</td>
        <td style="width:140px"><div class="meter"><i style="width:${(100 * c.bytes) / max}%"></i></div></td>
        <td class="n">${int(c.files)}</td>
        <td>${c.first_ts ? fdate(c.first_ts) + " – " + fdate(c.last_ts) : "—"}</td>
        <td class="n">${pct(c.dense_bytes, c.bytes)}</td><td class="n">${pct(c.night_bytes, c.bytes)}</td>
        <td class="n">${(() => { const x = OV.blocks.cameras.find((k) => k.camera === c.name); return x ? `<b>${fb(x.bytes)}</b><br><small class="muted">${pct(x.bytes, c.bytes)}</small>` : "—"; })()}</td>
        <td>${badge(c.state)}</td></tr>`).join("")}
    </table>
    <h3>📊 Объём по годам</h3>
    ${yearsChart()}
    <h3>🧠 Что видно по числам</h3>
    <div class="card"><ul>${insights(t).map((s) => `<li>${s}</li>`).join("")}</ul></div>`;
  if (OV.blocks.proposed.blocks || OV.blocks.quarantine.batches) m2Top("topblocks", null, 10).catch(() => {});
  else $("#topblocks").innerHTML = '<p class="muted">Пока нет: блоки собираются на экране <a href="#/stages">🧭 Этапы</a> для эпох с ролью (профиль → движение → блоки).</p>';
}

function yearsChart() {
  const byCam = new Map();
  OV.cameras.forEach((c, i) => byCam.set(c.name, i < PALETTE.length ? PALETTE[i] : OTHER));
  const years = [...new Set(OV.years.map((y) => y.year))].sort();
  if (!years.length) return '<p class="muted">нет данных</p>';
  const tot = years.map((y) => OV.years.filter((r) => r.year === y).reduce((a, r) => a + r.bytes, 0));
  const max = Math.max(...tot, 1), H = 170, bw = 46;
  let g = "";
  years.forEach((y, i) => {
    let yy = H;
    OV.years.filter((r) => r.year === y).sort((a, b) => b.bytes - a.bytes).forEach((r) => {
      const h = (H - 16) * (r.bytes / max);
      yy -= h;
      g += `<rect x="${8 + i * bw}" y="${yy}" width="${bw - 8}" height="${h}" fill="${byCam.get(r.camera)}"><title>${y} · ${esc(r.camera)}: ${fb(r.bytes)}, ${int(r.clips)} клипов</title></rect>`;
    });
    g += `<text x="${8 + i * bw + (bw - 8) / 2}" y="${H + 14}" text-anchor="middle">${y}</text><text x="${8 + i * bw + (bw - 8) / 2}" y="${yy - 3}" text-anchor="middle">${fb(tot[i])}</text>`;
  });
  const legend = OV.cameras.slice(0, PALETTE.length).map((c) => `<span><i style="background:${byCam.get(c.name)}"></i>${esc(c.name)}</span>`).join("") + (OV.cameras.length > PALETTE.length ? `<span><i style="background:${OTHER}"></i>остальные</span>` : "");
  return `<div class="card"><svg viewBox="0 0 ${years.length * bw + 16} ${H + 22}" width="100%" style="max-width:${years.length * bw + 80}px">${g}</svg><div class="legend">${legend}</div></div>`;
}

function insights(t) {
  const out = [], cams = OV.cameras;
  out.push(`Три крупнейшие камеры хранят ${pct(cams.slice(0, 3).reduce((a, c) => a + c.bytes, 0), t.bytes)} объёма — чистку разумно начинать с них.`);
  out.push(`🔁 В «плотных часах» (≥ ${OV.dense_clips} клипов в час) лежит ${fb(t.dense_bytes)} (${pct(t.dense_bytes, t.bytes)}). Это первые кандидаты: либо непрерывная запись пустой комнаты, либо шторм ложных срабатываний (ветер, насекомые). Анализировать их достаточно по ${int(t.dense_clips)} клипам вместо всех ${int(t.files)}.`);
  const dense = cams.filter((c) => c.dense_bytes / Math.max(c.bytes, 1) > 0.5).map((c) => esc(c.name));
  if (dense.length) out.push(`Камеры, где больше половины объёма в плотных часах: ${dense.join(", ")}.`);
  const sparse = cams.filter((c) => c.files > 1000 && c.dense_bytes / Math.max(c.bytes, 1) < 0.05).map((c) => esc(c.name));
  if (sparse.length) out.push(`Камеры с редкими событиями (почти без плотных часов): ${sparse.join(", ")} — там мусор искать труднее: это единичные ложные срабатывания, а не потоки.`);
  const other = cams.reduce((a, c) => a + c.other_bytes, 0), otherN = cams.reduce((a, c) => a + c.other_files, 0);
  if (otherN) out.push(`Не видео (снимки и пр.): ${int(otherN)} файлов, ${fb(other)} — в индекс клипов не входят и не трогаются.`);
  return out;
}

// ---- camera page
async function pCamera(name) {
  const d = await api("/api/camera/" + encodeURIComponent(name));
  const c = d.camera, months = new Map();
  for (const [day, clips, bytes] of d.days) {
    const dt = new Date(day * 86400000), k = dt.getUTCFullYear() * 100 + dt.getUTCMonth() + 1;
    const m = months.get(k) || { clips: 0, bytes: 0 };
    m.clips += clips; m.bytes += bytes; months.set(k, m);
  }
  const mItems = [...months].sort((a, b) => a[0] - b[0]).map(([k, m]) => ({ label: `${String(k % 100).padStart(2, "0")}.${Math.floor(k / 100)}`, short: k % 100 === 1 ? String(Math.floor(k / 100)) : "", v: m.bytes, extra: `${int(m.clips)} клипов` }));
  const SIZE_BINS = ["< 100 КиБ", "100–500 КиБ", "0,5–1 МиБ", "1–5 МиБ", "5–20 МиБ", "20–100 МиБ", "> 100 МиБ"];
  const DENS = ["≤ 1 клип/час", "2–5", "6–15", "16–29", `≥ ${OV.dense_clips} (плотные)`];
  const heavy = [...d.days].sort((a, b) => b[2] - a[2]).slice(0, 12);
  const gaps = [];
  for (let i = 1; i < d.days.length; i++) {
    const gap = d.days[i][0] - d.days[i - 1][0] - 1;
    if (gap >= 7) gaps.push({ from: d.days[i - 1][0] + 1, to: d.days[i][0] - 1, n: gap });
  }
  gaps.sort((a, b) => b.n - a.n);
  const notes = [];
  if (c.state !== "done") notes.push(`<div class="hint warn">${badge(c.state)} ${esc(c.last_error || "Индекс по этой камере неполный — числа могут быть занижены.")}</div>`);
  if (c.mtime_files) notes.push(`<div class="hint warn">⏱ У ${int(c.mtime_files)} клипов (${pct(c.mtime_files, c.files)}) время взято из даты файла, а не из имени. Если камера пережималась, эти даты сдвинуты.</div>`);
  if (c.missing_files) notes.push(`<div class="hint">📭 ${int(c.missing_files)} файлов, которые были в прошлом индексе, с шары пропали (учтены отдельно, в объём не входят).</div>`);
  view.innerHTML = `
    <p><a href="#/archive">← Карта архива</a></p>
    <h2>📷 ${esc(c.name)} ${badge(c.state)}</h2>
    <p class="sub">${c.first_ts ? fdate(c.first_ts) + " – " + fdate(c.last_ts) : "период неизвестен"} · индекс от ${c.scanned_at ? ftime(c.scanned_at) : "—"}${c.scan_secs ? " (" + fdur(c.scan_secs) + ")" : ""}</p>
    ${notes.join("")}
    <div class="kpis">
      ${kpi(fb(c.bytes), "💾 объём видео")}
      ${kpi(int(c.files), "🎞️ клипов", `средний ${fb(c.bytes / Math.max(c.files, 1))}`)}
      ${kpi(int(c.active_days), "📅 дней с записью", c.first_ts ? `из ${int(Math.round((c.last_ts - c.first_ts) / 86400) + 1)} в периоде` : "")}
      ${kpi(fb(c.bytes / Math.max(c.active_days, 1)), "📈 в день с записью", `${int(c.files / Math.max(c.active_days, 1))} клипов`)}
      ${kpi(pct(c.dense_bytes, c.bytes), "🔁 плотные часы", `${int(c.dense_hours)} ч · ${fb(c.dense_bytes)}`)}
      ${kpi(pct(c.night_bytes, c.bytes), "🌙 ночью (20–07)", fb(c.night_bytes))}
      ${kpi("≈ " + fdur(c.files * 1.5), "⏳ анализ всех клипов", `1,5 с на клип, на 1 потоке`)}
      ${(() => { const x = OV.blocks.cameras.find((k) => k.camera === c.name); return x ? kpi(fb(x.bytes), "🗑️ предложено к удалению", `${pct(x.bytes, c.bytes)} объёма · ${int(x.blocks)} блоков, ${int(x.clips)} клипов`) : kpi("—", "🗑️ предложено к удалению", "после этапа «Блоки»", "dim"); })()}
    </div>
    <h3>🗂️ Блоки к решению (от самых тяжёлых)</h3>
    <div id="camblocks"><p class="muted">Загрузка…</p></div>
    <h3>📅 Календарь: цвет = объём за день</h3>
    <p class="muted">Нажмите на день — ниже появится разбивка по часам. Пустые клетки — дни без записей.</p>
    ${heatmap(d.days)}
    <div id="dayinfo" class="card" style="display:none"></div>
    <h3>📊 Объём по месяцам</h3>
    <div class="card">${barChart(mItems)}</div>
    <div class="cols">
      <div><h3>🕐 По часам суток (весь период)</h3><div class="card">${hoursChart(d.hours, 120)}</div></div>
      <div><h3>🔁 Сколько клипов в час</h3>
        <table><tr><th>Клипов в час</th><th class="n">Часов</th><th class="n">Объём</th><th class="n">Доля</th></tr>
        ${d.density.map(([b, n, by]) => `<tr><td>${DENS[b]}</td><td class="n">${int(n)}</td><td class="n">${fb(by)}</td><td class="n">${pct(by, c.bytes)}</td></tr>`).join("")}</table>
        <p class="muted">Много часов с ≥ ${OV.dense_clips} клипами = непрерывная запись (статика) или шторм срабатываний.</p></div>
    </div>
    <div class="cols">
      <div><h3>📏 Размеры клипов</h3>
        <table><tr><th>Размер</th><th class="n">Клипов</th><th class="n">Объём</th><th class="n">Доля</th></tr>
        ${d.sizes.map(([b, n, by]) => `<tr><td>${SIZE_BINS[b]}</td><td class="n">${int(n)}</td><td class="n">${fb(by)}</td><td class="n">${pct(by, c.bytes)}</td></tr>`).join("")}</table></div>
      <div><h3>📁 Папки внутри камеры</h3>
        <table><tr><th>Папка</th><th class="n">Клипов</th><th class="n">Объём</th></tr>
        ${d.tops.map(([t, n, by]) => `<tr><td class="mono">${esc(t || "(корень)")}</td><td class="n">${int(n)}</td><td class="n">${fb(by)}</td></tr>`).join("")}</table></div>
    </div>
    <div class="cols">
      <div><h3>🏋️ Самые тяжёлые дни</h3>
        <table><tr><th>День</th><th class="n">Клипов</th><th class="n">Объём</th></tr>
        ${heavy.map(([day, n, by]) => `<tr class="click" data-day="${day}"><td>${fday(day)}</td><td class="n">${int(n)}</td><td class="n">${fb(by)}</td></tr>`).join("")}</table></div>
      <div><h3>🕳️ Перерывы в записи (≥ 7 дней)</h3>
        ${gaps.length ? `<table><tr><th>С</th><th>По</th><th class="n">Дней</th></tr>${gaps.slice(0, 12).map((g) => `<tr><td>${fday(g.from)}</td><td>${fday(g.to)}</td><td class="n">${int(g.n)}</td></tr>`).join("")}</table><p class="muted">Это может быть смена места/ракурса — кандидаты в границы эпох (этап «Эпохи»).</p>` : '<p class="muted">Перерывов нет.</p>'}</div>
    </div>`;
  view._cam = { name: c.name, bytes: c.bytes };
  m2Top("camblocks", c.name, 100).catch(() => {});
  try {
    const tl = await api("/api/epochs/camera/" + encodeURIComponent(name));
    ROLES = tl.roles;
    const box = document.createElement("div");
    box.innerHTML = `<h3>📍 Эпохи</h3>${tl.epochs.length ? segBar(tl.epochs, (e) => e.bytes, "по объёму") + `<p class="muted">Эпох: ${tl.epochs.length}, границ подтверждено: ${tl.epochs.slice(1).filter((e) => e.confirmed).length} из ${tl.epochs.length - 1}. <a href="#/epochs/${encodeURIComponent(name)}">Открыть ленту эпох →</a></p>` : `<p class="muted">Эпохи ещё не определены. <a href="#/stages">Запустите этап «Эпохи»</a> или откройте <a href="#/epochs/${encodeURIComponent(name)}">экран эпох</a>.</p>`}`;
    $("#dayinfo").after(box);
  } catch (e) { /* no epochs yet */ }
}

async function showDay(day) {
  const box = $("#dayinfo");
  if (!box) return;
  const { hours } = await api(`/api/camera/${encodeURIComponent(view._cam.name)}/day/${day}`);
  const clips = hours.reduce((a, h) => a + h[1], 0), bytes = hours.reduce((a, h) => a + h[2], 0);
  box.style.display = "block";
  box.innerHTML = `<b>${fday(day)}</b> — ${int(clips)} клипов, ${fb(bytes)}${hours.length ? "" : " (записей нет)"}${hoursChart(hours, 100)}`;
  box.scrollIntoView({ block: "nearest", behavior: "smooth" });
}

// ---- stages page
const STAGE_LIST = [
  ["index", "📂", "Индекс", "Список всех клипов на шаре и время каждого. Только чтение.", "≈ 10 мин на весь архив", "M0", true],
  ["epochs", "📍", "Эпохи", "Где и как стояла камера в каждый период: авто-кандидаты границ по кадру в день, вы подтверждаете и называете.", "≈ 1 ч на весь архив", "M1", true],
  ["zonescout", "🔭", "Разведка зон", "До 18 дневных клипов эпохи вместо одного кадра: постоянный шум (листва, блики, табличка со временем) и места, где ходят люди и звери. На выходе четыре картинки для рисования зон и доля срабатываний (светофор). Только чтение шары.", "≈ 20–30 с на эпоху", "C", true],
  ["profile", "🧩", "Профиль эпохи", "Шумовая маска (листва, блики), яркость день/ночь, типичная длительность клипа. Только эпохи с ролью.", "минуты на эпоху", "M2", true],
  ["motion", "🏃", "Движение", "По каждому клипу: доля изменений вне шумовой маски, пятно движения, вспышки ИК, карта движения. Сначала плотные часы.", "≈ 1–2 с на клип", "M2", true],
  ["detect", "🎯", "Люди и звери (YOLO)", "YOLOv8s на 3–5 самых подвижных кадрах клипов с движением вне маски; объект считается, если его рамка движется и лежит в правдоподобной зоне. Результат — в «Находках», для курятника и пустой детской — в политике блоков.", "≈ 2–4 с на клип", "M3", true],
  ["escalate", "🤖", "ИИ для спорного", "Спорные клипы детектора: сетка 3×3 кадров в Ollama на этом ПК, затем нерешённое и возможных хищников — в облако (Gemini) по жёсткому бюджету. Детская и комнаты без разрешения в облако не уходят.", "≈ 1–3 мин на 9 клипов (Ollama) · потолок 10 €", "M4", true],
  ["blocks", "🗂️", "Блоки", "Мусорные клипы склеены в блоки по времени, от самых тяжёлых.", "секунды", "M2", true],
  ["review", "👀", "Просмотр и одобрение", "Вы решаете по блокам: удалить / кроме отмеченных / не удалять. Экран блока открывается из списков на «Обзоре» и странице камеры.", "—", "M2", true],
  ["apply", "🗑️", "Карантин", "Перенос одобренного в карантин на шаре, возврат одной кнопкой. По умолчанию «сухой прогон».", "минуты", "M2", true],
  ["learn", "🧠", "Обучение на решениях", "Разбор ваших решений: где методика ошиблась, предложения правок с прогнозом, версии методики эпохи с откатом, пересчёт только затронутого. Экран «🧠 Обучение».", "секунды (пороги) – часы (маска, зоны)", "M5", true],
  ["convert", "🎞️", "Пережатие H.265", "Оставшееся после чистки — в H.265 с безопасной заменой: пробное пережатие и прогноз экономии, проверка кадров (SSIM), оригинал уходит в карантин. Плюс режим «📅 Раз в месяц» — только новые клипы.", "часы–сутки на камеру", "M6", true],
];

async function pStages() {
  [JOB, EJOB, EPV] = await Promise.all([api("/api/job"), api("/api/epochs/job"), api("/api/epochs")]);
  await m2Poll();
  const cams = OV.cameras;
  view.innerHTML = `
    <h2>🧭 Этапы</h2>
    <p class="sub">Что делает каждый этап и как его запустить. Тяжёлые этапы стартуют только по вашей кнопке: они делят шару и слабый ПК.</p>
    <details class="stages-d"><summary>📖 Что делает каждый этап (${STAGE_LIST.length})</summary>
    <div class="stages">${STAGE_LIST.map(([id, ic, name, text, cost, ms, live], i) => `
      <div class="stage ${live ? "live" : "soon"}"><h4>${ic} ${i + 1}. ${name} ${live ? '<span class="badge ok">готов</span>' : `<span class="badge">этап ${ms}</span>`}</h4>
      <p>${text}</p><p>⏱ ${cost}</p>
      ${id === "epochs" ? `<p>Сейчас: кадров ${int(EPV.cameras.reduce((a, c) => a + c.frames_ok, 0))} из ${int(EPV.cameras.reduce((a, c) => a + c.days, 0))} дней · эпох ${int(EPV.cameras.reduce((a, c) => a + c.epochs, 0))} · <a href="#/epochs">открыть</a></p>` : ""}
      ${id === "learn" ? '<p><a href="#/learn">🧠 открыть «Историю и обучение»</a></p>' : ""}
      ${id === "convert" ? '<p><a href="#/convert">🎞️ открыть «Конвертер»</a> · <a href="#/monthly">📅 «Раз в месяц»</a></p>' : ""}
      ${id === "index" ? `<p>${cams.length ? `Сейчас: ${int(cams.length)} камер, ${int(totals().files)} клипов, индекс от ${OV.last_index ? ftime(OV.last_index) : "—"}` : "Ещё не запускался"}</p>` : ""}</div>`).join("")}</div></details>
    <h3>▶️ Запуск этапа «Индекс»</h3>
    <div class="card" id="idxbox"></div>
    <h3>▶️ Запуск этапа «Эпохи»</h3>
    <div class="card" id="epbox"></div>
    <h3>▶️ Разведка зон: улики для рисования зон и доля срабатываний</h3>
    <div class="card" id="zsbox">Загрузка…</div>
    <details class="set-d"><summary>🔎 Что не доделано перед анализом</summary><div data-readiness></div></details>
    <h3>▶️ Анализ эпох с ролью: профиль → движение → люди и звери → блоки</h3>
    <div class="card" id="m2box">Загрузка…</div>
    <h3>▶️ Этап 7: 🤖 ИИ для спорного (Ollama → облако по бюджету)</h3>
    <div data-aistatus></div>
    <div class="card" id="aibox">Загрузка…</div>`;
  renderStagesLive(true);
  renderStagesEpochs(true);
  renderStagesScout(true);
  renderStagesM2(true);
  renderStagesAi(true);
}

let idxSel = null;
async function renderStagesLive(first) {
  const box = $("#idxbox");
  if (!box) return;
  const running = JOB && JOB.running;
  if (!running && (first || box.dataset.mode !== "pick")) {
    let names = OV.cameras.map((c) => c.name);
    try { const r = await api("/api/check-root?path=" + encodeURIComponent(OV.root)); if (r.ok) names = r.cameras; else box.innerHTML = `<div class="hint bad">❌ Шара недоступна: ${esc(r.error)}. Проверьте <a href="#/settings">Настройки</a>.</div>`; if (!r.ok) return; } catch (e) { /* use known */ }
    idxSel = idxSel || new Set(names);
    box.dataset.mode = "pick";
    const known = new Map(OV.cameras.map((c) => [c.name, c]));
    box.innerHTML = `
      <p>Программа только <b>читает</b> список файлов: ничего не удаляет и не переносит. Можно прервать и продолжить — результат сохраняется по камерам.</p>
      <table><tr><th></th><th>Камера</th><th class="n">Сейчас в индексе</th><th>Состояние</th></tr>
      ${names.map((n) => { const k = known.get(n); return `<tr><td><input type="checkbox" data-cam="${esc(n)}" ${idxSel.has(n) ? "checked" : ""}></td><td>${esc(n)}</td><td class="n">${k ? `${int(k.files)} · ${fb(k.bytes)}` : "—"}</td><td>${badge(k ? k.state : "new")}</td></tr>`; }).join("")}</table>
      <div class="toolbar"><button class="primary" data-act="start">▶️ Запустить индекс</button><button data-act="selall">выбрать все</button><button data-act="selnone">снять все</button></div>
      <p class="muted">Выбрано камер: <span id="selcount">${idxSel.size}</span>. Повторный индекс обновляет данные и находит новые файлы.</p>`;
    return;
  }
  if (running) {
    box.dataset.mode = "run";
    const elapsed = Math.max(1, Date.now() / 1000 - JOB.started);
    box.innerHTML = `<p>⏳ Идёт индекс · прошло ${fdur(elapsed)}. Можно закрыть эту вкладку — работа продолжится, пока открыто окно программы.</p>
      <table><tr><th>Камера</th><th>Состояние</th><th class="n">Клипов</th><th class="n">Объём</th><th class="n">Папок</th><th class="n">Ошибок</th><th class="n">Время</th></tr>
      ${JOB.cameras.map((c) => `<tr><td>${esc(c.name)}</td><td>${badge(c.state)}</td><td class="n">${int(c.files)}</td><td class="n">${fb(c.bytes)}</td><td class="n">${int(c.dirs)}</td><td class="n">${c.errors ? `<span class="badge bad">${c.errors}</span>` : 0}</td><td class="n">${c.secs ? fdur(c.secs) : "—"}</td></tr>`).join("")}</table>`;
  }
}

// ---- the guide "Путь": see guide.js (strip on top of every screen) and home.js (the scheme on Home)

// ---- settings page
async function pSettings() {
  const s = await api("/api/settings");
  view.innerHTML = `
    <h2>⚙️ Настройки</h2>
    <p class="sub">Сохраняются в файле на этом ПК (в git не попадает). <span class="mono adv">${esc(s.config_file)}</span></p>
    <div class="card" style="max-width:720px">
      <b>📂 Архив и анализ</b>
      <label class="row"><span>📂 Путь к архиву (шара)</span><input type="text" id="s-root" value="${esc(s.root)}" placeholder="\\\\nas\\Camera"><small>Папка, внутри которой по одной папке на камеру.</small></label>
      <div class="toolbar"><button data-act="checkroot">🔍 Проверить доступ</button><span id="rootres" class="muted"></span></div>
      <label class="row"><span>🎞️ Путь к ffmpeg</span><input type="text" id="s-ffmpeg" value="${esc(s.ffmpeg)}" placeholder="ffmpeg"><small>Имя из PATH или полный путь. Нужен этапу «Эпохи» (и дальше анализу).</small></label>
      <label class="row"><span>⚙️ Потоков (параллельных камер при индексе, параллельных кадров при эпохах)</span><input type="number" id="s-workers" min="1" max="8" value="${s.workers}"><small>ПК слабый — оставьте 2. Приоритет процесса уже «ниже обычного».</small></label>
      <label class="row"><span><input type="checkbox" id="s-sleep" ${s.prevent_sleep ? "checked" : ""}> 😴 Не давать ПК уходить в сон, пока идёт задача</span></label>
      <label class="row"><span><input type="checkbox" id="s-open" ${s.open_browser ? "checked" : ""}> 🌐 Открывать браузер при запуске</span></label>
      <label class="row"><span>🗑️ Срок карантина, дней</span><input type="number" id="s-purge" min="1" value="${s.purge_after_days}"><small>Через столько дней пакет карантина можно удалить окончательно.</small></label>
      <label class="row"><span>🎯 Модель YOLO (ONNX)</span><input type="text" id="s-detect" value="${esc(s.detect_model)}" placeholder="models/yolov8s.onnx"><small>Файл весов YOLOv8s в формате ONNX; в git он не входит (лицензия AGPL). Экспорт: <span class="mono">yolo export model=yolov8s.pt format=onnx imgsz=640</span>, положите в папку <span class="mono">models/</span>.</small></label>
      <label class="row"><span>🧪 Режим переноса в карантин</span><select id="s-mode"><option value="dry" ${s.cleanup_mode !== "live" ? "selected" : ""}>сухой прогон: на шаре ничего не создаётся и не двигается (по умолчанию)</option><option value="live" ${s.cleanup_mode === "live" ? "selected" : ""}>боевой: одобренное переносится в карантин на шаре</option></select><small>Боевой режим включайте, когда убедились на сухих прогонах, что список файлов верный. Возврат из карантина — на экране «Карантин».</small></label>
      <label class="row"><span><input type="checkbox" id="s-autopurge" ${s.auto_purge ? "checked" : ""}> 🔥 Удалять пакеты автоматически по истечении срока карантина (только боевой режим)</span><small>Выключено по умолчанию: тогда окончательное удаление — только вручную, с вводом слова.</small></label>
      <div class="toolbar"><button class="primary" data-act="savesettings">💾 Сохранить</button>${gdFlowBtns({ save: "settings" })}<span id="saveres" class="muted"></span></div>
    </div>
    <details class="set-d"><summary>🎞️ Конвертер H.265</summary>
    <div class="card" style="max-width:720px" id="cvset">Загрузка…</div></details>
    <details class="set-d"><summary>🤖 ИИ для спорного</summary>
    <div data-aistatus style="max-width:720px"></div>
    <div class="card" style="max-width:720px" id="aiset">Загрузка…</div></details>
    <details class="set-d"><summary>💾 Резервная копия</summary>
    <div class="card" style="max-width:920px" id="bkset">Загрузка…</div></details>
    <p class="muted">Игнорируются папки: ${s.ignore_dirs.map((d) => `<span class="mono">${esc(d)}</span>`).join(", ")}. Окно интерфейса слушает только ${esc(s.listen)}; база: <span class="mono">${esc(s.db)}</span>; кэш кадров: <span class="mono">${esc(s.cache)}</span>; профили эпох: <span class="mono">${esc(s.profiles)}</span> (в git не идут).</p>`;
  await aiSettingsLoad();
  await m6SettingsLoad();
  await bkLoad();
}

// ---------- epochs (M1) ----------
let ROLES = [];
const ROLE_COLOR = { nursery: "#d6336c", garden: "#2b9348", coop: "#d6a000", trap: "#9c36b5", room: "#0aa2c0", blocked: "#8b9bad", test: "#e8590c", street: "#5c940d", other: "#7048e8", "": "#b8c4d0" };
const roleOf = (id) => ROLES.find((r) => r.id === id) || { id: "", emoji: "▫️", label: "роль не выбрана", text: "" };
const roleBadge = (id) => { const r = roleOf(id); return `<span class="badge role" style="--rc:${ROLE_COLOR[id] || ROLE_COLOR[""]}">${r.emoji} ${r.label}</span>`; };
const f2 = (v) => nf(v, 2);
const isoOf = (day) => new Date(day * 86400000).toISOString().slice(0, 10);
const dayOfIso = (s) => { const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(s || ""); return m ? daysFromCivil(+m[1], +m[2], +m[3]) : null; };
const fclock = (ts) => { if (!ts) return ""; const d = new Date(ts * 1000); return `${p2(d.getUTCHours())}:${p2(d.getUTCMinutes())}`; };
function fdays(n) {
  if (n < 60) return `${int(n)} дн.`;
  if (n < 730) return `${nf(n / 30.44, 1)} мес.`;
  return `${nf(n / 365.25, 1)} лет`;
}
function simWord(v) {
  if (v >= 0.75) return ["та же сцена", "ok"];
  if (v >= 0.5) return ["похоже, но что-то изменилось", "warn"];
  return ["другая сцена", "bad"];
}
const simBadge = (v) => { const [w, c] = simWord(v); return `<b>${f2(v)}</b> <span class="badge ${c}">${w}</span>`; };
// How exact the zones of an epoch must be: by how much of the camera's recording lives in it.
const IMPORTANCE = {
  high: ["🔴", "решающая", "bad", "Здесь основная масса записей камеры: зоны и маски стоит рисовать точно"],
  mid: ["🟡", "заметная", "warn", "Заметная часть записей: зоны лучше проверить на кадрах из начала и конца эпохи"],
  low: ["⚪", "небольшая", "", "Мало клипов: грубых зон достаточно, ошибка почти ничего не стоит"],
};
const impBadge = (e) => { const [ic, w, c, t] = IMPORTANCE[e.importance] || IMPORTANCE.low; return `<span class="badge ${c}" title="${esc(t)}">${ic} ${w}</span>`; };
// The weakest spot INSIDE an epoch: a place where the app itself would put a boundary (a dip of similarity far below
// the camera's own norm): the scene differs before and after it, the camera may have been moved there.
const driftBad = (e) => !!e.drift;
const driftText = (e) => (e.drift ? `⚠️ ${fday(e.drift.day)} · сходство ${f2(e.drift.across)}${e.drift.rejected ? " (границу убирали вы)" : ""}` : e.frames >= 8 ? "✅ провалов нет" : "—");
const zonesState = (e) => (e.analysed > 0 ? ["🔒", "анализ сделан"] : !e.zones ? ["❌", "зон нет"] : e.inherited ? ["🟡", "унаследованы, проверьте"] : ["✅", "нарисованы"]);
const frameUrl = (camId, day) => `/api/frame/${camId}/${day}`;
const epName = (e) => e.name || `Эпоха ${e.idx + 1}`;
const SIM_HELP = "Сходство 0…1: 1 — кадры одной и той же сцены (мебель, дорожки, горизонт на тех же местах), около 0 — разные. Сравниваются «края» картинки, поэтому освещение, цвет и погода почти не мешают; мешают люди в кадре, туман, грязный объектив и сдвиг камеры.";

async function pEpochs() {
  const d = await api("/api/epochs");
  ROLES = d.roles;
  const cams = d.cameras;
  const t = cams.reduce((a, c) => ({ days: a.days + c.days, ok: a.ok + c.frames_ok, bad: a.bad + c.frames_failed, todo: a.todo + c.todo, ep: a.ep + c.epochs, bounds: a.bounds + Math.max(c.epochs - 1, 0), conf: a.conf + c.confirmed, bytes: a.bytes + c.bytes }), { days: 0, ok: 0, bad: 0, todo: 0, ep: 0, bounds: 0, conf: 0, bytes: 0 });
  view.innerHTML = `
    <h2>📍 Эпохи камер</h2>
    <p class="sub">Эпоха — период, когда камера стояла в одном месте. Методика чистки, маски и зоны привязаны к эпохе, а не к имени камеры. <a href="#/cameras">📷 Светофор камер →</a></p>
    ${gdDeferredHtml()}
    <div class="hint">💡 <b>Что здесь и что делать.</b> Программа берёт по одному кадру в день, сравнивает соседние дни и предлагает границы эпох. Дальше вы <b>открываете камеру</b>, смотрите кадры по обе стороны каждой границы и числа сходства, подтверждаете или двигаете границу, называете эпоху и выбираете роль (детская, сад, курятник…). Для сада и курятника можно нарисовать зоны. Кадры берутся этапом «Эпохи» (<a href="#/stages">🧭 Этапы</a>); он читает шару и ничего не меняет.</div>
    ${d.ffmpeg.ok ? "" : `<div class="hint bad">❌ ${esc(d.ffmpeg.error)}. Установите ffmpeg или укажите путь в <a href="#/settings">Настройках</a>.</div>`}
    ${t.todo ? `<div class="hint warn">⏳ Кадров ещё нужно взять: ${int(t.todo)} (≈ ${fdur((t.todo * d.frame_secs) / Math.max(OV.workers, 1))} при ${OV.workers} потоках). Запуск — на экране <a href="#/stages">🧭 Этапы</a>; пока можно работать с тем, что уже готово.</div>` : ""}
    <div class="kpis">
      ${kpi(int(t.ok), "🖼️ кадров готово", `из ${int(t.days)} дней с записью (${pct(t.ok, t.days)})`)}
      ${kpi(int(t.bad), "⚠️ дней без кадра", "битые или недоступные клипы", t.bad ? "" : "dim")}
      ${kpi(int(t.ep), "📍 Эпох всего", `из ориентира ${EP_BUDGET} · границ между ними: ${int(t.bounds)}`, epCls(t.ep))}
      ${kpi(t.bounds ? pct(t.conf, t.bounds) : "—", "✅ границ подтверждено", t.bounds ? `подтверждено ${int(t.conf)} из ${int(t.bounds)}, осталось проверить: ${int(t.bounds - t.conf)}` : "границ ещё нет", t.bounds ? "" : "dim")}
    </div>
    <h3>📷 Камеры</h3>
    <table>
      <tr><th>Камера</th><th class="n">Объём</th><th class="n">Дней</th><th>Кадры</th><th class="n">Эпох</th><th class="n" title="Подтверждённые границы из всех границ камеры">Границ подтверждено</th><th class="n" title="Сколько эпох уже получили роль">С ролью</th><th></th></tr>
      ${cams.map((c) => `<tr class="click" data-go="#/epochs/${encodeURIComponent(c.name)}">
        <td><b>${esc(c.name)}</b></td><td class="n">${fb(c.bytes)}</td><td class="n">${int(c.days)}</td>
        <td style="min-width:150px"><div class="meter"><i style="width:${c.days ? (100 * c.frames_ok) / c.days : 0}%"></i></div><small class="muted">${int(c.frames_ok)} из ${int(c.days)}${c.frames_failed ? ` · без кадра ${int(c.frames_failed)}` : ""}</small></td>
        <td class="n${c.epochs > EP_BAD ? " bad-cell" : c.epochs > EP_BUDGET ? " warn-cell" : ""}"${c.epochs > EP_BUDGET ? ` title="${esc(epBudgetNote(c.epochs, "У камеры эпох"))}"` : ""}><b>${int(c.epochs)}</b></td><td class="n">${c.epochs > 1 ? `${int(c.confirmed)} / ${int(c.epochs - 1)}` : "—"}</td><td class="n">${c.epochs ? `${int(c.with_role)} / ${int(c.epochs)}` : "—"}</td>
        <td>${c.frames_ok ? "Открыть →" : '<span class="muted">нет кадров</span>'}</td></tr>`).join("")}
    </table>
    ${await worklistHtml()}
    <p class="muted">Камеры без видео (только снимки) здесь не показаны. Профили эпох записываются в <span class="mono">profiles/&lt;камера&gt;.toml</span> при каждой правке (папка не в git). <button data-act="exportall">📤 Записать все профили сейчас</button> <span id="exportres" class="muted"></span></p>`;
}

// "Where is it worth being exact": epochs without zones or with copied zones, the biggest first.
async function worklistHtml() {
  let wl;
  try { wl = await api("/api/epochs/worklist"); } catch (err) { return ""; }
  const rows = wl.epochs.filter((e) => e.needs_zones);
  const todo = rows.filter((e) => !e.analysed && (!e.zones || e.inherited));
  const done = rows.filter((e) => e.analysed);
  const sum = (a, k) => a.reduce((x, e) => x + e[k], 0);
  const line = (e) => { const [zi, zt] = zonesState(e); return `<tr class="click" data-go="#/epoch/${e.id}"><td>${esc(e.camera)}</td><td><b>${esc(e.name || `эпоха ${e.idx + 1}`)}</b> ${roleBadge(e.role)}</td><td>${fday(e.start)} – ${fday(e.end)}</td><td class="n"><b>${int(e.span_days)}</b></td><td class="n"><b>${int(e.clips)}</b></td><td class="n">${fb(e.bytes)}</td><td>${impBadge(e)}</td><td>${zi} ${esc(zt)}</td><td>Открыть →</td></tr>`; };
  const head = `<tr><th>Камера</th><th>Эпоха</th><th>Период</th><th class="n">Дней</th><th class="n">Клипов</th><th class="n">Объём</th><th>Важность</th><th>Зоны</th><th></th></tr>`;
  return `<h3>🎯 Что уточнить: где зоны важнее всего</h3>
    <p class="muted">Эпохи без зон или с зонами, скопированными из соседней эпохи, <b>самые большие сверху</b>: именно там ошибка в зонах стоит дороже всего (в зонах считаются люди и звери, остальное — шум). Эпохи, где анализ уже сделан, сюда не входят. Осталось: <b>${int(todo.length)}</b> эпох, ${int(sum(todo, "clips"))} клипов, ${fb(sum(todo, "bytes"))}.</p>
    ${todo.length ? `<table class="eptable">${head}${todo.slice(0, 40).map(line).join("")}</table>${todo.length > 40 ? `<p class="muted">…и ещё ${todo.length - 40} мелких эпох.</p>` : ""}` : '<p class="muted">✅ Всё размечено.</p>'}
    ${driftHtml(wl.epochs)}
    ${done.length ? `<details><summary class="muted">🔒 Уже проанализированные эпохи (${done.length}): их зоны лучше не менять без пересчёта</summary><table class="eptable">${head}${done.map(line).join("")}</table></details>` : ""}`;
}

// Epochs with a deep dip of scene similarity inside them: the camera was probably moved there, so zones (drawn on one frame) fit only a part.
function driftHtml(epochs) {
  const rows = epochs.filter(driftBad).sort((a, b) => b.clips - a.clips).slice(0, 25);
  if (!rows.length) return "";
  return `<h3>🔎 Где камеру, вероятно, двигали внутри эпохи</h3>
    <p class="muted">Внутри этих эпох есть дата, до и после которой картинка заметно разная: ровно там программа сама поставила бы границу (на обычной чувствительности 3). Зоны, нарисованные на одном кадре, подходят только к части такой эпохи. Откройте ленту камеры, посмотрите кадры вокруг даты и, если камера правда сдвинулась, нажмите «Добавить границу с даты»: <b>новая часть унаследует название, роль и зоны</b>, их останется подвинуть.</p>
    <table class="eptable"><tr><th>Камера</th><th>Эпоха</th><th>Период</th><th class="n">Дней</th><th class="n">Клипов</th><th>Важность</th><th>Провал сходства</th><th></th></tr>
    ${rows.map((e) => `<tr class="click" data-go="#/epochs/${encodeURIComponent(e.camera)}"><td>${esc(e.camera)}</td><td><b>${esc(e.name || `эпоха ${e.idx + 1}`)}</b> ${roleBadge(e.role)}</td><td>${fday(e.start)} – ${fday(e.end)}</td><td class="n">${int(e.span_days)}</td><td class="n"><b>${int(e.clips)}</b></td><td>${impBadge(e)}</td><td>${driftText(e)}${e.analysed ? " · 🔒 анализ сделан" : ""}</td><td>Открыть ленту →</td></tr>`).join("")}</table>`;
}

// ---- one camera: timeline of epochs
let TL = null;

function segBar(epochs, valueOf, label) {
  const total = epochs.reduce((a, e) => a + Math.max(valueOf(e), 0), 0) || 1;
  return `<div class="segbar-wrap"><span class="muted">${label}</span><div class="segbar">${epochs.map((e) => `<a href="#/epoch/${e.id}" style="flex:${Math.max(valueOf(e), 0.001) / total};background:${ROLE_COLOR[e.role] || ROLE_COLOR[""]}" title="${esc(epName(e))}: ${fday(e.start)} – ${fday(e.end)}, ${fb(e.bytes)}">${valueOf(e) / total > 0.06 ? esc(epName(e)) : ""}</a>`).join("")}</div></div>`;
}

function simCurve(tl) {
  const pts = tl.curve; // [day, across, adj]
  if (pts.length < 2) return '<p class="muted">Недостаточно кадров для графика.</p>';
  const W = 960, H = 170, L = 34, B = 20, T = 8, n = pts.length;
  const x = (i) => L + ((W - L - 4) * i) / (n - 1), y = (v) => T + (H - T - B) * (1 - Math.max(0, Math.min(1, v)));
  const idxOfDay = (day) => { let lo = 0, hi = n - 1; while (lo < hi) { const m = (lo + hi) >> 1; if (pts[m][0] < day) lo = m + 1; else hi = m; } return lo; };
  let g = "";
  for (const v of [0, 0.5, 1]) g += `<line x1="${L}" x2="${W - 4}" y1="${y(v)}" y2="${y(v)}" stroke="var(--line)"/><text x="2" y="${y(v) + 4}">${v}</text>`;
  g += `<line x1="${L}" x2="${W - 4}" y1="${y(tl.thresholds.across)}" y2="${y(tl.thresholds.across)}" stroke="var(--warn)" stroke-dasharray="4 3"/><text x="${W - 150}" y="${y(tl.thresholds.across) - 3}" fill="var(--warn)">порог предложения</text>`;
  g += `<polyline fill="none" stroke="#9fb3c8" stroke-width="1" points="${pts.map((p, i) => `${x(i).toFixed(1)},${y(p[2]).toFixed(1)}`).join(" ")}"><title>сходство соседних дней</title></polyline>`;
  g += `<polyline fill="none" stroke="var(--accent)" stroke-width="1.6" points="${pts.map((p, i) => `${x(i).toFixed(1)},${y(p[1]).toFixed(1)}`).join(" ")}"/>`;
  let lastYear = null;
  pts.forEach((p, i) => { const yr = new Date(p[0] * 86400000).getUTCFullYear(); if (yr !== lastYear) { lastYear = yr; g += `<line x1="${x(i)}" x2="${x(i)}" y1="${T}" y2="${H - B}" stroke="var(--line)" stroke-width=".5"/><text x="${x(i) + 2}" y="${H - 6}">${yr}</text>`; } });
  tl.epochs.slice(1).forEach((e) => {
    const i = idxOfDay(e.start);
    g += `<line x1="${x(i)}" x2="${x(i)}" y1="${T}" y2="${H - B}" stroke="${e.confirmed ? "var(--ok)" : "var(--bad)"}" stroke-width="2" ${e.confirmed ? "" : 'stroke-dasharray="4 3"'}><title>граница ${fday(e.start)} ${e.confirmed ? "(подтверждена)" : "(предложена)"}</title></line>`;
  });
  return `<div class="card"><svg viewBox="0 0 ${W} ${H}" width="100%" style="max-width:${W}px" id="curve" data-days="${n}">${g}</svg>
    <div class="legend"><span><i style="background:var(--accent)"></i>сходство окон «3 дня до / 3 дня после» (по нему предлагаются границы)</span><span><i style="background:#9fb3c8"></i>сходство соседних дней</span><span><i style="background:var(--ok)"></i>подтверждённая граница</span><span><i style="background:var(--bad)"></i>предложенная</span></div></div>`;
}

// One row per epoch: how long it is (days), how much was recorded in it (clips, volume) and so how exact its zones must be.
function epochTable(eps, c) {
  if (!eps.length) return "";
  return `<h3>📏 Длина эпох: насколько важно быть точным</h3>
    <p class="muted">Зоны и шумовая маска действуют на <b>все клипы эпохи</b>. Чем больше клипов, тем дороже ошибка в зонах: 🔴 решающая — основная масса записей камеры, 🟡 заметная, ⚪ небольшая (грубых зон достаточно).</p>
    <table class="eptable">
      <tr><th>№</th><th>Эпоха</th><th>Период</th><th class="n">Дней</th><th class="n" title="Дней, в которые камера что-то записала">С записью</th><th class="n">Клипов</th><th class="n">Объём</th><th>Доля клипов камеры</th><th>Важность</th><th>Зоны</th><th title="Самый сильный провал сходства внутри эпохи: там программа сама поставила бы границу, камеру могли двигать">Сцена внутри</th></tr>
      ${eps.map((e) => { const [zi, zt] = zonesState(e); return `<tr class="click" data-go="#/epoch/${e.id}">
        <td>${e.idx + 1}</td><td><b>${esc(epName(e))}</b> ${roleBadge(e.role)}</td><td>${fday(e.start)} – ${fday(e.end)}</td>
        <td class="n"><b>${int(e.span_days)}</b></td><td class="n">${int(e.active_days)}</td><td class="n"><b>${int(e.clips)}</b></td><td class="n">${fb(e.bytes)}</td>
        <td style="min-width:110px"><div class="meter"><i style="width:${Math.min(100, 100 * e.share_clips)}%"></i></div><small class="muted">${pct(e.clips, c.files)}</small></td>
        <td>${impBadge(e)}</td><td>${zi} ${esc(zt)}${e.zones.length ? ` <small class="muted">(${e.zones.length})</small>` : ""}</td>
        <td${driftBad(e) ? ' class="warn-cell"' : ""} title="${e.drift ? `сходство окон до/после ${fday(e.drift.day)}: ${f2(e.drift.across)}; ниже нормы этой камеры, программа предложила бы здесь границу` : ""}">${driftText(e)}</td></tr>`; }).join("")}
      <tr><td></td><td><b>Всего</b></td><td>${fday(c.first_day)} – ${fday(c.last_day)}</td><td class="n"><b>${int(eps.reduce((a, e) => a + e.span_days, 0))}</b></td><td class="n">${int(eps.reduce((a, e) => a + e.active_days, 0))}</td><td class="n"><b>${int(eps.reduce((a, e) => a + e.clips, 0))}</b></td><td class="n">${fb(eps.reduce((a, e) => a + e.bytes, 0))}</td><td></td><td></td><td></td><td></td></tr>
    </table>`;
}

// How far the camera moved across a boundary (src/shift.rs): what the numbers say about the cause.
const EP_BUDGET = 30, EP_BAD = 40;
const epCls = (n) => (n > EP_BAD ? "bad" : n > EP_BUDGET ? "warn" : "");
const epBudgetNote = (n, what = "эпох") => (n > EP_BAD ? `❌ ${what}: ${int(n)} из ориентира ${EP_BUDGET} — это проблема, давайте разберём вместе` : n > EP_BUDGET ? `⚠️ ${what}: ${int(n)} из ориентира ${EP_BUDGET} — многовато, стоит убрать лишние границы` : "");
const SHIFT_KIND = {
  moved: ["📷", "камеру сдвинули", "bad"],
  nudge: ["📷", "камеру слегка сдвинули", "warn"],
  same: ["📦", "предмет или свет", "ok"],
  unmatched: ["🏞️", "другая сцена", "bad"],
};
function shiftHtml(e) {
  const s = e.boundary && e.boundary.shift;
  if (!s) return `<div class="bshift muted" data-bshift="${e.id}">⏳ сдвиг камеры считается…</div>`;
  const [ic, word, cls] = SHIFT_KIND[s.kind] || SHIFT_KIND.unmatched;
  const view = s.kind === "unmatched" ? "сцена другая: совместить кадры не удалось" : "кадры совмещены";
  const nums = s.kind === "unmatched" ? "" : `сдвиг ${nf(s.pct, 1)} %, поворот ${nf(s.rot, 1)}°, `;
  return `<div class="bshift" data-bshift="${e.id}" title="Сравнены соседние кадры ${fday(s.day_a)} и ${fday(s.day_b)}: карта краёв, сдвиг в % ширины кадра. Сходство ${f2(s.score)}, пик ×${nf(s.peak, 1)}">
    ↔️ ${nums}${view} · <span class="badge ${cls}">${ic} ${word}</span>
    ${s.temporary ? ' <span class="badge ok" title="Камера стоит на месте, а картинка изменилась: вещь, свет или сезон. Граница ничего не даёт для зон, но автоматически не убирается: решаете вы">🕒 похоже на временное изменение</span>' : ""}</div>`;
}
// Fills in the shifts that are not computed yet (frames come from the cache), then redraws only those lines.
async function shiftFill(name) {
  if (!TL || TL.camera.name !== name) return;
  const need = TL.epochs.slice(1).some((e) => e.boundary && !e.boundary.shift);
  if (!need) return;
  try {
    await api(`/api/epochs/camera/${encodeURIComponent(name)}/shift`, {});
    const fresh = await api("/api/epochs/camera/" + encodeURIComponent(name));
    if (!TL || TL.camera.name !== name) return;
    TL.epochs.forEach((e, i) => { e.boundary = fresh.epochs[i] && fresh.epochs[i].id === e.id ? fresh.epochs[i].boundary : e.boundary; });
    TL.epochs.slice(1).forEach((e) => { const el = document.querySelector(`[data-bshift="${e.id}"]`); if (el) el.outerHTML = e.boundary ? shiftHtml(e) : ""; });
  } catch (err) {
    document.querySelectorAll("[data-bshift]").forEach((el) => { if (el.textContent.includes("считается")) el.textContent = "↔️ сдвиг не посчитан: " + err.message; });
  }
}

function boundaryPanel(e, prev, cam) {
  const b = e.boundary;
  const fr = (day, cap) => `<figure><img loading="lazy" src="${frameUrl(cam.id, day)}" alt=""><figcaption>${cap} ${fday(day)}</figcaption></figure>`;
  return `<div class="boundary ${e.confirmed ? "ok" : "auto"}">
    <div class="bhead">${e.confirmed ? "✅ граница подтверждена" : "✋ предложенная граница — проверьте"} · <b>с ${fday(e.start)}</b>${e.origin === "manual" ? ' <span class="badge">поставлена вручную</span>' : ""}</div>
    <div class="bbody">
      ${b ? `<div class="bframes">${fr(b.prev_day, "до:")}<span class="arrow">➜</span>${fr(b.day, "после:")}</div>` : '<p class="muted">Для этой границы нет кадров.</p>'}
      <div class="bnums">
        ${b ? `<div title="${esc(SIM_HELP)}">📏 сходство соседних дней (${fday(b.prev_day)} → ${fday(b.day)}): ${simBadge(b.adj)}</div>
        <div title="${esc(SIM_HELP)}">📐 сходство окон «до / после»: ${simBadge(b.across)}<br><small class="muted">внутри окон дни обычно похожи на ${f2(b.within)}; чем больше разрыв, тем увереннее граница</small></div>
        ${shiftHtml(e)}
        ${b.gap_days >= 2 ? `<div>🕳️ перерыв в записи перед границей: <b>${int(b.gap_days)} дн.</b> <small class="muted">(камеру могли переставить в паузе)</small></div>` : ""}` : ""}
        <table class="mini"><tr><th></th><th class="n">Клипов</th><th class="n">Объём</th><th class="n">Длит.</th></tr>
          <tr><td>⬅️ до: ${esc(epName(prev))}</td><td class="n">${int(prev.clips)}</td><td class="n">${fb(prev.bytes)}</td><td class="n">${fdays(prev.span_days)}</td></tr>
          <tr><td>➡️ после: ${esc(epName(e))}</td><td class="n">${int(e.clips)}</td><td class="n">${fb(e.bytes)}</td><td class="n">${fdays(e.span_days)}</td></tr></table>
      </div>
      <div class="bactions">
        ${e.confirmed ? "" : `<button class="primary" data-act="econfirm" data-id="${e.id}">✅ Подтвердить</button>`}
        <a class="btn" href="#/epoch/${e.id}/shift">↔️ Сдвинуть дату</a>
        <button data-act="emerge" data-id="${e.id}" data-start="${e.start}" data-touched="${e.name || e.role || e.zones.length ? 1 : 0}">🔗 Убрать границу</button>
      </div>
    </div></div>`;
}

async function pTimeline(name) {
  const tl = await api("/api/epochs/camera/" + encodeURIComponent(name));
  TL = tl; ROLES = tl.roles;
  const c = tl.camera, eps = tl.epochs, confirmed = eps.slice(1).filter((e) => e.confirmed).length;
  const noFrames = c.frames_ok === 0;
  view.innerHTML = `
    <p><a href="#/epochs">← Эпохи</a> · <a href="#/camera/${encodeURIComponent(c.name)}">📷 объёмы камеры</a></p>
    <h2>📍 ${esc(c.name)}: эпохи</h2>
    <p class="sub">${c.first_day ? `${fday(c.first_day)} – ${fday(c.last_day)}` : "нет записей"} · кадров: ${int(c.frames_ok)} из ${int(c.days_total)} дней${c.frames_failed ? ` (без кадра: ${int(c.frames_failed)})` : ""}</p>
    <div class="toolbar gd-flow">${gdFlowBtns({ step: "bounds", key: "b:" + c.name, primary: true, label: "➡️ Дальше: следующая камера", skipLabel: "⏭ Пропустить камеру" })}<span class="muted gd-hint" data-gdhint data-step="bounds" data-key="b:${esc(c.name)}"></span></div>
    ${eps.length > EP_BUDGET ? `<div class="hint ${epCls(eps.length)}">${epBudgetNote(eps.length, "У этой камеры эпох")}. Кнопка «Убрать самые слабые границы» ниже оставляет не более N; сами границы автоматически не склеиваются.</div>` : ""}
    ${noFrames ? `<div class="hint warn">🖼️ Кадров этой камеры ещё нет. Запустите этап «Эпохи» на экране <a href="#/stages">🧭 Этапы</a>.</div>` : ""}
    <div class="hint">💡 <b>Что делать.</b> Идите по ленте сверху вниз. У каждой <b>границы</b> посмотрите два кадра («до» и «после»): если это действительно другое место или ракурс — <b>✅ подтвердите</b>; если граница ложная (в кадре просто люди, туман, смена освещения) — <b>🔗 уберите</b>; если дата неточна — <b>↔️ сдвиньте</b>. Потом откройте эпоху, <b>назовите её и выберите роль</b>. Границу, которой нет в ленте, можно добавить ниже. Ничего на шаре не меняется.</div>
    <div class="kpis">
      ${kpi(int(eps.length), "📍 эпох", `из ориентира ${EP_BUDGET} · подтверждено границ: ${confirmed} из ${Math.max(eps.length - 1, 0)}`, epCls(eps.length))}
      ${kpi(fb(c.bytes), "💾 объём камеры", `${int(c.files)} клипов`)}
      ${kpi(fdays((c.last_day - c.first_day + 1) || 0), "📅 период", "от первого до последнего дня")}
      ${kpi(`${eps.filter((e) => e.role).length} / ${eps.length}`, "🎭 эпох с ролью", "роль задаёт методику чистки")}
    </div>
    ${eps.length ? segBar(eps, (e) => e.span_days, "по времени") + segBar(eps, (e) => e.bytes, "по объёму") : ""}
    ${epochTable(eps, c)}
    <h3>📈 Где менялась сцена</h3>
    <p class="muted">Чем ниже линия, тем меньше дни до и после этой точки похожи друг на друга. Нажмите на график, чтобы подставить дату в «Добавить границу». ${esc(SIM_HELP)}</p>
    ${simCurve(tl)}
    <div class="toolbar">
      <label>🎚️ Чувствительность предложений:
        <select id="sens">${[[0, "0 · только очень явные (эпохи не короче месяца)"], [1, "1 · только явные смены"], [2, "2"], [3, "3 · обычная"], [4, "4"], [5, "5 · любые колебания"]].map(([v, t]) => `<option value="${v}" ${tl.sens === v ? "selected" : ""}>${t}</option>`).join("")}</select></label>
      <button data-act="suggest" data-cam="${esc(c.name)}">🔄 Предложить границы заново</button>
      <span class="muted">Подтверждённые, названные и размеченные эпохи не тронутся; убранные вами границы не вернутся. Сравнение идёт в основном по краям кадра: человек или вещь в центре границу почти не создают.</span>
    </div>
    <div class="toolbar">
      <label>✂️ Оставить не более <input type="number" id="trimkeep" min="1" max="500" value="${Math.max(5, Math.min(eps.length, 15))}" style="width:70px"> эпох</label>
      <button data-act="trim" data-cam="${esc(c.name)}">Убрать самые слабые границы</button>
      <span class="muted">Остаются первая, подтверждённые, названные и поставленные вручную эпохи и самые явные из предложенных; остальные сливаются с предыдущими.</span>
    </div>
    <div class="toolbar">
      <label>🎭 Всем эпохам без роли: <select id="bulkrole"><option value="">— выбрать —</option>${ROLES.map((r) => `<option value="${r.id}">${r.emoji} ${r.label}</option>`).join("")}</select></label>
      <button data-act="bulkrole">Назначить</button>
      <span class="muted">Без роли эпоха не анализируется. Роль каждой эпохи можно поменять прямо в её карточке ниже.</span>
    </div>
    <div class="toolbar"><label>➕ Добавить границу с даты: <input type="date" id="addday" min="${isoOf(c.first_day + 1)}" max="${isoOf(c.last_day)}"></label><button data-act="addsplit" data-cam="${esc(c.name)}">Добавить</button></div>
    <h3>🎞️ Лента эпох</h3>
    <div class="ribbon">${eps.map((e, i) => `${i ? boundaryPanel(e, eps[i - 1], c) : ""}${epochCard(e, c)}`).join("") || '<p class="muted">Эпох нет: после этапа «Эпохи» здесь появятся предложенные границы.</p>'}</div>
    <div class="savebar gd-flow">${gdFlowBtns({ step: "bounds", key: "b:" + c.name, primary: true, label: "➡️ Дальше: следующая камера", skipLabel: "⏭ Пропустить камеру" })}<span class="muted gd-hint" data-gdhint data-step="bounds" data-key="b:${esc(c.name)}"></span></div>`;
  shiftFill(c.name);
}

function epochCard(e, cam) {
  const rc = ROLE_COLOR[e.role] || ROLE_COLOR[""];
  return `<div class="epoch" style="--rc:${rc}">
    <div class="ehead"><span class="num">${e.idx + 1}</span> <a href="#/epoch/${e.id}"><b>${esc(epName(e))}</b></a> ${roleBadge(e.role)} ${impBadge(e)}
      ${e.inherited && e.zones.length ? '<span class="badge warn" title="Зоны скопированы из предыдущей части эпохи: откройте эпоху, посмотрите на её кадры, сдвиньте точки и нажмите «Зоны подходят»">🟡 зоны унаследованы</span>' : ""}
      ${e.no_cloud ? '<span class="badge warn" title="Кадры этой эпохи не уходят в облачный ИИ">🔒 без облака</span>' : e.cloud_policy === "empty_only" ? '<span class="badge" title="В облако уходят только кадры, на которых локальная проверка не нашла людей, после вашего подтверждения">🫥 облако: только пустые кадры</span>' : ""}
      ${e.zones.length ? `<span class="badge" title="Нарисованные зоны">🗺️ зон: ${e.zones.length}</span>` : ""}
      ${alChip(e.alarm)}
      ${e.draft ? `<span class="badge warn" title="ИИ предложил название, роль и зоны; ничего не применено, пока вы не откроете эпоху, не примете и не сохраните">🤖 не проверено</span>` : ""}</div>
    <div class="enums">
      <span>📅 ${fday(e.start)} – ${fday(e.end)}</span>
      <span>⏱️ <b>${int(e.span_days)} дн.</b> <small class="muted">(${fdays(e.span_days)}; с записью ${int(e.active_days)})</small></span>
      <span>🎞️ <b>${int(e.clips)} клипов</b> <small class="muted">(${pct(e.clips, cam.files)} камеры)</small></span>
      <span>💾 <b>${fb(e.bytes)}</b> <small class="muted">(${pct(e.bytes, cam.bytes)})</small></span>
      <span>🖼️ кадров: ${int(e.frames)}</span></div>
    <div class="thumbs">${e.samples.map((d) => `<a href="#/epoch/${e.id}"><img loading="lazy" src="${frameUrl(cam.id, d)}" alt="" title="${fday(d)}"></a>`).join("") || '<span class="muted">кадров нет</span>'}</div>
    ${e.note ? `<p class="muted">📝 ${esc(e.note)}</p>` : ""}
    <div class="toolbar quick">
      <input type="text" data-qname="${e.id}" value="${esc(e.name)}" placeholder="название" maxlength="80" style="width:200px">
      <select data-qrole="${e.id}" title="Роль задаёт методику чистки. «Тест» — вся эпоха одним блоком на удаление (через ваше одобрение и карантин)"><option value="">🎭 роль не выбрана</option>${ROLES.map((r) => `<option value="${r.id}" ${e.role === r.id ? "selected" : ""}>${r.emoji} ${r.label}</option>`).join("")}</select>
      <a class="btn" href="#/epoch/${e.id}">✏️ Подробно: зоны, заметка, облако</a></div></div>`;
}

// ---- one epoch: name, role, zones, start date
let EP = null;
const ZONE_KIND = { plausible: ["#2b9348", "здесь ходят люди или звери"], noise: ["#e8590c", "здесь только шум (листва, небо, блики)"], clear: ["#1c9bd8", "здесь не шум: снята авто-маска (правится на мониторе анализа)"] };

async function pEpoch(arg) {
  const [idStr, sub] = arg.split("/");
  const d = await api("/api/epoch/" + idStr);
  ROLES = d.roles;
  const e = d.epoch, cam = d.camera;
  delete AL.cache[e.id];
  EP = { id: e.id, camId: cam.id, cam: cam.name, zones: JSON.parse(JSON.stringify(e.zones)), draft: [], proposal: null, mode: "poly", kind: "plausible", frameDay: d.frames.length ? d.frames[Math.floor(d.frames.length / 2)].day : null, dirty: false, e, d };
  const b = e.boundary;
  if (e.draft) EP.proposal = { draft: true, provider: e.draft.source, model: "", ms: 0, cost_eur: 0, role: e.draft.role || null, name: e.draft.name, note: e.draft.note, zones: e.draft.zones, walk_cells: 0, noise_cells: 0, cells: 0 };
  view.innerHTML = `
    <p><a href="#/epochs/${encodeURIComponent(cam.name)}">← ${esc(cam.name)}: лента эпох</a>${d.prev ? ` · <a href="#/epoch/${d.prev.id}">⬅️ предыдущая</a>` : ""}${d.next ? ` · <a href="#/epoch/${d.next.id}">следующая ➡️</a>` : ""}</p>
    <h2>✏️ ${esc(epName(e))} <small class="muted">эпоха ${e.idx + 1} из ${d.count}</small></h2>
    <p class="sub">${esc(cam.name)} · ${fday(e.start)} – ${fday(e.end)}</p>
    <div class="hint">💡 <b>Что делать.</b> 1) Проверьте по кадрам ниже, что это одна и та же сцена. 2) Дайте название и выберите роль — от роли зависит методика чистки (docs/methods.md). 3) Для сада, двора, курятника нарисуйте зоны: <b>зелёные</b> — где реально ходят люди и звери (дорожка, земля), <b>оранжевые</b> — где бывает только шум (листва, небо, окно). 4) Нажмите «Сохранить».</div>
    <div class="kpis">
      ${kpi(fdays(e.span_days), "⏱️ длительность", `${fday(e.start)} – ${fday(e.end)}`)}
      ${kpi(int(e.clips), "🎞️ клипов", `дней с записью: ${int(e.active_days)}`)}
      ${kpi(fb(e.bytes), "💾 объём", `${pct(e.bytes, cam.bytes)} камеры`)}
      ${kpi(`${IMPORTANCE[e.importance][0]} ${IMPORTANCE[e.importance][1]}`, "🎯 важность зон", `${pct(e.clips, cam.files)} клипов камеры`, e.importance === "high" ? "bad" : e.importance === "mid" ? "warn" : "dim")}
      ${kpi(int(e.frames), "🖼️ кадров", "по одному в день")}
      ${b ? kpi(f2(b.across), "📐 сходство на границе", simWord(b.across)[0] + `; соседних дней ${f2(b.adj)}`) : kpi("—", "📐 сходство на границе", "первая эпоха: границы в начале нет", "dim")}
    </div>
    <div class="card" id="e-shiftcard"><b>🧭 Ракурс внутри эпохи</b> <span class="muted">— менялся ли вид между соседними кадрами (до 150 кадров, считается по кнопке и запоминается)</span>
      <div class="toolbar"><button data-act="eshiftrun">🔍 Проверить ракурс</button><span id="e-shiftres" class="muted"></span></div></div>
    <div class="hint ${e.importance === "high" ? "bad" : e.importance === "mid" ? "warn" : ""}">${IMPORTANCE[e.importance][0]} <b>Эпоха ${IMPORTANCE[e.importance][1]}:</b> ${int(e.span_days)} дн. (с записью ${int(e.active_days)}), ${int(e.clips)} клипов, ${fb(e.bytes)} — ${pct(e.clips, cam.files)} клипов камеры. ${IMPORTANCE[e.importance][3]}.</div>
    ${e.inherited && e.zones.length ? `<div class="hint warn">🟡 <b>Зоны унаследованы.</b> Эта эпоха начинается там, где в прежней разрезали период, и зоны, название и роль скопированы оттуда (камеру могли чуть сдвинуть). Выберите внизу кадры <b>из начала, середины и конца</b> этой эпохи, сдвиньте точки зон (режим «✋ двигать точки») или перерисуйте, затем нажмите «✅ Зоны подходят».
      <div class="toolbar"><button class="primary" data-act="zchecked">✅ Зоны подходят</button><span class="muted">Пока не нажато, эпоха остаётся в списке «🎯 Что уточнить».</span></div></div>` : ""}
    <div class="cols">
      <div class="card">
        <label class="row"><span>🏷️ Название эпохи</span><input type="text" id="e-name" maxlength="80" value="${esc(e.name)}" placeholder="например: двор у ворот, ракурс B"><small>Только для вас; попадает в профиль <span class="mono">profiles/${esc(cam.name)}.toml</span>. Не используйте имена людей, если репозиторием делитесь.</small></label>
        <label class="row"><span>🎭 Роль</span><select id="e-role"><option value="">— не выбрана —</option>${ROLES.map((r) => `<option value="${r.id}" ${e.role === r.id ? "selected" : ""}>${r.emoji} ${r.label}</option>`).join("")}</select><small id="e-roletext"></small></label>
        <label class="row"><span><input type="checkbox" id="e-nocloud" ${e.no_cloud ? "checked" : ""}> 🔒 Не отправлять кадры этой эпохи в облачный ИИ</span><small id="e-cloudtext"></small></label>
        <label class="row" id="e-cloudokrow"><span><input type="checkbox" id="e-cloudok" ${e.cloud_ok ? "checked" : ""}> ☁️ Разрешить облачный ИИ для этой улицы</span><small>Кадры улицы по умолчанию остаются на ПК (там бывают люди). Отметьте, только если вы согласны отправлять маленькие кадры спорных клипов в облако.</small></label>
        <div class="row" id="e-emptyrow" style="display:none"><span>🫥 Облако: только кадры без людей</span><div id="e-empty" class="muted">…</div></div>
        <label class="row"><span>📝 Заметка</span><input type="text" id="e-note" maxlength="500" value="${esc(e.note)}" placeholder="что здесь караулили, что важно помнить"></label>
      </div>
      <div class="card">
        <b>📈 Как эпоха выглядит</b>
        <p class="muted">Кадры вдоль эпохи (по дню). Нажмите на кадр — он станет фоном для рисования зон.</p>
        <div class="thumbs big" id="e-frames">${d.frames.map((f) => `<a data-frame="${f.day}" class="${f.day === EP.frameDay ? "sel" : ""}"><img loading="lazy" src="${frameUrl(cam.id, f.day)}" alt=""><span>${fday(f.day)} ${fclock(f.ts)}${f.ir ? " 🌙" : ""}</span></a>`).join("") || '<span class="muted">кадров нет — запустите этап «Эпохи»</span>'}</div>
      </div>
    </div>
    <h3>🗺️ Зоны на кадре</h3>
    <div class="card al-box" id="zalarm"></div>
    <div class="zones-wrap">
      <div>
        <div class="toolbar ztools">
          <span>Рисую:</span>
          <label class="zk"><input type="radio" name="zkind" value="plausible" checked> <i style="background:${ZONE_KIND.plausible[0]}"></i> ходят люди / звери</label>
          <label class="zk"><input type="radio" name="zkind" value="noise"> <i style="background:${ZONE_KIND.noise[0]}"></i> только шум</label>
          <span class="sep"></span>
          <label class="zk"><input type="radio" name="zmode" value="poly" checked> многоугольник (клики, Enter — замкнуть)</label>
          <label class="zk"><input type="radio" name="zmode" value="rect"> прямоугольник (тянуть мышью)</label>
          <label class="zk" title="Тяните за углы уже нарисованных зон, чтобы подогнать их под кадр"><input type="radio" name="zmode" value="edit"> ✋ двигать точки</label>
        </div>
        <div class="toolbar ztools"><span>Сдвинуть все зоны сразу (шаг 1 %):</span>
          <button data-act="zshift" data-dx="-0.01" data-dy="0" title="Влево">◀</button><button data-act="zshift" data-dx="0.01" data-dy="0" title="Вправо">▶</button><button data-act="zshift" data-dx="0" data-dy="-0.01" title="Вверх">▲</button><button data-act="zshift" data-dx="0" data-dy="0.01" title="Вниз">▼</button>
          <span class="muted">Если камера чуть сдвинулась: выберите кадр этой эпохи, сдвиньте всё, потом подправьте точки.</span></div>
        <div class="toolbar zai"><button data-act="zai" id="zai-btn" title="Один запрос по выбранному кадру: роль, название и зоны. Вы поправите и сохраните">🤖 ИИ предложит роль, название и зоны</button>
          <select id="zai-prov" title="Какая модель смотрит кадр"><option value="auto">авто: облако, если этой эпохе можно</option><option value="gemini">☁️ Gemini (≈ 2 с, доли цента)</option><option value="ollama">💻 Ollama на этом ПК (бесплатно, ≈ 5 мин)</option></select>
          <button data-ai="open" title="Что отправлено в модель и что пришло, время и стоимость">🔍 Что отправлено</button>
          <span class="muted" id="zai-msg">Берётся кадр, выбранный выше. Роль и запреты облака — те, что сохранены для эпохи.</span></div>
        <div id="zai-box"></div>
        <div class="zbox" id="zbox">${EP.frameDay != null ? `<img id="zimg" src="${frameUrl(cam.id, EP.frameDay)}" alt="" draggable="false">` : '<div class="muted" style="padding:40px">Нет кадра для рисования</div>'}<svg id="zsvg" viewBox="0 0 1000 1000" preserveAspectRatio="none"></svg><div id="zdots"></div></div>
        <div class="toolbar"><button data-act="zclose">⭕ Замкнуть</button><button data-act="zundo">↩️ Убрать последнюю точку</button><button data-act="zcancel">✖️ Отменить рисование</button><span class="muted" id="zhelp"></span></div>
      </div>
      <div><b>Нарисованные зоны</b><div id="zlist"></div>
        <p class="muted">Зоны относятся ко всей эпохи (сцена в ней одна). Методика (этапы M2–M3): людей и зверей (YOLO) считаем только в зелёных зонах; в оранжевых движение — шум. Без зон работает вся картинка.</p></div>
    </div>
    ${e.origin === "first" ? "" : `<h3 id="shift">↔️ Начало эпохи: ${fday(e.start)}</h3>
    <div class="card" id="shiftbox"><p class="muted">Кадры вокруг начала. Под каждым — сходство с предыдущим днём: резкий провал показывает, где сцена действительно сменилась. Нажмите на кадр, чтобы эпоха начиналась с этого дня.</p>
      <div class="toolbar"><label>Показать около даты: <input type="date" id="shiftday" value="${isoOf(e.start)}" min="${isoOf(cam.first_day + 1)}" max="${isoOf(cam.last_day)}"></label><button data-act="shiftshow">Показать</button><span class="muted" id="shiftmsg"></span></div>
      <div class="thumbs big" id="shiftframes"></div></div>`}
    <div class="savebar">${gdFlowBtns({ save: "epoch", primary: true })}<button data-act="esave" title="Сохранить и остаться на этой эпохе">💾 Сохранить</button>
      ${e.confirmed || e.origin === "first" ? "" : '<button data-act="esaveconfirm">💾 Сохранить и подтвердить границу</button>'}
      <span id="esaveres" class="muted"></span><span class="muted gd-hint" data-gdhint></span></div>`;
  wireEpochForm();
  zoneRedraw();
  if (e.origin !== "first") { await shiftShow(e.start); if (sub === "shift") $("#shift").scrollIntoView({ behavior: "smooth" }); }
}

function wireEpochForm() {
  const upd = () => {
    const r = roleOf($("#e-role").value), nc = $("#e-nocloud");
    $("#e-roletext").textContent = r.text || "Роль определяет методику чистки (docs/methods.md).";
    const role = $("#e-role").value;
    const emptyRole = role === "room" || role === "nursery";
    const needsOk = ["street", "test", "blocked"].includes(role);
    $("#e-cloudokrow").style.display = needsOk && !nc.checked ? "" : "none";
    // rooms and the nursery: the status of the check and the sheet are shown for the SAVED role (the server decides by what is saved)
    const showEmpty = emptyRole && !nc.checked && EP.e.role === role;
    $("#e-emptyrow").style.display = showEmpty ? "" : "none";
    if (showEmpty && !EP.emptyLoaded) { EP.emptyLoaded = true; emptyBlockLoad(); }
    $("#e-cloudtext").textContent = nc.checked ? "Кадры этой эпохи останутся на этом ПК (локальный ИИ Ollama, если нужен)." : emptyRole ? (EP.e.role === role ? "В облако уходят только кадры без людей: сначала проверка на этом ПК, потом листок, где вы подтверждаете. Кадры клипов по движению не уходят никогда." : "Сохраните эпоху с этой ролью: тогда можно проверить кадры на людей.") : needsOk && !$("#e-cloudok").checked ? "Улица: в облако только с отдельного разрешения ниже; без него — только Ollama." : "Спорные кадры могут уйти в облачный ИИ (Настройки → ИИ) в пределах бюджета.";
  };
  $("#e-cloudok").addEventListener("change", () => { upd(); EP.dirty = true; });
  $("#e-role").addEventListener("change", () => { upd(); EP.dirty = true; });
  $("#e-nocloud").addEventListener("change", () => { upd(); EP.dirty = true; });
  ["e-name", "e-note"].forEach((id) => $("#" + id).addEventListener("input", () => (EP.dirty = true)));
  upd();
  document.querySelectorAll("[name=zkind]").forEach((r) => r.addEventListener("change", () => (EP.kind = r.value)));
  document.querySelectorAll("[name=zmode]").forEach((r) => r.addEventListener("change", () => { EP.mode = r.value; EP.draft = []; zoneRedraw(); }));
  const box = $("#zbox");
  if (!box) return;
  const rel = (ev) => { const r = box.getBoundingClientRect(); return [Math.max(0, Math.min(1, (ev.clientX - r.left) / r.width)), Math.max(0, Math.min(1, (ev.clientY - r.top) / r.height))]; };
  let dragStart = null;
  // "move points": the nearest corner of any zone (within 3.5 % of the frame) follows the mouse
  let vertex = null;
  const nearest = (p) => { let best = null, bd = 0.035; EP.zones.forEach((z, zi) => z.points.forEach((q, pi) => { const d = Math.hypot(q[0] - p[0], q[1] - p[1]); if (d < bd) { bd = d; best = [zi, pi]; } })); return best; };
  box.addEventListener("mousedown", (ev) => {
    if (ev.button !== 0) return;
    if (EP.mode === "edit") { vertex = nearest(rel(ev)); if (vertex) ev.preventDefault(); return; }
    if (EP.mode !== "rect") return;
    ev.preventDefault(); dragStart = rel(ev); EP.draft = [dragStart, dragStart, dragStart, dragStart]; zoneRedraw();
  });
  box.addEventListener("mousemove", (ev) => {
    if (EP.mode === "edit" && vertex) { const p = rel(ev); EP.zones[vertex[0]].points[vertex[1]] = [Math.round(p[0] * 10000) / 10000, Math.round(p[1] * 10000) / 10000]; EP.dirty = true; zoneRedraw(); return; }
    if (EP.mode === "rect" && dragStart) { const p = rel(ev); EP.draft = [dragStart, [p[0], dragStart[1]], p, [dragStart[0], p[1]]]; zoneRedraw(); }
  });
  window.addEventListener("mouseup", () => {
    if (vertex) { vertex = null; return; }
    if (!dragStart) return;
    const [a, , c] = EP.draft; dragStart = null;
    if (Math.abs(c[0] - a[0]) > 0.01 && Math.abs(c[1] - a[1]) > 0.01) zoneAdd(); else EP.draft = [];
    zoneRedraw();
  });
  box.addEventListener("click", (ev) => {
    if (EP.mode !== "poly" || ev.button !== 0) return;
    const p = rel(ev), d = EP.draft;
    if (d.length >= 3 && Math.hypot(p[0] - d[0][0], p[1] - d[0][1]) < 0.025) { zoneAdd(); } else d.push(p);
    zoneRedraw();
  });
}

function zoneAdd() {
  if (EP.draft.length < 3) return;
  EP.zones.push({ kind: EP.kind, points: EP.draft.map(([x, y]) => [Math.round(x * 10000) / 10000, Math.round(y * 10000) / 10000]) });
  EP.draft = []; EP.dirty = true;
}

function zoneRedraw() {
  const svg = $("#zsvg");
  if (!svg) return;
  const poly = (pts, color, dashed) => `<polygon points="${pts.map((p) => `${p[0] * 1000},${p[1] * 1000}`).join(" ")}" fill="${color}" fill-opacity="${dashed ? 0.12 : 0.28}" stroke="${color}" stroke-width="2" vector-effect="non-scaling-stroke" ${dashed ? 'stroke-dasharray="6 4"' : ""}/>`;
  const prop = EP.proposal ? EP.proposal.zones.map((z) => poly(z.points, ZONE_KIND[z.kind][0], true)).join("") : "";
  zaiBox();
  alPaint($("#zalarm"), EP.id, EP.zones, EP.e.zones);
  svg.innerHTML = EP.zones.map((z) => poly(z.points, ZONE_KIND[z.kind][0], false)).join("") + prop + (EP.draft.length ? (EP.mode === "rect" ? poly(EP.draft, ZONE_KIND[EP.kind][0], true) : `<polyline points="${EP.draft.map((p) => `${p[0] * 1000},${p[1] * 1000}`).join(" ")}" fill="none" stroke="${ZONE_KIND[EP.kind][0]}" stroke-width="2" vector-effect="non-scaling-stroke" stroke-dasharray="6 4"/>`) : "");
  $("#zdots").innerHTML = EP.mode === "poly" ? EP.draft.map((p, i) => `<i class="dot ${i === 0 ? "first" : ""}" style="left:${p[0] * 100}%;top:${p[1] * 100}%;background:${ZONE_KIND[EP.kind][0]}"></i>`).join("")
    : EP.mode === "edit" ? EP.zones.map((z) => z.points.map((p) => `<i class="dot" style="left:${p[0] * 100}%;top:${p[1] * 100}%;background:${ZONE_KIND[z.kind][0]}"></i>`).join("")).join("") : "";
  $("#zlist").innerHTML = EP.zones.length ? EP.zones.map((z, i) => `<div class="zitem"><i style="background:${ZONE_KIND[z.kind][0]}"></i><span>${ZONE_KIND[z.kind][1]} <small class="muted">(${z.points.length} точек)</small></span><button data-act="zkind" data-i="${i}" title="Сменить вид зоны">⇄</button><button data-act="zdel" data-i="${i}" title="Удалить зону">🗑</button></div>`).join("") + `<button data-act="zclear">🧹 Удалить все зоны</button>` : '<p class="muted">Зон пока нет.</p>';
  $("#zhelp").textContent = EP.mode === "edit" ? (EP.zones.length ? "тяните за точки (углы) зон; «Сохранить» запомнит" : "зон ещё нет") : EP.mode === "poly" ? (EP.draft.length ? `точек: ${EP.draft.length}${EP.draft.length >= 3 ? " — Enter или клик у первой точки замкнёт" : ""}` : "кликайте по углам области") : "зажмите кнопку мыши и тяните";
}

// ---- AI proposal of zones: shown dashed over the frame, nothing is saved until the user accepts and saves
const SRC_DRAFT = { claude: "Claude по кадрам эпохи", gemini: "Gemini", ollama: "Ollama" };
function zaiBox() {
  const box = $("#zai-box");
  if (!box) return;
  const p = EP.proposal;
  if (!p) { box.innerHTML = ""; return; }
  const secs = (p.ms / 1000).toFixed(p.ms < 10000 ? 1 : 0);
  // role and name are only proposals: they fill empty fields, never overwrite what you typed or chose
  const curRole = $("#e-role").value, curName = $("#e-name").value.trim();
  const aiRole = p.role ? roleOf(p.role) : null;
  const meta = [aiRole ? `🎭 роль: <b>${aiRole.emoji} ${esc(aiRole.label)}</b>${curRole && curRole !== p.role ? ` <span class="muted">(у вас: ${esc(roleOf(curRole).label)}, останется)</span>` : ""}` : "", p.name ? `🏷️ название: <b>${esc(p.name)}</b>${curName && curName !== p.name ? ' <span class="muted">(у вас уже есть, останется)</span>' : ""}` : ""].filter(Boolean).join(" · ");
  const head = p.draft
    ? `🤖 <b>Черновик, не проверен</b> (${esc(SRC_DRAFT[p.provider] || p.provider)}): ${p.zones.length ? `зон — ${p.zones.length}, на кадре пунктиром. ` : ""}${p.note ? `<i>${esc(p.note)}</i>` : ""}`
    : `🤖 <b>Предложение ИИ</b> (${p.provider === "gemini" ? "☁️" : "💻"} ${esc(p.model)}${p.model_seen && p.model_seen !== p.model ? ` ⚠️ сервер ответил: ${esc(p.model_seen)}` : ""}, ${secs} с${p.cost_eur ? `, ${(p.cost_eur * 100).toFixed(3)} цента €` : ""}): 🟩 клеток для ходьбы — ${p.walk_cells}, 🟧 шума — ${p.noise_cells} из ${p.cells}. На кадре — пунктиром.`;
  box.innerHTML = `<div class="hint">${head}${meta ? `<br>${meta}` : ""}<br>ИИ ошибается: примите и поправьте (удалить, сменить вид ⇄, дорисовать), потом «Сохранить».${p.why_not_cloud ? `<br><span class="muted">☁️ облако не использовано: ${esc(p.why_not_cloud)}</span>` : ""}
    <div class="toolbar"><button data-act="zaiaccept">✅ Принять${EP.zones.length ? " (заменить мои зоны)" : ""}</button>${EP.zones.length ? '<button data-act="zaiadd">➕ Добавить к моим</button>' : ""}<button data-act="zaino">✖️ Отклонить</button></div></div>`;
}

function zaiFill() {
  const p = EP.proposal, role = $("#e-role"), name = $("#e-name");
  if (p.role && !role.value) { role.value = p.role; role.dispatchEvent(new Event("change")); }
  if (p.name && !name.value.trim()) { name.value = p.name; EP.dirty = true; }
}

async function emptyBlockLoad() {
  const box = $("#e-empty");
  if (!box) return;
  try { box.innerHTML = emptyBlockHtml(await api("/api/empty/" + EP.id)); } catch (er) { box.textContent = "❌ " + er.message; }
}

async function zoneAsk() {
  if (EP.frameDay == null) return alert("Нет кадра: запустите этап «Эпохи»");
  const btn = $("#zai-btn"), msg = $("#zai-msg");
  const prov = $("#zai-prov").value;
  // a room or the nursery may ask the cloud only about frames that were checked for people and confirmed on the sheet
  if (prov === "gemini" && EP.e.cloud_policy === "empty_only") {
    const ok = await emptySheet([EP.id], "в Gemini", { [EP.id]: epName(EP.e) });
    if (!ok || !ok.has(EP.id)) return;
  }
  btn.disabled = true; EP.proposal = null; zoneRedraw();
  const t0 = Date.now();
  // who is really asked and the usual time come from the journal of questions (the server chooses the model)
  let who = "", usual = "";
  api("/api/ailog?limit=1").then((h) => { const p = prov === "auto" ? null : prov; const t = h.typical_ms[p || "ollama"]; if (p && t) usual = `, обычно ≈ ${(t / 1000).toFixed(t < 10000 ? 1 : 0)} с`; }).catch(() => {});
  const poll = setInterval(async () => {
    try { const q = await api("/api/ailog/last"); if (q.state === "sending" && q.at >= Math.floor(t0 / 1000) - 2) { who = `${q.provider === "gemini" ? "☁️" : "💻"} ${q.model}`; const t = (await api("/api/ailog?limit=1")).typical_ms[q.provider]; usual = t ? `, обычно ≈ ${(t / 1000).toFixed(t < 10000 ? 1 : 0)} с` : ""; } } catch (e) { /* the journal is only a hint */ }
  }, 2000);
  const tick = setInterval(() => (msg.textContent = `⏳ ${who || "ИИ"} смотрит кадр… прошло ${Math.round((Date.now() - t0) / 1000)} с${usual}`), 500);
  try {
    EP.proposal = await api(`/api/epoch/${EP.id}/zones/suggest`, { day: EP.frameDay, provider: prov });
    msg.textContent = EP.proposal.zones.length ? "✅ готово: предложение на кадре пунктиром" : "ИИ не нашёл, что разметить";
  } catch (err) { msg.textContent = "❌ " + err.message; }
  finally { clearInterval(tick); clearInterval(poll); btn.disabled = false; zoneRedraw(); }
}

async function shiftShow(day) {
  const box = $("#shiftframes");
  if (!box) return;
  const r = await api(`/api/epochs/camera/${encodeURIComponent(EP.cam)}/around?day=${day}&n=5`);
  const min = Math.min(...r.days.filter((d) => d.adj != null).map((d) => d.adj), 1);
  box.innerHTML = r.days.map((f) => `<a data-shift="${f.day}" class="${f.day === EP.e.start ? "sel" : ""}"><img loading="lazy" src="${frameUrl(EP.camId, f.day)}" alt=""><span>${fday(f.day)} ${fclock(f.ts)}${f.ir ? " 🌙" : ""}<br>${f.adj != null ? `<b class="${f.adj === min && f.adj < 0.7 ? "low" : ""}">сходство с предыдущим: ${f2(f.adj)}</b>` : ""}</span></a>`).join("") || '<span class="muted">кадров нет</span>';
  $("#shiftmsg").textContent = "Рамка — текущее начало эпохи. Красное число — самый сильный провал сходства.";
}

async function saveEpoch(confirmToo) {
  const e = EP.e, ro = $("#e-role").value;
  const res = $("#esaveres");
  try {
    await api("/api/epoch/" + EP.id, { name: $("#e-name").value, role: ro, note: $("#e-note").value, no_cloud: $("#e-nocloud").checked, cloud_ok: $("#e-cloudok").checked, zones: EP.zones, draft_applied: !!EP.draftApplied });
    EP.draftApplied = false;
    if (confirmToo) await api(`/api/epoch/${EP.id}/confirm`, {});
    EP.dirty = false;
    e.zones = JSON.parse(JSON.stringify(EP.zones)); // the "before" of the alarm share is what is stored now
    zoneRedraw();
    res.textContent = "✅ сохранено, профиль записан в profiles/";
    if (confirmToo) await render();
    gdRefresh();
    return true;
  } catch (err) { res.textContent = "❌ " + err.message; return false; }
}

async function saveSettings() {
  await api("/api/settings", { root: $("#s-root").value, workers: Number($("#s-workers").value), prevent_sleep: $("#s-sleep").checked, open_browser: $("#s-open").checked, purge_after_days: Number($("#s-purge").value), ffmpeg: $("#s-ffmpeg").value, cleanup_mode: $("#s-mode").value, auto_purge: $("#s-autopurge").checked, detect_model: $("#s-detect").value });
  $("#saveres").textContent = "✅ сохранено";
  return true;
}

function renderStagesEpochs(first) {
  const box = $("#epbox");
  if (!box) return;
  const st = EJOB, running = st && st.running;
  if (!running && (first || box.dataset.mode !== "pick")) {
    box.dataset.mode = "pick";
    const d = EPV;
    const todo = d.cameras.reduce((a, c) => a + c.todo, 0);
    const sel = epSel || (epSel = new Set(d.cameras.filter((c) => c.todo > 0).map((c) => c.name)));
    const secs = (n) => (n * d.frame_secs) / Math.max(OV.workers, 1);
    const done = !running && st && st.finished && st.notes && st.notes.length;
    box.innerHTML = `
      ${done ? `<div class="hint ok">✅ Прошлый запуск закончен ${ftime(st.finished)}. ${st.notes.map((n) => esc(n)).join("; ")}. <a href="#/epochs">📍 Открыть эпохи</a></div>` : ""}
      ${st && st.error ? `<div class="hint bad">❌ ${esc(st.error)}</div>` : ""}
      ${d.ffmpeg.ok ? `<p class="muted">🎞️ ${esc(d.ffmpeg.version)}</p>` : `<div class="hint bad">❌ ${esc(d.ffmpeg.error)}. Установите ffmpeg (winget install Gyan.FFmpeg) или укажите путь в <a href="#/settings">Настройках</a>.</div>`}
      <p>Программа берёт <b>по одному кадру в день</b> (из клипа ближе всего к 13:00), сжимает его до карты «краёв» 64×36 и кэширует маленькую картинку в <span class="mono">cache/</span>. Шара только читается. Можно остановить и продолжить: каждый кадр сохраняется сразу.</p>
      <table><tr><th></th><th>Камера</th><th class="n">Дней с записью</th><th class="n">Кадров готово</th><th class="n">Без кадра</th><th class="n">Осталось</th><th class="n">Время (прогноз)</th></tr>
      ${d.cameras.map((c) => `<tr><td><input type="checkbox" data-epcam="${esc(c.name)}" ${sel.has(c.name) ? "checked" : ""} ${c.todo ? "" : ""}></td><td>${esc(c.name)}</td><td class="n">${int(c.days)}</td><td class="n">${int(c.frames_ok)}</td><td class="n">${c.frames_failed ? `<span class="badge warn">${int(c.frames_failed)}</span>` : 0}</td><td class="n">${int(c.todo)}</td><td class="n">${c.todo ? "≈ " + fdur(secs(c.todo)) : "✅"}</td></tr>`).join("")}</table>
      <div class="toolbar"><button class="primary" data-act="epstart" ${d.ffmpeg.ok ? "" : "disabled"}>▶️ Запустить этап «Эпохи»</button><button data-act="epselall">выбрать все</button><button data-act="epselnone">снять все</button>
        <label><input type="checkbox" id="epretry"> повторить дни, где кадр не вышел</label></div>
      <p class="muted">Всего осталось: <b id="epselinfo"></b>. Потоков: ${OV.workers} (меняется в ⚙️ Настройках); приоритет процесса ниже обычного, при обрыве шары программа ждёт и продолжает. Время по замеру прошлых запусков: ${nf(d.frame_secs, 2)} с на кадр на поток.</p>`;
    epSelInfo();
    return;
  }
  if (running) {
    box.dataset.mode = "run";
    const el = Math.max(1, Date.now() / 1000 - st.started), rate = st.done / el, left = st.todo - st.done;
    box.innerHTML = `
      ${st.share_waiting ? `<div class="hint warn">⏳ Шара не отвечает — жду её возвращения (потоков в ожидании: ${st.share_waiting}). Ничего не потеряно: работа продолжится сама.</div>` : ""}
      <p>⏳ Идёт этап «Эпохи» · прошло ${fdur(el)} · кадров <b>${int(st.done)}</b> из ${int(st.todo)} (${pct(st.done, st.todo)}) · ${nf(rate * 60, 0)} кадров/мин · осталось ≈ ${rate > 0 ? fdur(left / rate) : "…"}${st.failed ? ` · без кадра: ${int(st.failed)}` : ""}</p>
      <div class="meter" style="height:10px"><i style="width:${st.todo ? (100 * st.done) / st.todo : 0}%"></i></div>
      <table><tr><th>Камера</th><th>Состояние</th><th class="n">Дней</th><th>Ход</th><th class="n">Новых кадров</th><th class="n">Без кадра</th><th>Последняя ошибка</th></tr>
      ${st.cameras.map((c) => `<tr><td>${esc(c.name)}</td><td>${badge(c.state === "working" ? "scanning" : c.state)}</td><td class="n">${int(c.done)} / ${int(c.total)}</td><td style="min-width:120px"><div class="meter"><i style="width:${c.total ? (100 * c.done) / c.total : 0}%"></i></div></td><td class="n">${int(c.ok_new)}</td><td class="n">${c.failed_new ? `<span class="badge warn">${int(c.failed_new)}</span>` : 0}</td><td class="muted" style="max-width:340px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap" title="${esc(c.message)}">${esc(c.message)}</td></tr>`).join("")}</table>`;
  }
}
let epSel = null, EPV = null, EJOB = null;
function epSelInfo() {
  const el = $("#epselinfo");
  if (!el || !EPV) return;
  const picked = EPV.cameras.filter((c) => epSel.has(c.name)), todo = picked.reduce((a, c) => a + c.todo, 0);
  el.textContent = `${int(todo)} кадров ≈ ${fdur((todo * EPV.frame_secs) / Math.max(OV.workers, 1))} (камер выбрано: ${picked.length})`;
}

async function rerender() {
  const y = window.scrollY;
  await render();
  window.scrollTo(0, y);
}

// ---------- events ----------
document.addEventListener("click", async (e) => {
  const day = e.target.closest("[data-day]");
  if (day) return showDay(Number(day.dataset.day));
  const go = e.target.closest("[data-go]");
  if (go) { location.hash = go.dataset.go; return; }
  const fr = e.target.closest("[data-frame]");
  if (fr && EP) {
    EP.frameDay = Number(fr.dataset.frame);
    document.querySelectorAll("#e-frames a").forEach((a) => a.classList.toggle("sel", a === fr));
    const img = $("#zimg"); if (img) img.src = frameUrl(EP.camId, EP.frameDay);
    return;
  }
  const sh = e.target.closest("[data-shift]");
  if (sh && EP) {
    const day = Number(sh.dataset.shift);
    if (day === EP.e.start) return;
    if (!confirm(`Начать эпоху с ${fday(day)}? (сейчас она начинается ${fday(EP.e.start)})`)) return;
    try { await api(`/api/epoch/${EP.id}/move`, { day }); toast("✅ граница сдвинута"); await rerender(); } catch (err) { alert(err.message); }
    return;
  }
  const curve = e.target.closest("#curve");
  if (curve && TL) {
    const r = curve.getBoundingClientRect(), n = TL.curve.length, i = Math.round(((((e.clientX - r.left) / r.width) * 960 - 34) / (960 - 38)) * (n - 1));
    const p = TL.curve[Math.max(0, Math.min(n - 1, i))], inp = $("#addday");
    if (p && inp) { inp.value = isoOf(p[0]); toast(`Дата для новой границы: ${fday(p[0])} (сходство окон ${f2(p[1])})`); }
    return;
  }
  const b = e.target.closest("[data-act]");
  if (!b) return;
  try {
    switch (b.dataset.act) {
      case "epstart": {
        const cams = [...document.querySelectorAll("[data-epcam]")].filter((c) => c.checked).map((c) => c.dataset.epcam);
        if (!cams.length) return alert("Выберите хотя бы одну камеру");
        await api("/api/epochs/start", { cameras: cams, retry_failed: $("#epretry").checked });
        lastRunning = true; await poll(); break;
      }
      case "epstop": await api("/api/epochs/stop", {}); await poll(); break;
      case "epselall": epSel = new Set(EPV.cameras.map((c) => c.name)); document.querySelectorAll("[data-epcam]").forEach((c) => (c.checked = true)); epSelInfo(); break;
      case "epselnone": epSel = new Set(); document.querySelectorAll("[data-epcam]").forEach((c) => (c.checked = false)); epSelInfo(); break;
      case "exportall": { const r = await api("/api/epochs/export", {}); $("#exportres").textContent = `✅ записано файлов: ${r.files} в ${r.dir}/`; break; }
      case "zshift": {
        const dx = Number(b.dataset.dx), dy = Number(b.dataset.dy), c = (v) => Math.round(Math.max(0, Math.min(1, v)) * 10000) / 10000;
        EP.zones.forEach((z) => (z.points = z.points.map(([x, y]) => [c(x + dx), c(y + dy)])));
        EP.dirty = true; zoneRedraw(); break;
      }
      case "zchecked": {
        if (EP.dirty && !(await saveEpoch(false))) return;
        await api(`/api/epoch/${EP.id}/zones_checked`, {}); toast("✅ зоны отмечены как проверенные"); await rerender(); break;
      }
      case "eempcheck": {
        const out = $("#e-empmsg"); out.textContent = "⏳ проверяю кадры на людей (до пары минут)…"; b.disabled = true;
        try { $("#e-empty").innerHTML = emptyBlockHtml(await api(`/api/empty/${EP.id}/check`, {})); } catch (er) { out.textContent = "❌ " + er.message; b.disabled = false; }
        break;
      }
      case "eempsheet": {
        const ok = await emptySheet([EP.id], "в облако", { [EP.id]: epName(EP.e) });
        if (ok && ok.size) toast("✅ Кадры подтверждены на час");
        await emptyBlockLoad();
        break;
      }
      case "eshiftrun": {
        const out = $("#e-shiftres"); out.textContent = "⏳ считаю…"; b.disabled = true;
        try {
          const r = await api(`/api/epoch/${EP.id}/shift`, {});
          const big = r.biggest.map((x) => `${fday(x.day_b)}: ${nf(x.pct, 1)} %${x.rot ? `, ${nf(x.rot, 1)}°` : ""}`).join("; ");
          out.innerHTML = r.steps < 2 ? "мало кадров для сравнения" : `шагов ${int(r.steps)}: без сдвига ${int(r.same)}, лёгкий сдвиг ${int(r.nudge)}, ракурс менялся ${int(r.moved)}, не сопоставлено ${int(r.lost)}${big ? `. Самые заметные: ${esc(big)}` : ""} ${r.moved ? "⚠️ зоны, нарисованные на одном кадре, подойдут не ко всей эпохе" : r.nudge >= 6 ? "⚠️ мелкие подёргивания: проверьте зоны" : "✅"}`;
        } catch (er) { out.textContent = "❌ " + er.message; }
        b.disabled = false; break;
      }
      case "econfirm": await api(`/api/epoch/${b.dataset.id}/confirm`, {}); toast("✅ граница подтверждена"); await rerender(); break;
      case "emerge":
        if (!confirm(`Убрать границу ${fday(Number(b.dataset.start))}? Эпоха сольётся с предыдущей.${b.dataset.touched === "1" ? "\n\n⚠️ У этой эпохи есть название, роль или зоны — они пропадут." : ""}`)) return;
        await api(`/api/epoch/${b.dataset.id}/merge`, {}); toast("🔗 граница убрана"); await rerender(); break;
      case "suggest": {
        const r = await api(`/api/epochs/camera/${encodeURIComponent(b.dataset.cam)}/suggest`, { sens: Number($("#sens").value) });
        toast(`🔄 добавлено границ: ${r.added}, заменено прежних предложений: ${r.removed}`); await rerender(); break;
      }
      case "trim": {
        const keep = Number($("#trimkeep").value);
        if (!(keep >= 1)) return alert("Укажите число эпох (от 1)");
        if (!confirm(`Оставить не более ${keep} эпох? Самые слабые предложенные границы будут убраны (эпохи сольются с предыдущими) и больше не предлагаются. Подтверждённые, названные, размеченные и поставленные вами не тронутся.`)) return;
        const r = await api(`/api/epochs/camera/${encodeURIComponent(b.dataset.cam)}/trim`, { keep });
        toast(r.removed ? `✂️ убрано границ: ${r.removed}` : "✂️ нечего убирать: остальные эпохи защищены"); await rerender(); break;
      }
      case "bulkrole": {
        const role = $("#bulkrole").value;
        if (!role) return alert("Выберите роль");
        const todo = TL.epochs.filter((e) => !e.role);
        if (!todo.length) return toast("У всех эпох уже есть роль");
        if (!confirm(`Назначить роль «${roleOf(role).label}» ${todo.length} эпохам без роли?`)) return;
        for (const e of todo) await api("/api/epoch/" + e.id, { role });
        toast(`🎭 роль назначена: ${todo.length}`); await rerender(); break;
      }
      case "addsplit": {
        const day = dayOfIso($("#addday").value);
        if (day == null) return alert("Выберите дату");
        const r = await api(`/api/epochs/camera/${encodeURIComponent(b.dataset.cam)}/split`, { day });
        location.hash = `#/epoch/${r.id}`; break;
      }
      case "esave": await saveEpoch(false); break;
      case "esaveconfirm": await saveEpoch(true); break;
      case "shiftshow": { const day = dayOfIso($("#shiftday").value); if (day != null) await shiftShow(day); break; }
      case "zclose": zoneAdd(); zoneRedraw(); break;
      case "zundo": EP.draft.pop(); zoneRedraw(); break;
      case "zcancel": EP.draft = []; zoneRedraw(); break;
      case "zdel": EP.zones.splice(Number(b.dataset.i), 1); EP.dirty = true; zoneRedraw(); break;
      case "zkind": { const z = EP.zones[Number(b.dataset.i)]; z.kind = z.kind === "plausible" ? "noise" : "plausible"; EP.dirty = true; zoneRedraw(); break; }
      case "zai": await zoneAsk(); break;
      case "zaiaccept": if (EP.proposal) { if (EP.proposal.draft) EP.draftApplied = true; zaiFill(); EP.zones = EP.proposal.zones.map((z) => ({ kind: z.kind, points: z.points })); EP.proposal = null; EP.dirty = true; zoneRedraw(); } break;
      case "zaiadd": if (EP.proposal) { if (EP.proposal.draft) EP.draftApplied = true; zaiFill(); EP.zones.push(...EP.proposal.zones.map((z) => ({ kind: z.kind, points: z.points }))); EP.proposal = null; EP.dirty = true; zoneRedraw(); } break;
      case "zaino": {
        if (EP.proposal && EP.proposal.draft) {
          if (!confirm("Удалить черновик ИИ для этой эпохи? Он больше не вернётся.")) break;
          await api(`/api/epoch/${EP.id}/draft/clear`, {});
        }
        EP.proposal = null; zoneRedraw(); break;
      }
      case "zclear": if (confirm("Удалить все зоны этой эпохи?")) { EP.zones = []; EP.dirty = true; zoneRedraw(); } break;
      case "start": {
        const cams = [...document.querySelectorAll("[data-cam]")].filter((c) => c.checked).map((c) => c.dataset.cam);
        if (!cams.length) return alert("Выберите хотя бы одну камеру");
        await api("/api/index/start", { cameras: cams });
        lastRunning = true; await poll(); break;
      }
      case "stop": await api("/api/index/stop", {}); await poll(); break;
      case "selall": document.querySelectorAll("[data-cam]").forEach((c) => (c.checked = true)); idxSel = new Set([...document.querySelectorAll("[data-cam]")].map((c) => c.dataset.cam)); $("#selcount").textContent = idxSel.size; break;
      case "selnone": document.querySelectorAll("[data-cam]").forEach((c) => (c.checked = false)); idxSel = new Set(); $("#selcount").textContent = 0; break;
      case "guidedone": await api("/api/guide-done", {}); location.hash = "#/"; break;
      case "checkroot": {
        const r = await api("/api/check-root?path=" + encodeURIComponent($("#s-root").value));
        $("#rootres").innerHTML = r.ok ? `✅ доступно, камер: ${r.cameras.length} (${r.cameras.slice(0, 6).map(esc).join(", ")}${r.cameras.length > 6 ? "…" : ""})` : `❌ ${esc(r.error)}`;
        break;
      }
      case "savesettings": await saveSettings(); gdRefresh(); break;
    }
  } catch (err) { alert(err.message); }
});
document.addEventListener("change", (e) => {
  const ep = e.target.closest("[data-epcam]");
  if (ep) {
    epSel = new Set([...document.querySelectorAll("[data-epcam]")].filter((x) => x.checked).map((x) => x.dataset.epcam));
    epSelInfo();
    return;
  }
  const c = e.target.closest("[data-cam]");
  if (!c) return;
  idxSel = new Set([...document.querySelectorAll("[data-cam]")].filter((x) => x.checked).map((x) => x.dataset.cam));
  $("#selcount").textContent = idxSel.size;
});
document.addEventListener("keydown", (e) => {
  if (currentRoute().page !== "epoch" || !EP || e.target.closest("input[type=text], textarea, select")) return;
  if (e.key === "Enter" && EP.draft.length >= 3) { zoneAdd(); zoneRedraw(); }
  if (e.key === "Escape") { EP.draft = []; zoneRedraw(); }
});
// Quick name / role in the epoch ribbon: saved at once.
document.addEventListener("change", async (e) => {
  const qr = e.target.closest("[data-qrole]"), qn = e.target.closest("[data-qname]");
  if (!qr && !qn) return;
  try {
    if (qr) { await api("/api/epoch/" + qr.dataset.qrole, { role: qr.value }); toast(`🎭 ${qr.value ? roleOf(qr.value).label : "роль снята"}`); await rerender(); }
    else { await api("/api/epoch/" + qn.dataset.qname, { name: qn.value }); toast("🏷️ название сохранено"); }
  } catch (err) { alert(err.message); }
});

// ---------- picture zoom: a 🔍 on every picture of a screen, a big view with ← → and Esc ----------
// Frames of the epochs stage open in full size (made from the clip on demand); other pictures are enlarged as they are.
let LB = null;
function lbSrc(img) {
  const m = img.getAttribute("src").match(/^\/api\/frame\/\d+\/\d+$/);
  return m ? img.getAttribute("src") + "?big=1" : img.getAttribute("src");
}
function lbCaption(img) {
  const holder = img.closest("figure, a, .shot, .pair") || img.parentElement;
  const cap = holder && holder.querySelector("figcaption, span");
  return (img.title || (cap && cap.innerText) || img.alt || "").trim();
}
function lbShow(i) {
  const img = LB.list[i];
  if (!img) return;
  LB.i = i;
  const big = LB.el.querySelector("img"), note = LB.el.querySelector(".lb-cap");
  note.textContent = "⏳ " + lbCaption(img);
  big.onload = () => { note.textContent = `${lbCaption(img)}${LB.list.length > 1 ? `  ·  ${i + 1} / ${LB.list.length}` : ""}  ·  ${big.naturalWidth}×${big.naturalHeight}`; };
  big.onerror = () => { if (big.dataset.fallback !== "1") { big.dataset.fallback = "1"; big.src = img.getAttribute("src"); } else note.textContent = "❌ кадр не получен"; };
  big.dataset.fallback = "0";
  big.src = lbSrc(img);
}
function lbOpen(img) {
  const group = img.closest(".thumbs, .bframes, .clips, .pair, .ribbon");
  const list = group ? [...group.querySelectorAll("img")].filter((x) => !x.closest(".zbox")) : [img];
  const el = document.createElement("div");
  el.id = "lightbox";
  el.innerHTML = '<button class="lb-x" title="Закрыть (Esc)">✕</button><button class="lb-nav lb-prev" title="← предыдущий">‹</button><img alt=""><button class="lb-nav lb-next" title="→ следующий">›</button><div class="lb-cap"></div>';
  document.body.appendChild(el);
  LB = { el, list, i: 0 };
  lbShow(Math.max(0, list.indexOf(img)));
}
function lbClose() { if (LB) { LB.el.remove(); LB = null; } }
document.addEventListener("mouseover", (e) => {
  const img = e.target;
  if (!(img instanceof HTMLImageElement) || !img.closest("#view") || img.closest(".zbox") || img.id === "lightbox" || !img.getAttribute("src")) return;
  const p = img.parentElement;
  if (!p || p.querySelector(":scope > .zoom-btn")) return;
  if (getComputedStyle(p).position === "static") p.style.position = "relative";
  const b = document.createElement("button");
  b.className = "zoom-btn"; b.type = "button"; b.title = "Увеличить"; b.textContent = "🔍";
  img.after(b);
}, true);
document.addEventListener("click", (e) => {
  const z = e.target.closest(".zoom-btn");
  if (z) {
    e.preventDefault(); e.stopImmediatePropagation();
    const img = z.parentElement.querySelector(":scope > img");
    if (img) lbOpen(img);
    return;
  }
  if (!LB) return;
  if (e.target.closest(".lb-x") || e.target === LB.el) lbClose();
  else if (e.target.closest(".lb-prev")) lbShow((LB.i - 1 + LB.list.length) % LB.list.length);
  else if (e.target.closest(".lb-next") || e.target.closest("#lightbox > img")) lbShow((LB.i + 1) % LB.list.length);
}, true);
document.addEventListener("keydown", (e) => {
  if (!LB) return;
  if (e.key === "Escape") lbClose();
  else if (e.key === "ArrowLeft") lbShow((LB.i - 1 + LB.list.length) % LB.list.length);
  else if (e.key === "ArrowRight") lbShow((LB.i + 1) % LB.list.length);
  else return;
  e.preventDefault(); e.stopImmediatePropagation();
}, true);

function toast(msg) {
  const t = document.createElement("div");
  t.className = "toast";
  t.textContent = msg;
  document.body.appendChild(t);
  setTimeout(() => t.remove(), 4500);
}
window.addEventListener("beforeunload", (e) => { if (EP && EP.dirty && currentRoute().page === "epoch") e.preventDefault(); });
window.addEventListener("hashchange", () => { if (currentRoute().page !== "epoch") EP = null; render(); });
render();
poll();
