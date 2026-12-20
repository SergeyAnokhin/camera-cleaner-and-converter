"use strict";
// camclean web UI, stage M5: «История и обучение» — what the user's decisions say about the
// method of each epoch, suggestions with a forecast, versions with diff and rollback, re-runs.
// Loaded after m4.js, before app.js. Nothing here changes the method without the user's button.

let LRN = null, LEP = null, lTrial = {}, lCloud = false;

const ACTION_RU = { approve: "✅ одобрен", approve_except: "✂️ кроме отмеченных", reject: "❌ отклонён", later: "⏭ позже", clip_verdict: "✏️ вердикт клипа" };
const REASON_RU = { people_animals: "там люди или звери", memory: "ценные записи", child: "в кадре ребёнок", harsh: "методика слишком жёсткая", unsure: "нужен второй взгляд", other: "другое" };
const ORIGIN_RU = { base: "исходная", suggestion: "💡 предложение", manual: "✍️ вручную", rollback: "↩️ откат", zones: "🗺️ зоны" };
const STEP_RU = { blocks: "блоки", ai_apply: "наложение ответов ИИ", rejudge: "детектор по рамкам (без видео)", escalate: "вопрос ИИ по спорному", motion: "движение по видео", detect: "детектор" };
const RUN_STATE = { pending: ["⏳ ждёт пересчёта", "warn"], running: ["⏳ идёт", "run"], done: ["✅ готово", "ok"], stopped: ["⏸️ остановлен", "warn"], error: ["❌ ошибка", "bad"] };
const CHANGE_RU = { new: ["🆕 новый", "warn"], grew: ["📈 вырос", "warn"], shrank: ["📉 уменьшился", "ok"], same: ["＝ без изменений", ""], gone: ["🗑️ исчез", "ok"] };
const CAUSE_ICON = { weak: "📉", weak_low: "📉", zone: "🗺️", mask: "🎭", box_mask: "🎭", static: "🧊", calm: "🍃", one_frame: "🎞️", species: "🐾", ai: "🖥️", ai_cloud: "☁️", no_detect: "🎯", not_moving: "🪨", still: "🪨", no_boxes: "🙈", broken: "💔", no_motion: "⏳", fixed: "✅", unknown: "❓" };
const SOURCE_RU = { marked: "✂️ вы оставили при одобрении", rejected_marked: "❌ отмечен в отклонённом блоке", word: "✏️ ваш вердикт «есть кто-то»" };

const gib = (b) => fb(Math.abs(b || 0));
const signed = (n, f = int) => (n > 0 ? "+" : n < 0 ? "−" : "±") + f(Math.abs(n));
const runBadge = (s) => `<span class="badge ${(RUN_STATE[s] || ["", ""])[1]}">${(RUN_STATE[s] || [s])[0]}</span>`;

/** Stacked bar: approved as is / approved with edits / kept back / rejected. */
function accBar(a) {
  const tot = a.proposed_bytes;
  if (!tot) return '<span class="muted">решений ещё нет</span>';
  const seg = (b, c, t) => (b > 0 ? `<a style="width:${(100 * b) / tot}%;background:${c}" title="${t}: ${gib(b)}">${(100 * b) / tot >= 12 ? gib(b) : ""}</a>` : "");
  return `<div class="segbar">${seg(a.clean.bytes, "var(--ok)", "✅ одобрено без правок")}${seg(a.edited.bytes, "#7bb37b", "✂️ одобрено с правками")}${seg(a.edited.marked_bytes, "var(--warn)", "✂️ оставлено вами внутри блоков")}${seg(a.rejected.bytes, "var(--bad)", "❌ отклонено")}</div>`;
}
const accLegend = `<div class="legend"><span><i style="background:var(--ok)"></i>✅ одобрено без правок</span><span><i style="background:#7bb37b"></i>✂️ одобрено с правками</span><span><i style="background:var(--warn)"></i>оставлено вами (ложный мусор)</span><span><i style="background:var(--bad)"></i>❌ отклонено</span></div>`;

