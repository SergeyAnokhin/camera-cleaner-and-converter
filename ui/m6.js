"use strict";
// camclean web UI, stage M6: screen «🎞️ Конвертер» (queue, quality of epochs, trial re-encode, journal),
// screen «📅 Раз в месяц» (plan, run, card of the month), their job-bar entries, settings of the converter.
// Loaded after m5.js, before app.js. The live switch of the converter exists ONLY in the settings.

let CJOB = null, MJOB = null, CV = null, MP = null, MS = null, cvSel = new Set(), cvOpen = new Set(), cvJournal = { state: "", camera: "" };

const CV_STATE = {
  done: ["✅ заменён", "ok"], dry: ["🧪 сухой прогон", "warn"], kept: ["↔️ выгоды нет", ""], hevc: ["🎞️ уже H.265", ""], bad: ["💔 битый", "bad"], error: ["❌ ошибка", "bad"],
  conflict: ["⚠️ конфликт имён", "warn"], trial: ["🔬 сжато (проба)", "ok"], gone: ["👻 исчез", ""], restored: ["↩️ возвращён", ""], swapping: ["⏳ замена…", "run"], changed: ["✏️ изменился", "warn"],
};
const cvBadge = (s) => `<span class="badge ${(CV_STATE[s] || ["", ""])[1]}">${(CV_STATE[s] || [s])[0]}</span>`;
const hms = (s) => (s > 0 ? fdur(s) : "—");

// ---------- job bar and polling (called from app.js) ----------
async function m6Poll() {
  [CJOB, MJOB] = await Promise.all([api("/api/convert/job"), api("/api/monthly/job")]);
}

function m6JobBar() {
  const c = CJOB;
  if (c && c.running) {
    const x = c.extra || {}, el = Math.max(1, Date.now() / 1000 - c.started), active = Math.max(1, x.elapsed || el);
    const rate = x.done_bytes ? x.done_bytes / active : 0, left = Math.max(0, (x.todo_bytes || 0) - (x.done_bytes || 0));
    const label = c.kind === "convert_trial" ? "🔬 Пробное пережатие" : x.mode === "live" ? "🎞️ Пережатие (боевой режим)" : "🎞️ Пережатие (сухой прогон)";
    const why = c.paused ? (c.pause_why === "schedule" ? " · ⏸ вне расписания" : " · ⏸ пауза") : "";
    return `<b>${label}</b><span>${int(c.done)} / ${int(c.todo)} (${pct(c.done, c.todo)})${c.share_waiting ? " · ⏳ жду шару" : ""}${why}</span>
      <div class="bar"><i style="width:${c.todo ? (100 * c.done) / c.todo : 0}%"></i></div>
      <span>${rate ? nf(rate / MIB, 1) + " МиБ/с" : "…"} · осталось ≈ ${rate > 0 ? fdur(left / rate) : "…"} · ${x.mode === "live" ? "освобождено" : "сэкономило бы"} ${fb(x.mode === "live" ? x.freed_bytes || 0 : (x.in_bytes || 0) - (x.out_bytes || 0))}${x.free_gib != null ? ` · свободно на шаре ${nf(x.free_gib, 0)} ГиБ` : ""}</span>
      <button data-m6="cpause" data-on="${c.paused && c.pause_why === "user" ? 0 : 1}" ${c.pause_why === "schedule" ? "disabled" : ""}>${c.paused && c.pause_why === "user" ? "▶ Продолжить" : "⏸ Пауза"}</button>
      <button data-m6="cstop" ${c.stopping ? "disabled" : ""}>${c.stopping ? "Останавливаю…" : "⏹ Остановить"}</button>`;
  }
  const m = MJOB;
  if (m && m.running) {
    const n = (m.todo || 0);
    return `<b>📅 Раз в месяц</b><span>${esc(m.step || "старт")}</span><span>${n ? `${int(m.done)} / ${int(n)} (${pct(m.done, n)})` : ""}${m.share_waiting ? " · ⏳ жду шару" : ""}</span>
      <div class="bar"><i style="width:${n ? (100 * m.done) / n : 0}%"></i></div>
      <button data-m6="mstop" ${m.stopping ? "disabled" : ""}>${m.stopping ? "Останавливаю…" : "⏹ Остановить"}</button>`;
  }
  return null;
}

function m6Running() { return !!((CJOB && CJOB.running) || (MJOB && MJOB.running)); }

// live refresh of the open screens while a job runs (called from poll())
async function m6Tick(route) {
  if (route.page === "convert" && CJOB && CJOB.running) { await cvRefreshLive(); }
  if (route.page === "monthly" && MJOB && MJOB.running) { await mnRefreshLive(); }
}

// ================================================================= 🎞️ Конвертер
async function pConvert() {
  CV = await api("/api/convert/overview");
  CJOB = await api("/api/convert/job");
  cvRender();
}

async function cvRefreshLive() {
  const box = $("#cvlive");
  if (!box) return;
  box.innerHTML = cvLiveHtml();
}

