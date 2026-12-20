"use strict";
// camclean web UI, stage M3: marks of the detector on clips (block screen) and the "Находки" gallery.
// Loaded after m2.js, before app.js; uses helpers of app.js / m2.js (api, esc, nf, int, fb, ftime, view, $, roleBadge, thumbUrl-like urls).

const PRIO_ICON = { 1: "🔴", 2: "🟠", 3: "🟡", 4: "⚪" };
const PRIO_TEXT = { 1: "хищники и вредители", 2: "люди", 3: "звери и спорное", 4: "птицы" };

/** The second of the clip worth showing: the detector's best frame, else the motion peak. */
const frameAt = (c) => (c.det && c.det.t != null ? c.det.t : c.peak || 1);

/** CSS class of a clip card by the detector's verdict. */
function detKind(det) {
  if (!det) return "";
  if (det.verdict === "person" || det.verdict === "animal") return "finding";
  if (det.verdict === "unsure") return "unsure";
  return "";
}

/** Short description of what the detector (or an AI, or the user) decided: "🟠 человек 74 %". */
function detText(det) {
  if (!det) return "";
  const conf = det.conf != null ? ` ${nf(det.conf * 100, 0)} %` : "";
  const ai = det.src && det.src !== "yolo";
  switch (det.verdict) {
    case "person": return `${PRIO_ICON[det.prio] || "🟠"} человек${conf}`;
    case "animal": return `${PRIO_ICON[det.prio] || "🟡"} ${det.cls_ru || "зверь"}${conf}`;
    case "unsure": return `❓ спорное${det.cls_ru ? `: похоже на «${det.cls_ru}»${conf}` : ""}`;
    case "bird": return `⚪ ${det.cls_ru || "птица"}${conf}`;
    case "none": return ai ? `∅ никого${conf}` : "";
    default: return "";
  }
}

/** Who decided: "🎯 YOLO", "🖥️ Ollama", "☁️ Gemini", "👤 вы"; and what YOLO thought before. */
function srcLine(det) {
  if (!det) return "";
  const src = det.src || "yolo";
  const was = det.yolo ? ` · YOLO: ${det.yolo.verdict === "unsure" ? "❓ спорное" : esc(det.yolo.verdict)}${det.yolo.cls_ru ? ` «${esc(det.yolo.cls_ru)}»` : ""}` : "";
  return `<br><small class="src src-${src}" title="Кто решил">${SRC_LABEL[src] || esc(src)}${was}${det.ai_note && src !== "user" ? ` · <i>${esc(det.ai_note)}</i>` : ""}</small>`;
}

/** Box and label drawn over the frame (the box is in shares of the frame). */
function detOverlay(det) {
  if (!det || !["person", "animal", "unsure"].includes(det.verdict)) return "";
  const b = det.box;
  const box = b ? `<i class="box" style="left:${b[0] * 100}%;top:${b[1] * 100}%;width:${(b[2] - b[0]) * 100}%;height:${(b[3] - b[1]) * 100}%"></i>` : "";
  return `${box}<span class="tag">${esc(detText(det))}</span>`;
}

/** Under the picture of a clip of the block screen. */
function detLine(det) {
  if (!det) return "";
  const t = detText(det);
  if (!t) return `<br><small class="muted">🎯 людей и зверей нет</small>`;
  return `<br><small><b>${esc(t)}</b>${det.flags && det.flags.length ? " · " + det.flags.map(esc).join("; ") : ""}</small>${srcLine(det)}`;
}

// ---------- the gallery ----------
let FND = { camera: "", cls: "", epoch: "", prio: "", src: "", birds: false, rooms: false, ai_none: false, offset: 0, data: null, items: [] };

function fndQuery(offset) {
  const q = new URLSearchParams({ limit: "48", offset: String(offset) });
  for (const k of ["camera", "cls", "epoch", "prio", "src"]) if (FND[k]) q.set(k, FND[k]);
  if (FND.birds) q.set("birds", "1");
  if (FND.ai_none) q.set("ai_none", "1");
  if (FND.rooms) q.set("rooms", "1");
  return "/api/findings?" + q.toString();
}

