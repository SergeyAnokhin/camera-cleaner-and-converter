"use strict";
// camclean web UI, stage M4: AI for doubtful clips (card of stage 6 on "Этапы", AI settings,
// who decided a clip and the user's own verdict). Loaded after m3.js, before app.js.

const SRC_LABEL = { yolo: "🎯 YOLO", ollama: "🖥️ Ollama", gemini: "☁️ Gemini", user: "👤 вы" };
const PICK = [["predator", "🦊 хищник"], ["wild", "🦔 дикий зверь"], ["pet", "🐈 кошка/собака"], ["person", "👤 человек"], ["bird", "🐦 птица, курица"], ["nothing", "∅ никого"]];
const CLOUD_MODE = { on: ["☁️ облако включено", "ok"], dry: ["🧪 облако: сухой прогон", "warn"], off: ["облако выключено", ""] };
let AIV = null, aiSel = null, aiLocal = true, aiCloud = true, aiLimit = "", aiOpenReq = null;
const eur = (v) => `${nf(v, v > 0 && v < 0.01 ? 4 : 2)} €`;

/** "✏️ это…": the user's own verdict on a clip the detector looked at. */
function verdictPicker(cam, p, det) {
  if (!det) return "";
  return `<select class="vpick" data-m4="verdict" data-vcam="${cam}" data-p="${esc(p)}" title="Ваш вердикт: перекрывает YOLO и ИИ, запоминается для обучения">
    <option value="">✏️ это…</option>${PICK.map(([v, l]) => `<option value="${v}">${l}</option>`).join("")}
    ${det.src === "user" ? '<option value="reset">↩️ вернуть автоматический вердикт</option>' : ""}</select>`;
}

// ---------- stage 6 card ----------
function aiPick() { return AIV.epochs.filter((e) => aiSel.has(e.id)); }

function aiForecast(list) {
  const per = AIV.per_grid, lim = Number(aiLimit) > 0 ? Number(aiLimit) : 0;
  let localClips = list.reduce((a, e) => a + e.local_left, 0), cloudClips = list.reduce((a, e) => a + e.cloud_cands, 0);
  if (lim) { localClips = Math.min(localClips, lim); cloudClips = Math.min(cloudClips, lim); }
  const lreq = list.reduce((a, e) => a + Math.ceil(e.local_left / per), 0), creq = list.reduce((a, e) => a + Math.ceil(e.cloud_cands / per), 0);
  const lr = lim ? Math.ceil(localClips / per) : lreq, cr = lim ? Math.ceil(cloudClips / per) : creq;
  return { localClips, cloudClips, lreq: lr, creq: cr, lsecs: lr * AIV.local.secs_per_request, ceur: cr * AIV.cloud.est_request_eur };
}