function cvLiveHtml() {
  const c = CJOB;
  if (!c || (!c.running && !c.finished)) return "";
  const x = c.extra || {};
  const notes = (c.notes || []).slice(-8).map((n) => `<li>${esc(n)}</li>`).join("");
  const units = (c.units || []).map((u) => `<tr><td>${esc(u.name)}</td><td>${u.state === "done" ? "✅" : u.state === "working" ? "⏳" : u.state === "stopped" ? "⏸️" : "·"}</td><td class="n">${int(u.done)} / ${int(u.total)}</td><td class="n">${u.bad ? `<span class="badge bad">${int(u.bad)}</span>` : ""}</td><td class="muted">${esc(u.message || "")}</td></tr>`).join("");
  const head = c.running
    ? `⏳ Идёт «${c.kind === "convert_trial" ? "пробное пережатие" : "пережатие"}» · заменено ${int(x.done || 0)} · сухих ${int(x.dry || 0)} · без выгоды ${int(x.kept || 0)} · уже H.265 ${int(x.hevc || 0)} · битых ${int(x.bad || 0)} · ошибок ${int(x.errors || 0)}${c.paused ? " · ⏸ на паузе" : ""}`
    : c.error ? `❌ ${esc(c.error)}` : `✅ Последний запуск закончен ${ftime(c.finished)}: заменено ${int(x.done || 0)}, сухих ${int(x.dry || 0)}, без выгоды ${int(x.kept || 0)}, уже H.265 ${int(x.hevc || 0)}, битых ${int(x.bad || 0)}, ошибок ${int(x.errors || 0)}`;
  return `<div class="hint ${c.error ? "bad" : c.running ? "" : "ok"}">${head}${x.in_bytes ? `<br>Объём: было ${fb(x.in_bytes)} → стало ${fb(x.out_bytes)} (−${fb(x.in_bytes - x.out_bytes)}, ${pct(x.in_bytes - x.out_bytes, x.in_bytes)})` : ""}</div>
    ${units ? `<table class="mini"><tr><th>Эпоха</th><th></th><th class="n">Клипов</th><th class="n">Сбоев</th><th>Последнее</th></tr>${units}</table>` : ""}
    ${notes ? `<ul class="muted" style="font-size:.8125rem">${notes}</ul>` : ""}`;
}

function cvQualityRow(e) {
  const q = e.quality;
  return `<div class="toolbar cvq" data-ep="${e.id}">
    <label><input type="checkbox" data-q="enabled" ${q.enabled ? "checked" : ""}> в очереди</label>
    <label title="Чем больше число, тем сильнее сжатие и хуже качество. Для старых камер 28, для маленьких 640×360 — 34 вместе с понижением до 720p.">CRF <input type="number" data-q="crf" min="16" max="45" value="${q.crf}" style="width:60px"></label>
    <label>пресет <select data-q="preset">${CV.settings.presets.map((p) => `<option ${p === q.preset ? "selected" : ""}>${p}</option>`).join("")}</select></label>
    <label title="0 — оставить размер кадра">высота <input type="number" data-q="scale_height" min="0" max="2160" step="1" value="${q.scale_height}" style="width:70px"></label>
    <label>звук <select data-q="audio"><option value="copy" ${q.audio === "copy" ? "selected" : ""}>как есть (если можно)</option><option value="aac" ${q.audio === "aac" ? "selected" : ""}>AAC 64k</option><option value="none" ${q.audio === "none" ? "selected" : ""}>без звука</option></select></label>
    <label title="Если сжатие даёт меньше — оригинал остаётся">мин. экономия <input type="number" data-q="min_saving_pct" min="0" max="90" value="${q.min_saving_pct}" style="width:60px"> %</label>
    <label title="Свежие клипы не трогаем (камера может ещё писать)">возраст ≥ <input type="number" data-q="min_age_hours" min="0" value="${q.min_age_hours}" style="width:60px"> ч</label>
    <button data-m6="qsave" data-id="${e.id}">💾 Сохранить качество</button>${gdFlowBtns({ save: "cvq", step: "cqual", key: "q:" + e.id, id: e.id, label: "💾➡️ и дальше", skipLabel: "⏭ Пропустить" })}
  </div>`;
}

function cvSamplesHtml(e) {
  if (!e.samples.length) return `<p class="muted">Пробных пережатий с этим качеством ещё нет.${e.stale_trials ? ` (Есть ${int(e.stale_trials)} от другого качества — они не считаются.)` : ""}</p>`;
  return `<div class="samples">${e.samples.map((s) => `<div class="sample">
    ${s.img ? `<div class="pair"><img loading="lazy" src="/api/convert/frame?id=${s.id}&which=a" title="до"><img loading="lazy" src="/api/convert/frame?id=${s.id}&which=b" title="после"></div>` : ""}
    <div><span class="mono">${esc(s.path)}</span><br>${cvBadge(s.state === "ok" ? "trial" : s.state)} ${s.new_size != null ? `${fb(s.size)} → <b>${fb(s.new_size)}</b> (−${nf(100 * (s.saving || 0), 0)} %)` : fb(s.size)}${s.w ? ` · ${s.w}×${s.h}${s.ow && s.ow !== s.w ? ` → ${s.ow}×${s.oh}` : ""}` : ""}${s.ssim != null ? ` · SSIM ${nf(s.ssim, 3)}` : ""}${s.secs ? ` · ${nf(s.secs, 1)} с` : ""}${s.err ? `<br><small class="muted">${esc(s.err)}</small>` : ""}</div></div>`).join("")}</div>
    <p class="muted" style="font-size:.8125rem">Слева «до», справа «после» (середина клипа). Пробные пережатия идут только на копиях во временной папке ПК: на шаре ничего не меняется.</p>`;
}