function fndCard(c) {
  const t = c.t != null ? c.t : 1;
  const url = `/api/thumb?cam=${c.camera_id}&p=${encodeURIComponent(c.p)}&t=${nf(t, 1).replace(",", ".")}`;
  const det = { verdict: c.verdict, cls: c.cls, cls_ru: c.cls_ru, conf: c.conf, box: c.box, prio: c.prio, src: c.src, ai_note: c.ai_note, yolo: c.yolo };
  const lastAi = c.last_ai && c.src === "yolo" && c.verdict === "unsure" ? `<small class="muted">${SRC_LABEL[c.last_ai.provider] || ""} не уверен: «${esc(c.last_ai.cls_ru)}» ${c.last_ai.conf != null ? nf(c.last_ai.conf * 100, 0) + " %" : ""}</small><br>` : "";
  const red = c.in_deleted_part && (c.block_status === "new" || c.block_status === "later");
  const where = c.block
    ? `<a href="#/block/${c.block}">блок № ${c.block}</a>${red ? ' <span class="badge bad" title="Клип входит в удаляемую часть открытого блока">🗑️ в блоке на удаление</span>' : c.block_status === "quarantined" ? ' <span class="badge warn">в карантине</span>' : ""}`
    : '<span class="muted">не входит ни в один блок</span>';
  return `<figure class="clip ${detKind(det)} ${red ? "finding" : ""}" data-clip="${esc(c.p)}" data-cam="${c.camera_id}">
    <div class="shot"><img loading="lazy" src="${url}" alt="" onerror="this.classList.add('err');this.alt='кадр не получен'">${detOverlay(det)}
      <button class="play" data-m2="play" data-p="${esc(c.p)}" title="Посмотреть клип (до 2 мин, 360p)">▶</button></div>
    <figcaption><b>${ftime(c.ts)}</b> · ${esc(c.camera)}<br>
      ${c.role ? roleBadge(c.role) : ""} <small class="muted">${esc(c.epoch || "")}</small><br>
      ${c.flags.length ? `<small>${c.flags.map(esc).join("; ")}</small><br>` : ""}${detText(det) && (det.src || "yolo") !== "yolo" ? `<small><b>${esc(detText(det))}</b></small>` : ""}${srcLine(det)}<br>${lastAi}<small>${where}</small>${verdictPicker(c.camera_id, c.p, det)}</figcaption></figure>`;
}

function fndChips(title, key, items, labelOf) {
  const cur = String(FND[key]);
  const chips = items.map((f) => `<span class="chip ${String(f.key) === cur ? "on" : ""}" data-fnd="set" data-k="${key}" data-v="${esc(f.key)}">${esc(labelOf(f))}<small>${int(f.n)}</small></span>`).join("");
  if (!chips) return "";
  return `<div class="chips"><b>${title}</b><span class="chip ${cur === "" ? "on" : ""}" data-fnd="set" data-k="${key}" data-v="">все</span>${chips}</div>`;
}

