"use strict";
// camclean web UI: "Claude Code" (#/bridge). The app prepares a package (cache/exchange/<id>/: task.md, input.json, frames),
// the user lets Claude Code read it in a separate chat, Claude writes result.json / report.md into the folder, the app notices
// the answer and shows it for confirmation. An accepted row only becomes a DRAFT (see confirm.js): nothing is applied by itself.
// Loaded before app.js; uses api, esc, int, fb, toast, view, $, ROLES, ensureRoles, roleOf, ftime.

const BR = { open: null, timer: 0, cand: null, sel: new Set(), roleless: false, bcand: null, bsel: new Set(), all: false };
// how many epochs go into one package: up to 30 is normal, up to 40 is still allowed (yellow), above 40 the server refuses
const BR_BUDGET = { normal: 30, max: 40 };
const brCandUrl = () => "/api/exchange/candidates" + (BR.all ? "?all=1" : "");
const BR_STATE = { waiting: ["⏳", "ждёт Claude"], answered: ["📥", "ответ пришёл"], imported: ["✅", "разобран"] };
const BR_KIND = { epochs: "🗺️ Роли и зоны", report: "📊 Отчёт по архиву", boundaries: "📐 Границы эпох" };
const BR_ACTION = { keep: ["✅", "оставить границу"], merge: ["🔗", "склеить с предыдущей эпохой"], move: ["↔️", "сдвинуть дату"] };
const BR_CAUSE = { camera_moved: "📷 камеру сдвинули", scene_changed: "🏞️ другая сцена", object_changed: "📦 предмет", light_or_season: "🌤️ свет или сезон", lens_or_weather: "🌫️ объектив или погода", ir_switch: "🌙 ИК ↔ цвет", unclear: "❔ неясно" };
const BR_ROW = { new: "", draft: '<span class="badge">📝 черновик</span>', accepted: '<span class="badge ok">✅ принято</span>', rejected: '<span class="badge">🚫 отклонено</span>', gone: '<span class="badge warn" title="Эпоха или её граница изменились после подготовки пакета">⚠️ граница уже изменилась</span>' };
// ---------- the sheet "Эти кадры уйдут в облако" (rooms and the nursery) ----------
// Rooms and the nursery go to a cloud model (Claude Code, Gemini) only as frames where the check on this PC found nobody, and only
// after the user looks at them here and presses "Отправить". The server asks the same question again at the moment of sending.
const ES_STATUS = { unchecked: ["⏳", "кадры ещё не проверены"], ok: ["🫥", "пустые кадры найдены, нужно подтвердить"], approved: ["✅", "кадры подтверждены"], not_enough: ["🚫", "почти всегда кто-то в кадре"], no_model: ["⚠️", "нет модели проверки"] };

function emptyBlockHtml(st) {
  if (st.policy === "deny") return `<span class="muted">🔒 в облако нельзя: ${esc(st.reason || "запрещено")}</span>`;
  if (st.policy !== "empty_only") return '<span class="muted">для этой роли проверка не нужна</span>';
  const [ic] = ES_STATUS[st.status] || ["", ""];
  return `${ic} ${esc(st.text)}<br><small class="muted">дневных цветных кадров: ${int(st.day_frames)} · прошли проверку: <b>${int(st.passed)}</b> (нужно не меньше ${st.need}) · порог человека ${st.conf}, проходов ${st.passes}</small>
    <div class="toolbar"><button data-act="eempcheck">🔍 Проверить кадры</button><button data-act="eempsheet" ${st.passed >= st.need ? "" : "disabled"}>📋 Листок «уйдут в облако»</button><span class="muted" id="e-empmsg"></span></div>`;
}