function cvForecastHtml(e) {
  const f = e.forecast;
  if (!f) return `<span class="muted">прогноза нет: сделайте пробное пережатие</span>`;
  const src = f.source === "trial" ? `по ${int(f.n)} пробным (${int(f.ok)} сжато${f.hevc ? `, ${int(f.hevc)} уже H.265` : ""}${f.kept ? `, ${int(f.kept)} без выгоды` : ""})` : `по журналу старого конвертера (${int(f.n)} клипов)`;
  return `ожидаемо <b>−${fb(f.saved_bytes)}</b> (${nf(100 * (1 - f.ratio), 0)} % от очереди) · ${f.secs ? "≈ " + fdur(f.secs) : "время неизвестно"} · <span class="muted">${src}</span>`;
}

function cvRender() {
  const T = CV.total, S = CV.settings, live = S.live;
  const cams = CV.cameras;
  const hasEnabled = cams.some((c) => c.enabled);
  const toolsBad = !CV.ffmpeg.ok || !CV.ffprobe.ok;
  view.innerHTML = `
    <h2>🎞️ Конвертер H.265</h2>
    <p class="sub">Оставшееся после чистки пережимается в H.265. Оригинал не удаляется: он уходит в карантин. <span class="adv muted">На его место встаёт проверенный файл с тем же именем и временем.</span></p>
    ${live ? `<div class="hint bad">🔴 <b>Боевой режим включён</b> (в ⚙️ Настройках): кнопка «Запустить» заменяет файлы на шаре; оригиналы уходят в «${esc(CV.quarantine_dir)}».</div>`
      : `<div class="hint warn">🧪 <b>Сухой прогон</b> (режим по умолчанию): на шаре ничего не создаётся, не меняется и не двигается. Боевой режим включается <b>только</b> в <a href="#/settings">⚙️ Настройках</a>.</div>`}
    ${toolsBad ? `<div class="hint bad">❌ ${!CV.ffmpeg.ok ? "ffmpeg: " + esc(CV.ffmpeg.error) : ""} ${!CV.ffprobe.ok ? "ffprobe: " + esc(CV.ffprobe.error) : ""} — укажите пути в <a href="#/settings">⚙️ Настройках</a>.</div>` : ""}
    ${!cams.length ? `<div class="hint warn">📍 Нет камер с эпохами. Конвертер работает по эпохам (у каждой своё качество): выполните этапы «Индекс» и «Эпохи» на экране <a href="#/stages">🧭 Этапы</a>.</div>` : ""}
    <div class="kpis">
      ${kpi(fb(T.bytes), "📦 в очереди", `${int(T.clips)} клипов (только включённые эпохи)`, T.clips ? "" : "dim")}
      ${kpi(T.with_forecast ? "−" + fb(T.saved_bytes) : "—", "💾 ожидаемая экономия", T.with_forecast ? `по ${int(T.with_forecast)} эпохам с прогнозом` : "нужно пробное пережатие", T.with_forecast ? "" : "dim")}
      ${kpi(T.secs ? "≈ " + fdur(T.secs) : "—", "⏳ ожидаемое время", `потоков кодирования: ${S.workers}${S.run_hours.length ? " · окно " + esc(S.run_hours.join(", ")) : ""}`, T.secs ? "" : "dim")}
      ${kpi(T.junk_bytes ? fb(T.junk_bytes) : "—", "🗑️ ждёт решения по чистке", "эти клипы не пережимаются, пока блоки не решены", T.junk_bytes ? "" : "dim")}
      ${kpi(CV.quarantine.clips ? fb(CV.quarantine.bytes) : "—", "📦 оригиналов в карантине", `${int(CV.quarantine.clips)} клипов · <a href="#/quarantine">открыть</a>`, CV.quarantine.clips ? "" : "dim")}
    </div>
    <div class="toolbar">
      <button class="primary" data-m6="cstart" ${CJOB && CJOB.running || toolsBad || !hasEnabled ? "disabled" : ""}>${live ? "▶ Запустить пережатие (боевой режим)" : "▶ Сухой прогон (до 20 клипов на эпоху)"}</button>
      ${!live ? `<button data-m6="cstartall" ${CJOB && CJOB.running || toolsBad || !hasEnabled ? "disabled" : ""} title="Все клипы очереди: пережимает и проверяет, но на шаре ничего не меняет">▶ Сухой прогон всей очереди</button>` : ""}
      <button data-m6="ctrial" ${CJOB && CJOB.running || toolsBad ? "disabled" : ""}>🔬 Пробное пережатие выбранных эпох (${S.trial_clips} клипов)</button>
      <button data-m6="cimport" title="Журнал старого конвертера на шаре (_h265-journal) и файл camera-profiles.json из настроек">📥 Учесть журнал старого конвертера</button>
      <span id="cvres" class="muted"></span>
    </div>
    <div id="cvlive">${cvLiveHtml()}</div>
    ${CV.legacy_rows ? `<p class="muted">📜 Из журнала старого конвертера учтено клипов: <b>${int(CV.legacy_rows)}</b> — они не пережимаются повторно.</p>` : ""}
    <h3>📷 Очередь по камерам</h3>
    ${cams.map((c) => {
      const j = c.journal;
      return `<div class="card">
      <h4 style="margin:0 0 6px">${esc(c.name)} <span class="badge">${c.enabled}/${c.epochs.length} эпох в очереди</span></h4>
      <div class="kpis" style="margin:6px 0">
        ${kpi(fb(c.queue.bytes), "в очереди", `${int(c.queue.clips)} клипов`, c.queue.clips ? "" : "dim")}
        ${kpi(int(j.done), "✅ пережато", `−${fb(j.saved_bytes)}${j.done_legacy ? ` · из них старым конвертером ${int(j.done_legacy)}` : ""}`, j.done ? "" : "dim")}
        ${kpi(int(j.kept + j.hevc), "↔️ не нужно", `уже H.265: ${int(j.hevc)} · без выгоды: ${int(j.kept)}`, j.kept + j.hevc ? "" : "dim")}
        ${kpi(int(j.bad + j.error), "⚠️ проблемных", `битых ${int(j.bad)} · ошибок ${int(j.error)}`, j.bad + j.error ? "" : "dim")}
      </div>
      ${c.epochs.map((e) => `<div class="epcard ${e.quality.enabled ? "on" : ""}">
        <div class="toolbar"><label><input type="checkbox" data-m6sel="${e.id}" ${cvSel.has(e.id) ? "checked" : ""}> <b>${esc(e.name || "эпоха " + fday(e.start))}</b></label>
          ${e.role ? roleBadge(e.role) : '<span class="badge warn" title="Роль эпохи не выбрана: решайте о пережатии после чистки">нет роли</span>'}
          <span class="muted">${fday(e.start)} – ${fday(e.end)}</span> <span class="badge">${esc(e.label)}</span>${e.custom ? "" : ' <span class="badge" title="Параметры по умолчанию из настроек">по умолчанию</span>'}</div>
        ${cvQualityRow(e)}
        <p>📦 очередь: <b>${fb(e.queue.bytes)}</b> (${int(e.queue.clips)} клипов)${e.junk_pending.clips ? ` · 🗑️ ждут решения по чистке: ${fb(e.junk_pending.bytes)} (${int(e.junk_pending.clips)})` : ""}<br>💾 ${cvForecastHtml(e)}</p>
        <details ${cvOpen.has(e.id) ? "open" : ""} data-cvopen="${e.id}"><summary>🔬 Пробные пережатия (${int(e.trials)}) · кадры до/после</summary>${cvSamplesHtml(e)}</details>
      </div>`).join("")}
    </div>`;
    }).join("")}
    <h3>📜 Журнал</h3>
    <div class="toolbar"><label>состояние <select id="cvj-state"><option value="">все</option>${Object.keys(CV_STATE).map((s) => `<option value="${s}" ${cvJournal.state === s ? "selected" : ""}>${CV_STATE[s][0]}</option>`).join("")}</select></label>
      <label>камера <select id="cvj-cam"><option value="">все</option>${cams.map((c) => `<option ${cvJournal.camera === c.name ? "selected" : ""}>${esc(c.name)}</option>`).join("")}</select></label>
      <button data-m6="jload">Показать</button></div>
    <div id="cvjournal" class="muted">…</div>`;
  cvJournalLoad();
}

