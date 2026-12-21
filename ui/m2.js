"use strict";
// camclean web UI, stages M2 + M3: profile / motion / detector / blocks on the "Этапы" screen, block screen, quarantine screen.
// Loaded before app.js; uses its helpers (api, esc, fb, int, nf, pct, fdur, fdate, ftime, kpi, badge, toast, view, $, roleBadge).

let SJOB = null, AJOB = null, RESUME = null, M2 = null, BLK = null, m2Sel = null, m2Scope = "dense", m2Limit = "", m2Built = null, m2Samples = true;

const KIND_LABEL = { profile: "🎚️ Профиль", motion: "🏃 Движение", detect: "🎯 Люди и звери", escalate: "🤖 ИИ для спорного", apply: "🗑️ Перенос в карантин", restore: "↩️ Возврат из карантина", purge: "🔥 Окончательное удаление", learn: "🧠 Пересчёт после правки методики", chain: "🔗 Всё по порядку", zonescout: "🔭 Разведка зон" };
const BLOCK_KIND = { static: "статика", calm: "без движения вне маски", whole: "вся эпоха", coop: "по дням", trap: "статика", empty: "пустая комната", broken: "битые файлы" };
const RISK_TEXT = { needs_detect: "В части клипов с движением детектор людей и хищников ещё не работал (этап «Люди и звери»): запустите его на экране «Этапы» и пересоберите блоки либо решайте строго по кадрам." };
const BATCH_STATE = { planned: ["в очереди", ""], moving: ["⏳ переносится", "run"], done: ["✅ в карантине", "ok"], dry: ["🧪 сухой прогон", "warn"], restoring: ["⏳ возвращается", "run"], restored: ["↩️ возвращено", ""], purging: ["⏳ удаляется", "run"], purged: ["🔥 удалено", ""] };
const fclk = (ts) => { const d = new Date(ts * 1000); return `${p2(d.getHours())}:${p2(d.getMinutes())}`; };
const period = (t0, t1) => (fdate(t0) === fdate(t1) ? `${ftime(t0)} – ${fclk(t1)}` : `${ftime(t0)} – ${ftime(t1)}`);

async function ensureRoles() {
  if (typeof ROLES !== "undefined" && ROLES.length) return;
  try { ROLES = (await api("/api/epochs")).roles; } catch (e) { /* optional */ }
}

// ---------- job bar and polling (called from app.js) ----------
async function m2Poll() {
  [SJOB, AJOB] = await Promise.all([api("/api/stage/job"), api("/api/apply/job")]);
  if (SJOB.running) RESUME = null;
  else { try { RESUME = await api("/api/stage/resume"); } catch (e) { RESUME = null; } }
}

// Progress of a step as the person counts it: what earlier runs did (before a pause or a restart) plus this run.
const jDone = (j) => (j.done || 0) + (j.before || 0);
const jTodo = (j) => (j.todo || 0) + (j.before || 0);
const jBeforeNote = (j) => (j.before ? `В этом запуске: ${int(j.done)} из ${int(j.todo)}. Раньше уже было сделано: ${int(j.before)}. Готовое не пересчитывается.` : "");

// Where the person goes to watch a running job (the whole bar is a link there).
function jobBarTarget() {
  if (typeof CJOB !== "undefined" && CJOB && CJOB.running) return "#/convert";
  if (typeof MJOB !== "undefined" && MJOB && MJOB.running) return "#/monthly";
  if (SJOB && SJOB.running) return "#/stages";
  if (AJOB && AJOB.running) return "#/quarantine";
  return "#/stages";
}

function m2JobBar() {
  for (const [j, stop] of [[SJOB, "m2stop"], [AJOB, "m2astop"]]) {
    if (!j || !j.running) continue;
    const eta = stop === "m2stop" ? jobEtaHtml(j) : (() => { const el = Math.max(1, Date.now() / 1000 - j.started), rate = j.done / el; return `${nf(rate * 60, 0)}/мин · осталось ≈ ${rate > 0 ? fdur((j.todo - j.done) / rate) : "…"}`; })();
    const pause = stop === "m2stop" ? `<button data-m2="m2pause" data-on="${j.paused ? 0 : 1}" ${j.stopping ? "disabled" : ""}>${j.paused ? "▶️ Продолжить" : "⏸ Пауза"}</button>` : "";
    return `<b>${KIND_LABEL[j.kind] || j.kind}</b>${j.step ? `<span>${esc(j.step)}</span>` : ""}<span title="${esc(jBeforeNote(j))}">${int(jDone(j))} / ${int(jTodo(j))} (${pct(jDone(j), jTodo(j))})${j.share_waiting ? " · ⏳ жду шару" : ""}</span>
      <div class="bar"><i style="width:${jTodo(j) ? (100 * jDone(j)) / jTodo(j) : 0}%"></i></div>
      <span>${eta}</span>${pause}
      <button data-m2="${stop}" ${j.stopping ? "disabled" : ""}>${j.stopping ? "Останавливаю…" : "⏹ Остановить"}</button>`;
  }
  return null;
}

// ---------- Этапы: profile / motion / blocks ----------
function m2Epochs() { return (M2 && M2.epochs) || []; }

// The choice of epochs survives a reload: it is the user's, not the program's.
const M2_SEL_KEY = "camclean.m2sel";
function m2SelLoad(list) {
  try {
    const raw = localStorage.getItem(M2_SEL_KEY);
    if (raw !== null) { const ids = new Set(JSON.parse(raw)); return new Set(list.filter((e) => ids.has(e.id)).map((e) => e.id)); }
  } catch (e) { /* ignore */ }
  return new Set(list.map((e) => e.id));
}
function m2SelSave() { try { localStorage.setItem(M2_SEL_KEY, JSON.stringify([...m2Sel])); } catch (e) { /* ignore */ } }
// Redraws the table and sets the header tick: all / none / some (a dash).
function m2Paint() {
  const box = $("#m2box"); if (!box) return;
  const y = window.scrollY;
  box.innerHTML = m2StageHtml();
  const all = $("#m2all"), n = m2Epochs().length;
  if (all) { all.checked = n > 0 && m2Sel.size >= n; all.indeterminate = m2Sel.size > 0 && m2Sel.size < n; }
  window.scrollTo(0, y);
}
// Epochs with something left to do for the chosen scope.
function m2Unfinished(e) {
  if (!e.needs_analysis) return false;
  const pr = e.profile, mo = e.motion, dt = e.detect;
  return !(pr.has_profile && pr.windows_done >= pr.windows) || (m2Scope === "all" ? mo.pending_all : mo.pending_dense) > 0 || !!(dt && dt.needed && (dt.pending > 0 || (m2Samples && dt.samples_pending > 0)));
}