function matrixHtml(rows) {
  if (!rows.length) return '<p class="muted">Пока не с чем сравнивать: нужны решения по блокам или ваши вердикты «✏️ это…» по клипам, которые смотрели YOLO или ИИ.</p>';
  const by = {};
  rows.forEach((r) => (by[r.source] = by[r.source] || []).push(r));
  const body = Object.entries(by).map(([src, list]) => list.sort((a, b) => b.total - a.total).map((r, i) => {
    const ag = r.agree == null ? '<span class="muted">—</span>' : `<b class="${r.agree / r.total >= 0.8 ? "" : "low"}">${int(r.agree)} из ${int(r.total)}</b> <small class="muted">(${pct(r.agree, r.total)})</small>`;
    return `<tr>${i === 0 ? `<td rowspan="${list.length}"><b>${esc(src)}</b></td>` : ""}<td>«${esc(r.said_ru)}»</td><td class="n">${int(r.keep)}</td><td class="n">${int(r.junk)}</td><td class="n">${ag}</td></tr>`;
  }).join("")).join("");
  return `<table class="mini matrix"><tr><th>Кто</th><th>Сказал</th><th class="n" title="Вы оставили клип (отметка, вердикт «есть кто-то»)">👤 вы: оставить</th><th class="n" title="Вы одобрили удаление или сказали «никого»">🗑️ вы: мусор</th><th class="n">Подтверждено</th></tr>${body}</table>
    <p class="muted" style="font-size:12px">«Подтверждено» — сколько раз ваше решение совпало со сказанным: «человек/зверь» ↔ вы оставили, «никого/птица/мусор» ↔ вы одобрили удаление. «Спорное» и «не понять» ничего не утверждают.</p>`;
}

// ---------- overview ----------
async function pLearn(arg) {
  await ensureRoles();
  if (arg) return pLearnEpoch(Number(arg));
  LRN = await api("/api/learn");
  const t = LRN.total, eps = LRN.epochs;
  const stable = eps.filter((e) => e.stability.state === "stable").length, withDec = eps.filter((e) => e.acc.decisions).length;
  const rows = eps.map((e) => {
    const a = e.acc, ep = e.epoch;
    return `<tr class="click" data-go="#/learn/${ep.id}"><td><b>${esc(ep.camera)}</b><br><small class="muted">${esc(ep.label.split(" · ").slice(1).join(" · "))} · ${fday(ep.start)} – ${fday(ep.end)}</small></td>
      <td>${roleBadge(ep.role)}</td><td class="n">v${ep.ver}<br><small class="muted">итераций ${e.iterations}</small></td>
      <td class="n">${int(a.decisions)}${a.dry ? `<br><small class="muted">🧪 сухих ${int(a.dry)}</small>` : ""}</td>
      <td style="min-width:180px">${accBar(a)}</td>
      <td class="n">${a.proposed_bytes ? pct(a.clean.bytes, a.proposed_bytes) : "—"}</td>
      <td class="n">${e.misses ? `<b class="low">${int(e.misses)}</b>${e.hard ? `<br><small class="muted">трудных ${int(e.hard)}</small>` : ""}` : "0"}</td>
      <td class="n">${e.suggestions ? `<span class="badge warn">💡 ${e.suggestions}</span>` : "—"}</td>
      <td><small>${esc(e.stability.text)}</small></td>
      <td class="n">${e.broken.clips ? `<span class="badge warn" title="${gib(e.broken.bytes)}">${int(e.broken.clips)}</span>` : "0"}</td></tr>`;
  }).join("");
  const recent = LRN.recent.map((d) => `<tr><td>${ftime(d.at)}</td><td>${esc(d.camera || "")}<br><small class="muted">${esc(d.epoch)}</small></td>
      <td>${ACTION_RU[d.action] || esc(d.action)}${d.dry ? ' <span class="badge warn">🧪 сухой</span>' : ""}</td>
      <td><small>${d.action === "clip_verdict" ? `«${esc(PICK.find((x) => x[0] === d.reason)?.[1] || d.reason)}» · <span class="mono">${esc(d.path)}</span>` : `${esc(REASON_RU[d.reason] || d.reason)}${d.marked ? ` · отмечено ${int(d.marked)}` : ""}`}</small></td>
      <td class="n">${d.action === "clip_verdict" ? "1 клип" : `${int(d.clips)} · ${gib(d.bytes)}`}</td><td class="n">v${d.mver}</td></tr>`).join("");
  view.innerHTML = `<h2>🧠 История и обучение</h2>
    <p class="sub">Что ваши решения говорят о методике каждой эпохи: где она ошиблась, что поправить и что изменится. Методика меняется только по вашей кнопке, каждая правка — новая версия с историей и откатом.</p>
    <div class="hint">💡 <b>Как это работает.</b> 1) Вы решаете по блокам («Удалить», «кроме отмеченных», «Не удалять») и по клипам («✏️ это…»); в сухом прогоне решения тоже запоминаются. 2) Здесь видно, сколько гигабайт методика предложила верно, а где ошиблась: отмеченные вами клипы — «ложный мусор». 3) Для каждой ошибки программа ищет причину (слабая рамка ниже порога, объект вне зоны, пятно под шумовой маской, ответ ИИ) и предлагает правку с прогнозом. 4) «Применить» пишет новую версию методики эпохи в профиль и пересчитывает только затронутое; что изменилось — в отчёте пересчёта. Цель — 2–3 итерации на эпоху.</div>
    <div class="kpis">
      ${kpi(int(t.decisions), "🗳️ решений по блокам", `${t.dry ? `🧪 из них сухих ${int(t.dry)} · ` : ""}эпох с решениями: ${withDec}`)}
      ${kpi(gib(t.clean.bytes), "✅ одобрено без правок", `${int(t.clean.n)} блоков · ${pct(t.clean.bytes, t.proposed_bytes)} предложенного`)}
      ${kpi(gib(t.edited.bytes), "✂️ одобрено с правками", `оставлено вами ${int(t.edited.marked_clips)} клипов · ${gib(t.edited.marked_bytes)}`)}
      ${kpi(gib(t.rejected.bytes), "❌ отклонено", `${int(t.rejected.n)} блоков`)}
      ${kpi(t.proposed_bytes ? pct(t.clean.bytes + t.edited.bytes, t.proposed_bytes) : "—", "🎯 точность методики", "доля предложенного объёма, которую вы отпустили")}
      ${kpi(`${stable} / ${eps.length}`, "🟢 эпох стабилизировалось", "≥ 3 решений на версии, ≥ 90 % без правок")}
    </div>
    ${t.proposed_bytes ? accBar(t) + accLegend : ""}
    <h3>📍 Эпохи</h3>
    <table><tr><th>Камера и эпоха</th><th>Роль</th><th class="n">Версия</th><th class="n">Решений</th><th>Предложено → решено</th><th class="n" title="Доля объёма, одобренная без правок">Без правок</th><th class="n" title="Клипы, которые вы оставили, а методика считала мусором">Ошибки</th><th class="n">Правки</th><th>Стабильность</th><th class="n" title="Файлы, которые ffmpeg не читает">Битые</th></tr>${rows || '<tr><td colspan="10" class="muted">Нет эпох с ролью.</td></tr>'}</table>
    <h3>🤖 Кто что сказал → что решили вы</h3>
    ${matrixHtml(LRN.matrix)}
    ${runsHtml(LRN.runs, true)}
    <h3>🗂️ Последние решения</h3>
    ${recent ? `<table class="mini"><tr><th>Когда</th><th>Эпоха</th><th>Решение</th><th>Причина / отметки</th><th class="n">Объём</th><th class="n">Версия</th></tr>${recent}</table>` : '<p class="muted">Решений пока нет: начните с блоков на экране «Обзор».</p>'}`;
}