// ids: epochs of a room / the nursery; labels: {id: "эпоха с 2025-01-01"}. Resolves to a Set of the epochs the user confirmed, or null if cancelled.
function emptySheet(ids, what, labels) {
  return new Promise((resolve) => {
    const back = document.createElement("div");
    back.className = "aimodal es-back";
    back.innerHTML = `<div class="es-win" role="dialog" aria-label="Эти кадры уйдут в облако">
      <h3>☁️ Эти кадры уйдут ${esc(what || "в облако")}</h3>
      <p class="muted">Комнаты и детская: наружу идут <b>только кадры, на которых проверка на этом ПК не нашла людей</b> (весь кадр, четыре фрагмента, зеркало). Проверка может пропустить человека, поэтому посмотрите кадры сами: увидели человека, тень или что-то личное — уберите кадр крестиком.</p>
      <div id="es-body"><p class="muted">⏳ Проверяю кадры на этом ПК. Это может занять до пары минут на эпоху…</p></div>
      <div class="toolbar"><button class="primary" id="es-send" disabled>☁️ Отправить</button><button id="es-cancel">Отмена</button><span class="muted" id="es-msg"></span></div></div>`;
    document.body.appendChild(back);
    const secs = [];
    let done = false;
    const close = (v) => { if (done) return; done = true; document.removeEventListener("keydown", onKey); back.remove(); resolve(v); };
    const onKey = (ev) => { if (ev.key === "Escape") close(null); };
    document.addEventListener("keydown", onKey);
    const body = back.querySelector("#es-body"), send = back.querySelector("#es-send"), msg = back.querySelector("#es-msg");
    const ready = (s) => s.frames && s.kept.size >= s.need;
    const render = () => {
      body.innerHTML = secs.map((s, i) => {
        const head = `<h4>${esc((labels && labels[s.id]) || "эпоха " + s.id)}</h4>`;
        if (!s.frames) return `<div class="es-sec">${head}<p class="hint warn">🚫 ${esc(s.why)}</p></div>`;
        const left = s.kept.size;
        return `<div class="es-sec">${head}
          <div class="es-grid">${s.frames.map((f) => `<figure class="es-fig ${s.kept.has(f.day) ? "" : "off"}" data-es="${i}" data-day="${f.day}">
            <img src="/api/empty/${s.id}/frame/${f.day}" alt="" loading="lazy"><figcaption><span>${esc(f.date)}</span><button type="button" data-esx="${i}" data-day="${f.day}" title="${s.kept.has(f.day) ? "Убрать кадр" : "Вернуть кадр"}">${s.kept.has(f.day) ? "✕" : "↩"}</button></figcaption></figure>`).join("")}</div>
          <p class="${ready(s) ? "muted" : "hint warn"}">Уйдёт кадров: <b>${left}</b> из ${s.frames.length}.${ready(s) ? "" : ` Нужно не меньше ${s.need}: эта эпоха не уйдёт.`}</p></div>`;
      }).join("");
      send.disabled = !secs.some(ready);
    };
    body.addEventListener("click", (ev) => {
      const x = ev.target.closest("[data-esx]");
      if (!x) return;
      const s = secs[+x.dataset.esx], day = +x.dataset.day;
      if (s.kept.has(day)) s.kept.delete(day); else s.kept.add(day);
      render();
    });
    back.addEventListener("click", (ev) => { if (ev.target === back) close(null); });
    back.querySelector("#es-cancel").addEventListener("click", () => close(null));
    send.addEventListener("click", async () => {
      send.disabled = true;
      try {
        const ok = new Set();
        for (const s of secs.filter(ready)) {
          await api(`/api/empty/${s.id}/approve`, { days: [...s.kept] });
          ok.add(s.id);
        }
        close(ok);
      } catch (er) { msg.textContent = "❌ " + er.message; send.disabled = false; }
    });
    (async () => {
      for (let k = 0; k < ids.length && !done; k++) {
        const id = ids[k];
        msg.textContent = ids.length > 1 ? `эпоха ${k + 1} из ${ids.length}…` : "";
        try {
          let st = await api("/api/empty/" + id);
          if (st.policy === "empty_only" && st.status === "unchecked") st = await api(`/api/empty/${id}/check`, {});
          if (st.policy !== "empty_only") secs.push({ id, frames: null, why: st.reason || "для этой эпохи листок не нужен" });
          else if (!st.frames.length || st.status === "not_enough" || st.status === "no_model") secs.push({ id, frames: null, why: st.text });
          else secs.push({ id, frames: st.frames, kept: new Set(st.frames.map((f) => f.day)), need: st.need });
        } catch (er) { secs.push({ id, frames: null, why: er.message }); }
        if (!done) render();
      }
      msg.textContent = "";
      if (!done && !secs.length) close(new Set());
    })();
  });
}

const brCount = (p) => (p.kind === "boundaries" ? `границ: ${int(p.boundaries || 0)}, камер: ${int(p.cameras || 0)}${p.parent ? " · второй круг" : ""}` : `эпох: ${int(p.epochs || 0)}`);