function m2Forecast(list) {
  const w = Math.max(OV.workers, 1);
  let prof = 0, profSecs = 0, mot = { dense: 0, all: 0 }, readBytes = { dense: 0, all: 0 }, det = 0, detSamples = 0;
  for (const e of list) {
    if (e.detect && e.detect.needed) { det += e.detect.pending; detSamples += e.detect.samples_pending; }
    if (!e.needs_analysis) continue;
    prof += e.profile.sample_left;
    const avg = e.clips ? e.bytes / e.clips : 0;
    mot.dense += e.motion.pending_dense; mot.all += e.motion.pending_all;
    readBytes.dense += e.motion.pending_dense * avg; readBytes.all += e.motion.pending_all * avg;
  }
  profSecs = (prof * M2.profile_secs) / w;
  return { prof, profSecs, mot, motSecs: { dense: (mot.dense * M2.motion_secs) / w, all: (mot.all * M2.motion_secs) / w }, readBytes, det, detSamples };
}

function m2StageHtml() {
  const list = m2Epochs();
  if (!M2.ffmpeg.ok) return `<div class="hint bad">❌ ${esc(M2.ffmpeg.error)}. Установите ffmpeg или укажите путь в <a href="#/settings">Настройках</a>.</div>`;
  if (!list.length) {
    return `<div class="hint warn">📍 Нет ни одной эпохи с ролью (эпох всего: ${int(M2.epochs_total)}). Анализ работает только по эпохам, которым вы выбрали роль на экране <a href="#/epochs">📍 Эпохи</a>: так шумовая маска и методика берутся под конкретный ракурс и задачу камеры.</div>`;
  }
  if (!m2Sel) m2Sel = m2SelLoad(list);
  const pick = list.filter((e) => m2Sel.has(e.id));
  const f = m2Forecast(pick), sc = m2Scope;
  const lim = Number(m2Limit) > 0 ? Number(m2Limit) : 0;
  const rows = list.map((e) => {
    const pr = e.profile, mo = e.motion;
    const profCell = !e.needs_analysis ? '<span class="muted">не нужен</span>' : pr.has_profile && pr.windows_done >= pr.windows ? `✅ окон ${pr.windows_done}/${pr.windows}` : pr.windows_done ? `⏳ окон ${pr.windows_done}/${pr.windows}` : `окон 0/${pr.windows}`;
    const motCell = !e.needs_analysis ? '<span class="muted">не нужно</span>' : `<span title="готово · плохие (не читаются) · устарели">✅ ${int(mo.ok)}${mo.bad ? ` · <span class="badge warn">${int(mo.bad)} ошибок</span>` : ""}${mo.stale ? ` · <span class="badge warn">${int(mo.stale)} устарело</span>` : ""}</span>`;
    const pend = !e.needs_analysis ? "—" : int(sc === "all" ? mo.pending_all : mo.pending_dense);
    const dt = e.detect, V = (dt && dt.verdicts) || {};
    const detCell = !dt || !dt.needed ? '<span class="muted">не нужно</span>' : `<span title="клипов с движением вне маски: проверено детектором / всего">${int(dt.done)} / ${int(dt.gated)}</span>${dt.bad ? ` <span class="badge warn">${int(dt.bad)} ошибок</span>` : ""}${dt.stale ? ` <span class="badge warn">${int(dt.stale)} устарело</span>` : ""}
      <br><small class="muted">${V.person ? `🟠 людей ${int(V.person)} · ` : ""}${V.animal ? `🟡 зверей ${int(V.animal)} · ` : ""}${V.unsure ? `❓ спорных ${int(V.unsure)} · ` : ""}${V.bird ? `⚪ птиц ${int(V.bird)}` : ""}${dt.samples_total ? `<br>пустая комната: образцов ${int(dt.samples_total - dt.samples_pending)} / ${int(dt.samples_total)}` : ""}</small>`;
    return `<tr><td><input type="checkbox" data-m2ep="${e.id}" ${m2Sel.has(e.id) ? "checked" : ""}></td>
      <td><b>${esc(e.camera)}</b><br><small class="muted">${esc(e.name || "эпоха")} · ${fdate(e.start * 86400)} – ${fdate(e.end * 86400)}</small></td>
      <td>${roleBadge(e.role)}${e.zones ? ` <span class="badge" title="Зон, нарисованных на экране эпохи">зон ${e.zones}</span>` : ""}</td>
      <td class="n">${fb(e.bytes)}<br><small class="muted">${int(e.clips)} клипов</small></td>
      <td class="n">${fb(e.dense_bytes)}<br><small class="muted">${int(e.dense_clips)} клипов</small></td>
      <td>${profCell}${e.needs_analysis && pr.has_profile ? `<br><small class="muted">яркость день ${pr.bright_day == null ? "—" : nf(pr.bright_day, 0)} · ночь ${pr.bright_night == null ? "—" : nf(pr.bright_night, 0)}${pr.dur ? ` · клип ≈ ${nf(pr.dur, 0)} с` : ""}</small>` : ""}</td>
      <td>${motCell}</td><td class="n">${pend}</td><td>${detCell}</td></tr>`;
  }).join("");
  const lastNotes = SJOB && !SJOB.running && SJOB.finished ? `<div class="hint ${SJOB.error ? "bad" : "ok"}">${SJOB.error ? "❌ " + esc(SJOB.error) : `✅ Прошлый запуск «${KIND_LABEL[SJOB.kind] || SJOB.kind}» закончен ${ftime(SJOB.finished)}: ${int(SJOB.done)} из ${int(SJOB.todo)}${SJOB.failed ? `, не читаются: ${int(SJOB.failed)}` : ""}.`} ${SJOB.notes.map(esc).join("; ")}</div>` : "";
  const pendN = sc === "all" ? f.mot.all : f.mot.dense;
  const motN = lim ? Math.min(pendN, lim * pick.length) : pendN;
  const motSecs = lim ? (motN * M2.motion_secs) / Math.max(OV.workers, 1) : f.motSecs[sc];
  const motRead = lim && pendN ? (f.readBytes[sc] * motN) / pendN : f.readBytes[sc];
  const dn = f.det + (m2Samples ? f.detSamples : 0), detN = lim ? Math.min(dn, lim * pick.filter((e) => e.detect && e.detect.needed).length) : dn;
  const detSecs = (detN * M2.detect.secs) / Math.max(OV.workers, 1);
  const model = M2.detect.model;
  const modelHint = model.ok ? `🎯 YOLOv8s: <span class="mono">${esc(model.path)}</span> · метод ${esc(M2.detect.method)}` : `<span class="badge bad">❌ нет модели YOLO</span> ${esc(model.error)}`;
  return `${resumeCardHtml(RESUME)}${lastNotes}
    <p class="muted">🎞️ ${esc(M2.ffmpeg.version)} · метод ${esc(M2.method)} · шара только читается; можно остановить и продолжить (результат пишется после каждого клипа).</p>
    <table><tr><th><input type="checkbox" id="m2all" title="Выбрать все эпохи / снять все"></th><th>Камера и эпоха</th><th>Роль</th><th class="n">Весь объём</th><th class="n" title="Часы, где ≥ ${M2.dense_clips} клипов">Плотные часы</th><th>Профиль (маски)</th><th>Движение</th><th class="n">К анализу</th><th title="YOLO на клипах с движением вне маски">Люди и звери</th></tr>${rows}</table>
    <div class="toolbar">
      <label>Охват движения: <select id="m2scope"><option value="dense" ${sc === "dense" ? "selected" : ""}>только плотные часы (≥ ${M2.dense_clips} клипов в час)</option><option value="all" ${sc === "all" ? "selected" : ""}>все клипы эпохи</option></select></label>
      <label title="Пробный запуск: N подряд идущих клипов самого плотного участка эпохи (из них склеиваются блоки). Пусто — без ограничения">пробный запуск, клипов подряд на эпоху: <input type="number" id="m2limit" min="0" style="width:90px" value="${esc(m2Limit)}" placeholder="все"></label>
      <label title="Для детской: по одному тихому клипу на ${M2.detect.sample_step / 60} минут показывается YOLO на трёх кадрах. Если людей нигде нет, пустую комнату можно предложить к удалению целиком (без таймлапса); иначе остаётся таймлапс."><input type="checkbox" id="m2samples" ${m2Samples ? "checked" : ""}> детская: кадры-образцы для «пустой комнаты»</label>
    </div>
    <p class="muted">${modelHint}</p>
    <div class="toolbar">
      <button class="primary" data-m2="profile" ${pick.some((e) => e.needs_analysis) ? "" : "disabled"}>▶️ 1. Профиль эпох</button>
      <button class="primary" data-m2="motion" ${pick.some((e) => e.needs_analysis) ? "" : "disabled"}>▶️ 2. Движение</button>
      <button class="primary" data-m2="detect" ${model.ok && pick.some((e) => e.detect && e.detect.needed) ? "" : "disabled"} title="YOLO на клипах с движением вне маски; нужны профиль и движение">▶️ 3. Люди и звери (YOLO)</button>
      <button class="primary" data-m2="blocks" ${list.length ? "" : "disabled"}>🗂️ 4. Собрать блоки</button>
      <button class="primary" data-m2="chain" ${pick.some((e) => e.needs_analysis) ? "" : "disabled"} title="Профиль → движение → люди и звери → блоки одним запуском, с общей оценкой времени. Паузу и остановку можно нажать в любой момент.">🔗 Всё по порядку</button>
      <button data-m2="seltodo" title="Оставить галочки только у эпох, где ещё что-то не посчитано">☑️ Только недоделанные</button>
    </div>
    <div class="card"><b>⏳ Прогноз для выбранных эпох (${pick.length}), потоков ${OV.workers}, 0 €:</b><br>
      🎚️ профиль: ${f.prof ? `${int(f.prof)} клипов-образцов ≈ ${fdur(f.profSecs)}` : "готово"} ·
      🏃 движение: ${motN ? `${int(motN)} клипов ≈ ${fdur(motSecs)}, прочитать с шары ≈ ${fb(motRead)}` : "готово"}${lim ? ` <span class="muted">(пробный: по ${lim} на эпоху)</span>` : ""} ·
      🎯 люди и звери: ${detN ? `${int(detN)} клипов ≈ ${fdur(detSecs)} (${int(f.det)} с движением${m2Samples && f.detSamples ? ` + ${int(f.detSamples)} образцов детской` : ""}); читается лишь окно у пика движения` : "готово"}<br>
      <small class="muted">Время по замерам прошлых запусков (${nf(M2.profile_secs, 1)} с на образец профиля, ${nf(M2.motion_secs, 1)} с на клип движения, ${nf(M2.detect.secs, 1)} с на клип детектора, на один поток; до первого запуска — оценка). Детектор берёт 3–5 кадров около секунды пика движения; в облако ничего не уходит (YOLO работает на этом ПК). Приоритет процесса ниже обычного; при обрыве шары программа ждёт и продолжает.</small></div>
    <div id="m2built">${m2Built ? m2BuiltHtml(m2Built) : ""}</div>`;
}