function aiHtml() {
  const L = AIV.local, C = AIV.cloud;
  if (!aiSel) aiSel = new Set(AIV.epochs.filter((e) => e.unsure > 0).map((e) => e.id));
  const list = AIV.epochs, pick = aiPick(), f = aiForecast(pick);
  const total = list.reduce((a, e) => a + e.unsure, 0);
  if (!list.length) return `<div class="hint warn">Нет эпох с ролью, где работал детектор. Сначала «Люди и звери (YOLO)» выше.</div>`;
  const mode = CLOUD_MODE[C.mode] || CLOUD_MODE.dry;
  const spentPct = C.budget_eur > 0 ? Math.min(100, (100 * C.spent_eur) / C.budget_eur) : 100;
  const rows = list.map((e) => {
    const s = e.by_src || {}, res = Object.entries(s).map(([k, n]) => { const [src, v] = k.split(":"); return `<span style="white-space:nowrap" title="${esc(SRC_LABEL[src] || src)}">${(SRC_LABEL[src] || src).split(" ")[0]} ${v === "animal" ? "🐾 зверь" : v === "person" ? "👤 человек" : v === "bird" ? "🐦 птица" : v === "none" ? "∅ никого" : esc(v)} <b>${int(n)}</b></span>`; }).join("<br>");
    const cloud = e.cloud_refusal ? `<span class="badge" title="${esc(e.cloud_refusal)}">🔒 ${esc(e.cloud_refusal)}</span>` : `<span title="кандидатов в облако / уже отправлено">${int(e.cloud_cands)} / ${int(e.cloud_done)}</span>${e.cloud_batch ? `<br><small class="muted" title="уже отправлены пакетом, Google ещё не ответил">⏳ ждут ответа: ${int(e.cloud_batch)}</small>` : ""}${e.person_like && !C.people ? `<br><small class="muted">👤 ${int(e.person_like)} — только локально</small>` : ""}`;
    return `<tr><td><input type="checkbox" data-m4ep="${e.id}" ${aiSel.has(e.id) ? "checked" : ""} ${e.unsure ? "" : "disabled"}></td>
      <td><b>${esc(e.camera)}</b><br><small class="muted">${esc(e.name || "эпоха")} · ${fday(e.start)} – ${fday(e.end)}</small></td>
      <td>${roleBadge(e.role)}</td><td class="n"><b>${int(e.unsure)}</b></td>
      <td class="n">${int(e.local_done)} / ${int(e.unsure)}<br><small class="muted">решено ${int(e.local_resolved)}</small></td>
      <td>${cloud}</td><td><small>${res || '<span class="muted">—</span>'}</small></td>
      <td class="n">${e.broken ? `<span class="badge warn" title="mp4 не читается ffmpeg: остаются в архиве, вне блоков; в ИИ не идут">${int(e.broken)}</span>` : 0}</td></tr>`;
  }).join("");
  const banned = list.filter((e) => e.cloud_refusal);
  const last = SJOB && !SJOB.running && SJOB.finished && SJOB.kind === "escalate"
    ? `<div class="hint ${SJOB.error ? "bad" : "ok"}">${SJOB.error ? "❌ " + esc(SJOB.error) : `✅ Прошлый запуск закончен ${ftime(SJOB.finished)}: ${int(SJOB.done)} из ${int(SJOB.todo)}${SJOB.failed ? `, сбоев ${int(SJOB.failed)}` : ""}.`}<br>${SJOB.notes.map(esc).join("<br>")}</div>` : "";
  return `${last}${aiBatchBanner()}
    <div class="hint">💡 <b>Что это.</b> Детектор сомневается в ${int(total)} клипах: зверь неизвестного вида (YOLO принимает пёстрых кур за собак и овец, не знает лису и ласку), слабая уверенность, ночное пятно у земли; в курятнике ИИ перепроверяет и уверенных «собак, кошек, овец» YOLO — обычно это куры. Программа собирает по 9 таких клипов в одну картинку 3×3 (кадр вокруг объекта, с номером) и спрашивает: человек, хищник, ёж/заяц, кошка/собака, птица, мусор или никого. Сначала <b>Ollama на этом ПК</b> (бесплатно, медленно), затем <b>облако</b> — только нерешённое и возможных хищников, только из разрешённых эпох и в пределах бюджета. Ответ ИИ меняет вердикт клипа (видно, кто решил), его можно перекрыть вручную «✏️ это…».</div>
    <div class="kpis">
      ${kpi(int(total), "❓ клипов для ИИ", `в ${list.filter((e) => e.unsure).length} эпохах`)}
      ${kpi(`${int(list.reduce((a, e) => a + e.local_done, 0))}`, "🖥️ разобрано Ollama", `решено уверенно: ${int(list.reduce((a, e) => a + e.local_resolved, 0))} · модель ${esc(L.model)}`, L.enabled ? "" : "dim")}
      ${kpi(eur(C.spent_eur), "💶 потрачено и зарезервировано", `из ${eur(C.budget_eur)} · осталось ${eur(C.left_eur)}${C.waiting && C.waiting.reserved_eur > 0 ? ` · в резерве у Google ${eur(C.waiting.reserved_eur)}` : ""}<div class="meter"><i style="width:${spentPct}%"></i></div>`)}
      ${kpi(`<span class="badge ${mode[1]}">${mode[0]}</span>`, "☁️ " + esc(C.model), C.key_ok ? `🔑 ключ: ${esc(C.key_source)}` : `🔑 ключа нет (${esc(C.key_source)})`)}
    </div>
    <table><tr><th></th><th>Камера и эпоха</th><th>Роль</th><th class="n" title="Спорные клипы детектора; в курятнике — также его уверенные «звери»: YOLO принимает кур за собак, кошек и овец">В ИИ</th><th class="n">Ollama</th><th>Облако</th><th>Итог ИИ</th><th class="n" title="Клипы, которые ffmpeg не читает (битый mp4)">Не читаются</th></tr>${rows}</table>
    ${banned.length ? `<p class="muted">🔒 <b>Облако запрещено</b> для: ${banned.map((e) => `${esc(e.camera)} · ${esc(e.name || "эпоха")} (${esc(e.cloud_refusal)})`).join("; ")}. Их спорные клипы разбирает только Ollama. Разрешение для комнат и улицы — на экране эпохи.</p>` : ""}
    <div class="toolbar">
      <label><input type="checkbox" id="ai-local" ${aiLocal ? "checked" : ""} ${L.enabled ? "" : "disabled"}> 🖥️ Ollama (${esc(L.model)})</label>
      <label><input type="checkbox" id="ai-cloud" ${aiCloud ? "checked" : ""} ${C.mode === "off" ? "disabled" : ""}> ☁️ облако (${C.mode === "on" ? "отправка" : C.mode === "dry" ? "сухой прогон: только сетки и прогноз" : "выключено"})</label>
      <label title="Пробный запуск: первые N спорных клипов, самые важные вперёд">пробный запуск, клипов: <input type="number" id="ai-limit" min="0" style="width:80px" value="${esc(aiLimit)}" placeholder="все"></label>
    </div>
    <div class="card"><b>⏳ Прогноз для выбранных эпох (${pick.length}):</b><br>
      🖥️ Ollama: ${aiLocal && L.enabled ? (f.localClips ? `${int(f.localClips)} клипов → ${int(f.lreq)} запросов ≈ ${fdur(f.lsecs)} (≈ ${nf(L.secs_per_request, 0)} с на запрос${L.done_requests ? ", по замеру" : ", оценка"}), 0 €` : "всё разобрано") : "не запускается"}<br>
      ☁️ Облако: ${aiCloud && C.mode !== "off" ? (f.cloudClips ? `${int(f.cloudClips)} клипов → ${int(f.creq)} запросов ≈ <b>${eur(f.ceur)}</b> (≈ ${eur(C.est_request_eur)} за запрос${C.done_requests ? " по замеру" : ", оценка"}); ${C.mode === "on" ? `уйдёт в ${esc(C.model)}` : "<b>ничего не отправится</b> (сухой прогон)"}${C.batch ? ` · <b>пакетом Google: цена ${nf(C.batch_discount * 100, 0)} % от обычной (≈ ${eur(C.est_request_full_eur)} → ${eur(C.est_request_eur)} за запрос), ответ придёт через часы (до 24 ч)</b>` : ""}` : "отправлять нечего") : "не запускается"}${aiCloud && aiLocal && L.enabled ? '<br><small class="muted">Кандидаты облака посчитаны по уже разобранному Ollama; после её прохода их станет меньше (уверенно решённое локально в облако не идёт, кроме возможных хищников).</small>' : ""}
      <br><small class="muted">Жёсткий потолок ${eur(C.budget_eur)}: перед каждым запросом проверяется «потрачено + этот запрос»; при достижении облако выключается, Ollama работает дальше. Шара только читается, кадры и сетки — в кэше на этом ПК.</small></div>
    <div class="toolbar">
      <button class="primary" data-m4="start" ${pick.some((e) => e.unsure) ? "" : "disabled"}>▶️ Запустить ИИ для спорного</button>
      <button data-m4="selall">выбрать все</button><button data-m4="selnone">снять все</button>
      ${C.batch || (C.waiting && C.waiting.batches) ? `<button data-m4="batchcollect" title="Спросить у Google, готовы ли отправленные пакеты, и записать ответы">📥 Проверить пакеты${C.waiting && C.waiting.batches ? ` (${int(C.waiting.batches)})` : ""}</button><span id="ai-batchres" class="muted"></span>` : ""}
      <a class="btn" href="#/settings">⚙️ Настройки ИИ</a>
    </div>
    ${aiRequestsHtml()}`;
}