// ---------- re-runs ----------
function runHtml(r, withEpoch) {
  const a = r.after;
  const head = `<div class="ehead">${runBadge(r.state)} <b>v${r.ver}</b>${withEpoch ? ` · <a href="#/learn/${r.epoch_id}">${esc(r.camera)} · ${esc(r.epoch || "эпоха")}</a>` : ""} <small class="muted">${ftime(r.started)}${r.finished ? " → " + ftime(r.finished) : ""} · шаги: ${(r.steps || []).map((s) => STEP_RU[s] || s).join(" → ")}</small></div>`;
  const note = r.note ? `<div class="muted" style="font-size:12px">${esc(r.note)}</div>` : "";
  const again = !withEpoch && ["pending", "stopped", "error"].includes(r.state) ? `<div class="toolbar"><button class="primary" data-m5="rerun">▶️ Пересчитать</button><label title="Только для эпох, где облако разрешено; по умолчанию — только Ollama"><input type="checkbox" id="l-cloud" ${lCloud ? "checked" : ""}> ☁️ спорное — и в облако (по настройкам и бюджету)</label></div>` : "";
  if (!a) return `<div class="card">${head}${note}${again}</div>`;
  const blocks = a.blocks.filter((b) => b.change !== "same");
  const bl = blocks.length ? `<table class="mini"><tr><th>Блок</th><th>Период</th><th class="n">Было</th><th class="n">Стало</th></tr>${blocks.slice(0, 40).map((b) => `<tr><td><span class="badge ${(CHANGE_RU[b.change] || ["", ""])[1]}">${(CHANGE_RU[b.change] || [b.change])[0]}</span> ${esc(BLOCK_KIND[b.kind] || b.kind)}</td><td>${period(b.t0, b.t1)}</td><td class="n">${b.was_bytes ? gib(b.was_bytes) : "—"}</td><td class="n">${b.bytes ? gib(b.bytes) : "—"}</td></tr>`).join("")}</table>` : '<p class="muted">Блоки не изменились.</p>';
  const left = a.left.list.length ? `<details><summary>🔙 ушли из мусора: ${int(a.left.clips)} клипов · ${gib(a.left.bytes)}</summary><div class="mono" style="max-height:220px;overflow:auto">${a.left.list.map((c) => `${ftime(c.ts)} · ${esc(c.p)}`).join("<br>")}</div></details>` : "";
  const came = a.came.list.length ? `<details><summary>➕ пришли в мусор: ${int(a.came.clips)} клипов · ${gib(a.came.bytes)}</summary><div class="mono" style="max-height:220px;overflow:auto">${a.came.list.map((c) => `${ftime(c.ts)} · ${esc(c.p)}`).join("<br>")}</div></details>` : "";
  return `<div class="card">${head}${note}
    <div class="enums"><span>было: <b>${int(a.before.blocks)}</b> блоков · <b>${int(a.before.clips)}</b> клипов · <b>${gib(a.before.bytes)}</b></span><span>стало: <b>${int(a.after.blocks)}</b> · <b>${int(a.after.clips)}</b> · <b>${gib(a.after.bytes)}</b></span>
      <span>ушли из мусора: <b>${int(a.left.clips)}</b></span><span>пришли: <b>${int(a.came.clips)}</b></span></div>
    ${bl}${left}${came}${again}</div>`;
}
function runsHtml(runs, withEpoch) {
  if (!runs.length) return withEpoch ? "" : `<h3>🔁 Пересчёты</h3><p class="muted">Пересчётов ещё не было.</p>`;
  return `<h3>🔁 Пересчёты: что изменилось</h3>${runs.map((r) => runHtml(r, withEpoch)).join("")}`;
}