function m2UnitsHtml(st) {
  return `<table><tr><th>Эпоха</th><th>Состояние</th><th class="n">Готово</th><th>Ход</th><th class="n">Ошибок</th><th>Сообщение</th></tr>
    ${st.units.map((u) => `<tr><td>${esc(u.name)}</td><td>${badge(u.state === "working" ? "scanning" : u.state)}</td><td class="n">${int(u.done)} / ${int(u.total)}</td><td style="min-width:120px"><div class="meter"><i style="width:${u.total ? (100 * u.done) / u.total : 0}%"></i></div></td><td class="n">${u.bad ? `<span class="badge warn">${int(u.bad)}</span>` : 0}</td><td class="muted" style="max-width:340px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap" title="${esc(u.message)}">${esc(u.message)}</td></tr>`).join("")}</table>`;
}

function m2BuiltHtml(r) {
  const rows = r.epochs.map((e) => `<tr><td>${esc(e.epoch)}</td><td>${e.role ? roleBadge(e.role) : ""}</td><td class="n">${int(e.analysed)}</td><td class="n">${int(e.detected || 0)}</td><td class="n">${int(e.blocks)}</td><td class="n">${fb(e.bytes)}</td><td class="n">${int(e.clips)}</td><td class="n" title="Мусор, но кусками меньше ${fb(r.min_bytes)}: отдельным блоком не предлагается">${fb(e.small_bytes)}</td><td class="muted">${esc(e.note || (e.stale ? `устарело клипов: ${int(e.stale)}` : ""))}</td></tr>`).join("");
  return `<h3>🗂️ Результат сборки блоков</h3>
    <div class="hint ${r.blocks ? "ok" : ""}">${r.blocks ? `✅ Предложено блоков: <b>${int(r.blocks)}</b>, ${int(r.clips)} клипов, <b>${fb(r.bytes)}</b>. Откройте самые тяжёлые ниже или на странице камеры.` : "Блоков для предложения нет: нужно посчитать движение (этапы 1–2) или мусор не набрал минимального размера блока."}</div>
    <table><tr><th>Эпоха</th><th>Роль</th><th class="n">Проанализировано</th><th class="n" title="Клипов, на которые смотрел YOLO">Детектор</th><th class="n">Блоков</th><th class="n">Объём</th><th class="n">Клипов</th><th class="n">Мелкие куски</th><th>Заметка</th></tr>${rows}</table>`;
}