/** "Waiting for Google": batches sent and not answered yet, and the latest jobs. */
function aiBatchBanner() {
  const C = AIV.cloud, W = C.waiting, B = C.batches || [];
  if (!W || !W.batches) return B.length && B[0].state === "error" ? `<div class="hint warn">⚠️ Последний пакет не выполнен: ${esc(B[0].err || "ошибка")}. Деньги не списаны; клипы можно отправить снова.</div>` : "";
  const old = W.oldest ? Math.max(0, Math.floor(Date.now() / 1000) - W.oldest) : 0;
  return `<div class="hint run">⏳ <b>Ждут ответа Google</b>: заданий ${int(W.batches)}, сеток ${int(W.requests)}, клипов ${int(W.clips)}, в резерве ${eur(W.reserved_eur)} (по цене пакета). Самому раннему ${fdur(old)}; Google обещает до 24 часов, обычно быстрее. Приложение само проверяет раз в 20 минут, пока оно открыто, и при запуске; ответы запишутся сами, ничего делать не нужно. Кнопка «📥 Проверить пакеты» спросит прямо сейчас.</div>`;
}

function aiRequestsHtml() {
  const r = AIV.requests || [];
  if (!r.length) return "";
  const st = { ok: ["✅", "ok"], error: ["❌ ошибка", "bad"], sending: ["⏳ отправляется", "run"], batch: ["⏳ ждёт ответа Google", "run"], dry: ["🧪 не отправлено", "warn"] };
  return `<h4>🖼️ Последние запросы <span class="muted" style="font-weight:400">— что именно видел ИИ</span></h4>
    <div class="clips">${r.map((q) => `<figure class="clip ${aiOpenReq === q.id ? "marked" : ""}"><div class="shot" style="aspect-ratio:${784 / 592}">${q.grid ? `<img loading="lazy" src="/api/ai/grid/${q.id}" alt="сетка">` : ""}</div>
      <figcaption><b>№ ${q.id}</b> ${SRC_LABEL[q.provider] || esc(q.provider)} · ${int(q.clips)} клипов · <span class="badge ${(st[q.state] || ["", ""])[1]}">${(st[q.state] || [q.state])[0]}</span><br>
      <small class="muted">${ftime(q.at)}${q.ms ? ` · ${nf(q.ms / 1000, 0)} с` : ""}${q.provider === "gemini" ? ` · ${q.state === "dry" ? "≈ " + eur(q.est_eur) : eur(q.cost_eur)}` : ""}${q.tokens_in ? ` · токенов ${int(q.tokens_in)}+${int(q.tokens_out || 0)}` : ""}</small>
      ${q.err ? `<br><small class="bad">${esc(q.err)}</small>` : ""}${q.state === "ok" ? `<br><button data-m4="req" data-id="${q.id}">${aiOpenReq === q.id ? "скрыть ответ" : "ответ по клеткам"}</button>` : ""}</figcaption></figure>`).join("")}</div>
    <div id="ai-req"></div>`;
}