// ---------- forecasts ----------
function fcHtml(fc) {
  const steps = (fc.steps || []).map((s) => STEP_RU[s] || s).join(" → ");
  const time = fc.eta_secs > 1 ? ` · по времени ≈ ${fdur(fc.eta_secs)}` : " · секунды, без видео";
  if (!fc.ready) return `<div class="hint warn">⏳ ${esc(fc.note)}<br><small>Шаги: ${steps}${time}. Сейчас в мусоре: ${int(fc.junk_before.clips)} клипов · ${gib(fc.junk_before.bytes)}.</small></div>`;
  const d = fc.delta, u = fc.undecided_delta, m = fc.marks;
  const less = d.clips < 0 ? `в мусоре станет на <b>${int(-d.clips)} клипов / ${gib(-d.bytes)} меньше</b>` : d.clips > 0 ? `в мусоре станет на <b>${int(d.clips)} клипов / ${gib(d.bytes)} больше</b>` : "объём мусора не изменится";
  const marks = m.in_junk ? `из ваших отметок покрыто <b>${int(m.covered)} из ${int(m.in_junk)}</b>` : m.total ? "ваши отметки уже не в мусоре" : "отметок нет";
  const warn = fc.approved_lost ? `<br>⚠️ одобренных вами к удалению клипов выпадет из мусора: <b>${int(fc.approved_lost)}</b>` : "";
  const fnd = fc.findings_delta ? ` · находок людей и зверей ${signed(fc.findings_delta)}` : "";
  return `<div class="hint ${m.in_junk && m.covered === m.in_junk && !fc.approved_lost ? "ok" : ""}">🔮 ${less}; ${marks}${fnd}.<br><small>Среди ещё не решённого: ${signed(u.clips)} клипов / ${d.bytes === 0 && u.bytes === 0 ? "0" : (u.bytes > 0 ? "+" : u.bytes < 0 ? "−" : "") + gib(u.bytes)} · блоков ${fc.blocks_before} → ${fc.blocks_after} · шаги: ${steps}${time}</small>${warn}</div>`;
}
const diffHtml = (diff) => (diff && diff.length ? `<ul class="diff">${diff.map((x) => `<li>${esc(x.label)}: <s>${esc(x.from)}</s> → <b>${esc(x.to)}</b></li>`).join("")}</ul>` : "");

// ---------- epoch ----------
function knobInput(k) {
  const cur = k.key in lTrial ? lTrial[k.key] : k.value;
  if (k.unit === "choice") return `<select data-l5k="${k.key}">${k.choices.map((c) => `<option value="${c.id}" ${c.id === cur ? "selected" : ""}>${esc(c.label)}</option>`).join("")}</select>`;
  if (k.unit === "set") return k.choices.map((c) => `<label style="white-space:nowrap;margin-right:8px"><input type="checkbox" data-l5set="${k.key}" value="${c.id}" ${cur.includes(c.id) ? "checked" : ""}> ${esc(c.label)}</label>`).join(" ");
  if (k.unit === "bool") return `<label><input type="checkbox" data-l5k="${k.key}" ${cur ? "checked" : ""}> да</label>`;
  const [mul, step] = k.unit === "share" ? [100, 0.01] : k.unit === "conf" ? [100, 1] : k.unit === "secs" ? [1 / 60, 1] : [1, 1];
  return `<input type="number" data-l5k="${k.key}" data-mul="${mul}" step="${step}" min="${nf(k.min * mul, 4).replace(/\s/g, "").replace(",", ".")}" max="${String(k.max * mul)}" value="${String(Math.round(cur * mul * 10000) / 10000)}" style="width:110px"> <small class="muted">${k.unit === "share" || k.unit === "conf" ? "%" : k.unit === "secs" ? "мин" : ""}</small>`;
}
const showVal = (k, v) => (k.unit === "share" ? nf(v * 100, v < 0.01 ? 2 : 1) + " %" : k.unit === "conf" ? nf(v * 100, 0) + " %" : k.unit === "secs" ? nf(v / 60, 0) + " мин" : k.unit === "bool" ? (v ? "да" : "нет") : k.unit === "set" ? (v.length ? v.join(", ") : "нет") : esc(v));