const brSteps = (st) => ["📤 выгружен", "⏳ ждёт Claude", "📥 ответ пришёл", "✅ разобран"].map((t, i) => {
  const at = { waiting: 1, answered: 2, imported: 3 }[st];
  return `<span class="br-st ${i < at ? "done" : i === at ? "cur" : ""}">${t}</span>`;
}).join('<span class="muted">→</span>');

function brPackage(p) {
  const open = BR.open === p.id;
  return `<div class="card br-pkg" data-id="${p.id}">
    <div class="br-h"><b>${BR_KIND[p.kind] || p.kind}</b> <span class="muted">· ${p.created ? ftime(p.created) : ""} · ${brCount(p)}</span>
      <span class="badge ${p.state === "answered" ? "warn" : p.state === "imported" ? "ok" : ""}">${BR_STATE[p.state][0]} ${BR_STATE[p.state][1]}</span></div>
    <div class="br-steps">${brSteps(p.state)}</div>
    ${p.state === "waiting" ? `<p>Вставьте это в <b>отдельный чат Claude Code</b>:</p>
      <div class="br-prompt"><code>${esc(p.prompt)}</code><button data-br="copy" data-id="${p.id}">📋 Копировать</button></div>
      <p class="muted">Claude прочитает задание и кадры и запишет <span class="mono">result.json</span> в папку пакета. Страница сама заметит ответ.</p>` : ""}
    ${p.state === "answered" ? `<div class="toolbar"><button class="primary" data-br="open" data-id="${p.id}">📥 Посмотреть ответ</button></div>` : ""}
    ${p.state === "imported" && p.kind === "boundaries" ? `<div class="toolbar"><button data-br="open" data-id="${p.id}">📥 Открыть ответ</button></div>` : ""}
    ${p.state === "imported" && p.kind !== "boundaries" ? `<p class="muted">Ответ перенесён в черновики. <a href="#/confirm">Подтвердить в очереди →</a></p>` : ""}
    <details class="adv"><summary class="muted">Папка пакета</summary><p class="mono">${esc(p.dir)}</p></details>
    ${open ? `<div class="br-detail" id="brd-${p.id}"><p class="muted">Читаю ответ…</p></div>` : ""}
  </div>`;
}

// One row per boundary: what Claude said, why, how sure; accept (runs the usual merge / move) or reject (nothing changes).
function brBoundaryHtml(d) {
  const rows = d.answers.map((a) => {
    const [ic, word] = BR_ACTION[a.action] || ["", a.action];
    const act = a.action === "move" ? `${ic} ${word} → <b>${fday(Math.round(Date.parse(a.move_to) / 864e5))}</b>` : `${ic} ${word}`;
    const open = a.state === "new" || a.state === "draft";
    return `<tr><td><b>${esc(a.camera)}</b><br><small class="muted">граница с ${fday(Math.round(Date.parse(a.date) / 864e5))}</small></td>
      <td>${act}</td><td title="${esc(a.cause_text || "")}">${BR_CAUSE[a.cause] || esc(a.cause)}</td>
      <td class="n"><b>${Math.round(a.confidence * 100)} %</b></td><td class="muted">${esc(a.note) || ""}</td>
      <td class="nowrap">${open ? `<button class="primary" data-br="bacc" data-id="${d.id}" data-ep="${a.id}">Принять</button> <button data-br="brej" data-id="${d.id}" data-ep="${a.id}">Отклонить</button>` : ""} ${BR_ROW[a.state] || ""}</td></tr>`;
  }).join("");
  const fresh = d.answers.filter((a) => a.state === "new").length;
  const missed = d.missed.map((m) => `<li>между <b>${fday(Math.round(Date.parse(m.from) / 864e5))}</b> и <b>${fday(Math.round(Date.parse(m.to) / 864e5))}</b>: ${esc(m.why)}</li>`).join("");
  const need = d.need_frames.map((n) => `<li><b>${esc(n.camera)}</b>: ${n.dates.map((x) => fday(Math.round(Date.parse(x) / 864e5))).join(", ")} — ${esc(n.why)}</li>`).join("");
  return `${d.errors.length ? `<div class="hint warn">⚠️ Часть ответа не принята:<ul>${d.errors.map((x) => `<li>${esc(x)}</li>`).join("")}</ul></div>` : ""}
    ${d.answers.length ? `<table><tr><th>Граница</th><th>Что сказал Claude</th><th>Причина</th><th class="n">Уверенность</th><th>Заметка</th><th></th></tr>${rows}</table>
      <p class="muted"><b>Принять</b> выполняет обычное действие для одной границы («склеить» убирает границу, «сдвинуть» меняет дату; «оставить» ничего не меняет) и записывает это в «Что сделано». <b>Отклонить</b> ничего не меняет и границу не запоминает как убранную.</p>
      ${fresh ? `<div class="toolbar"><button data-br="bimport" data-id="${d.id}">📝 Сохранить непринятое как черновики (${fresh})</button></div>` : ""}` : `<p class="muted">В ответе нет ни одной принятой строки.</p>`}
    ${missed ? `<h4>🔎 Где границы, по мнению Claude, не нашли</h4><ul>${missed}</ul><p class="muted">Откройте ленту камеры и добавьте границу вручную, если согласны.</p>` : ""}
    ${need ? `<h4>🖼️ Claude просит ещё кадры</h4><ul>${need}</ul><div class="toolbar"><button class="primary" data-br="bmore" data-id="${d.id}">📤 Собрать пакет по этим датам</button></div>` : ""}
    ${d.report ? `<h4>📝 Заметки Claude</h4><pre class="br-rep">${esc(d.report)}</pre>` : ""}`;
}