async function aiShowRequest(id) {
  const box = $("#ai-req");
  if (!box) return;
  if (aiOpenReq === id) { aiOpenReq = null; box.innerHTML = ""; return; }
  aiOpenReq = id;
  const d = await api(`/api/ai/request/${id}`);
  box.innerHTML = `<table><tr><th class="n">Клетка</th><th>Клип</th><th>Ответ</th><th class="n">Уверенность</th><th>Заметка модели</th><th></th></tr>
    ${d.cells.map((c) => `<tr><td class="n"><b>${c.cell}</b></td><td>${esc(c.camera)}<br><small class="muted">${ftime(c.ts)}</small></td>
      <td>${esc(c.cls_ru)}${c.species ? ` <small class="muted">(${esc(c.species)})</small>` : ""}</td><td class="n">${c.conf != null ? nf(c.conf * 100, 0) + " %" : "—"}${c.resolved ? "" : ' <span class="badge">не решает</span>'}</td>
      <td class="muted">${esc(c.note || "")}</td><td><a href="#/findings">в «Находки»</a></td></tr>`).join("")}</table>
    <p class="muted">Заметки модели — просто текст ответа: программа их показывает, но не выполняет. Ответ ниже порога уверенности ${nf(AIV.min_conf * 100, 0)} % вердикт не меняет.</p>`;
}