async function renderStagesM2(first) {
  const box = $("#m2box");
  if (!box) return;
  if (SJOB && SJOB.running) {
    box.dataset.mode = "run";
    liveRender(box, SJOB);
    return;
  }
  if (first || box.dataset.mode !== "pick") {
    try { M2 = await api("/api/stage/overview"); } catch (e) { box.innerHTML = `<div class="hint bad">❌ ${esc(e.message)}</div>`; return; }
    await ensureRoles();
    box.dataset.mode = "pick";
    m2Paint();
  }
}

async function m2Top(boxId, camera, limit) {
  const box = document.getElementById(boxId);
  if (!box) return;
  await ensureRoles();
  const q = `/api/blocks?limit=${limit}${camera ? "&camera=" + encodeURIComponent(camera) : ""}`;
  const d = await api(q);
  if (!document.getElementById(boxId)) return;
  box.innerHTML = blocksSection(d, camera);
}

function blocksSection(d, camera) {
  const o = d.open, a = d.approved;
  const head = `<div class="kpis">
    ${kpi(fb(o.bytes), "🗑️ предложено к удалению", `${int(o.blocks)} блоков · ${int(o.clips)} клипов`, o.blocks ? "" : "dim")}
    ${kpi(fb(a.bytes), "✅ одобрено / в карантине", `${int(a.blocks)} блоков · ${int(a.clips)} клипов`, a.blocks ? "" : "dim")}
    ${kpi(fb(d.rejected.bytes), "❌ оставлено вами", `${int(d.rejected.blocks)} блоков`, d.rejected.blocks ? "" : "dim")}</div>`;
  if (!d.blocks.length) return head + `<p class="muted">Блоков к решению нет. Они появятся после этапов «Профиль» → «Движение» → «Блоки» на экране <a href="#/stages">🧭 Этапы</a> (нужны эпохи с ролью).</p>`;
  const max = Math.max(...d.blocks.map((b) => b.bytes), 1);
  return head + `<table><tr><th class="n">Объём</th><th></th>${camera ? "" : "<th>Камера</th>"}<th>Эпоха</th><th>Период</th><th class="n">Клипов</th><th class="n" title="Клипы блока со следом движения вне шумовой маски">С движением</th><th>Причина</th><th></th></tr>
    ${d.blocks.map((b) => `<tr class="click" data-go="#/block/${b.id}"><td class="n"><b>${fb(b.bytes)}</b></td><td style="width:90px"><div class="meter"><i style="width:${(100 * b.bytes) / max}%"></i></div></td>
      ${camera ? "" : `<td>${esc(b.camera)}</td>`}<td>${roleBadge(b.role)}<br><small class="muted">${esc(b.epoch || "")}</small></td>
      <td>${period(b.t0, b.t1)}<br><small class="muted">${fdur(b.dur)}</small></td><td class="n">${int(b.clips)}${b.keep_clips ? `<br><small class="muted">оставить ${int(b.keep_clips)}</small>` : ""}</td>
      <td class="n">${b.moving ? `<span class="badge warn">${int(b.moving)}</span>` : 0}</td>
      <td class="muted reason" title="${esc(b.reason)}">${esc(b.reason.length > 95 ? b.reason.slice(0, 92) + "…" : b.reason)}${b.risk ? ` <span class="badge warn" title="${esc(RISK_TEXT[b.risk] || "")}">⚠️ не проверено на людей</span>` : ""}${b.unsure ? ` <span class="badge warn" title="Клипы, в которых детектор сомневается (зверь неизвестного вида, ночное пятно): они видны на экране блока">❓ спорных ${int(b.unsure)}</span>` : ""}${b.kind === "empty" ? ' <span class="badge ok" title="YOLO проверил кадры-образцы: людей нет">✅ людей нет</span>' : ""}${b.status === "later" ? ' <span class="badge">⏭ позже</span>' : ""}</td>
      <td>Открыть →</td></tr>`).join("")}</table>`;
}

// ---------- block screen ----------
const mapCanvas = (b64) => `<canvas class="mmap" width="32" height="18" data-map="${b64}"></canvas>`;
function drawMaps(root) {
  root.querySelectorAll("canvas[data-map]").forEach((c) => {
    const raw = atob(c.dataset.map), ctx = c.getContext("2d"), img = ctx.createImageData(32, 18);
    for (let i = 0; i < 576 && i < raw.length; i++) {
      const v = raw.charCodeAt(i);
      img.data[i * 4] = 255; img.data[i * 4 + 1] = 40; img.data[i * 4 + 2] = 0; img.data[i * 4 + 3] = Math.min(230, v * 1.6);
    }
    ctx.putImageData(img, 0, 0);
    c.removeAttribute("data-map");
  });
}

const thumbUrl = (cam, c) => `/api/thumb?cam=${cam}&p=${encodeURIComponent(c.p)}&t=${nf(frameAt(c), 1).replace(",", ".")}`;
const prevUrl = (cam, c) => `/api/preview?cam=${cam}&p=${encodeURIComponent(c.p)}`;

function clipCard(cam, c, big) {
  const m = c.m == null ? "не проанализирован" : `движение вне маски ${nf(c.m * 100, 1)} % кадра${c.blob != null ? `, пятно ${nf(c.blob * 100, 1)} %` : ""}`;
  const dk = detKind(c.det);
  return `<figure class="clip ${c.marked ? "marked" : ""} ${big ? "big" : ""} ${dk}" data-clip="${esc(c.p)}" data-cam="${cam}">
    <div class="shot"><img loading="lazy" src="${thumbUrl(cam, c)}" alt="" onerror="this.classList.add('err');this.alt='кадр не получен'">${c.map ? mapCanvas(c.map) : ""}${detOverlay(c.det)}
      <button class="play" data-m2="play" data-p="${esc(c.p)}" title="Посмотреть клип (до 2 мин, 360p)">▶</button></div>
    <figcaption><b>${ftime(c.ts)}</b> · ${fb(c.size)}${c.night ? " 🌙" : ""}${c.flashes ? " ⚡" : ""}${detLine(c.det)}${verdictPicker(cam, c.p, c.det)}<br><small class="muted">${m}</small>
      <label class="mk" title="Отметить: при «Удалить кроме отмеченных» этот клип останется"><input type="checkbox" data-m2mark="${esc(c.p)}" ${c.marked ? "checked" : ""}> ✂️ оставить</label></figcaption></figure>`;
}