async function cvJournalLoad() {
  const box = $("#cvjournal");
  if (!box) return;
  const q = new URLSearchParams({ limit: 150 });
  if (cvJournal.state) q.set("state", cvJournal.state);
  if (cvJournal.camera) q.set("camera", cvJournal.camera);
  const j = await api("/api/convert/journal?" + q);
  box.innerHTML = j.rows.length ? `<table class="mini"><tr><th>Когда</th><th>Камера</th><th>Клип</th><th>Итог</th><th class="n">Было</th><th class="n">Стало</th><th>Причина / примечание</th></tr>
    ${j.rows.map((r) => `<tr><td>${ftime(r.at)}</td><td>${esc(r.camera)}</td><td class="mono" style="max-width:300px;overflow:hidden;text-overflow:ellipsis">${esc(r.path)}</td><td>${cvBadge(r.state)}${r.src === "legacy" ? ' <span class="badge" title="Запись старого конвертера">старый</span>' : ""}</td>
      <td class="n">${fb(r.size)}</td><td class="n">${r.new_size != null ? fb(r.new_size) : "—"}</td><td class="muted">${esc(r.err || "")}${r.attempts > 1 ? ` (попыток ${r.attempts})` : ""}${r.ssim != null ? ` SSIM ${nf(r.ssim, 3)}` : ""}</td></tr>`).join("")}</table>` : "<p>Записей нет.</p>";
}