async function renderStagesAi(first) {
  const box = $("#aibox");
  if (!box) return;
  if (SJOB && SJOB.running) {
    box.dataset.mode = "run";
    // the progress table itself is drawn by the analysis card above (m2box)
    box.innerHTML = SJOB.kind === "escalate"
      ? `<p>⏳ ИИ разбирает спорные клипы — ход в таблице выше. Ответы сохраняются после каждого запроса: остановка и перезапуск ничего не теряют.</p>${SJOB.notes.length ? `<div class="hint">${SJOB.notes.map(esc).join("<br>")}</div>` : ""}`
      : `<p class="muted">⏳ Идёт «${KIND_LABEL[SJOB.kind] || SJOB.kind}»: этап ИИ можно запустить после него.</p>`;
    return;
  }
  if (first || box.dataset.mode !== "pick") {
    try { AIV = await api("/api/ai/overview"); } catch (e) { box.innerHTML = `<div class="hint bad">❌ ${esc(e.message)}</div>`; return; }
    await ensureRoles();
    box.dataset.mode = "pick";
    box.innerHTML = aiHtml();
  }
}

function aiRedraw() { const y = window.scrollY; const box = $("#aibox"); if (box && AIV) box.innerHTML = aiHtml(); window.scrollTo(0, y); }