// "62 % → 14 %": the share now and the one the zones of the answer would give (counted by the app, not taken on trust)
function brAlarmCell(a) {
  const b = a.alarm_before, f = a.alarm_after;
  if (!a.zones.length || !f || f.share == null) return `<span class="muted">${a.expected_alarm != null ? `по Claude ≈ ${Math.round(a.expected_alarm * 100)} %` : "—"}</span>`;
  const [ic] = AL_LIGHT[f.light] || AL_LIGHT.none;
  return `${b && b.share != null ? `${alPct(b.share)} → ` : ""}<b>${ic} ${alPct(f.share)}</b>${a.expected_alarm != null ? `<br><small class="muted">по Claude ≈ ${Math.round(a.expected_alarm * 100)} %</small>` : ""}${f.light === "red" || f.light === "bad" ? `<br><small class="muted">${esc(AL_TEXT[f.light])}</small>` : ""}`;
}

function brAnswerHtml(d) {
  if (d.kind === "boundaries") return brBoundaryHtml(d);
  if (d.kind === "report") {
    return d.report ? `<h4>📊 Отчёт Claude</h4><pre class="br-rep">${esc(d.report)}</pre>` : `<p class="muted">Файла <span class="mono">report.md</span> пока нет.</p>`;
  }
  const label = new Map(d.from_input.map((e) => [e.id, e]));
  const rows = d.answers.map((a) => {
    const e = label.get(a.id) || {};
    return `<tr><td><input type="checkbox" data-bra="${a.id}" ${a.role ? "checked" : ""}></td>
      <td>эпоха с ${esc(e.from || "?")}<br><small class="muted">${BR_NEEDS[e.needs] || "нужна роль"}</small></td>
      <td>${a.role ? roleBadge(a.role) : '<span class="muted">не уверен</span>'}</td><td>${esc(a.name) || "—"}</td>
      <td>${a.zones.length ? `${a.zones.length} зон` : "—"}</td><td>${brAlarmCell(a)}</td><td class="muted">${esc(a.note) || ""}</td></tr>`;
  }).join("");
  return `${d.errors.length ? `<div class="hint warn">⚠️ Часть ответа не принята:<ul>${d.errors.map((x) => `<li>${esc(x)}</li>`).join("")}</ul></div>` : ""}
    ${d.answers.length ? `<table><tr><th></th><th>Эпоха</th><th>Роль</th><th>Название</th><th>Зоны</th><th title="Доля клипов с «тревогой»: сейчас → по зонам Claude. Считает приложение по картам разведки; в скобках — оценка самого Claude">Срабатывания: до → после</th><th>Заметка Claude</th></tr>${rows}</table>
      <p class="muted">Отмеченное станет <b>черновиком</b>: вы увидите его на кадре и подтвердите (или поправите) в очереди «Подтвердить». Сама эпоха не изменится.</p>
      <div class="toolbar"><button class="primary" data-br="import" data-id="${d.id}">✅ Принять отмеченное в черновики</button></div>` : `<p class="muted">В ответе нет ни одной принятой строки.</p>`}
    ${d.report ? `<h4>📝 Заметки Claude</h4><pre class="br-rep">${esc(d.report)}</pre>` : ""}`;
}