function missCard(cam, m) {
  const t = m.t != null ? m.t : 0;
  const box = m.box ? `<i class="box" style="left:${m.box[0] * 100}%;top:${m.box[1] * 100}%;width:${(m.box[2] - m.box[0]) * 100}%;height:${(m.box[3] - m.box[1]) * 100}%"></i><span class="tag">${esc(m.box_cls)} ${nf(m.box_conf * 100, 0)} %</span>` : "";
  const causes = m.causes.map((c) => `<li class="${c.hard ? "muted" : ""}">${CAUSE_ICON[c.code] || "•"} ${esc(c.text)}${c.fix && c.fix.text ? ` <small>→ ${esc(c.fix.text)}</small>` : c.fix && c.fix.key === "zones" ? " <small>→ расширить зону</small>" : ""}</li>`).join("");
  return `<figure class="clip ${m.hard ? "" : "unsure"}" data-clip="${esc(m.p)}" data-cam="${cam}">
    <div class="shot"><img loading="lazy" src="/api/thumb?cam=${cam}&p=${encodeURIComponent(m.p)}&t=${String(Math.round(t * 10) / 10)}" alt="" onerror="this.classList.add('err');this.alt='кадр не получен'">${box}
      <button class="play" data-m2="play" data-p="${esc(m.p)}" title="Посмотреть клип">▶</button></div>
    <figcaption><b>${ftime(m.ts)}</b> · ${fb(m.size)}${m.night ? " 🌙" : ""}<br><small>${SOURCE_RU[m.source] || esc(m.source)}</small>${m.hard ? ' <span class="badge">🧩 трудный пример</span>' : ""}
      <ul class="causes">${causes}</ul></figcaption></figure>`;
}