// ---------- settings ----------
async function aiSettingsLoad() {
  const box = $("#aiset");
  if (!box) return;
  const s = await api("/api/ai/settings"), o = s.ollama, g = s.gemini;
  box.innerHTML = `
    <label class="row"><span>Кто отвечает на пакеты автопилота</span><select id="ai-exec">
      <option value="gemini" ${s.executor === "gemini" ? "selected" : ""}>☁️ Gemini</option>
      <option value="openrouter" ${s.executor === "openrouter" ? "selected" : ""}>🌐 OpenRouter</option>
      <option value="none" ${s.executor === "none" ? "selected" : ""}>📋 никто: пакеты разбирает Claude Code</option></select></label>
    <label class="row"><span>🔒 Порог «возможно, человек»</span><input type="number" id="ai-pconf" min="0.05" max="0.35" step="0.05" value="${s.person_conf}"><small>Кадр, где детектор видит человека хотя бы с такой уверенностью, не покидает ПК. Меньше — строже. Человек целиком под одеялом может остаться незамеченным: такие места запретите облаку в «Эпохах».</small></label>
    <b>🖥️ Ollama (локально)</b>
    <label class="row"><span><input type="checkbox" id="ai-oen" ${o.enabled ? "checked" : ""}> Использовать Ollama</span></label>
    <label class="row"><span>Адрес</span><input type="text" id="ai-ourl" value="${esc(o.url)}" placeholder="http://127.0.0.1:11434"></label>
    <label class="row"><span>Модель со зрением</span><input type="text" id="ai-omodel" value="${esc(o.model)}" placeholder="qwen2.5vl:3b" list="ai-ovision"><datalist id="ai-ovision"></datalist><small>По умолчанию <span class="mono">qwen2.5vl:3b</span> (установка: <span class="mono">ollama pull qwen2.5vl:3b</span>, ≈ 3 ГБ). Подойдёт любая установленная модель с поддержкой картинок — их покажет проверка.</small></label>
    <label class="row"><span>Потоков процессора для Ollama</span><input type="number" id="ai-othreads" min="0" max="64" value="${o.threads}"><small>0 — сколько решит Ollama (все ядра). ПК слабый: 4 оставляет место другой работе.</small></label>
    <div class="toolbar"><button data-m4="check" data-what="ollama">🔍 Проверить Ollama</button><span id="ai-ores" class="muted"></span></div>
    <b>☁️ Облако (Gemini Flash-Lite)</b>
    <label class="row"><span>Режим</span><select id="ai-cloud-mode">
      <option value="dry" ${s.cloud === "dry" ? "selected" : ""}>🧪 сухой прогон: собрать сетки и прогноз, ничего не отправлять (по умолчанию)</option>
      <option value="on" ${s.cloud === "on" ? "selected" : ""}>☁️ включено: отправлять в пределах бюджета</option>
      <option value="off" ${s.cloud === "off" ? "selected" : ""}>выключено</option></select></label>
    <label class="row"><span>💶 Потолок расходов на весь архив, €</span><input type="number" id="ai-budget" min="0" step="0.5" value="${s.budget_eur}"><small>Жёсткий: при достижении облако выключается, Ollama работает дальше.</small></label>
    <label class="row"><span>Модель</span><input type="text" id="ai-gmodel" value="${esc(g.model)}" placeholder="gemini-3.1-flash-lite"><small>Цены (USD за 1 млн токенов) — ниже.</small></label>
    <label class="row"><span>🔑 Ключ API</span><input type="text" id="ai-genv" value="${esc(g.key_env)}" placeholder="GEMINI_API_KEY_CAMERA_CLEANER_AND_CONVERTER"><small>Имя переменной окружения с ключом. Сейчас: ${g.key_ok ? `✅ найден (${esc(g.key_source)})` : `❌ не найден (${esc(g.key_source)})`}. Сам ключ здесь не показывается и в camclean.toml не пишется.</small></label>
    <label class="row"><span>или файл с ключом (вне git)</span><input type="text" id="ai-gfile" value="${esc(g.key_file)}" placeholder="local/gemini.key"><small>Первая строка файла — ключ. Папка <span class="mono">local/</span> в git не попадает.</small></label>
    <label class="row"><span><input type="checkbox" id="ai-gbatch" ${g.batch ? "checked" : ""}> Пакетный режим Google (Batch API): дешевле, но не сразу</span><small>Запросы уходят одним заданием и обрабатываются асинхронно: ответ приходит через минуты или часы (Google обещает до 24 ч), цена — ${nf(g.batch_discount * 100, 0)} % от обычной. Задание и резерв денег записываются в базу до отправки: перезапуск программы ничего не теряет. Ответы подбираются сами (при запуске, раз в 20 минут, перед «Раз в месяц», по кнопке в карточке ИИ). Действует, когда режим облака — «включено»; выключите флажок, чтобы спрашивать сразу и по полной цене.</small></label>
    <label class="row"><span>Доля обычной цены у пакета</span><input type="number" id="ai-gdisc" min="0.05" max="1" step="0.05" value="${g.batch_discount}"><small>0.5 — скидка 50 %, как у Google. Влияет на прогноз и резерв бюджета; фактическая стоимость считается по токенам из ответа.</small></label>
    <label class="row"><span>Цены: вход / выход, $ за 1 млн токенов; курс € за $</span><span><input type="number" id="ai-pin" step="0.01" min="0" style="width:90px" value="${g.usd_in_per_m}"> / <input type="number" id="ai-pout" step="0.01" min="0" style="width:90px" value="${g.usd_out_per_m}"> · <input type="number" id="ai-rate" step="0.01" min="0" style="width:80px" value="${g.eur_per_usd}"></span></label>
    <label class="row"><span>Порог уверенности ответа</span><input type="number" id="ai-minconf" min="0.3" max="0.99" step="0.05" value="${s.min_conf}"><small>Ответ ниже порога вердикт не меняет (клип остаётся спорным и может уйти в облако).</small></label>
    <div class="toolbar"><button data-m4="check" data-what="gemini">🔍 Проверить ключ Gemini</button><span id="ai-gres" class="muted"></span></div>
    <p class="muted">Проверка ключа запрашивает только описание модели: кадры не отправляются и денег не стоит.</p>
    <b>🌐 OpenRouter</b>
    <label class="row"><span>Модель</span><input type="text" id="ai-rmodel" value="${esc(s.openrouter.model)}" placeholder="qwen/qwen3.7-flash"><small>Любая модель OpenRouter, которая понимает картинки. Цену сообщает сам сервис.</small></label>
    <label class="row"><span>🔑 Имя переменной с ключом</span><input type="text" id="ai-renv" value="${esc(s.openrouter.key_env)}" placeholder="OPENROUTER_API_KEY_CAMERA_CLEANER_AND_CONVERTER"><small>Сейчас: ${s.openrouter.key_ok ? "✅ найден" : "❌ не найден"} (${esc(s.openrouter.key_source)})</small></label>
    <label class="row"><span>или файл с ключом (вне git)</span><input type="text" id="ai-rfile" value="${esc(s.openrouter.key_file)}" placeholder="local/openrouter.key"></label>
    <div class="toolbar"><button data-m4="check" data-what="openrouter">🔍 Проверить ключ OpenRouter</button><span id="ai-rres" class="muted"></span></div>
    <div class="toolbar"><button class="primary" data-m4="aisave">💾 Сохранить настройки ИИ</button><span id="ai-saveres" class="muted"></span></div>`;
}