async function pBlock(id) {
  await ensureRoles();
  const d = await api("/api/block/" + id);
  BLK = { id: Number(id), d };
  const b = d.block, s = d.stats, th = d.thresholds, cam = b.camera_id;
  const open = b.status === "new" || b.status === "later";
  const dry = d.mode !== "live";
  const del = b.clips, keep = b.keep_clips;
  const modeBanner = dry
    ? `<div class="hint warn">🧪 <b>Режим «сухой прогон».</b> Кнопка «Удалить» только проверит файлы и покажет, что было бы перенесено: на шаре ничего не создаётся и не двигается, статус блока не меняется. Боевой режим включается в <a href="#/settings">⚙️ Настройках</a>.</div>`
    : `<div class="hint ok">🔒 <b>Боевой режим.</b> «Удалить» переносит клипы в карантин на шаре (<span class="mono">_camclean_quarantine</span>): это переименование на том же томе, возврат — кнопкой на экране «Карантин»; окончательное удаление — только отдельно.</div>`;
  const statusLine = open ? "" : `<div class="hint">ℹ️ По блоку уже принято решение: <b>${esc(b.status)}</b>${b.batch_id ? ` · <a href="#/quarantine">пакет карантина № ${b.batch_id}</a>` : ""}. Кнопки решений отключены.</div>`;
  const dt = d.detect, finds = d.findings || [], unsureClips = d.unsure_clips || [], aiCleared = d.ai_cleared || [];
  const detBanner = finds.length
    ? `<div class="redzone"><h3>🔴 В удаляемой части блока найдены люди или звери: ${int(dt.findings)}</h3>
        <p>Детектор увидел движущийся объект в клипах, которые блок собирается удалить (блок собран до проверки, либо порог поменялся). Они выделены красным. Отметьте их «✂️ оставить» (кнопка ниже) и выберите «Удалить кроме отмеченных», либо оставьте блок целиком.</p>
        <div class="toolbar"><button data-m2="markfind" ${open ? "" : "disabled"}>✂️ Отметить все находки (${int(dt.findings)}) как «оставить»</button></div>
        <div class="clips findings">${finds.map((c) => clipCard(cam, c, true)).join("")}</div></div>`
    : "";
  const detInfo = !dt ? "" : dt.gated === 0 && dt.samples === 0
    ? `<div class="hint">🎯 В блоке нет клипов с движением вне маски выше порога (${nf(dt.gate * 100, 1)} %): детектору смотреть нечего.</div>`
    : `<div class="hint ${dt.gated && dt.checked < dt.gated ? "warn" : ""}">🎯 <b>Детектор (YOLO):</b> клипов с движением вне маски — ${int(dt.gated)}, из них проверено ${int(dt.checked)} (${pct(dt.checked, dt.gated)})${dt.samples ? `; кадров-образцов тихих клипов ${int(dt.samples)}` : ""}${dt.checked < dt.gated ? `. Остальные детектор не видел: запустите «Люди и звери» на экране «Этапы» и пересоберите блоки, либо смотрите кадры сами.` : "."} Находок среди удаляемых: <b>${int(dt.findings)}</b>, спорных: <b>${int(dt.unsure)}</b>.</div>`;
  const emptyWarn = b.kind === "empty" ? `<div class="hint warn">🧸 <b>Пустая комната.</b> YOLO не нашёл человека ни в одном кадре-образце (всего ${int(dt ? dt.samples + dt.checked : 0)} проверок; порог доверия очень низкий). Но человека под одеялом или лежащего спиной к камере в ИК-картинке детектор может не заметить: пролистайте сетку кадров, прежде чем одобрять. Таймлапс в этом блоке не остаётся.</div>` : "";
  const unsureSection = unsureClips.length
    ? `<h3>❓ Спорное <span class="muted" style="font-weight:400">— детектор сомневается: зверь неизвестного вида (в базе YOLO нет лисы, ласки, ежа), слабая уверенность или ночное пятно на земле в зоне зверей. Эти клипы внутри блока и будут удалены вместе с ним</span></h3>
       <div class="clips findings">${unsureClips.map((c) => clipCard(cam, c, true)).join("")}</div>`
    : "";
  const aiSection = aiCleared.length
    ? `<h3>🤖 ИИ счёл пустыми или птицами <span class="muted" style="font-weight:400">— были спорными у детектора; ИИ (${[...new Set(aiCleared.map((c) => SRC_LABEL[c.det.src] || c.det.src))].join(", ")}) решил, что зверя нет. Если не согласны — выберите «✏️ это…» на карточке</span></h3>
       <div class="clips">${aiCleared.map((c) => clipCard(cam, c, true)).join("")}</div>`
    : "";
  const lowCover = s.analysed < del * 0.99 && b.kind !== "whole" ? `<div class="hint warn">⚠️ Движение посчитано только по ${int(s.analysed)} из ${int(del)} клипов блока.</div>` : "";
  const risk = b.risk ? `<div class="hint warn">⚠️ ${esc(RISK_TEXT[b.risk] || b.risk)} Одобрение потребует дополнительного подтверждения.</div>` : "";
  const reasonOpts = `<option value="">— причина —</option>` + d.reasons.map((r) => `<option value="${r.id}">${esc(r.label)}</option>`).join("");
  view.innerHTML = `
    <p><a href="#/camera/${encodeURIComponent(b.camera)}">← ${esc(b.camera)}</a>${d.next_id ? ` · <a href="#/block/${d.next_id}">следующий по размеру →</a>` : ""}</p>
    <h2>🗂️ Блок № ${b.id}: ${esc(b.camera)} ${roleBadge(b.role)} <span class="badge">${BLOCK_KIND[b.kind] || esc(b.kind)}</span></h2>
    <p class="sub">${period(b.t0, b.t1)} · длится ${fdur(b.dur)} · эпоха «${esc(b.epoch || "")}»</p>
    ${modeBanner}${statusLine}${risk}${lowCover}${emptyWarn}${detInfo}${detBanner}
    <div class="hint">💡 <b>Почему предложен:</b> ${esc(b.reason)}. <b>Что делать:</b> просмотрите «подозрительные» клипы (с самым сильным движением вне маски) и сетку кадров. Если в блоке нет ничего нужного — «Удалить блок». Если пара клипов дорога — отметьте их ✂️ и выберите «Удалить кроме отмеченных». Если блок нельзя трогать — «Не удалять» с причиной (она пойдёт в обучение порогов).</div>
    <div class="kpis">
      ${kpi(fb(b.bytes), "💾 к удалению", `${int(del)} клипов${keep ? ` · останется ${int(keep)} (${fb(b.keep_bytes)}) для обзора` : ""}`)}
      ${kpi(int(b.moving), "🏃 клипов со следом движения", `вне шумовой маски; из ${int(s.analysed)} проанализированных`, b.moving ? "" : "dim")}
      ${kpi(s.median == null ? "—" : nf(s.median * 100, 2) + " %", "📉 медиана движения вне маски", `порог «статики» ${nf((s.night > s.analysed / 2 ? th.static_night : th.static_day) * 100, 1)} %`)}
      ${kpi(s.max == null ? "—" : nf(s.max * 100, 1) + " %", "📈 максимум", `95-й процентиль ${s.p95 == null ? "—" : nf(s.p95 * 100, 1) + " %"} · пятно до ${nf(s.blob_max * 100, 1)} % кадра`)}
      ${kpi(int(s.night), "🌙 ночных клипов", `⚡ вспышек ИК: ${int(s.flashes)}`)}
      ${kpi(int(s.marked), "✂️ отмечено «оставить»", s.marked ? fb(s.marked_bytes) : "ничего не отмечено", s.marked ? "" : "dim")}
    </div>
    <div class="toolbar decide">
      <button class="primary" data-m2="approve" ${open ? "" : "disabled"} title="Y">✅ Удалить блок <kbd>Y</kbd></button>
      <button data-m2="except" id="b-except" ${open && s.marked ? "" : "disabled"} title="X">✂️ Удалить кроме отмеченных (${int(s.marked)}) <kbd>X</kbd></button>
      <span class="sep"></span>
      <select id="b-reason" ${open ? "" : "disabled"}>${reasonOpts}</select><button data-m2="reject" ${open ? "" : "disabled"} title="N">❌ Не удалять <kbd>N</kbd></button>
      <button data-m2="later" ${open ? "" : "disabled"} title="L">⏭ Позже <kbd>L</kbd></button>
      <label class="muted"><input type="checkbox" id="b-maps" checked> карта движения <kbd>M</kbd></label>
    </div>
    ${unsureSection}${aiSection}
    <h3>🔍 Подозрительные клипы <span class="muted" style="font-weight:400">— самое сильное движение вне маски; сначала их</span></h3>
    <div class="clips" id="b-suspects">${d.suspects.length ? d.suspects.map((c) => clipCard(cam, c, true)).join("") : '<p class="muted">Нет клипов с посчитанным движением.</p>'}</div>
    <h3>🖼️ Сетка кадров <span class="muted" style="font-weight:400">— ${d.grid.length} клипов, равномерно по всему блоку</span></h3>
    <div class="clips" id="b-grid">${d.grid.map((c) => clipCard(cam, c, false)).join("")}</div>
    ${d.keepers.length ? `<h3>📌 Остаются в архиве (для обзора, ${int(keep)} клипов)</h3><div class="clips">${d.keepers.map((c) => clipCard(cam, c, false)).join("")}</div>` : ""}
    <p class="muted">Кадры берутся с шары по требованию (только чтение) и кэшируются. Красным показана карта движения (сетка 32×18): где в клипе что-то менялось.</p>`;
  drawMaps(view);
  toggleMaps();
}