async function pLearnEpoch(id) {
  const d = await api(`/api/learn/epoch/${id}`);
  if (!LEP || LEP.epoch.id !== id) lTrial = {};
  LEP = d;
  const e = d.epoch, a = d.accuracy, st = d.stability;
  const cls = { stable: "ok", unstable: "warn", learning: "" }[st.state] || "";
  const vers = d.by_version.map((v) => `<tr><td><b>v${v.ver}</b>${v.ver === e.ver ? ' <span class="badge run">текущая</span>' : ""}</td><td class="n">${int(v.acc.decisions)}</td><td style="min-width:200px">${accBar(v.acc)}</td><td class="n">${pct(v.acc.clean.bytes, v.acc.proposed_bytes)}</td><td class="n">${int(v.acc.edited.marked_clips)}</td><td class="n">${int(v.acc.rejected.n)}</td></tr>`).join("");
  const sugg = d.suggestions.map((s, i) => `<div class="card sugg"><div class="ehead">💡 <b>${esc(s.title)}</b></div>
      <div class="muted">${esc(s.why)}</div>${diffHtml(s.diff)}${fcHtml(s.forecast)}
      <div class="toolbar"><button class="primary" data-m5="apply-sugg" data-i="${i}">✅ Применить как версию v${e.ver + 1}</button><span class="muted">запишется в профиль эпохи; откатить можно в истории версий</span></div></div>`).join("");
  const misses = d.misses;
  const open = misses.filter((m) => !m.hard), hard = misses.filter((m) => m.hard);
  const knobs = d.knobs.map((k) => `<tr class="${k.changed ? "chg" : ""}"><td>${esc(k.label)}${k.help ? `<br><small class="muted">${esc(k.help)}</small>` : ""}</td>
      <td class="n">${showVal(k, k.value)}${k.changed ? `<br><small class="muted">по умолчанию ${showVal(k, k.default)}</small>` : ""}</td><td>${knobInput(k)}</td><td><small class="muted">${STEP_RU[k.rerun] || k.rerun}</small></td></tr>`).join("");
  const hist = d.history.map((h) => `<tr><td><b>v${h.ver}</b>${h.ver === e.ver ? ' <span class="badge run">текущая</span>' : ""}</td><td>${ftime(h.at)}</td><td>${ORIGIN_RU[h.origin] || esc(h.origin)}${h.note ? `<br><small class="muted">${esc(h.note)}</small>` : ""}</td>
      <td>${diffHtml(h.diff) || '<span class="muted">—</span>'}${h.forecast && h.forecast.ready ? `<small class="muted">прогноз был: ${signed(h.forecast.delta.clips)} клипов мусора, отметок покрыто ${h.forecast.marks.covered} из ${h.forecast.marks.in_junk}</small>` : ""}</td>
      <td>${h.ver !== e.ver ? `<button data-m5="rollback" data-ver="${h.ver}">↩️ Вернуть эту</button>` : ""}</td></tr>`).join("");
  const br = d.broken;
  const rej = d.rejected_whole.map((r) => `<tr><td>${period(r.t0, r.t1)}</td><td>${esc(BLOCK_KIND[r.kind] || r.kind)}</td><td>${esc(REASON_RU[r.reason] || r.reason)}${r.dry ? ' <span class="badge warn">🧪</span>' : ""}</td><td class="n">${int(r.clips)} · ${gib(r.bytes)}</td><td class="n">v${r.mver}</td></tr>`).join("");
  const decs = d.decisions.map((x) => `<tr><td>${ftime(x.at)}</td><td>${ACTION_RU[x.action] || esc(x.action)}${x.dry ? ' <span class="badge warn">🧪 сухой</span>' : ""}</td><td>${period(x.t0, x.t1)}<br><small class="muted">${esc(BLOCK_KIND[x.kind] || x.kind)}</small></td><td class="n">${int(x.clips)} · ${gib(x.bytes)}</td><td class="n">${x.marked ? `${int(x.marked)} · ${gib(x.marked_bytes)}` : "—"}</td><td><small>${esc(REASON_RU[x.reason] || x.reason)}</small></td><td class="n">v${x.mver}</td></tr>`).join("");
  const pending = d.runs.find((r) => ["pending", "stopped", "error"].includes(r.state));
  view.innerHTML = `<p><a href="#/learn">← История и обучение</a></p>
    <h2>🧠 ${esc(e.camera)} · ${esc(e.label.split(" · ").slice(1).join(" · "))} ${roleBadge(e.role)}</h2>
    <p class="sub">${fday(e.start)} – ${fday(e.end)} · методика <b>v${e.ver}</b> · <a href="#/epoch/${e.id}">🗺️ зоны и роль эпохи</a></p>
    <div class="hint ${cls}">${esc(st.text)} · итераций: <b>${st.iterations}</b> (цель 2–3)</div>
    ${pending ? `<div class="hint warn">⏳ Последняя правка ещё не пересчитана: ${(pending.steps || []).map((s) => STEP_RU[s] || s).join(" → ")}. <button class="primary" data-m5="rerun">▶️ Пересчитать</button> <label><input type="checkbox" id="l-cloud" ${lCloud ? "checked" : ""}> ☁️ спорное — и в облако</label></div>` : ""}
    <div class="kpis">
      ${kpi(int(a.decisions), "🗳️ решений", a.dry ? `🧪 сухих ${int(a.dry)}` : "")}
      ${kpi(a.proposed_bytes ? pct(a.clean.bytes, a.proposed_bytes) : "—", "✅ без правок", gib(a.clean.bytes))}
      ${kpi(int(a.edited.marked_clips), "✂️ ложный мусор", `вы оставили ${gib(a.edited.marked_bytes)}`)}
      ${kpi(gib(a.rejected.bytes), "❌ отклонено", `${int(a.rejected.n)} блоков`)}
      ${kpi(`${int(d.base.clips)}`, "🗂️ в мусоре сейчас", `${gib(d.base.bytes)} · блоков ${d.base.blocks}${d.base.ready ? "" : " · движение устарело"}`)}
    </div>
    ${a.proposed_bytes ? accBar(a) + accLegend : ""}
    ${vers ? `<h3>📊 Точность по версиям методики</h3><table class="mini"><tr><th>Версия</th><th class="n">Решений</th><th>Объём</th><th class="n">Без правок</th><th class="n">Оставлено вами</th><th class="n">Отклонено</th></tr>${vers}</table>` : ""}
    <h3>💡 Предложения с прогнозом</h3>
    ${sugg || `<p class="muted">${misses.length ? "Для найденных ошибок нечего подстроить автоматически — посмотрите трудные примеры ниже или попробуйте значения вручную." : "Ошибок методики не найдено."}</p>`}
    <h3>🔍 Где методика ошиблась (${int(open.length)})</h3>
    <p class="muted">Клипы, которые методика считала мусором, а вы оставили. Для каждого — причина и что могло бы помочь.${d.fixed ? ` Уже исправлено текущей версией: ${int(d.fixed)}.` : ""}</p>
    ${open.length ? `<div class="clips findings">${open.map((m) => missCard(e.camera_id, m)).join("")}</div>` : '<p class="muted">—</p>'}
    ${hard.length ? `<h3>🧩 Трудные примеры (${int(hard.length)})</h3><p class="muted">Объект неподвижен, слишком мал или детектор его не видит: порогами это не поправить. Такие клипы — кандидаты на «Не удалять» или на отдельную эпоху.</p><div class="clips findings">${hard.map((m) => missCard(e.camera_id, m)).join("")}</div>` : ""}
    ${rej ? `<h3>❌ Блоки, отклонённые целиком</h3><p class="muted">Без отметок неясно, какие клипы ценные. В следующий раз отметьте их «✂️ оставить» — тогда программа найдёт причину.</p><table class="mini"><tr><th>Период</th><th>Вид</th><th>Причина</th><th class="n">Объём</th><th class="n">Версия</th></tr>${rej}</table>` : ""}
    <h3>🎛️ Параметры эпохи: попробовать своё значение</h3>
    <p class="muted">Поменяйте значения → «🔮 Прогноз» покажет, что станет с мусором; «Применить» запишет новую версию. Значения по умолчанию общие для роли; меняются только для этой эпохи.</p>
    <table class="mini knobs"><tr><th>Параметр</th><th class="n">Сейчас</th><th>Пробное значение</th><th>Что пересчитать</th></tr>${knobs}</table>
    <div class="toolbar"><button data-m5="trial-fc">🔮 Прогноз</button><button class="primary" data-m5="trial-apply">✅ Применить как v${e.ver + 1}</button><button data-m5="trial-reset">↺ Сбросить пробные</button></div>
    <div id="l-trial"></div>
    <h3>🤖 Кто что сказал → что решили вы</h3>${matrixHtml(d.matrix)}
    <h3>📜 История версий методики</h3>
    ${hist ? `<table class="mini"><tr><th>Версия</th><th>Когда</th><th>Откуда</th><th>Что изменилось</th><th></th></tr>${hist}</table>` : '<p class="muted">Методика эпохи ещё не менялась (v0 — значения по умолчанию для роли).</p>'}
    ${runsHtml(d.runs, false)}
    <h3>💔 Битые файлы (${int(br.clips)})</h3>
    ${br.clips ? `<p class="muted">ffmpeg не смог прочитать эти клипы (обрыв записи, нулевой размер): посмотреть нечего, методика их не трогает. Их можно вынести отдельным блоком «битые файлы» на ваше решение «удалить / оставить» (через карантин, как обычно).</p>
      <div class="toolbar">${br.as_block ? `<span class="badge ok">предлагаются блоком</span><button data-m5="broken" data-on="0">Не предлагать</button>` : `<button class="primary" data-m5="broken" data-on="1">🗂️ Предложить блоком на решение (${gib(br.bytes)})</button>`}</div>
      <div class="mono" style="max-height:200px;overflow:auto">${br.list.map((x) => `${ftime(x.ts)} · ${fb(x.size)} · ${esc(x.p)}${x.err ? ` <span class="muted">— ${esc(x.err)}</span>` : ""}`).join("<br>")}</div>` : '<p class="muted">Нет.</p>'}
    <h3>🗳️ Решения по этой эпохе</h3>
    ${decs ? `<table class="mini"><tr><th>Когда</th><th>Решение</th><th>Блок</th><th class="n">Отпущено / отклонено</th><th class="n">Оставлено</th><th>Причина</th><th class="n">Версия</th></tr>${decs}</table>` : '<p class="muted">Решений пока нет.</p>'}`;
}