async function brLoadDetail(id) {
  const d = await api("/api/exchange/" + id);
  const box = document.getElementById("brd-" + id);
  if (box) box.innerHTML = brAnswerHtml(d);
}

async function brRefresh() {
  const box = $("#brlist");
  if (!box) { clearInterval(BR.timer); BR.timer = 0; return; }
  const l = await api("/api/exchange/list");
  const html = l.packages.length ? l.packages.map(brPackage).join("") : `<p class="muted">Пока нет ни одного пакета.</p>`;
  // do not rebuild while an answer is open (it would lose the checkboxes): only refresh the states
  const sig = l.packages.map((p) => p.id + p.state).join();
  if (box.dataset.sig !== sig) {
    box.dataset.sig = sig;
    box.innerHTML = html;
    if (BR.open) brLoadDetail(BR.open).catch(() => {});
  }
}

const BR_NEEDS = { zones: "🗺️ зоны", role: "🎭 роль", recheck: "🔁 перепроверить зоны" };
function brEvidence(e) {
  const v = e.evidence;
  if (!v) return '<span class="muted" title="Без разведки Claude увидит только три кадра. Запустите «🔭 Разведка зон» на экране «Этапы»">нет улик</span>';
  return `🔭 клипов ${v.clips_used}${v.stale ? ' <span class="badge warn" title="Границы эпохи менялись после разведки: в пакет улики не пойдут">устарело</span>' : ""}`;
}
function brCandHtml(c) {
  const toggle = `<label class="muted"><input type="checkbox" id="br-all" ${BR.all ? "checked" : ""}> показать и эпохи, у которых зоны уже есть (перепроверка)</label>`;
  if (!c.epochs.length) return `<p class="muted">✅ Все эпохи уже размечены: ролей и зон не хватает ни у одной.</p>${toggle}`;
  const rows = c.epochs.map((e) => {
    const dis = !!e.excluded;
    return `<tr class="${dis ? "muted" : ""}"><td><input type="checkbox" data-brc="${e.id}" ${dis ? "disabled" : BR.sel.has(e.id) ? "checked" : ""}></td>
      <td>эпоха с ${esc(e.from)}</td><td>${e.no_role ? '<span class="badge warn">без роли</span>' : roleBadge(e.role)}${e.empty && e.empty.policy === "empty_only" ? `<br><small class="muted" title="${esc(e.empty.text)}">${(ES_STATUS[e.empty.status] || [""])[0]} только пустые кадры: ${int(e.empty.passed)}/${e.empty.need}</small>` : ""}</td>
      <td>${BR_NEEDS[e.needs] || e.needs}</td><td class="n">${fb(e.bytes)}</td><td>${brEvidence(e)}</td><td>${alChip(e.alarm) || '<span class="muted">—</span>'}</td><td>${dis ? "🚫 " + esc(e.excluded) : ""}</td></tr>`;
  }).join("");
  const n = BR.sel.size;
  const budget = n > BR_BUDGET.max ? `<p class="hint bad">⛔ Отмечено эпох: <b>${n}</b>, в один пакет — не больше ${BR_BUDGET.max}. Уберите лишние: остальные пойдут следующим пакетом.</p>`
    : n > BR_BUDGET.normal ? `<p class="hint warn">🟡 Отмечено эпох: <b>${n}</b>. Обычно в пакете до ${BR_BUDGET.normal}: больше — Claude читает дольше и чаще ошибается. Лучше разбить на два пакета.</p>` : "";
  const noEv = c.epochs.filter((e) => !e.excluded && BR.sel.has(e.id) && !e.evidence).length;
  const anyRoleless = c.epochs.some((e) => e.no_role && !e.excluded && BR.sel.has(e.id));
  return `<table><tr><th></th><th>Эпоха</th><th>Роль</th><th>Что нужно</th><th class="n">Объём</th><th title="Измерение по многим клипам: шум и места, где ходят">Улики</th><th title="Доля клипов, в которых зона «сработала»">Срабатывания</th><th></th></tr>${rows}</table>
    ${budget}${noEv ? `<p class="hint">🔭 У отмеченных эпох без улик (${noEv}) Claude увидит только три кадра. Лучше сначала запустить «Разведку зон» на экране <a href="#/stages">🧭 Этапы</a>.</p>` : ""}${toggle}
    ${anyRoleless ? `<label class="hint warn br-ack"><input type="checkbox" id="br-roleless" ${BR.roleless ? "checked" : ""}> Я подтверждаю: у отмеченных эпох без роли <b>нет детской</b>. Их кадры увидит Claude (облачная модель).</label>` : ""}
    <div class="toolbar"><button class="primary" data-br="make" ${BR.sel.size && BR.sel.size <= BR_BUDGET.max ? "" : "disabled"}>📤 Подготовить пакет (${BR.sel.size})</button></div>`;
}