function toggleMaps() {
  const on = $("#b-maps") ? $("#b-maps").checked : true;
  view.classList.toggle("nomaps", !on);
}

async function blockDecide(action) {
  if (!BLK) return;
  const { id, d } = BLK, b = d.block, s = d.stats;
  if (b.status !== "new" && b.status !== "later") return;
  const dry = d.mode !== "live";
  try {
    if (action === "later") {
      await api(`/api/block/${id}/decide`, { action });
      toast("⏭ отложено");
      return goNext(d);
    }
    if (action === "reject") {
      const reason = $("#b-reason").value;
      if (!reason) { $("#b-reason").focus(); return toast("Выберите причину из списка: она нужна для обучения порогов"); }
      await api(`/api/block/${id}/decide`, { action, reason });
      toast("❌ блок оставлен в архиве");
      return goNext(d);
    }
    const except = action === "approve_except";
    if (except && !s.marked) return toast("Сначала отметьте клипы ✂️, которые нужно оставить");
    const n = except ? b.clips - s.marked : b.clips, bytes = except ? b.bytes - s.marked_bytes : b.bytes;
    const ok = await uxAsk({
      title: dry ? "Сухой прогон блока" : except ? "Убрать блок, кроме отмеченного?" : "Убрать блок в карантин?",
      what: `${except ? "Из блока" : "Блок"} № ${id} уйдёт ${int(n)} клипов, ${fb(bytes)}.${except ? ` Останутся отмеченные: ${int(s.marked)}.` : ""} ${dry ? "Это пробный прогон: на шаре ничего не изменится." : "Клипы переносятся в карантин на шаре, не удаляются."}`,
      undo: dry ? "Ничего не меняется, возвращать нечего." : "Да: пока карантин не очищен, клипы можно вернуть на экране «Корзина».",
      ok: dry ? "Запустить сухой прогон" : "Перенести в карантин",
    });
    if (!ok) return;
    if (b.risk && !confirm(`⚠️ ${RISK_TEXT[b.risk] || b.risk}\n\nВсё равно продолжить?`)) return;
    const fl = (d.findings || []).filter((c) => !c.marked).length;
    if (fl && !confirm(`🔴 В удаляемой части блока найдено людей или зверей: ${fl} (красные карточки).\n\nУдалить и их тоже? Отмена — вернуться и отметить находки кнопкой «✂️ Отметить все находки».`)) return;
    const r = await api(`/api/block/${id}/decide`, { action });
    if (r.dry) toast("🧪 сухой прогон запущен — итог на экране «Карантин»");
    else toast("🗑️ перенос в карантин начат");
    lastRunning = true; await poll();
    if (!r.dry) goNext(d);
  } catch (err) { alert(err.message); }
}

function goNext(d) {
  location.hash = d.next_id ? `#/block/${d.next_id}` : `#/camera/${encodeURIComponent(d.block.camera)}`;
}