function cvEpochQuality(id) {
  const row = document.querySelector(`.cvq[data-ep="${id}"]`);
  const g = (k) => row.querySelector(`[data-q="${k}"]`);
  return { enabled: g("enabled").checked, crf: Number(g("crf").value), preset: g("preset").value, scale_height: Number(g("scale_height").value), audio: g("audio").value, min_saving_pct: Number(g("min_saving_pct").value), min_age_hours: Number(g("min_age_hours").value) };
}

async function cvQualitySave(id) {
  await api("/api/convert/quality", { epochs: [id], patch: cvEpochQuality(id) });
  await cvAfter("💾 качество сохранено (и записано в профиль камеры)");
  return true;
}

async function cvAfter(msg) {
  if (msg) toast(msg);
  CV = await api("/api/convert/overview");
  cvRender();
}

document.addEventListener("click", async (ev) => {
  const b = ev.target.closest("[data-m6]");
  if (!b) return;
  try {
    switch (b.dataset.m6) {
      case "cpause": await api("/api/convert/pause", { on: b.dataset.on === "1" }); await poll(); break;
      case "cstop": await api("/api/convert/stop", {}); await poll(); break;
      case "mstop": await api("/api/monthly/stop", {}); await poll(); break;
      case "qsave": await cvQualitySave(Number(b.dataset.id)); break;
      case "ctrial": {
        if (!cvSel.size) return alert("Отметьте эпохи галочкой слева от названия");
        await api("/api/convert/trial", { epochs: [...cvSel] });
        [...cvSel].forEach((i) => cvOpen.add(i));
        lastRunning = true; await poll(); break;
      }
      case "cstart":
      case "cstartall": {
        const live = CV.settings.live;
        if (live && !(await uxAsk({ title: "Запустить пережатие по-настоящему?", what: "Файлы на шаре будут заменены пережатыми (H.265), оригиналы уйдут в карантин.", undo: "Да: пока карантин не очищен, оригиналы можно вернуть на экране «Корзина».", ok: "Запустить" }))) return;
        await api("/api/convert/start", b.dataset.m6 === "cstart" && !live ? { limit: 20 } : {});
        lastRunning = true; await poll(); break;
      }
      case "cimport": {
        const r = await api("/api/convert/import-legacy", { force: true });
        const j = r.journal, p = r.profiles;
        $("#cvres").textContent = `✅ журнал: учтено ${int(j.imported)} клипов${j.skipped_unknown_camera ? ` (чужих камер ${int(j.skipped_unknown_camera)})` : ""}${p && p.epochs ? `; качество камер из camera-profiles.json применено к ${int(p.epochs)} эпохам (в очередь они не включены)` : ""}${(j.sources || []).length ? "" : "; журнала на шаре не найдено"}`;
        await cvAfter(); break;
      }
      case "jload":
        cvJournal = { state: $("#cvj-state").value, camera: $("#cvj-cam").value };
        await cvJournalLoad(); break;
      case "mplan": await mnLoad(); break;
      case "mstart": {
        const cloud = !!($("#mn-cloud") && $("#mn-cloud").checked);
        await api("/api/monthly/start", { cloud });
        lastRunning = true; await poll(); break;
      }
      case "mconvert": {
        if (CV === null) CV = await api("/api/convert/overview");
        const live = CV.settings.live;
        if (!(await uxAsk(live
          ? { title: "Пережать новые клипы по-настоящему?", what: "Новые клипы будут заменены пережатыми, оригиналы уйдут в карантин.", undo: "Да: пока карантин не очищен, оригиналы можно вернуть на экране «Корзина».", ok: "Запустить" }
          : { title: "Сухой прогон пережатия", what: "Пробное пережатие новых клипов.", undo: "На шаре ничего не меняется, возвращать нечего.", ok: "Запустить сухой прогон" }))) return;
        await api("/api/monthly/convert", {});
        lastRunning = true; await poll(); break;
      }
      case "mdrift": {
        await api("/api/monthly/drift-ok", { camera_id: Number(b.dataset.cam), day: Number(b.dataset.day) });
        toast("✅ принято: камера войдёт в следующий прогон");
        await mnLoad(); break;
      }
      case "csetsave": await cvSettingsSave(); break;
    }
  } catch (err) { alert(err.message); }
}, true);

document.addEventListener("change", (ev) => {
  const s = ev.target.closest("[data-m6sel]");
  if (s) { const id = Number(s.dataset.m6sel); if (s.checked) cvSel.add(id); else cvSel.delete(id); }
});
document.addEventListener("toggle", (ev) => {
  const d = ev.target.closest && ev.target.closest("[data-cvopen]");
  if (d) { const id = Number(d.dataset.cvopen); if (d.open) cvOpen.add(id); else cvOpen.delete(id); }
}, true);