function brBoundCandHtml(c) {
  if (!c.cameras.length) return `<p class="muted">Пока нет камер хотя бы с двумя эпохами: сначала запустите этап «Эпохи».</p>`;
  const rows = c.cameras.map((x) => {
    const rooms = (x.empty_epochs || []).length;
    const dis = !x.boundaries && !rooms;
    return `<tr class="${dis ? "muted" : ""}"><td><input type="checkbox" data-brb="${x.camera_id}" ${dis ? "disabled" : BR.bsel.has(x.camera_id) ? "checked" : ""}></td>
      <td><b>${esc(x.name)}</b></td><td class="n">${int(x.epochs)}</td><td class="n"><b>${int(x.boundaries)}</b></td>
      <td>${rooms ? `🫥 комнат или детских эпох: ${rooms}, перед отправкой покажу листок с пустыми кадрами<br>` : ""}${x.skipped ? `🚫 ${int(x.skipped)}: ${esc((x.why || []).join("; "))}` : ""}</td></tr>`;
  }).join("");
  const cams = c.cameras.filter((x) => BR.bsel.has(x.camera_id));
  const n = cams.reduce((a, x) => a + x.boundaries, 0);
  const roomsSel = cams.reduce((a, x) => a + (x.empty_epochs || []).length, 0);
  return `<table><tr><th></th><th>Камера</th><th class="n">Эпох</th><th class="n">Границ в пакет</th><th>Не пойдёт</th></tr>${rows}</table>
    <p class="${n > 60 ? "hint warn" : "muted"}">📦 В пакете: камер <b>${cams.length}</b>, границ <b>${n}</b>${n > 60 ? " — слишком много, не больше 60: выберите меньше камер" : ""}. Имена камер в пакет не пишутся (cam1, cam2…). Комнаты и детская идут только пустыми кадрами с вашего листка; эпохи без роли не идут.</p>
    <div class="toolbar"><button class="primary" data-br="bmake" ${(n || roomsSel) && n <= 60 ? "" : "disabled"}>📤 Подготовить пакет границ</button></div>`;
}