async function aiSave() {
  const v = (id) => $("#" + id).value, n = (id) => Number($("#" + id).value);
  const r = await api("/api/ai/settings", {
    budget_eur: n("ai-budget"), cloud: v("ai-cloud-mode"), executor: v("ai-exec"), person_conf: n("ai-pconf"), openrouter: { model: v("ai-rmodel"), key_env: v("ai-renv"), key_file: v("ai-rfile") }, min_conf: n("ai-minconf"),
    ollama: { enabled: $("#ai-oen").checked, url: v("ai-ourl"), model: v("ai-omodel"), threads: n("ai-othreads") },
    gemini: { model: v("ai-gmodel"), key_env: v("ai-genv"), key_file: v("ai-gfile"), usd_in_per_m: n("ai-pin"), usd_out_per_m: n("ai-pout"), eur_per_usd: n("ai-rate"), batch: $("#ai-gbatch").checked, batch_discount: n("ai-gdisc") },
  });
  $("#ai-saveres").textContent = r.warn && r.warn.length ? "⚠️ сохранено, но: " + r.warn.join("; ") : "✅ сохранено";
}

// ---------- events ----------
document.addEventListener("click", async (e) => {
  const b = e.target.closest("[data-m4]");
  if (!b || b.tagName === "SELECT") return;
  e.stopPropagation();
  try {
    switch (b.dataset.m4) {
      case "start": {
        const ids = [...aiSel];
        if (!ids.length) return alert("Выберите хотя бы одну эпоху");
        const lim = Number($("#ai-limit").value) || null;
        aiLimit = lim ? String(lim) : "";
        if (aiCloud && AIV.cloud.mode === "on") {
          const f = aiForecast(aiPick());
          if (f.creq && !confirm(`Отправить в облако (${AIV.cloud.model}) до ${f.creq} сеток кадров ≈ ${eur(f.ceur)}${AIV.cloud.batch ? " — пакетом, по цене со скидкой, ответ придёт через часы" : ""}?\nПотрачено ${eur(AIV.cloud.spent_eur)} из ${eur(AIV.cloud.budget_eur)}.\nДетская и запрещённые эпохи не отправляются.`)) return;
        }
        await api("/api/stage/escalate/start", { epochs: ids, limit: lim, local: aiLocal, cloud: aiCloud });
        lastRunning = true; await poll(); break;
      }
      case "selall": aiSel = new Set(AIV.epochs.filter((x) => x.unsure).map((x) => x.id)); aiRedraw(); break;
      case "selnone": aiSel = new Set(); aiRedraw(); break;
      case "req": await aiShowRequest(Number(b.dataset.id)); aiRedrawReqButtons(); break;
      case "check": {
        const out = $({ gemini: "#ai-gres", openrouter: "#ai-rres" }[b.dataset.what] || "#ai-ores");
        out.textContent = "⏳ проверяю…";
        const r = await api("/api/ai/check", { what: b.dataset.what });
        out.textContent = (r.ok ? "✅ " : "❌ ") + r.text;
        if (r.vision) { const dl = $("#ai-ovision"); if (dl) dl.innerHTML = r.vision.map((m) => `<option value="${esc(m)}">`).join(""); if (r.vision.length) out.textContent += ` · модели со зрением: ${r.vision.join(", ")}`; }
        break;
      }
      case "aisave": await aiSave(); break;
      case "batchcollect": {
        const out = $("#ai-batchres");
        if (out) out.textContent = "⏳ спрашиваю Google…";
        b.disabled = true;
        try {
          const r = await api("/api/ai/batch/collect", {});
          if (out) out.textContent = (r.errors.length ? "⚠️ " : "✅ ") + r.text;
          toast(r.finished ? `✅ получено заданий: ${r.finished}, решено клипов: ${r.resolved}` : r.text);
          if (r.finished || r.failed) { AIV = await api("/api/ai/overview"); aiRedraw(); }
        } finally { b.disabled = false; }
        break;
      }
    }
  } catch (err) { alert(err.message); }
}, true);