// ================================================================= 📅 Раз в месяц
async function pMonthly() {
  await mnLoad();
}

async function mnLoad() {
  [MP, MS] = await Promise.all([api("/api/monthly/plan"), api("/api/monthly/state")]);
  MJOB = MS.job;
  mnRender();
}

async function mnRefreshLive() {
  MS = await api("/api/monthly/state");
  MJOB = MS.job;
  const box = $("#mnlive");
  if (box) box.innerHTML = mnLiveHtml();
}

const STEP_ICON = { pending: "·", running: "⏳", done: "✅", skipped: "⏭️", error: "❌" };

function mnStepsHtml(steps) {
  if (!steps || !steps.length) return "";
  return `<table class="mini"><tr><th></th><th>Шаг</th><th>Итог</th></tr>${steps.map((s) => `<tr><td>${STEP_ICON[s.state] || "·"}</td><td>${esc(s.label)}</td><td class="muted">${esc(s.note || "")}</td></tr>`).join("")}</table>`;
}

function mnLiveHtml() {
  const j = MJOB, last = MS && MS.last;
  if (!last) return "";
  const running = j && j.running;
  const head = running ? `⏳ Идёт прогон «Раз в месяц» · ${esc(j.step || "")}` : last.state === "error" ? `❌ Последний прогон остановился с ошибкой: ${esc((j && j.error) || "см. шаги")}` : last.state === "stopped" ? "⏸️ Последний прогон остановлен" : `✅ Последний прогон закончен ${ftime(last.finished)}`;
  return `<div class="hint ${running ? "" : last.state === "error" ? "bad" : last.state === "stopped" ? "warn" : "ok"}">${head}</div>${mnStepsHtml(last.steps)}
    ${j && j.notes && j.notes.length ? `<ul class="muted" style="font-size:.8125rem">${j.notes.slice(-6).map((n) => `<li>${esc(n)}</li>`).join("")}</ul>` : ""}`;
}

function mnPlanHtml() {
  const P = MP, T = P.total, running = MJOB && MJOB.running;
  const fresh = P.cameras.filter((c) => c.first_run);
  const rows = P.cameras.filter((c) => !c.first_run).map((c) => `<tr><td><b>${esc(c.name)}</b></td><td>${esc(c.since_iso)}</td><td class="n">${int(c.clips)}</td><td class="n">${fb(c.bytes)}</td><td class="n">${int(c.to_analyse)}</td><td class="n">≈ ${fb(c.junk_bytes)}</td>
      <td class="n">${c.convert.clips ? `${fb(c.convert.bytes)} → −${c.convert.forecast_known ? fb(c.convert.saved_bytes) : "?"}` : "—"}</td></tr>`).join("");
  return `<h3>🗓️ План на месяц</h3>
    ${P.warnings.map((w) => `<div class="hint warn">⚠️ ${esc(w)}</div>`).join("")}
    <div class="kpis">
      ${kpi(int(T.clips), "🎞️ новых клипов", fb(T.bytes))}
      ${kpi("≈ " + fdur(T.secs), "⏳ время (на этом ПК)", "индекс + движение + YOLO + Ollama" + (T.convert_bytes ? " + пережатие" : ""))}
      ${kpi("≈ " + fb(T.freed_bytes), "💾 освободится", `чистка ≈ ${fb(T.junk_bytes)} (доля мусора ${nf(100 * P.junk_share, 0)} %) + пережатие ≈ ${fb(T.convert_saved_bytes)}`)}
      ${kpi(nf(P.ai.last30_eur, 2) + " €", "☁️ облако за 30 дней", `${int(P.ai.last30_requests)} запросов · режим «${esc(P.ai.cloud)}» · бюджет осталось ${nf(P.ai.left_eur, 2)} из ${nf(P.ai.budget_eur, 2)} €`)}
    </div>
    <table><tr><th>Камера</th><th>Новые клипы с</th><th class="n">Клипов</th><th class="n">Объём</th><th class="n">К анализу</th><th class="n">Мусор (оценка)</th><th class="n">Пережатие новых</th></tr>${rows}</table>
    ${fresh.length ? `<p class="muted">Не анализировались и в прогон не входят (${fresh.length}): ${fresh.map((c) => esc(c.name)).join(", ")} — для них сначала обычный путь: профиль → движение → блоки.</p>` : ""}
    <p class="muted" style="font-size:.8125rem">Оценка по скорости прошлых прогонов (пока их не было — по замерам этапов) и доле мусора на вашем архиве; сам индекс может найти больше клипов, чем известно сейчас. Камеры «не анализировалась» не участвуют: для них сначала обычный путь (профиль → движение → блоки).</p>
    <div class="toolbar">
      <button class="primary" data-m6="mstart" ${running || (CJOB && CJOB.running) ? "disabled" : ""}>📅 Запустить «Раз в месяц»</button>
      <label title="Облако спросит о спорных клипах только если оно включено в настройках, хватает бюджета и эпоха не детская"><input type="checkbox" id="mn-cloud" ${P.cloud_mode === "on" ? "" : "disabled"}> спрашивать и облако (режим: ${esc(P.cloud_mode)})</label>
      <button data-m6="mplan">🔄 Пересчитать план</button>
    </div>
    <p class="muted" style="font-size:.8125rem">Прогон только читает шару: индекс → кадры новых дней → проверка сцены → движение → люди и звери → Ollama → блоки. Эпоха по умолчанию продолжается; если кадры новых дней сильно другие, камера пропускается и вы увидите «возможно, новая эпоха». Ничего не удаляется и не заменяется: блоки ждут вашего решения, пережатие — отдельная кнопка после чистки.</p>`;
}

