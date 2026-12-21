"use strict";
// camclean web UI: backup of everything typed in by hand (card at the bottom of ⚙️ Настройки).
// Loaded before app.js; app.js calls bkLoad() from the settings page. Logic and format: src/backup.rs.

const BK_KIND = { manual: "✋ вручную", auto: "🔄 авто", "pre-restore": "🛟 перед восстановлением", "pre-apply": "📦 перед пачкой ответов Claude" };

async function bkLoad() {
  const box = $("#bkset");
  if (!box) return;
  const d = await api("/api/backup/list");
  const rows = d.items.map((it) => {
    if (it.broken) return `<tr><td colspan="4" class="muted">⚠️ <span class="mono">${esc(it.name)}</span> — не читается (повреждён?)</td><td></td></tr>`;
    const s = it.summary || {};
    return `<tr>
      <td>${ftime(it.created)}</td>
      <td><span class="badge">${BK_KIND[it.kind] || esc(it.kind)}</span></td>
      <td class="muted" style="white-space:nowrap" title="Эпох с названием или ролью: ${int(s.named || 0)}; версий методики: ${int(s.versions || 0)}; ваших вердиктов по клипам: ${int(s.verdicts || 0)}; решений по блокам: ${int(s.decisions || 0)}">📍 ${int(s.epochs || 0)} эпох · ✏️ ${int(s.zones || 0)} зон · 🧠 ${int((s.verdicts || 0) + (s.decisions || 0))}</td>
      <td class="n">${fb(it.size)}</td>
      <td style="white-space:nowrap"><button data-bk="restore" data-name="${esc(it.name)}">↩️ Восстановить</button> <a class="btn" href="/api/backup/file/${encodeURIComponent(it.name)}" download title="Скачать файл копии">⬇️</a></td>
    </tr>`;
  }).join("");
  box.innerHTML = `
    <p class="muted" style="margin-top:0">Всё, что вы ввели руками: настройки, эпохи (границы, названия, роли, заметки), зоны, версии методики, качество пережатия, ваши вердикты по клипам и решения по блокам. Кадры, индекс и результаты анализа в копию не входят — они пересчитываются. Файлы лежат в <span class="mono">${esc(d.dir)}</span> (в git не попадают: там названия камер и комнат).</p>
    <div class="toolbar">
      <button class="primary" data-bk="create">💾 Сохранить копию сейчас</button>
      <button data-bk="pick">📂 Восстановить из файла…</button>
      <input type="file" id="bk-file" accept=".json,application/json" hidden>
      <span id="bk-res" class="muted"></span>
    </div>
    <label class="row"><span><input type="checkbox" id="bk-auto" ${d.auto ? "checked" : ""}> 🔄 Делать копию автоматически</span><small>Не чаще раза в 6 часов и только если что-то изменилось; хранятся последние 30 автоматических. Ручные копии не удаляются никогда.</small></label>
    ${d.items.length ? `<table><thead><tr><th>Когда</th><th>Вид</th><th>Что внутри</th><th class="n">Размер</th><th></th></tr></thead><tbody>${rows}</tbody></table>` : `<p class="muted">Копий пока нет. Нажмите «Сохранить копию сейчас».</p>`}
    <p class="muted">Восстановление сначала показывает, что изменится, и ничего не делает без вашего «ОК». Перед ним текущее состояние само сохраняется отдельной копией («🛟 перед восстановлением»), так что его можно откатить. Режимы «боевой» (перенос, конвертер), автоудаление карантина, облачный ИИ и папки программы из копии не возвращаются — их включают в настройках осознанно.</p>`;
}

function bkReport(r) {
  const L = [`💾 Копия от ${ftime(r.created)}`, ""];
  L.push(`📷 Камер в копии: ${r.cameras}` + (r.new_cameras.length ? `; в базе их ещё нет: ${r.new_cameras.join(", ")} (заведу пустые записи, индекс заполнит их)` : ""));
  L.push(`📍 Эпохи: изменить ${r.epochs_changed}, добавить ${r.epochs_added}, убрать ${r.epochs_removed} (лишние границы, которых нет в копии), без изменений ${r.epochs_same}`);
  L.push(`🕘 Версий методики: ${r.versions}; снятых вами границ: ${r.rejects}`);
  L.push(`🧠 Вердикты по клипам: добавить ${r.verdicts_added} (пропустить ${r.verdicts_skipped}); решения по блокам: добавить ${r.decisions_added} (пропустить ${r.decisions_skipped})`);
  if (r.settings) L.push("⚙️ Настройки: будут восстановлены");
  (r.kept || []).forEach((k) => L.push("   🔒 остаётся: " + k));
  (r.warnings || []).forEach((w) => L.push("⚠️ " + w));
  return L.join("\n");
}

function bkChanges(r) {
  return r.epochs_changed + r.epochs_added + r.epochs_removed + r.verdicts_added + r.decisions_added + r.new_cameras.length + (r.settings ? 1 : 0);
}

// src: {name} (a copy of the folder) or {content} (text of a chosen file)
async function bkRestore(src) {
  const res = $("#bk-res");
  res.textContent = "⏳ смотрю, что изменится…";
  const pv = (await api("/api/backup/restore", { ...src, dry: true })).report;
  res.textContent = "";
  if (!bkChanges(pv)) { alert(bkReport(pv) + "\n\n✅ Состояние уже совпадает с копией, менять нечего."); return; }
  if (!confirm(bkReport(pv) + "\n\nПеред восстановлением текущее состояние сохранится отдельной копией. Восстановить?")) return;
  res.textContent = "⏳ восстанавливаю…";
  const done = (await api("/api/backup/restore", { ...src, dry: false })).report;
  toast("↩️ Восстановлено" + (done.safety_copy ? ` (прежнее состояние: ${done.safety_copy})` : ""));
  await pSettings();
  const r2 = $("#bk-res");
  if (r2) r2.textContent = "✅ восстановлено; прежнее состояние сохранено в " + (done.safety_copy || "копии");
}

document.addEventListener("click", async (e) => {
  const b = e.target.closest("[data-bk]");
  if (!b) return;
  try {
    switch (b.dataset.bk) {
      case "create": {
        b.disabled = true;
        try {
          const r = await api("/api/backup/create", {});
          toast("💾 Копия сохранена: " + r.name);
        } finally { b.disabled = false; }
        await bkLoad();
        break;
      }
      case "pick": $("#bk-file").click(); break;
      case "restore": await bkRestore({ name: b.dataset.name }); break;
    }
  } catch (err) { alert(err.message); }
});

document.addEventListener("change", async (e) => {
  try {
    if (e.target.id === "bk-file") {
      const f = e.target.files && e.target.files[0];
      e.target.value = "";
      if (f) await bkRestore({ content: await f.text() });
    } else if (e.target.id === "bk-auto") {
      await api("/api/settings", { auto_backup: e.target.checked });
      toast(e.target.checked ? "🔄 автокопии включены" : "⏸️ автокопии выключены");
    }
  } catch (err) { alert(err.message); }
});