// ---------- quarantine screen ----------
async function pQuarantine() {
  const q = await api("/api/quarantine");
  const dry = q.mode !== "live", S = q.summary;
  const due = new Set(q.due);
  const days = (ts) => (ts ? Math.ceil((ts - Date.now() / 1000) / 86400) : null);
  const rows = q.batches.map((r) => {
    const st = r.dry && r.state === "dry" ? BATCH_STATE.dry : BATCH_STATE[r.state] || [r.state, ""];
    const left = days(r.purge_after);
    const can = (k) => (r.state === k || (k === "done" && false));
    const acts = [];
    if ((r.state === "planned" || r.state === "moving") && r.batch_kind !== "convert") acts.push(`<button data-m2="qresume" data-id="${r.id}">▶ Продолжить перенос</button>`);
    if (r.state === "done" || r.state === "restoring") acts.push(`<button data-m2="qrestore" data-id="${r.id}">↩️ Вернуть</button>`);
    if (r.state === "done" || r.state === "purging") acts.push(`<button data-m2="qpurge" data-id="${r.id}" class="danger">🔥 Удалить окончательно…</button>`);
    return `<tr><td class="n">${r.id}</td><td>${esc(r.camera)}${r.role ? " " + roleBadge(r.role) : ""}${r.batch_kind === "convert" ? ' <span class="badge" title="Оригиналы клипов, которые заменил конвертер H.265. Возврат вернёт оригинал и уберёт пережатый файл.">🎞️ оригиналы пережатых</span>' : ""}<br><small class="muted">${r.t0 ? period(r.t0, r.t1) : ""}</small></td>
      <td><span class="badge ${st[1]}">${st[0]}</span>${due.has(r.id) ? ' <span class="badge bad">срок вышел</span>' : ""}${r.errors ? ` <span class="badge bad" title="${esc(r.note)}">ошибок ${int(r.errors)}</span>` : ""}</td>
      <td class="n">${int(r.moved)} / ${int(r.clips)}</td><td class="n">${fb(r.dry ? r.bytes : r.moved_bytes)}</td><td>${ftime(r.created)}</td>
      <td>${r.state === "done" && left != null ? (left > 0 ? `ещё ${left} дн.` : "срок вышел") : r.state === "purged" ? ftime(r.purged_at) : r.state === "restored" ? ftime(r.restored_at) : "—"}</td>
      <td class="muted" style="max-width:260px">${esc(r.dry ? r.note || "ничего не перенесено" : r.dir)}</td><td>${acts.join(" ")}</td></tr>`;
  }).join("");
  view.innerHTML = `
    <h2>🗑️ Карантин</h2>
    <p class="sub">Одобренные клипы лежат здесь, пока вы их не вернёте или не удалите окончательно (через ${q.purge_days} дн.). <span class="adv muted">Папка на шаре: <span class="mono">${esc(q.folder)}</span>; удалить раньше срока — кнопкой со словом «${esc(q.word)}».</span></p>
    ${dry ? `<div class="hint warn">🧪 <b>Режим «сухой прогон».</b> Пакеты ниже со статусом «сухой прогон» — проверки без перемещения файлов. Переключение в боевой режим — в <a href="#/settings">⚙️ Настройках</a>.</div>` : `<div class="hint ok">🔒 Боевой режим: одобренное переносится в карантин, автоудаление по сроку ${q.auto_purge ? "<b>включено</b>" : "выключено (удаляйте вручную)"}.</div>`}
    ${q.due.length ? `<div class="hint bad">⏰ У ${q.due.length} пакет(ов) срок карантина вышел. Проверьте и удалите окончательно (кнопка ниже)${q.auto_purge ? " — либо программа сделает это сама" : ""}. Не забудьте: снапшоты DSM держат удалённое до ротации.</div>` : ""}
    <div class="kpis">
      ${kpi(fb(S.quarantine.bytes), "📦 сейчас в карантине", `${int(S.quarantine.batches)} пакетов · ${int(S.quarantine.clips)} клипов`, S.quarantine.batches ? "" : "dim")}
      ${kpi(fb(S.purged.bytes), "🔥 удалено окончательно", `${int(S.purged.batches)} пакетов`, S.purged.batches ? "" : "dim")}
      ${kpi(fb(S.proposed.bytes), "🗑️ ещё предложено", `${int(S.proposed.blocks)} блоков`, S.proposed.blocks ? "" : "dim")}
      ${kpi(int(S.decisions), "🧠 ваших решений записано", "для будущего обучения порогов", S.decisions ? "" : "dim")}
    </div>
    ${q.batches.length ? `<table><tr><th class="n">№</th><th>Камера / период</th><th>Состояние</th><th class="n">Клипов</th><th class="n">Объём</th><th>Создан</th><th>Срок / итог</th><th>Где / заметка</th><th></th></tr>${rows}</table>` : '<p class="muted">Пакетов ещё нет: они появятся, когда вы одобрите первый блок.</p>'}`;
}

async function qAct(act, id) {
  try {
    if (act === "qresume") await api(`/api/quarantine/${id}/resume`, {});
    else if (act === "qrestore") {
      if (!(await uxAsk({ title: "Вернуть клипы на место?", what: `Клипы пакета № ${id} вернутся из карантина на прежние места на шаре.`, undo: "Да: после этого блок снова можно убрать в карантин.", ok: "Вернуть" }))) return;
      await api(`/api/quarantine/${id}/restore`, {});
    } else if (act === "qpurge") {
      const w = prompt(`ОКОНЧАТЕЛЬНОЕ удаление пакета № ${id} без возврата.\n(Снапшоты DSM могут ещё хранить файлы до ротации.)\n\nВведите слово УДАЛИТЬ:`);
      if (w == null) return;
      await api(`/api/quarantine/${id}/purge`, { word: w });
    }
    lastRunning = true; await poll();
  } catch (err) { alert(err.message); }
}