function mnCardHtml() {
  const L = MS.last;
  if (!L || !L.card || !L.card.cameras) return `<div class="hint">📭 Прогонов «Раз в месяц» ещё не было — карточка появится после первого.</div>`;
  const C = L.card, T = C.total;
  const cams = C.cameras.map((c) => `<tr><td><b>${esc(c.name)}</b></td><td>${esc(c.since_iso)}</td><td class="n">${int(c.clips)}</td><td class="n">${int(c.analysed)}</td>
    <td class="n">${c.junk.blocks ? `<b>${fb(c.junk.bytes)}</b><br><small class="muted">${int(c.junk.clips)} клипов · ${int(c.junk.blocks)} бл.</small>` : "—"}</td>
    <td class="n">${c.findings.people || c.findings.animals ? `👤 ${int(c.findings.people)} · 🐾 ${int(c.findings.animals)}` : "—"}</td><td class="n">${c.doubtful ? "❓ " + int(c.doubtful) : "—"}</td>
    <td>${c.held ? `<span class="badge warn">возможно, новая эпоха с ${esc(c.held.day_iso)}</span> <button data-m6="mdrift" data-cam="${c.id}" data-day="${c.held.day}" title="Это тот же ракурс (люди, туман, свет): камера войдёт в следующий прогон">Это та же эпоха</button> <a href="#/epochs">📍 решить</a>` : c.analysed || !c.clips ? '<span class="badge ok">продолжает эпоху</span>' : '<span class="badge warn" title="Новые клипы лежат в эпохе без роли: выберите роль на экране «Эпохи»">анализ пропущен</span>'}</td></tr>`).join("");
  return `<h3>🗒️ Что накопилось за месяц <small class="muted">(прогон от ${ftime(L.started)})</small></h3>
    ${(C.warnings || []).map((w) => `<div class="hint warn">⚠️ ${esc(w)}</div>`).join("")}
    <div class="kpis">
      ${kpi(int(T.clips), "🎞️ новых клипов", fb(T.bytes))}
      ${kpi(fb(T.junk_bytes), "🗑️ предложено к удалению из новых", `${int(T.junk_clips)} клипов`, T.junk_clips ? "" : "dim")}
      ${kpi(C.waiting.blocks ? fb(C.waiting.bytes) : "—", "⏳ всего ждёт решения", `${int(C.waiting.blocks)} блоков · <a href="#/decide">к списку блоков</a>`, C.waiting.blocks ? "" : "dim")}
      ${kpi(int(C.waiting.findings.unsure), "❓ спорных", `находок: 👤 ${int(C.waiting.findings.people)} · 🐾 ${int(C.waiting.findings.animals)} · <a href="#/findings">открыть</a>`, C.waiting.findings.unsure ? "" : "dim")}
      ${kpi(C.outdated.clips ? int(C.outdated.clips) : "0", "♻️ устарело по версии методики", C.outdated.clips ? `клипов в ${int(C.outdated.epochs)} эпохах — не трогал; <a href="#/learn">🧠 пересчёт кнопкой</a>` : "всё актуально", C.outdated.clips ? "" : "dim")}
    </div>
    <table><tr><th>Камера</th><th>С дня</th><th class="n">Новых</th><th class="n">Посчитано</th><th class="n">К удалению</th><th class="n">Находки</th><th class="n">Спорные</th><th>Эпоха</th></tr>${cams}</table>
    ${mnStepsHtml(L.steps)}
    <h3>🎞️ После одобрения чистки</h3>
    <p>Пережать новые клипы можно, когда блоки решены: клипы из открытых блоков конвертер не берёт. Режим конвертера сейчас: <b>${C.convert_mode === "live" ? "боевой" : "сухой прогон"}</b> (меняется только в ⚙️ Настройках).</p>
    <div class="toolbar"><button class="primary" data-m6="mconvert" ${(CJOB && CJOB.running) || (MJOB && MJOB.running) ? "disabled" : ""}>🎞️ Пережать новые клипы</button> <a href="#/convert">открыть «Конвертер»</a></div>`;
}

function mnRender() {
  view.innerHTML = `
    <h2>📅 Раз в месяц</h2>
    <p class="sub">Раз в месяц обрабатываются только новые клипы: старые результаты не пересчитываются. Консольный вариант: <span class="mono">camclean monthly</span>.</p>
    <div id="mnlive">${mnLiveHtml()}</div>
    ${mnPlanHtml()}
    ${mnCardHtml()}`;
}