function trialSet() {
  const set = {};
  for (const k of LEP.knobs) {
    if (!(k.key in lTrial)) continue;
    const v = lTrial[k.key];
    if (JSON.stringify(v) !== JSON.stringify(k.value)) set[k.key] = JSON.stringify(v) === JSON.stringify(k.default) ? null : v;
  }
  return set;
}

async function l5apply(body, what) {
  const r = await api("/api/learn/apply", body);
  let msg = `✅ ${what}: методика эпохи v${r.ver}`;
  if (r.background) msg += r.started ? " · пересчёт запущен" : ` · ${r.note || "нужен пересчёт"}`;
  toast(msg);
  lTrial = {};
  if (r.started) { lastRunning = true; await poll(); }
  await rerender();
}

document.addEventListener("click", async (ev) => {
  const b = ev.target.closest("[data-m5]");
  if (!b) return;
  ev.stopPropagation();
  const e = LEP && LEP.epoch;
  try {
    switch (b.dataset.m5) {
      case "apply-sugg": {
        const s = LEP.suggestions[Number(b.dataset.i)];
        const fc = s.forecast;
        const text = fc.ready ? `в мусоре ${signed(fc.delta.clips)} клипов (${signed(fc.delta.bytes, gib)}), отметок покрыто ${fc.marks.covered} из ${fc.marks.in_junk}` : "точный прогноз — после пересчёта движения";
        if (!confirm(`Применить к эпохе «${e.label}»:\n${s.title}\n\nПрогноз: ${text}.\nШаги: ${(fc.steps || []).map((x) => STEP_RU[x] || x).join(" → ")}.\n\nЭто новая версия v${e.ver + 1}; откатить можно в истории версий. На шаре ничего не меняется.`)) return;
        await l5apply({ epoch_id: e.id, set: s.set, zones: s.zones, origin: "suggestion", note: s.title }, "применено");
        break;
      }
      case "trial-fc": {
        const set = trialSet();
        if (!Object.keys(set).length) { $("#l-trial").innerHTML = '<p class="muted">Пробные значения совпадают с текущими.</p>'; return; }
        $("#l-trial").innerHTML = '<p class="muted">⏳ считаю прогноз…</p>';
        const r = await api("/api/learn/forecast", { epoch_id: e.id, set });
        $("#l-trial").innerHTML = diffHtml(r.diff) + fcHtml(r.forecast);
        break;
      }
      case "trial-apply": {
        const set = trialSet();
        if (!Object.keys(set).length) return alert("Пробные значения совпадают с текущими");
        const r = await api("/api/learn/forecast", { epoch_id: e.id, set });
        const fc = r.forecast;
        const text = fc.ready ? `в мусоре ${signed(fc.delta.clips)} клипов (${signed(fc.delta.bytes, gib)}), отметок покрыто ${fc.marks.covered} из ${fc.marks.in_junk}` : "точный прогноз — после пересчёта движения";
        if (!confirm(`Новая версия v${e.ver + 1}:\n${r.diff.map((x) => `${x.label}: ${x.from} → ${x.to}`).join("\n")}\n\nПрогноз: ${text}.`)) return;
        await l5apply({ epoch_id: e.id, set, origin: "manual", note: "пробные значения" }, "применено");
        break;
      }
      case "trial-reset": lTrial = {}; await rerender(); break;
      case "rollback": {
        const ver = Number(b.dataset.ver);
        if (!confirm(`Вернуть методику эпохи к версии v${ver}? Это будет новая версия v${e.ver + 1} с теми же значениями, что в v${ver}; затронутое пересчитается.`)) return;
        const r = await api("/api/learn/rollback", { epoch_id: e.id, ver });
        toast(`↩️ откат: методика эпохи v${r.ver}${r.background ? (r.started ? " · пересчёт запущен" : " · нужен пересчёт") : ""}`);
        if (r.started) { lastRunning = true; await poll(); }
        await rerender();
        break;
      }
      case "rerun": {
        const id = e ? e.id : null;
        if (!id) return;
        if (lCloud && !confirm("Спорные клипы этой эпохи могут уйти в облако (если облако включено, эпоха разрешена и бюджет не исчерпан). Продолжить?")) return;
        await api("/api/learn/rerun", { epoch_id: id, cloud: lCloud });
        toast("▶️ пересчёт запущен"); lastRunning = true; await poll();
        break;
      }
      case "broken": {
        const on = b.dataset.on === "1";
        if (!confirm(on ? "Предложить битые файлы этой эпохи отдельным блоком? Удалять их или нет — решите на экране блока, как обычно." : "Больше не предлагать битые файлы блоком?")) return;
        await l5apply({ epoch_id: e.id, set: { broken: on ? true : null }, origin: "manual", note: on ? "битые файлы — блоком на решение" : "битые файлы не предлагать" }, on ? "битые файлы будут блоком" : "блок битых файлов убран");
        break;
      }
    }
  } catch (err) { alert(err.message); }
}, true);

document.addEventListener("change", (ev) => {
  if (ev.target.id === "l-cloud") { lCloud = ev.target.checked; return; }
  const k = ev.target.closest("[data-l5k]");
  if (k && LEP) {
    const knob = LEP.knobs.find((x) => x.key === k.dataset.l5k);
    if (knob.unit === "bool") lTrial[knob.key] = k.checked;
    else if (knob.unit === "choice") lTrial[knob.key] = k.value;
    else { const v = Number(k.value); if (Number.isFinite(v)) lTrial[knob.key] = Math.round((v / Number(k.dataset.mul)) * 1e6) / 1e6; }
    return;
  }
  const s = ev.target.closest("[data-l5set]");
  if (s && LEP) lTrial[s.dataset.l5set] = [...document.querySelectorAll(`[data-l5set="${s.dataset.l5set}"]`)].filter((x) => x.checked).map((x) => x.value);
});