// ---------- events ----------
document.addEventListener("click", async (e) => {
  const b = e.target.closest("[data-m2]");
  if (!b) return;
  e.stopPropagation();
  const act = b.dataset.m2;
  try {
    switch (act) {
      case "profile":
      case "motion": {
        const ids = [...m2Sel];
        if (!ids.length) return alert("Выберите хотя бы одну эпоху");
        const limit = Number($("#m2limit").value) || null;
        m2Limit = limit ? String(limit) : "";
        await api(act === "profile" ? "/api/stage/profile/start" : "/api/stage/motion/start", { epochs: ids, scope: m2Scope, limit });
        lastRunning = true; await poll(); break;
      }
      case "detect": {
        const ids = [...m2Sel];
        if (!ids.length) return alert("Выберите хотя бы одну эпоху");
        const limit = Number($("#m2limit").value) || null;
        m2Limit = limit ? String(limit) : "";
        await api("/api/stage/detect/start", { epochs: ids, limit, samples: m2Samples });
        lastRunning = true; await poll(); break;
      }
      case "markfind": {
        const r = await api(`/api/block/${BLK.id}/mark-findings`, {});
        toast(`✂️ отмечено находок: ${r.marked}`);
        await pBlock(BLK.id); break;
      }
      case "blocks": {
        b.disabled = true;
        m2Built = await api("/api/blocks/build", {});
        const box = $("#m2built"); if (box) box.innerHTML = m2BuiltHtml(m2Built);
        b.disabled = false;
        toast(`🗂️ блоков: ${m2Built.blocks}`); break;
      }
      case "seltodo": m2Sel = new Set(m2Epochs().filter(m2Unfinished).map((x) => x.id)); m2SelSave(); m2Paint(); break;
      case "chain": {
        const ids = [...m2Sel];
        if (!ids.length) return alert("Выберите хотя бы одну эпоху");
        const limit = Number($("#m2limit").value) || null;
        m2Limit = limit ? String(limit) : "";
        const pick = m2Epochs().filter((e) => m2Sel.has(e.id)), f = m2Forecast(pick), pn = m2Scope === "all" ? f.mot.all : f.mot.dense, w = Math.max(OV.workers, 1);
        const motN = limit ? Math.min(pn, limit * pick.length) : pn, dn = f.det + (m2Samples ? f.detSamples : 0);
        const detN = limit ? Math.min(dn, limit * pick.filter((e) => e.detect && e.detect.needed).length) : dn;
        const plan_secs = { profile: f.profSecs, motion: (motN * M2.motion_secs) / w, detect: (detN * M2.detect.secs) / w, blocks: 30 };
        await api("/api/stage/chain/start", { epochs: ids, scope: m2Scope, limit, samples: m2Samples, plan_secs });
        lastRunning = true; await poll(); break;
      }
      case "m2pause": await api("/api/stage/pause", { on: b.dataset.on === "1" }); await poll(); break;
      case "resume": await api("/api/stage/resume", {}); toast("▶️ Продолжаю с места остановки"); lastRunning = true; await poll(); break;
      case "forget": await api("/api/stage/resume/forget", {}); RESUME = null; if ($("#m2box") && $("#m2box").dataset.mode === "pick") m2Paint(); else if (typeof render === "function") await render(); break;
      case "m2stop": case "m2astop": await api(act === "m2stop" ? "/api/stage/stop" : "/api/apply/stop", {}); await poll(); break;
      case "approve": await blockDecide("approve"); break;
      case "except": await blockDecide("approve_except"); break;
      case "reject": await blockDecide("reject"); break;
      case "later": await blockDecide("later"); break;
      case "qresume": case "qrestore": case "qpurge": await qAct(act, b.dataset.id); break;
      case "play": playClip(b); break;
    }
  } catch (err) { alert(err.message); }
}, true);

function playClip(btn) {
  const fig = btn.closest("figure"), shot = fig.querySelector(".shot"), p = fig.dataset.clip;
  if (shot.querySelector("video")) return;
  const note = document.createElement("div");
  note.className = "vnote"; note.textContent = "⏳ готовлю просмотр (читаю клип с шары)…";
  const v = document.createElement("video");
  v.controls = true; v.autoplay = true; v.muted = true; v.loop = true; v.src = `/api/preview?cam=${fig.dataset.cam || (BLK && BLK.d.block.camera_id)}&p=${encodeURIComponent(p)}`;
  v.addEventListener("loadeddata", () => note.remove());
  v.addEventListener("error", () => { note.textContent = "❌ не удалось показать клип (шара недоступна или ffmpeg не справился)"; v.remove(); });
  shot.append(v, note);
  btn.style.display = "none";
}

document.addEventListener("change", async (e) => {
  if (e.target.id === "m2all") {
    m2Sel = e.target.checked ? new Set(m2Epochs().map((x) => x.id)) : new Set();
    m2SelSave(); m2Paint();
    return;
  }
  const ep = e.target.closest("[data-m2ep]");
  if (ep) {
    m2Sel = new Set([...document.querySelectorAll("[data-m2ep]")].filter((x) => x.checked).map((x) => Number(x.dataset.m2ep)));
    m2SelSave(); m2Paint();
    return;
  }
  if (e.target.id === "m2scope" || e.target.id === "m2limit" || e.target.id === "m2samples") {
    if (e.target.id === "m2scope") m2Scope = e.target.value; else if (e.target.id === "m2samples") m2Samples = e.target.checked; else m2Limit = e.target.value;
    m2Paint();
    return;
  }
  if (e.target.id === "b-maps") return toggleMaps();
  const mk = e.target.closest("[data-m2mark]");
  if (mk && BLK) {
    try {
      await api(`/api/block/${BLK.id}/mark`, { path: mk.dataset.m2mark, on: mk.checked });
      document.querySelectorAll("figure.clip").forEach((f) => { if (f.dataset.clip === mk.dataset.m2mark) { f.classList.toggle("marked", mk.checked); const c = f.querySelector("[data-m2mark]"); if (c) c.checked = mk.checked; } });
      const s = BLK.d.stats;
      s.marked += mk.checked ? 1 : -1;
      const bytes = (BLK.d.suspects.concat(BLK.d.grid).find((c) => c.p === mk.dataset.m2mark) || {}).size || 0;
      s.marked_bytes += mk.checked ? bytes : -bytes;
      const ex = $("#b-except"); if (ex) { ex.disabled = s.marked <= 0; ex.firstChild.textContent = `✂️ Удалить кроме отмеченных (${int(s.marked)}) `; }
    } catch (err) { mk.checked = !mk.checked; alert(err.message); }
  }
});

document.addEventListener("keydown", (e) => {
  if (currentRoute().page !== "block" || !BLK || e.ctrlKey || e.metaKey || e.altKey || e.target.closest("input[type=text], input[type=number], textarea, select")) return;
  const map = { KeyY: "approve", KeyX: "approve_except", KeyN: "reject", KeyL: "later" };
  if (map[e.code]) { e.preventDefault(); blockDecide(map[e.code]); }
  if (e.code === "KeyM") { const c = $("#b-maps"); if (c) { c.checked = !c.checked; toggleMaps(); } }
});
