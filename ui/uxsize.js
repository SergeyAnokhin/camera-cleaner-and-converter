"use strict";
// camclean web UI: text size (A- / A / A+) and folding of long explanations.
// Loaded in <head> before everything else: the size is applied at once, without a flash.
// Nothing here touches data; both choices live in the browser (localStorage).

const UX_SIZES = [0.9, 1, 1.15, 1.3, 1.5];
const UX_DEFAULT = 2; // index of 115 %

const uxGet = (k, d) => { try { const v = localStorage.getItem(k); return v === null ? d : v; } catch (e) { return d; } };
const uxPut = (k, v) => { try { localStorage.setItem(k, v); } catch (e) { /* storage may be blocked */ } };

let UXI = Math.min(Math.max(parseInt(uxGet("ux_size", String(UX_DEFAULT)), 10) || 0, 0), UX_SIZES.length - 1);
document.documentElement.style.setProperty("--fs", String(UX_SIZES[UXI]));

// mode: "simple" (default) hides technical numbers, thresholds and expert screens (.adv); "full" shows everything
let UXMODE = uxGet("ux_mode", "simple") === "full" ? "full" : "simple";
document.documentElement.classList.toggle("simple", UXMODE === "simple");
function uxMode(m) {
  UXMODE = m === "full" ? "full" : "simple";
  uxPut("ux_mode", UXMODE);
  document.documentElement.classList.toggle("simple", UXMODE === "simple");
  document.querySelectorAll(".modesw button").forEach((b) => b.classList.toggle("on", b.dataset.mode === UXMODE));
}

// keep the "Ещё" group open while one of its screens is shown
function uxNavSync() {
  const d = document.getElementById("navmore"), a = d && d.querySelector("a.active");
  if (a) d.open = true;
}

function uxLabel() { return `${Math.round(UX_SIZES[UXI] * 100)} %`; }
function uxStep(d) {
  UXI = Math.min(Math.max(UXI + d, 0), UX_SIZES.length - 1);
  uxPut("ux_size", String(UXI));
  document.documentElement.style.setProperty("--fs", String(UX_SIZES[UXI]));
  const l = document.getElementById("fsz-l");
  if (l) l.textContent = "Текст " + uxLabel();
  document.getElementById("fsz-minus").disabled = UXI === 0;
  document.getElementById("fsz-plus").disabled = UXI === UX_SIZES.length - 1;
}

// ---- long "💡 what is this" blocks fold to two lines; the choice is remembered per block
const UX_FOLD_MIN = 120;
const UX_FOLD_STATUS = 230; // warnings and notices: the first two lines stay
const UX_FOLD_SUB = 150;   // the line under a screen title
const uxKey = (el) => "ux_open_" + (el.textContent || "").trim().slice(0, 48);

function uxFoldOne(h) {
  h.classList.add("fold");
  if (uxGet(uxKey(h), "0") === "1") h.classList.add("open");
  const b = document.createElement("button");
  b.type = "button"; b.className = "foldbtn";
  const sync = () => { b.textContent = h.classList.contains("open") ? "Свернуть ▴" : "Подробнее ▾"; };
  sync();
  b.addEventListener("click", (e) => {
    e.preventDefault(); e.stopPropagation();
    h.classList.toggle("open");
    uxPut(uxKey(h), h.classList.contains("open") ? "1" : "0");
    sync();
  });
  h.appendChild(b);
}

// Long text is cut to two lines with «Подробнее». Never folded: errors, and anything holding a button or link-button (an action is needed).
function uxFold(root) {
  root.querySelectorAll(".hint:not(.bad):not(.fold)").forEach((h) => {
    const tx = (h.textContent || "").trim();
    if (h.querySelector("button, .btn")) return;
    const note = /^(💡|ℹ️)/.test(tx);
    if ((note && tx.length >= UX_FOLD_MIN) || (!note && tx.length >= UX_FOLD_STATUS)) uxFoldOne(h);
  });
  root.querySelectorAll("p.sub:not(.fold)").forEach((p) => {
    if ((p.textContent || "").trim().length >= UX_FOLD_SUB && !p.querySelector("button, .btn")) uxFoldOne(p);
  });
}

document.addEventListener("DOMContentLoaded", () => {
  const nav = document.querySelector("nav .sp");
  if (nav) {
    const sw = document.createElement("div");
    sw.className = "modesw";
    sw.title = "Просто: только нужное. Подробно: все числа и экраны.";
    sw.innerHTML = `<button type="button" data-mode="simple">🙂 Просто</button><button type="button" data-mode="full">🔧 Подробно</button>`;
    nav.parentNode.insertBefore(sw, nav);
    sw.addEventListener("click", (e) => { const b = e.target.closest("button[data-mode]"); if (b) uxMode(b.dataset.mode); });
    uxMode(UXMODE);
    const box = document.createElement("div");
    box.className = "fsz";
    box.title = "Размер текста";
    box.innerHTML = `<button type="button" id="fsz-minus" aria-label="Мельче">A−</button><span id="fsz-l">Текст ${uxLabel()}</span><button type="button" id="fsz-plus" aria-label="Крупнее">A+</button>`;
    nav.parentNode.insertBefore(box, nav);
    document.getElementById("fsz-minus").addEventListener("click", () => uxStep(-1));
    document.getElementById("fsz-plus").addEventListener("click", () => uxStep(1));
    uxStep(0);
  }
  const view = document.getElementById("view");
  if (view) {
    let busy = false;
    new MutationObserver(() => {
      if (busy) return;
      busy = true;
      try { uxFold(view); } finally { busy = false; }
    }).observe(view, { childList: true, subtree: true });
    uxFold(view);
  }
});

// ---- confirmation window for big actions: what happens · can it be undone · the button (instead of a bare confirm())
// uxAsk({ title, what, undo, ok, danger }) -> Promise<boolean>. Esc / click outside / «Отмена» = false.
function uxAsk(o) {
  return new Promise((resolve) => {
    const esc1 = (t) => String(t).replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]);
    const wrap = document.createElement("div");
    wrap.className = "ux-ask";
    wrap.innerHTML = `<div class="ux-box" role="dialog" aria-modal="true">
      <h3>${esc1(o.title || "Подтвердите")}</h3>
      <div class="ux-row"><b>⚙️ Что произойдёт</b><p>${esc1(o.what || "")}</p></div>
      <div class="ux-row"><b>${o.danger ? "⚠️" : "↩️"} Можно ли вернуть</b><p>${esc1(o.undo || "")}</p></div>
      <div class="ux-btns"><button class="${o.danger ? "danger" : "primary"}" data-ux="ok">${esc1(o.ok || "Да")}</button><button data-ux="no">Отмена</button></div></div>`;
    const done = (v) => { document.removeEventListener("keydown", key, true); wrap.remove(); resolve(v); };
    const key = (e) => { if (e.key === "Escape") { e.preventDefault(); done(false); } };
    wrap.addEventListener("click", (e) => {
      const b = e.target.closest("[data-ux]");
      if (b) done(b.dataset.ux === "ok");
      else if (e.target === wrap) done(false);
    });
    document.addEventListener("keydown", key, true);
    document.body.appendChild(wrap);
    wrap.querySelector(o.danger ? '[data-ux="no"]' : '[data-ux="ok"]').focus();
  });
}