function aiRedrawReqButtons() {
  document.querySelectorAll('[data-m4="req"]').forEach((x) => { x.textContent = Number(x.dataset.id) === aiOpenReq ? "скрыть ответ" : "ответ по клеткам"; });
}

document.addEventListener("change", async (e) => {
  const ep = e.target.closest("[data-m4ep]");
  if (ep) { aiSel = new Set([...document.querySelectorAll("[data-m4ep]")].filter((x) => x.checked).map((x) => Number(x.dataset.m4ep))); aiRedraw(); return; }
  if (["ai-local", "ai-cloud", "ai-limit"].includes(e.target.id)) {
    if (e.target.id === "ai-local") aiLocal = e.target.checked; else if (e.target.id === "ai-cloud") aiCloud = e.target.checked; else aiLimit = e.target.value;
    aiRedraw(); return;
  }
  const pick = e.target.closest('select[data-m4="verdict"]');
  if (pick && pick.value) {
    try {
      const r = await api("/api/clip/verdict", { cam: Number(pick.dataset.vcam), p: pick.dataset.p, cls: pick.value });
      toast(pick.value === "reset" ? "↩️ вердикт снова автоматический" : `✅ записано: ${pick.options[pick.selectedIndex].text} (решение пойдёт в обучение)`);
      if (r.det) await rerender();
    } catch (err) { alert(err.message); pick.value = ""; }
  }
});