async function pBridge(arg) {
  if (arg === "answers") return pAnswers();
  await ensureRoles();
  BR.open = null; BR.sel = new Set(); BR.roleless = false; BR.bsel = new Set();
  view.innerHTML = `
    <h2>📤 Пакеты для Claude Code</h2>
    <p class="sub">Приложение готовит пакет с заданием и кадрами, <b>отдельный чат Claude Code</b> его разбирает, а ответ возвращается сюда на ваше подтверждение.</p>
    <div class="br-flow"><span>📤 Пакет</span><i>→</i><span>🟣 Claude Code</span><i>→</i><span>📥 Ответ в файле</span><i>→</i><span>✅ Вы подтверждаете</span></div>
    <div id="branswers"></div>
    <h3>1. Что отправить</h3>
    <div class="card"><h4>🗺️ Роли и зоны для эпох</h4><div id="brcand"><p class="muted">Читаю список эпох…</p></div></div>
    <div class="card"><h4>📐 Границы эпох: оставить, склеить или сдвинуть</h4>
      <p class="muted">Для каждой границы Claude получает кадры до и после, их наложение, измеренный сдвиг и сходство и решает: настоящая ли граница (камеру сдвинули) или это предмет, свет, сезон.</p>
      <div id="brbound"><p class="muted">Читаю список камер…</p></div></div>
    <div class="card"><h4>📊 Отчёт по архиву</h4><p class="muted">Обезличенная сводка (без названий камер и кадров): Claude напишет, с чего начать чистку и что выглядит странно.</p>
      <div class="toolbar"><button data-br="makereport">📤 Подготовить пакет-отчёт</button></div></div>
    <div class="card"><h4>🦊 Спорные клипы</h4><p class="muted">Клипы, где нужен взгляд человека или Claude, собраны на отдельном экране: <a href="#/review">🔎 На проверку ИИ</a>.</p></div>
    <h3>2. Пакеты и ответы</h3>
    <div id="brlist"><p class="muted">Загрузка…</p></div>`;
  api("/api/claude/feed").then((f) => {
    const n = f.cards.length, el = $("#branswers");
    if (el) el.innerHTML = n || f.need.length ? `<div class="hint ok">📥 <b>Ответов Claude на разбор: ${n}</b>${f.need.length ? ` · просьба о кадрах: ${f.need.length}` : ""}. <a class="btn primary" href="#/bridge/answers">Разобрать ответы Claude →</a></div>` : "";
  }).catch(() => {});
  BR.cand = await api(brCandUrl());
  // pre-ticked: epochs with the evidence first (they give the best answers), then the rest, up to the normal size of a package
  const okc = BR.cand.epochs.filter((e) => !e.excluded && !e.no_role && e.needs !== "recheck");
  [...okc.filter((e) => e.evidence && !e.evidence.stale), ...okc.filter((e) => !(e.evidence && !e.evidence.stale))].slice(0, BR_BUDGET.normal).forEach((e) => BR.sel.add(e.id));
  $("#brcand").innerHTML = brCandHtml(BR.cand);
  try {
    BR.bcand = await api("/api/exchange/boundary_candidates");
    BR.bcand.cameras.filter((x) => x.boundaries).slice(0, 3).forEach((x) => BR.bsel.add(x.camera_id));
    $("#brbound").innerHTML = brBoundCandHtml(BR.bcand);
  } catch (er) { $("#brbound").innerHTML = `<p class="muted">❌ ${esc(er.message)}</p>`; }
  await brRefresh();
  clearInterval(BR.timer);
  BR.timer = setInterval(() => brRefresh().catch(() => {}), 4000);
}

document.addEventListener("change", (e) => {
  const c = e.target.closest("[data-brc]");
  if (c) {
    const id = +c.dataset.brc;
    if (c.checked) BR.sel.add(id); else BR.sel.delete(id);
    $("#brcand").innerHTML = brCandHtml(BR.cand);
    return;
  }
  const cb = e.target.closest("[data-brb]");
  if (cb) {
    const id = +cb.dataset.brb;
    if (cb.checked) BR.bsel.add(id); else BR.bsel.delete(id);
    $("#brbound").innerHTML = brBoundCandHtml(BR.bcand);
  } else if (e.target.id === "br-roleless") BR.roleless = e.target.checked;
  else if (e.target.id === "br-all") {
    BR.all = e.target.checked; BR.sel = new Set();
    api(brCandUrl()).then((c) => { BR.cand = c; $("#brcand").innerHTML = brCandHtml(c); }).catch((er) => toast("❌ " + er.message));
  }
});