function fndBody() {
  const d = FND.data, f = d.facets;
  const none = !d.total;
  const clsRu = (id) => (id === "unsure" ? "❓ спорное" : id === "none" ? "∅ ИИ: никого" : (d.classes.find((c) => c.id === id) || { ru: id }).ru);
  const prioKpis = d.prio.filter((p) => p.id < 4 || FND.birds).map((p) => {
    const n = (f.prio.find((x) => String(x.key) === String(p.id)) || { n: 0 }).n;
    return kpi(int(n), `${p.icon} ${PRIO_TEXT[p.id]}`, p.text, n ? "" : "dim");
  }).join("");
  return `<div class="kpis">${prioKpis}</div>
    <div class="toolbar">
      <label><input type="checkbox" data-fnd="toggle" data-k="birds" ${FND.birds ? "checked" : ""}> показывать птиц (куры и воробьи не повод оставлять клип)</label>
      <label title="Люди в детской и в комнатах — это семья: по умолчанию скрыты"><input type="checkbox" data-fnd="toggle" data-k="rooms" ${FND.rooms ? "checked" : ""}> показывать людей в детской и комнатах</label>
      <label title="Спорные клипы, которые ИИ (Ollama или облако) или вы сочли пустыми: чтобы проверить ИИ или вернуть свою правку"><input type="checkbox" data-fnd="toggle" data-k="ai_none" ${FND.ai_none ? "checked" : ""}> показывать отброшенные ИИ и вами</label>
    </div>
    ${fndChips("Важность:", "prio", f.prio, (x) => `${PRIO_ICON[x.key] || ""} ${PRIO_TEXT[x.key] || x.key}`)}
    ${fndChips("Кто:", "cls", f.cls, (x) => clsRu(x.key))}
    ${fndChips("Камера:", "camera", f.camera, (x) => x.label)}
    ${f.src && f.src.length > 1 || FND.src ? fndChips("Кто решил:", "src", f.src, (x) => SRC_LABEL[x.key] || x.key) : ""}
    ${f.epoch.length > 1 || FND.epoch ? `<div class="chips"><b>Эпоха:</b><select data-fnd="sel" data-k="epoch"><option value="">все эпохи</option>${f.epoch.map((x) => `<option value="${esc(x.key)}" ${String(x.key) === String(FND.epoch) ? "selected" : ""}>${esc(x.label)} (${int(x.n)})</option>`).join("")}</select></div>` : ""}
    ${none ? `<p class="muted">По этим условиям находок нет.</p>` : `<p class="muted">Показано ${int(FND.items.length)} из ${int(d.total)}, от самых важных; внутри уровня — по уверенности и новизне.</p>
    <div class="clips findings">${FND.items.map(fndCard).join("")}</div>
    ${FND.items.length < d.total ? `<div class="toolbar"><button data-fnd="more">Показать ещё</button></div>` : ""}`}`;
}

async function fndLoad(append) {
  const offset = append ? FND.items.length : 0;
  const d = await api(fndQuery(offset));
  FND.data = d;
  FND.items = append ? FND.items.concat(d.items) : d.items;
  const box = $("#fndbox");
  if (box) box.innerHTML = fndBody();
}

async function pFindings() {
  await ensureRoles();
  view.innerHTML = `
    <h2>🦊 Находки</h2>
    <p class="sub">Клипы, в которых детектор (YOLO) увидел движущегося человека или зверя в правдоподобной зоне, и спорные случаи — от самых важных: 🔴 хищники и вредители у курятника и ловушек, 🟠 люди, 🟡 другие звери и спорное. Рамка и подпись нарисованы по результату детектора.</p>
    <div class="hint">💡 <b>Что делать:</b> просмотрите находки; ▶ показывает клип. Если клип входит в блок на удаление, он подсвечен красным, а в самом блоке его можно отметить «оставить». Звери неизвестного вида (лиса, ласка, ёж: в базе YOLO их нет) помечены ❓: их разбирает этап «🤖 ИИ для спорного» (🧭 Этапы); под карточкой видно, кто решил — 🎯 YOLO, 🖥️ Ollama, ☁️ облако или 👤 вы, а «✏️ это…» меняет вердикт вручную (решение запоминается для обучения). Птицы и куры сюда не попадают, пока вы не включите показ.</div>
    <div id="fndbox">Загрузка…</div>`;
  await fndLoad(false);
}

document.addEventListener("click", async (e) => {
  const b = e.target.closest("[data-fnd]");
  if (!b || b.tagName === "INPUT" || b.tagName === "SELECT") return;
  e.stopPropagation();
  try {
    if (b.dataset.fnd === "set") { FND[b.dataset.k] = b.dataset.v; await fndLoad(false); }
    else if (b.dataset.fnd === "more") await fndLoad(true);
  } catch (err) { alert(err.message); }
}, true);

document.addEventListener("change", async (e) => {
  const b = e.target.closest("[data-fnd]");
  if (!b) return;
  try {
    if (b.dataset.fnd === "toggle") { FND[b.dataset.k] = b.checked; await fndLoad(false); }
    else if (b.dataset.fnd === "sel") { FND[b.dataset.k] = b.value; await fndLoad(false); }
  } catch (err) { alert(err.message); }
});