// reminder on the overview: «последний прогон …»
async function m6OverviewNote() {
  try {
    const s = await api("/api/monthly/state");
    const l = s.last, el = document.createElement("div");
    const days = l && l.finished ? Math.floor((Date.now() / 1000 - l.finished) / 86400) : null;
    el.className = "hint " + (days == null || days > 35 ? "warn" : "ok");
    el.innerHTML = days == null ? `📅 «Раз в месяц» ещё не запускался. <a href="#/monthly">Открыть план →</a>` : `📅 Последний прогон «Раз в месяц»: ${ftime(l.finished)} (${days} дн. назад)${days > 35 ? " — пора запустить новый" : ""}. <a href="#/monthly">Открыть →</a>`;
    const h2 = view.querySelector("h2");
    if (h2 && !view.querySelector(".m6note")) { el.classList.add("m6note"); h2.insertAdjacentElement("afterend", el); }
  } catch (e) { /* optional */ }
}

// ================================================================= settings of the converter
function cvSettingsHtml(s) {
  return `<label class="row"><span>🎞️ Режим конвертера</span><select id="s-cmode"><option value="dry" ${s.convert_mode !== "live" ? "selected" : ""}>сухой прогон: на шаре ничего не меняется (по умолчанию)</option><option value="live" ${s.convert_mode === "live" ? "selected" : ""}>боевой: файлы заменяются пережатыми, оригиналы — в карантин</option></select><small>Боевой режим включается только здесь. Перед ним сделайте пробное пережатие и сухой прогон на экране «Конвертер».</small></label>
    <label class="row"><span>⚙️ Параллельных пережатий</span><input type="number" id="s-cwork" min="1" max="4" value="${s.convert_workers}"><small>ПК слабый: 1. Потоки ffmpeg делятся поровну.</small></label>
    <label class="row"><span>🧵 Потоков ffmpeg на клип (0 — автоматически)</span><input type="number" id="s-cthr" min="0" max="64" value="${s.convert_threads}"></label>
    <label class="row"><span>💽 Остановиться, если на томе шары свободно меньше, ГиБ (0 — не проверять)</span><input type="number" id="s-cfree" min="0" value="${s.convert_min_free_gib}"></label>
    <label class="row"><span>⏳ Не трогать клипы моложе, часов</span><input type="number" id="s-cage" min="0" value="${s.convert_min_age_hours}"></label>
    <label class="row"><span>🕘 Работать только в окнах (через запятую, пусто — всегда)</span><input type="text" id="s-crun" value="${esc((s.convert_run_hours || []).join(", "))}" placeholder="22:00-07:00"><small>Вне окна задача ждёт («⏸ вне расписания») и сама продолжается.</small></label>
    <label class="row"><span>🤫 «Тихие» часы: один поток, 2 потока ffmpeg (пока вы работаете)</span><input type="text" id="s-cquiet" value="${esc((s.convert_quiet_hours || []).join(", "))}" placeholder="09:00-18:00"></label>
    <label class="row"><span>📄 Файл camera-profiles.json старого конвертера (необязательно)</span><input type="text" id="s-clegacy" value="${esc(s.convert_legacy_profiles || "")}"><small>Берётся только качество по камерам; применяется кнопкой «Учесть журнал старого конвертера» на экране «Конвертер».</small></label>
    <label class="row"><span>🔎 Путь к ffprobe (пусто — рядом с ffmpeg)</span><input type="text" id="s-cprobe" value="${esc(s.ffprobe || "")}"></label>
    <div class="toolbar"><button class="primary" data-m6="csetsave">💾 Сохранить настройки конвертера</button>${gdFlowBtns({ save: "cvset" })}<span id="cvsetres" class="muted"></span></div>`;
}

async function m6SettingsLoad() {
  const box = $("#cvset");
  if (!box) return;
  const s = await api("/api/settings");
  box.innerHTML = cvSettingsHtml(s);
  box.dataset.mode = s.convert_mode;
}

async function cvSettingsSave() {
  const box = $("#cvset"), mode = $("#s-cmode").value;
  if (mode === "live" && box.dataset.mode !== "live" && !(await uxAsk({ title: "Включить боевой режим конвертера?", what: "Пережатые файлы будут заменять оригиналы на шаре. Оригиналы уходят в карантин.", undo: "Да: пока карантин не очищен, оригиналы можно вернуть. Режим можно выключить в любой момент.", ok: "Включить" }))) return false;
  const list = (id) => $(id).value.split(",").map((x) => x.trim()).filter(Boolean);
  await api("/api/settings", { convert_mode: mode, convert_workers: Number($("#s-cwork").value), convert_threads: Number($("#s-cthr").value), convert_min_free_gib: Number($("#s-cfree").value), convert_min_age_hours: Number($("#s-cage").value), convert_run_hours: list("#s-crun"), convert_quiet_hours: list("#s-cquiet"), convert_legacy_profiles: $("#s-clegacy").value, ffprobe: $("#s-cprobe").value });
  box.dataset.mode = mode;
  $("#cvsetres").textContent = "✅ сохранено";
  return true;
}