document.addEventListener("click", async (e) => {
  const b = e.target.closest("[data-br]");
  if (!b) return;
  e.preventDefault();
  try {
    switch (b.dataset.br) {
      case "make": {
        const ids = [...BR.sel];
        const roleless = BR.cand.epochs.some((x) => ids.includes(x.id) && x.no_role);
        if (roleless && !BR.roleless) { toast("☝️ Отметьте подтверждение про эпохи без роли"); return; }
        // rooms and the nursery: the sheet of checked empty frames first, only confirmed epochs go into the package
        const rooms = ids.filter((id) => BR.cand.epochs.find((x) => x.id === id)?.empty?.policy === "empty_only");
        let go = ids;
        if (rooms.length) {
          const labels = Object.fromEntries(BR.cand.epochs.map((x) => [x.id, "эпоха с " + x.from]));
          const ok = await emptySheet(rooms, "в пакет для Claude Code", labels);
          if (!ok) return;
          go = ids.filter((id) => !rooms.includes(id) || ok.has(id));
          if (!go.length) { toast("Пакет не создан: ни одна комната не подтверждена"); return; }
          if (go.length < ids.length) toast(`ℹ️ Без подтверждения остались ${ids.length - go.length} эпох: они в пакет не пойдут`);
        }
        b.disabled = true;
        const p = await api("/api/exchange/create", { kind: "epochs", epoch_ids: go, include_roleless: BR.roleless });
        toast("📤 Пакет готов");
        $("#brlist").dataset.sig = ""; await brRefresh();
        BR.sel = new Set(); BR.cand = await api(brCandUrl()); $("#brcand").innerHTML = brCandHtml(BR.cand);
        const el = document.querySelector(`[data-id="${p.id}"]`); if (el) el.scrollIntoView({ block: "center", behavior: "smooth" });
        break;
      }
      case "bmake": {
        const rooms = (BR.bcand?.cameras || []).filter((x) => BR.bsel.has(x.camera_id)).flatMap((x) => x.empty_epochs || []);
        if (rooms.length) {
          const ok = await emptySheet(rooms, "в пакет границ для Claude Code", Object.fromEntries(rooms.map((id) => [id, "комната или детская, эпоха №" + id])));
          if (!ok) return;
        }
        b.disabled = true;
        const p = await api("/api/exchange/create", { kind: "boundaries", camera_ids: [...BR.bsel] });
        toast("📤 Пакет границ готов");
        $("#brlist").dataset.sig = ""; await brRefresh();
        const el = document.querySelector(`[data-id="${p.id}"]`); if (el) el.scrollIntoView({ block: "center", behavior: "smooth" });
        b.disabled = false;
        break;
      }
      case "bmore": {
        b.disabled = true;
        const p = await api("/api/exchange/create", { kind: "boundaries_more", parent: b.dataset.id });
        toast("📤 Пакет второго круга готов");
        $("#brlist").dataset.sig = ""; await brRefresh();
        const el = document.querySelector(`[data-id="${p.id}"]`); if (el) el.scrollIntoView({ block: "center", behavior: "smooth" });
        break;
      }
      case "bacc": case "brej": {
        const acc = b.dataset.br === "bacc";
        const row = b.closest("tr");
        if (acc && !confirm("Принять решение Claude для этой границы?\n\n«Склеить» уберёт границу (эпоха сольётся с предыдущей), «сдвинуть» изменит дату. Это можно поправить на ленте камеры.")) return;
        await api(`/api/exchange/${b.dataset.id}/boundary/${b.dataset.ep}/${acc ? "accept" : "reject"}`, {});
        toast(acc ? "✅ принято, записано в «Что сделано»" : "🚫 отклонено: ничего не изменено");
        await brLoadDetail(b.dataset.id);
        break;
      }
      case "bimport": {
        const d = await api("/api/exchange/" + b.dataset.id);
        const r = await api(`/api/exchange/${b.dataset.id}/import`, { epoch_ids: d.answers.filter((a) => a.state === "new").map((a) => a.id) });
        toast(`📝 Черновиков: ${r.drafts}`); await brLoadDetail(b.dataset.id);
        break;
      }
      case "makereport": await api("/api/exchange/create", { kind: "report" }); toast("📤 Пакет готов"); $("#brlist").dataset.sig = ""; await brRefresh(); break;
      case "copy": {
        const p = (await api("/api/exchange/list")).packages.find((x) => x.id === b.dataset.id);
        if (p) { try { await navigator.clipboard.writeText(p.prompt); toast("📋 Скопировано: вставьте в чат Claude Code"); } catch (er) { toast("Не удалось скопировать: выделите текст вручную"); } }
        break;
      }
      case "open": BR.open = b.dataset.id; $("#brlist").dataset.sig = ""; await brRefresh(); break;
      case "import": {
        const ids = [...document.querySelectorAll("[data-bra]")].filter((c) => c.checked).map((c) => +c.dataset.bra);
        if (!ids.length) { toast("Отметьте хотя бы одну эпоху"); return; }
        const r = await api(`/api/exchange/${b.dataset.id}/import`, { epoch_ids: ids });
        toast(`✅ Черновиков: ${r.drafts}`); BR.open = null; $("#brlist").dataset.sig = ""; await brRefresh();
        location.hash = "#/confirm";
        break;
      }
    }
  } catch (er) { toast("❌ " + er.message); b.disabled = false; }
});
