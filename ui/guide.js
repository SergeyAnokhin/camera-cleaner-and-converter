"use strict";
// camclean web UI: interactive guide (route map, "next step" coach, on-screen spotlight on real buttons).
// Loaded before app.js; uses its helpers (api, esc, int, fb, nf, toast, view, $, OV, currentRoute, render).
// All globals here are prefixed gd/GD so they do not clash with m2..m6.

const GD = { S: null, at: 0, spot: null, raf: 0, min: false };
try { GD.min = localStorage.getItem("gd_coach_min") === "1"; } catch (e) { /* storage may be blocked */ }

const gdSeen = (k) => { try { return localStorage.getItem("gd_" + k) === "1"; } catch (e) { return false; } };
const gdMark = (k) => { try { localStorage.setItem("gd_" + k, "1"); } catch (e) { /* ignore */ } };
const gdSum = (a, f) => a.reduce((x, y) => x + (Number(f(y)) || 0), 0);
const gdPage = (hash) => hash.replace(/^#\/?/, "").split("/")[0] || "overview";

// roles where zones change the result, and the smallest epoch worth drawing them for (also used by readiness.js)
const GD_ZONE_ROLES = ["garden", "coop", "trap", "street"];
const GD_ZONE_MIN_BYTES = 1073741824;

// ---------------------------------------------------------------- phases and steps
const GD_PHASES = [
  { id: "A", ic: "🔌", name: "Подготовка", time: "≈ 20 мин", goal: "Программа узнаёт, где архив, и читает список файлов." },
  { id: "B", ic: "📍", name: "Разметка камер", time: "≈ 1–2 ч (в основном ожидание)", goal: "Камеры переезжали: фиксируем, где и с каким ракурсом каждая стояла." },
  { id: "C", ic: "🔍", name: "Анализ", time: "часы–сутки, с остановкой и продолжением", goal: "Программа находит мусорные блоки и защищает людей и зверей." },
  { id: "D", ic: "👀", name: "Просмотр и удаление", time: "вечер на самые тяжёлые блоки", goal: "Вы смотрите кадры и решаете. Удаляется только одобренное, и только через карантин." },
  { id: "E", ic: "🎞️", name: "Пережатие H.265", time: "часы–сутки на камеру", goal: "То, что осталось после чистки, сжимается с проверкой качества." },
  { id: "F", ic: "📅", name: "Дальше раз в месяц", time: "≈ 10 мин вашего времени", goal: "Новые клипы разбираются по тому же пути, без повторной настройки." },
];

const GD_STEPS = [
  // ---------------- A. Подготовка
  { id: "root", ph: "A", ic: "📂", t: "Указать, где лежит архив", time: "1 мин", route: "#/settings",
    why: "Путь к шаре: внутри по одной папке на камеру. Ничего не меняется, только запоминается.",
    spots: [
      { sel: "#s-root", tx: "Впишите путь к шаре, например <b>\\\\nas\\Camera</b>. Внутри должна быть отдельная папка на каждую камеру." },
      { sel: '[data-act="checkroot"]', tx: "Нажмите «Проверить доступ»: программа покажет, сколько камер она нашла. Если ❌, смотрите сеть и права на шару." },
      { sel: "#s-ffmpeg", opt: 1, tx: "ffmpeg нужен для кадров и анализа. Если он не в PATH, укажите полный путь." },
      { sel: '[data-act="savesettings"]', tx: "Сохраните настройки. Режимы «сухой прогон» уже включены по умолчанию: на шаре ничего не создаётся и не двигается." },
    ],
    warn: ["ПК слабый: оставьте потоков 2. Приоритет процесса уже ниже обычного."],
    done: (S, O) => !!O.root, note: (S, O) => (O.root ? `шара: ${O.root}` : "путь не задан") },

  { id: "index", ph: "A", ic: "📂", t: "Запустить «Индекс»", time: "≈ 15 мин", route: "#/stages",
    why: "Программа читает список клипов и время каждого. Только чтение, это основа для всего остального.",
    spots: [
      { sel: "#idxbox", tx: "Здесь камеры шары. По умолчанию отмечены все; снимите галочки с тех, что не нужны." },
      { sel: '#idxbox [data-act="start"]', tx: "Запустите индекс. Можно закрыть вкладку: работа идёт, пока открыто окно программы. После обрыва продолжится с места остановки." },
    ],
    warn: [], done: (S, O) => O.cameras.length > 0, note: (S, O) => (O.cameras.length ? `камер в индексе: ${O.cameras.length}` : "ещё не запускался") },

  { id: "overview", ph: "A", ic: "🏠", t: "Посмотреть карту архива", time: "2 мин", route: "#/archive", opt: 1,
    why: "Где лежит объём и в каких часах клипов особенно много: там чаще всего пустые записи.",
    spots: [
      { sel: ".kpis", tx: "Сводка: объём, период, «плотные часы» (много клипов в час = статика или шторм ложных срабатываний)." },
      { sel: "table", tx: "Камеры по убыванию объёма. Чистку разумно начинать с трёх крупнейших. Клик по строке открывает камеру с календарём." },
    ],
    warn: [], done: () => gdSeen("overview"), note: () => "" },

  // ---------------- B. Разметка
  { id: "frames", ph: "B", ic: "🖼️", t: "Взять кадры «по одному в день»", time: "≈ 30–60 мин", route: "#/stages",
    why: "По одному кадру в день видно, когда камеру переставили или повернули. Шара только читается.",
    spots: [
      { sel: "#epbox", tx: "Для каждой камеры показано, сколько кадров осталось и сколько это займёт." },
      { sel: '#epbox [data-act="epstart"]', tx: "Запустите этап «Эпохи». Нужен ffmpeg; можно остановить и продолжить, каждый кадр сохраняется сразу." },
    ],
    warn: [], done: (S) => { const C = (S.ep && S.ep.cameras) || []; return C.length > 0 && gdSum(C, (c) => c.frames_ok) > 0 && gdSum(C, (c) => c.todo) === 0; },
    note: (S) => { const C = (S.ep && S.ep.cameras) || []; return C.length ? `кадров ${int(gdSum(C, (c) => c.frames_ok))} из ${int(gdSum(C, (c) => c.days))} дней` : ""; } },

  { id: "bounds", ph: "B", ic: "📍", t: "Подтвердить границы эпох", time: "≈ 5 мин на камеру", pages: ["epochs"],
    route: async (S) => { const C = ((S.ep && S.ep.cameras) || []).filter((c) => c.epochs > 1); const c = C.find((x) => x.confirmed < x.epochs - 1) || C[0]; return c ? "#/epochs/" + encodeURIComponent(c.name) : "#/epochs"; },
    why: "Программа предлагает, где менялась сцена. Вы смотрите два кадра («до» и «после») и решаете.",
    spots: [
      { sel: "#curve", opt: 1, tx: "Чем ниже линия, тем меньше дни до и после похожи. Красные штрихи: предложенные границы, зелёные: подтверждённые." },
      { sel: ".boundary", tx: "Слева кадр <b>до</b>, справа <b>после</b>. Если это действительно другое место или ракурс, граница настоящая." },
      { sel: '.boundary [data-act="econfirm"]', opt: 1, tx: "<b>✅ Подтвердить</b>, если сцена сменилась." },
      { sel: '.boundary [data-act="emerge"]', tx: "<b>🔗 Убрать границу</b>, если она ложная (в кадре люди, туман, другое освещение)." },
      { sel: '.boundary a.btn', opt: 1, tx: "<b>↔️ Сдвинуть дату</b>, если смена была в другой день." },
      { sel: '.gd-flow [data-gd="flow"]', opt: 1, tx: "<b>➡️ Дальше</b> откроет следующую камеру с неподтверждёнными границами; <b>⏭ Пропустить</b> отложит камеру в список «Отложенное» гида." },
    ],
    warn: ["Если у камеры одна эпоха (границ нет), этот шаг для неё пропускается."],
    done: (S, O) => O.bounds_total === 0 ? O.frames_ok > 0 : O.bounds_confirmed >= O.bounds_total,
    note: (S, O) => (O.bounds_total ? `границ подтверждено ${O.bounds_confirmed} из ${O.bounds_total}` : "границ нет") },

  { id: "roles", ph: "B", ic: "🎭", t: "Назвать эпохи и выбрать роли", time: "≈ 3 мин на эпоху", pages: ["epoch", "epochs"],
    route: async () => "#/epochs", // normally the first open epoch comes from GD_ITEMS.roles
    why: "Роль (детская, сад, курятник…) задаёт методику чистки. <b>Эпоха без роли не анализируется.</b>",
    spots: [
      { sel: "#e-name", tx: "Дайте название: «двор у ворот, ракурс B». Только для вас; без имён людей." },
      { sel: "#e-role", tx: "<b>Роль</b> задаёт методику. Для детской облачный ИИ отключён всегда, для комнат и улицы нужно отдельное разрешение." },
      { sel: "#zbox", opt: 1, tx: "Для сада и курятника нарисуйте зоны: <b>зелёные</b> — где ходят люди и звери, <b>оранжевые</b> — где только шум (листва, небо)." },
      { sel: '[data-gd="flow"]', tx: "<b>💾 Сохранить и дальше →</b>: сохраняет эпоху (профиль запишется в <b>profiles/</b>) и сразу открывает следующую эпоху без роли, по всем камерам подряд. Когда эпохи кончатся, программа сама перейдёт к следующему этапу." },
      { sel: '[data-gd="skip"]', opt: 1, tx: "<b>⏭ Пропустить</b>: эпоху не заполняете сейчас (или совсем). Она уходит в «Отложенное» в 🧭 Гиде, оттуда её можно вернуть в маршрут." },
      { sel: '[data-act="esave"]', opt: 1, tx: "Просто «Сохранить» остаётся на месте, если нужно сохранить и остаться на этой эпохе." },
    ],
    warn: ["Дальше анализ идёт только по эпохам с ролью. Если пропустить роль, эпоха останется вне чистки."],
    done: (S) => { const C = ((S.ep && S.ep.cameras) || []).filter((c) => c.epochs > 0); return C.length > 0 && C.every((c) => c.with_role >= c.epochs); },
    note: (S) => { const C = (S.ep && S.ep.cameras) || []; return C.length ? `эпох с ролью ${gdSum(C, (c) => c.with_role)} из ${gdSum(C, (c) => c.epochs)}` : ""; } },

  { id: "zones", ph: "B", ic: "🗺️", t: "Нарисовать зоны (сад, курятник, ловушки, улица)", time: "≈ 3 мин на эпоху", pages: ["epoch", "epochs"],
    route: async () => "#/epochs", // normally the first epoch without zones comes from GD_ITEMS.zones
    why: "Зоны показывают, где ходят люди и звери, а где только шум (листва, небо). Без них листва даёт ложное «движение». Касается эпох от 1 ГиБ с ролью сад, курятник, ловушки, улица.",
    spots: [
      { sel: "#zbox", tx: "Нарисуйте <b>зелёные</b> зоны там, где ходят люди и звери (дорожка, земля), и <b>оранжевые</b> там, где только шум (листва, небо, окно)." },
      { sel: '[data-gd="flow"]', tx: "<b>💾 Сохранить и дальше →</b> сохраняет эпоху и сразу открывает следующую эпоху без зон, по всем камерам подряд. Когда зоны везде нарисованы, программа сама ведёт к анализу." },
      { sel: '[data-gd="skip"]', opt: 1, tx: "<b>⏭ Пропустить</b>: у этой эпохи зоны не нужны (сцена без листвы и неба). Она уходит в «Отложенное»." },
    ],
    warn: ["Зоны не обязательны: без них анализ работает по всей картинке, но шума будет больше."],
    done: (S) => { const it = GD_ITEMS.zones(S); return !!it && it.every((i) => !i.pending); },
    note: (S) => { const it = GD_ITEMS.zones(S); return it ? `эпох без зон: ${it.filter((i) => i.pending).length} из ${it.length}` : ""; } },

  // ---------------- C. Анализ
  { id: "profile", ph: "C", ic: "🧩", t: "Профиль эпох (шумовые маски)", time: "минуты на эпоху", route: "#/stages",
    why: "Программа учит, что в этой эпохе «шум» (листва, блики), чтобы не принять его за движение.",
    spots: [
      { sel: "[data-readiness] .ais", opt: 1, tx: "<b>🔎 Что не доделано:</b> зоны, пустые эпохи, сбитые часы, устаревший индекс. Красное мешает анализу, жёлтое можно исправить или скрыть." },
      { sel: "#m2box table", tx: "Эпохи с ролью. Отметьте нужные (по умолчанию все)." },
      { sel: '[data-m2="profile"]', tx: "<b>1. Профиль эпох</b>. Быстро, берёт небольшую выборку клипов." },
    ],
    warn: [], done: (S) => { const E = ((S.st && S.st.epochs) || []).filter((e) => e.needs_analysis); return E.length > 0 && E.every((e) => e.profile.has_profile && e.profile.windows_done >= e.profile.windows); },
    note: (S) => { const E = ((S.st && S.st.epochs) || []).filter((e) => e.needs_analysis); return E.length ? `профилей готово ${E.filter((e) => e.profile.has_profile && e.profile.windows_done >= e.profile.windows).length} из ${E.length}` : "нет эпох с ролью"; } },

  { id: "motion", ph: "C", ic: "🏃", t: "Движение: сначала пробный запуск", time: "≈ 1–2 с на клип", route: "#/stages",
    why: "Для каждого клипа: сколько изменений вне шумовой маски. Так отделяется пустая запись от события.",
    spots: [
      { sel: "#m2scope", tx: "Охват: «только плотные часы» быстрее и берёт самое мусорное. «Все клипы» дольше." },
      { sel: "#m2limit", tx: "<b>Пробный запуск</b>: впишите 100–300. Так вы проверите время и результат, прежде чем отдавать ПК на сутки." },
      { sel: '[data-m2="motion"]', tx: "<b>2. Движение</b>. Прогноз времени показан ниже. Результат пишется после каждого клипа, остановка ничего не теряет." },
    ],
    warn: ["После пробного запуска очистите поле «пробный запуск» и запустите на всё: так будет полная картина."],
    done: (S) => { const E = ((S.st && S.st.epochs) || []).filter((e) => e.needs_analysis); return E.length > 0 && E.every((e) => e.motion.ok > 0 && e.motion.pending_dense === 0); },
    note: (S) => { const E = ((S.st && S.st.epochs) || []).filter((e) => e.needs_analysis); return E.length ? `осталось клипов (плотные часы): ${int(gdSum(E, (e) => e.motion.pending_dense))}` : ""; } },

  { id: "detect", ph: "C", ic: "🎯", t: "Люди и звери (YOLO)", time: "≈ 2–4 с на клип", route: "#/stages",
    why: "Среди «мусорных» клипов ищет людей и зверей, чтобы случайно не удалить нужное.",
    spots: [
      { sel: "#m2box .muted .badge.bad, #m2box [data-m2=detect]", tx: "Если тут красное «нет модели YOLO», положите <b>models/yolov8s.onnx</b> (см. README) и обновите страницу." },
      { sel: '[data-m2="detect"]', tx: "<b>3. Люди и звери (YOLO)</b>. Сначала пробный запуск, как с движением. Всё считается на этом ПК, в облако ничего не уходит." },
    ],
    warn: ["Без этого шага блоки будут помечены «⚠️ не проверено на людей», и одобрение потребует дополнительного подтверждения."],
    done: (S) => { const all = (S.st && S.st.epochs) || [], E = all.filter((e) => e.detect && e.detect.needed); return all.some((e) => e.motion.ok > 0) && E.every((e) => e.detect.pending === 0 && e.detect.done > 0); },
    note: (S) => { const E = ((S.st && S.st.epochs) || []).filter((e) => e.detect && e.detect.needed); return E.length ? `клипов проверено ${int(gdSum(E, (e) => e.detect.done))} из ${int(gdSum(E, (e) => e.detect.gated))}` : ""; } },

  { id: "ai", ph: "C", ic: "🤖", t: "ИИ для спорного (по желанию)", time: "минуты, облако по бюджету", route: "#/stages", opt: 1,
    why: "Детектор сомневается в части клипов (лиса, ёж, ночное пятно). ИИ разбирает их по сетке кадров.",
    spots: [
      { sel: "#aibox .kpis", tx: "Сколько спорных клипов, сколько уже разобрала Ollama и сколько потрачено на облако." },
      { sel: "#ai-limit", tx: "Сначала пробный запуск на небольшом числе клипов." },
      { sel: '[data-m4="start"]', tx: "Запуск. Сначала Ollama на этом ПК (бесплатно), затем облако, только нерешённое и в пределах бюджета." },
    ],
    warn: ["Облако по умолчанию в «сухом прогоне»: сетки и прогноз € есть, ничего не отправляется.", "Эпохи с ролью «детская» в облако не уходят никогда."],
    done: (S) => { const E = (S.ai && S.ai.epochs) || []; const u = gdSum(E, (e) => e.unsure); return !!S.ai && u > 0 && gdSum(E, (e) => e.local_done) >= u; },
    note: (S) => { const E = (S.ai && S.ai.epochs) || []; const u = gdSum(E, (e) => e.unsure); return S.ai ? `спорных ${int(u)}, разобрано локально ${int(gdSum(E, (e) => e.local_done))}` : ""; } },

  { id: "blocks", ph: "C", ic: "🗂️", t: "Собрать блоки мусора", time: "секунды", route: "#/stages",
    why: "Мусорные клипы склеиваются в блоки «день/ночь», от самых тяжёлых. Это ваш список для просмотра.",
    spots: [
      { sel: '[data-m2="blocks"]', tx: "<b>4. Собрать блоки</b>. Можно нажимать повторно после новых этапов анализа." },
      { sel: "#m2built", opt: 1, tx: "Итог: сколько блоков и сколько ГиБ предложено к удалению." },
    ],
    warn: [], done: (S, O) => O.blocks.proposed.blocks > 0 || O.blocks.quarantine.batches > 0 || O.blocks.decisions > 0,
    note: (S, O) => (O.blocks.proposed.blocks ? `предложено: ${int(O.blocks.proposed.blocks)} блоков, ${fb(O.blocks.proposed.bytes)}` : "блоков пока нет") },

  // ---------------- D. Просмотр и удаление
  { id: "review", ph: "D", ic: "👀", t: "Открыть самый тяжёлый блок и решить", time: "≈ 2–5 мин на блок", pages: ["block"],
    route: async () => { const d = await api("/api/blocks?limit=1"); return d.blocks && d.blocks.length ? "#/block/" + d.blocks[0].id : null; },
    need: "Блоков пока нет: сначала соберите их на экране «Этапы».", fallback: "#/stages",
    why: "Глазами проверяете, что в блоке нет ничего нужного. Начните с «подозрительных» клипов.",
    spots: [
      { sel: ".kpis", tx: "Сколько данных уйдёт и сколько клипов со следом движения. Медиана около нуля означает «пустая запись»." },
      { sel: ".redzone", opt: 1, tx: "🔴 <b>Красная зона</b>: детектор нашёл человека или зверя в удаляемой части. Отметьте находки «✂️ оставить»." },
      { sel: "#b-suspects", tx: "<b>Подозрительные клипы</b>: самое сильное движение вне маски. Нажмите ▶ на карточке, чтобы посмотреть сам клип." },
      { sel: "#b-grid", tx: "<b>Сетка кадров</b> равномерно по всему блоку. Пролистайте глазами: если везде пусто, блок можно удалять." },
      { sel: "[data-m2mark]", opt: 1, tx: "<b>✂️ оставить</b>: отметьте клипы, которые жалко, и выберите «Удалить кроме отмеченных»." },
      { sel: ".toolbar.decide", tx: "Решение: <kbd>Y</kbd> удалить блок, <kbd>X</kbd> удалить кроме отмеченных, <kbd>N</kbd> не удалять (нужна причина, она обучает пороги), <kbd>L</kbd> позже." },
    ],
    warn: ["Пока включён «сухой прогон», «Удалить» только проверяет файлы и ничего не двигает.", "Детская: людей в ИК-картинке детектор может не заметить, пролистайте сетку внимательно."],
    done: (S, O) => O.blocks.decisions > 0 || ((S.q && S.q.batches) || []).length > 0,
    note: (S, O) => (O.blocks.decisions ? `решений записано: ${O.blocks.decisions}` : "решений ещё нет") },

  { id: "qdry", ph: "D", ic: "🧪", t: "Проверить результат сухого прогона", time: "1 мин", route: "#/quarantine",
    why: "Видно, что было бы перенесено. На шаре при этом ничего не создаётся.",
    spots: [
      { sel: ".hint.warn, .hint.ok", tx: "Режим сейчас: «сухой прогон» или «боевой»." },
      { sel: "table", opt: 1, tx: "Пакеты. «🧪 сухой прогон» — проверка без перемещения; ошибок быть не должно." },
    ],
    warn: [], done: (S) => gdSeen("qdry") || ((S.se && S.se.cleanup_mode) === "live"), note: () => "" },

  { id: "live", ph: "D", ic: "🔴", t: "Включить боевой режим переноса", time: "1 мин", route: "#/settings",
    why: "До этого ничего не удалялось. Теперь одобренное будет переноситься в карантин на шаре.",
    spots: [
      { sel: "#s-mode", tx: "Выберите «боевой». Это переименование внутри шары, не копирование: быстро и обратимо." },
      { sel: "#s-autopurge", tx: "Автоудаление по сроку лучше оставить <b>выключенным</b>: окончательное удаление будет только вручную." },
      { sel: '[data-act="savesettings"]', tx: "Сохраните." },
    ],
    warn: ["Включайте после того, как список файлов в сухом прогоне оказался верным.", "Снапшоты DSM держат удалённое до ротации: точки удаляете вы в DSM."],
    done: (S) => (S.se && S.se.cleanup_mode) === "live", note: (S) => (S.se ? (S.se.cleanup_mode === "live" ? "боевой режим" : "сухой прогон") : "") },

  { id: "rest", ph: "D", ic: "🗂️", t: "Разобрать остальные блоки", time: "вечер", route: "#/decide",
    why: "Идите сверху вниз: первые блоки дают основную часть освобождённого места.",
    spots: [
      { sel: "#topblocks table", tx: "Список от самых тяжёлых. Клик по строке открывает блок. После решения программа сама ведёт к следующему." },
    ],
    warn: ["Не уверены: «⏭ Позже». Блок вернётся в список."],
    done: (S, O) => O.blocks.proposed.blocks === 0 && (O.blocks.quarantine.batches > 0 || O.blocks.purged.batches > 0),
    note: (S, O) => (O.blocks.proposed.blocks ? `осталось ${int(O.blocks.proposed.blocks)} блоков, ${fb(O.blocks.proposed.bytes)}` : "") },

  { id: "quar", ph: "D", ic: "📦", t: "Карантин: вернуть или удалить окончательно", time: "по сроку", route: "#/quarantine", opt: 1,
    why: "Ошибки исправляются возвратом. Окончательное удаление только после срока и с вводом слова.",
    spots: [
      { sel: ".kpis", tx: "Сколько сейчас в карантине и сколько удалено окончательно." },
      { sel: '[data-m2="qrestore"]', opt: 1, tx: "<b>↩️ Вернуть</b> пакет на прежние места." },
      { sel: '[data-m2="qpurge"]', opt: 1, tx: "<b>🔥 Удалить окончательно</b>: только осознанно, без возврата." },
    ],
    warn: ["Освободит место на шаре только окончательное удаление (после снапшотов DSM)."],
    done: (S, O) => O.blocks.purged.batches > 0, note: () => "" },

  // ---------------- E. Пережатие
  { id: "ctrial", ph: "E", ic: "🔬", t: "Пробное пережатие и прогноз экономии", time: "минуты", route: "#/convert",
    why: "Пережимает несколько клипов на копиях в временной папке ПК и показывает кадры «до/после» и экономию.",
    spots: [
      { sel: "[data-m6sel]", tx: "Отметьте эпохи для пробы." },
      { sel: '[data-m6="ctrial"]', tx: "<b>🔬 Пробное пережатие</b>. На шаре ничего не меняется." },
      { sel: "details[data-cvopen] summary", opt: 1, tx: "Откройте «Пробные пережатия»: сравните кадры <b>до/после</b> и SSIM. Если качество не устраивает, снизьте CRF." },
    ],
    warn: ["Клипы из нерешённых блоков конвертер не берёт: сначала закончите чистку."],
    done: (S) => { const C = (S.cv && S.cv.cameras) || []; return C.some((c) => c.epochs.some((e) => e.trials > 0)); },
    note: (S) => { const C = (S.cv && S.cv.cameras) || []; const n = gdSum(C, (c) => gdSum(c.epochs, (e) => e.trials)); return S.cv ? `пробных пережатий: ${int(n)}` : ""; } },

  { id: "cqual", ph: "E", ic: "🎚️", t: "Выбрать качество и включить эпохи в очередь", time: "≈ 2 мин на эпоху", route: "#/convert", pages: ["convert"],
    why: "CRF: чем больше, тем сильнее сжатие и хуже качество. У каждой эпохи своё.",
    spots: [
      { sel: '.cvq [data-q="enabled"]', tx: "<b>В очереди</b>: только отмеченные эпохи пережимаются." },
      { sel: '.cvq [data-q="crf"]', tx: "<b>CRF</b>: ориентир 28 для старых камер, 34 для маленьких 640×360 вместе с понижением." },
      { sel: '.cvq [data-q="min_saving_pct"]', opt: 1, tx: "Если экономия меньше этого процента, оригинал остаётся." },
      { sel: '[data-m6="qsave"]', tx: "<b>💾 Сохранить качество</b> (запишется и в профиль камеры)." },
      { sel: '.cvq [data-gd="flow"]', opt: 1, tx: "<b>💾➡️</b> сохраняет и подсвечивает следующую эпоху, которую ещё не включили в очередь. <b>⏭</b> откладывает эпоху (например, не хотите пережимать её)." },
    ],
    warn: [], done: (S) => { const C = (S.cv && S.cv.cameras) || []; return C.some((c) => c.epochs.some((e) => e.quality.enabled)); },
    note: (S) => { const C = (S.cv && S.cv.cameras) || []; return S.cv ? `эпох в очереди: ${gdSum(C, (c) => c.enabled)}` : ""; } },

  { id: "cdry", ph: "E", ic: "🧪", t: "Сухой прогон пережатия", time: "≈ 20 клипов на эпоху", route: "#/convert",
    why: "Клип копируется на ПК, пережимается и проверяется, на шаре ничего не меняется.",
    spots: [
      { sel: '[data-m6="cstart"]', tx: "<b>▶ Сухой прогон</b>: до 20 клипов на эпоху. «Весь прогон очереди» рядом, если нужна полная картина." },
      { sel: "#cvlive", opt: 1, tx: "Итог: сколько заменилось бы, без выгоды, битых." },
    ],
    warn: [], done: (S) => !!(S.cvj && S.cvj.rows && S.cvj.rows.length) || ((S.se && S.se.convert_mode) === "live"), note: () => "" },

  { id: "clive", ph: "E", ic: "🔴", t: "Включить боевой режим конвертера", time: "1 мин", route: "#/settings",
    why: "Пережатый файл заменит оригинал; оригинал уйдёт в карантин и его можно вернуть.",
    spots: [
      { sel: "#s-cmode", tx: "Выберите «боевой». Включается <b>только здесь</b>." },
      { sel: "#s-crun", opt: 1, tx: "Можно ограничить работу окном времени, например <b>22:00-07:00</b>, чтобы ПК не мешал днём." },
      { sel: '[data-m6="csetsave"]', tx: "Сохраните настройки конвертера." },
    ],
    warn: ["Делайте только после проб и сухого прогона."],
    done: (S) => (S.se && S.se.convert_mode) === "live", note: (S) => (S.se ? (S.se.convert_mode === "live" ? "боевой режим" : "сухой прогон") : "") },

  { id: "crun", ph: "E", ic: "🎞️", t: "Запустить пережатие", time: "часы–сутки на камеру", route: "#/convert",
    why: "Идёт в фоне с паузой, остановкой и продолжением; журнал по каждому клипу.",
    spots: [
      { sel: '[data-m6="cstart"]', tx: "<b>▶ Запустить пережатие</b>. Прогресс виден вверху на любом экране; доступны ⏸ Пауза и ⏹ Остановить." },
      { sel: "#cvjournal", opt: 1, tx: "Журнал: что заменено, что без выгоды, что битое." },
    ],
    warn: ["Оригиналы лежат в карантине: проверьте воспроизведение, затем окончательное удаление."],
    done: (S) => { const C = (S.cv && S.cv.cameras) || []; return gdSum(C, (c) => c.journal.done) > 0; },
    note: (S) => { const C = (S.cv && S.cv.cameras) || []; return S.cv ? `пережато клипов: ${int(gdSum(C, (c) => c.journal.done))}` : ""; } },

  // ---------------- F. Раз в месяц
  { id: "monthly", ph: "F", ic: "📅", t: "Запускать «Раз в месяц»", time: "≈ 10 мин вашего времени", route: "#/monthly",
    why: "Только новые клипы: индекс, анализ, блоки. Старое не пересчитывается.",
    spots: [
      { sel: ".kpis", tx: "План на месяц: новых клипов, время, сколько освободится." },
      { sel: '[data-m6="mstart"]', tx: "<b>📅 Запустить «Раз в месяц»</b>. Потом откройте блоки (шаг «Разобрать блоки») и пережмите новое." },
    ],
    warn: ["Если кадры новых дней сильно другие, камера пропускается с пометкой «возможно, новая эпоха»."],
    done: (S) => { const l = S.mn && S.mn.last; return !!(l && l.finished && Date.now() / 1000 - l.finished < 35 * 86400); },
    note: (S) => { const l = S.mn && S.mn.last; return l && l.finished ? `последний прогон ${ftime(l.finished)}` : "ещё не запускался"; } },

  { id: "learn", ph: "F", ic: "🧠", t: "Обучение на ваших решениях", time: "по желанию", route: "#/learn", opt: 1,
    why: "Ваши решения подстраивают пороги: где методика ошибалась, какие правки предлагаются.",
    spots: [{ sel: "h2", tx: "Здесь точность методики, разбор ошибок и предложения с прогнозом. Любую правку можно откатить." }],
    warn: [], done: () => gdSeen("learn"), note: () => "" },
];

// ---------------------------------------------------------------- state
// `only`: refresh just these parts of the cached state (the slow ones, like the converter overview, are left alone)
async function gdLoad(force, only) {
  const g = (p) => api(p).catch(() => null);
  if (only && GD.S) {
    const URL = { st: "/api/stage/overview", ep: "/api/epochs", ai: "/api/ai/overview", cv: "/api/convert/overview", mn: "/api/monthly/state", se: "/api/settings", q: "/api/quarantine", td: "/api/epochs/todo" };
    await Promise.all(only.map(async (k) => { GD.S[k] = await g(URL[k]); }));
    GD.at = Date.now();
    return GD.S;
  }
  if (!force && GD.S && Date.now() - GD.at < 20000) return GD.S;
  const [st, ep, ai, cv, mn, se, q, cvj, td] = await Promise.all([g("/api/stage/overview"), g("/api/epochs"), g("/api/ai/overview"), g("/api/convert/overview"), g("/api/monthly/state"), g("/api/settings"), g("/api/quarantine"), g("/api/convert/journal?limit=1&state=dry"), g("/api/epochs/todo")]);
  GD.S = { st, ep, ai, cv, mn, se, q, cvj, td };
  GD.at = Date.now();
  return GD.S;
}

// ---------------------------------------------------------------- "Пропустить": deferred steps and items
// Stored in the browser (localStorage). Key: "s:<step>" for a whole step, "e:<epoch id>", "b:<camera>", "q:<epoch id>" for one item.
const gdSkipsGet = () => { try { const m = JSON.parse(localStorage.getItem("gd_skips") || "{}"); return m && typeof m === "object" ? m : {}; } catch (e) { return {}; } };
const gdSkipsPut = (m) => { try { localStorage.setItem("gd_skips", JSON.stringify(m)); } catch (e) { /* storage may be blocked */ } };
function gdSkipAdd(key, info) { const m = gdSkipsGet(); m[key] = { ...info, at: Date.now() }; gdSkipsPut(m); }
function gdSkipDel(key) { const m = gdSkipsGet(); delete m[key]; gdSkipsPut(m); }

// Steps that are a list of places to visit (every camera, every epoch). `null` = data not loaded yet.
const GD_ITEMS = {
  bounds: (S) => (S.ep ? S.ep.cameras.filter((c) => c.frames_ok > 0 && c.epochs > 1).map((c) => ({ key: "b:" + c.name, label: `${c.name}: границы эпох`, hash: "#/epochs/" + encodeURIComponent(c.name), pending: c.confirmed < c.epochs - 1 })) : null),
  roles: (S) => {
    if (!S.ep || !S.td) return null;
    const ok = new Set(S.ep.cameras.filter((c) => c.frames_ok > 0).map((c) => c.name));
    return S.td.epochs.filter((e) => ok.has(e.camera)).map((e) => ({ key: "e:" + e.id, label: `${e.camera}: ${e.name || "эпоха " + (e.idx + 1)} (с ${fday(e.start)})`, hash: "#/epoch/" + e.id, pending: !e.role }));
  },
  zones: (S) => {
    if (!S.ep || !S.td) return null;
    const ok = new Set(S.ep.cameras.filter((c) => c.frames_ok > 0).map((c) => c.name));
    return S.td.epochs.filter((e) => ok.has(e.camera) && GD_ZONE_ROLES.includes(e.role) && e.bytes >= GD_ZONE_MIN_BYTES)
      .map((e) => ({ key: "z:" + e.id, label: `${e.camera}: ${e.name || "эпоха " + (e.idx + 1)}, зоны (с ${fday(e.start)})`, hash: "#/epoch/" + e.id, focus: "#zbox", pending: !e.zones }));
  },
  cqual: (S) => (S.cv ? S.cv.cameras.flatMap((c) => c.epochs.map((e) => ({ key: "q:" + e.id, label: `${c.name}: качество «${e.name || "эпоха " + fday(e.start)}»`, hash: "#/convert", focus: `.cvq[data-ep="${e.id}"]`, pending: !e.quality.enabled }))) : null),
};

function gdCompute(S) {
  const O = OV, skips = gdSkipsGet();
  let changed = false;
  const steps = GD_STEPS.map((s) => {
    let done = false, note = "", items = null;
    try { done = !!s.done(S, O); note = s.note(S, O) || ""; } catch (e) { /* state not loaded: treat as not done */ }
    try { items = GD_ITEMS[s.id] ? GD_ITEMS[s.id](S) : null; } catch (e) { items = null; }
    let pend = [], live = [];
    if (items) {
      const open = new Set(items.filter((i) => i.pending).map((i) => i.key));
      // an item that is filled in (or gone) no longer needs its deferral
      for (const k of Object.keys(skips)) if (skips[k].kind === "item" && skips[k].step === s.id && !open.has(k)) { delete skips[k]; changed = true; }
      pend = items.filter((i) => i.pending);
      live = pend.filter((i) => !skips[i.key]);
    }
    if (done && skips["s:" + s.id]) { delete skips["s:" + s.id]; changed = true; }
    const deferred = !done && (!!skips["s:" + s.id] || (!!items && pend.length > 0 && live.length === 0));
    return { ...s, isDone: done, noteText: note, items, pend, live, deferred, skippedN: pend.length - live.length };
  });
  if (changed) gdSkipsPut(skips);
  const need = steps.filter((s) => !s.opt), cur = need.find((s) => !s.isDone && !s.deferred) || null;
  const phases = GD_PHASES.map((p) => {
    const mine = steps.filter((s) => s.ph === p.id), req = mine.filter((s) => !s.opt);
    return { ...p, steps: mine, doneN: req.filter((s) => s.isDone).length, total: req.length, current: !!cur && cur.ph === p.id };
  });
  const deferred = Object.entries(skips).map(([key, v]) => ({ key, ...v })).sort((a, b) => a.at - b.at);
  return { steps, cur, phases, doneN: need.filter((s) => s.isDone).length, total: need.length, skipN: need.filter((s) => !s.isDone && s.deferred).length, deferred };
}

// ---------------------------------------------------------------- walking the route: "Дальше" / "Пропустить"
const gdStepPages = (s) => s.pages || (typeof s.route === "string" ? [gdPage(s.route)] : []);

// where a step wants us: its first open (not deferred) item, else its screen
async function gdStepTarget(step, S) {
  const it = (step.live && step.live[0]) || (step.pend && step.pend[0]);
  if (it) return { hash: it.hash, focus: it.focus || null };
  const h = typeof step.route === "function" ? await step.route(S) : step.route;
  return h ? { hash: h, focus: null } : null;
}

// which step and item the current screen (or the pressed button) belongs to
function gdCtx(G, btn) {
  const R = currentRoute(), byId = (id) => G.steps.find((s) => s.id === id) || null;
  if (btn && btn.dataset.step) return { step: byId(btn.dataset.step), key: btn.dataset.key || null };
  if (R.page === "epoch") {
    // an epoch without a role belongs to the roles walk; one with a role but without zones, to the zones walk
    const id = R.arg.split("/")[0], rs = byId("roles"), zs = byId("zones");
    const r = rs && rs.items && rs.items.find((x) => x.key === "e:" + id), z = zs && zs.items && zs.items.find((x) => x.key === "z:" + id);
    if (!(r && r.pending) && z && z.pending) return { step: zs, key: "z:" + id };
    return { step: rs, key: "e:" + id };
  }
  if (R.page === "epochs" && R.arg) return { step: byId("bounds"), key: "b:" + R.arg };
  const cur = G.cur;
  return { step: cur && gdStepPages(cur).includes(R.page) ? cur : null, key: null };
}

// the next place after the context: open items of the same step (cyclic), then the next unfinished step
async function gdNext(S, G, ctx) {
  const { step, key } = ctx, skips = gdSkipsGet();
  if (step && step.items && step.items.length) {
    const it = step.items, n = it.length, i0 = key ? it.findIndex((x) => x.key === key) : -1;
    for (let k = 1; k <= n; k++) {
      const x = it[(i0 + k + n) % n];
      if (x.key !== key && x.pending && !skips[x.key]) return { hash: x.hash, focus: x.focus || null, label: x.label, kind: "item", left: step.live.filter((y) => y.key !== key && y.key !== x.key).length };
    }
  }
  const si = step ? G.steps.indexOf(step) : -1;
  const cand = G.steps.filter((s) => !s.opt && !s.isDone && !s.deferred && (!step || s.id !== step.id));
  for (const s of [...cand.filter((s) => G.steps.indexOf(s) > si), ...cand.filter((s) => G.steps.indexOf(s) <= si)]) {
    const tg = await gdStepTarget(s, S);
    if (tg) return { ...tg, label: `${s.ic} ${s.t}`, kind: "step", step: s };
  }
  return null;
}

function gdNavigate(tg) {
  GD.focus = tg.focus || null;
  GD.tries = 0;
  GD.top = !tg.focus;
  if (location.hash !== tg.hash) location.hash = tg.hash;
  else gdApplyFocus();
}

function gdApplyFocus() {
  if (GD.top) { GD.top = false; window.scrollTo(0, 0); }
  if (!GD.focus) return;
  const el = document.querySelector(GD.focus);
  if (!el) { // the screen may still be loading (an epoch screen fetches its data first): look again for a few seconds
    if ((GD.tries = (GD.tries || 0) + 1) <= 16) setTimeout(gdApplyFocus, 250);
    return;
  }
  GD.focus = null;
  const card = el.closest(".epcard") || el;
  card.scrollIntoView({ block: "center", behavior: "smooth" });
  card.classList.add("gd-flash");
  setTimeout(() => card.classList.remove("gd-flash"), 2600);
}

// what each "💾 Сохранить и дальше" saves first (true = saved, false = stay here)
const GD_SAVERS = {
  epoch: () => saveEpoch(false),
  settings: () => saveSettings(),
  ai: async () => { await aiSave(); return true; },
  cvset: () => cvSettingsSave(),
  cvq: (b) => cvQualitySave(Number(b.dataset.id)),
};

let gdBusy = false;
async function gdFlow(b, skip) {
  if (gdBusy) return;
  gdBusy = true;
  document.body.classList.add("gd-busy");
  try {
    const route = currentRoute();
    if (skip && route.page === "epoch" && EP && EP.dirty && !confirm("Несохранённые правки этой эпохи пропадут. Всё равно пропустить?")) return;
    // on an epoch screen the walk (roles or zones) is decided by what was missing BEFORE saving: giving the epoch a role must not switch the walk
    const pre = route.page === "epoch" && GD.S ? gdCtx(gdCompute(GD.S), b) : null;
    if (!skip && b.dataset.save) {
      let ok = false;
      try { ok = (await GD_SAVERS[b.dataset.save](b)) !== false; } catch (err) { alert(err.message); }
      if (!ok) return;
    }
    const S = await gdLoad(true, ["ep", "td", "se"]);
    if (route.page === "convert" && typeof CV !== "undefined" && CV) S.cv = CV; // the converter screen has just reloaded it
    let G = gdCompute(S);
    const ctx = pre && pre.step ? { step: G.steps.find((s) => s.id === pre.step.id) || null, key: pre.key } : gdCtx(G, b), item = ctx.key && ctx.step && ctx.step.items ? ctx.step.items.find((x) => x.key === ctx.key) : null;
    if (skip) {
      if (!ctx.step) { toast("ℹ️ Здесь нечего пропускать: этот экран сейчас не нужен текущему шагу маршрута."); return; }
      if (ctx.key && item) gdSkipAdd(ctx.key, { kind: "item", step: ctx.step.id, t: item.label, hash: item.hash, focus: item.focus || null });
      else gdSkipAdd("s:" + ctx.step.id, { kind: "step", step: ctx.step.id, t: `${ctx.step.ic} ${ctx.step.t}` });
      G = gdCompute(S);
    } else if (!ctx.key && ctx.step && !ctx.step.isDone) {
      toast(`ℹ️ Сохранено. Шаг «${ctx.step.t}» ещё не выполнен: сделайте его или нажмите «⏭ Пропустить».`);
      return;
    }
    const tg = await gdNext(S, G, ctx), left = G.deferred.length;
    const stillOpen = !skip && item && item.pending ? ` Эта запись осталась незаполненной: она вернётся позже (или «⏭ Пропустить»).` : "";
    if (!tg) {
      toast(`🏁 ${left ? `Основной путь пройден, но отложено: ${left}. Они в 🧭 Гиде.` : "Основной путь пройден."}${stillOpen}`);
      GD.top = true; location.hash = "#/guide";
      return;
    }
    toast(`${skip ? "⏭ Отложено. " : "✅ "}${tg.kind === "item" ? `Дальше: ${tg.label}${tg.left ? ` (ещё ${tg.left} после неё)` : ""}.` : `Здесь всё. Следующий этап: ${tg.label}.`}${stillOpen}`);
    gdNavigate(tg);
  } finally { gdBusy = false; document.body.classList.remove("gd-busy"); }
}

// "дальше: …" preview next to the buttons
async function gdHints() {
  const els = document.querySelectorAll("[data-gdhint]");
  if (!els.length || !GD.S) return;
  const G = gdCompute(GD.S);
  for (const el of els) {
    let t = "";
    try {
      const ctx = gdCtx(G, el), nx = await gdNext(GD.S, G, ctx);
      t = nx ? (nx.kind === "item" ? `➡️ дальше: ${nx.label}${nx.left ? ` · ещё ${nx.left}` : ""}` : `➡️ дальше: этап ${nx.label}`) : "🏁 дальше: основной путь пройден";
    } catch (e) { t = ""; }
    el.textContent = t;
  }
}

async function gdRefresh() { if (gdBusy) return; try { await gdLoad(true, ["ep", "td", "se"]); gdCoachUpdate(); gdHints(); } catch (e) { /* guide is optional */ } }

/** Buttons for a save bar: save and go to the next open place; defer this one. o = {save, step, key, id, primary, label} */
function gdFlowBtns(o) {
  const at = (o.step ? ` data-step="${o.step}"` : "") + (o.key ? ` data-key="${esc(o.key)}"` : "") + (o.id != null ? ` data-id="${o.id}"` : "");
  return `<button class="${o.primary ? "primary" : ""}" data-gd="flow" ${o.save ? `data-save="${o.save}"` : ""}${at} title="${o.save ? "Сохранить и открыть следующее незаполненное место маршрута" : "Открыть следующее незаполненное место маршрута"}">${o.label || "💾 Сохранить и дальше →"}</button><button data-gd="skip"${at} title="Не заполнять сейчас: отложить и перейти дальше. Список отложенного в 🧭 Гиде.">${o.skipLabel || "⏭ Пропустить"}</button>`;
}

// ---------------------------------------------------------------- guide page
async function pGuide() {
  view.innerHTML = `<h2>🧭 Гид по шагам</h2><p class="muted">Читаю состояние программы…</p>`;
  const S = await gdLoad(true), G = gdCompute(S);
  const cur = G.cur;
  const pct100 = G.total ? Math.round((100 * G.doneN) / G.total) : 0;
  const stepHtml = (s) => {
    const isCur = cur && cur.id === s.id;
    return `<li class="gd-step ${s.isDone ? "done" : ""} ${isCur ? "cur" : ""}" id="gd-s-${s.id}">
      <div class="gd-si">${s.isDone ? "✅" : s.deferred ? "⏭" : isCur ? "👉" : s.opt ? "➕" : "⏳"}</div>
      <div class="gd-sb">
        <div><b>${s.ic} ${s.t}</b> ${s.opt ? '<span class="badge">по желанию</span>' : ""} ${s.deferred ? '<span class="badge warn">⏭ отложено</span>' : ""} <span class="badge" title="Оценка времени">⏱ ${s.time}</span>${s.noteText ? ` <span class="muted">· ${esc(s.noteText)}</span>` : ""}${s.items && !s.isDone && s.pend.length ? ` <span class="muted">· ещё не заполнено: ${s.live.length}${s.skippedN ? `, отложено: ${s.skippedN}` : ""}</span>` : ""}</div>
        <div class="muted">${s.why}</div>
        ${s.warn && s.warn.length ? `<ul class="gd-w">${s.warn.map((w) => `<li>⚠️ ${w}</li>`).join("")}</ul>` : ""}
        <div class="toolbar"><button class="${isCur ? "primary" : ""}" data-gd="show" data-id="${s.id}">👉 Показать на экране</button>${s.isDone || s.opt ? "" : s.deferred ? (gdSkipsGet()["s:" + s.id] ? `<button data-gd="unskip" data-key="s:${s.id}">↩️ Вернуть в маршрут</button>` : "") : `<button data-gd="skipstep" data-id="${s.id}" title="Не делать этот шаг сейчас: он уйдёт в «Отложенное», маршрут пойдёт дальше">⏭ Отложить шаг</button>`}</div>
      </div></li>`;
  };
  const deferHtml = G.deferred.length ? `<div class="hint warn gd-defer" id="gd-defer"><b>⏭ Отложено (${G.deferred.length})</b> <span class="muted">— то, что вы пропустили кнопкой «Пропустить». Это не мешает идти дальше; вернитесь, когда будет время.</span>
      <ul class="gd-dl">${G.deferred.map((d) => `<li><span>${d.kind === "step" ? "📌 шаг" : d.key[0] === "b" ? "📍 камера" : d.key[0] === "q" ? "🎚️ качество" : "🎭 эпоха"}</span> <b>${esc(d.t)}</b>
        ${d.kind === "step" ? `<button data-gd="show" data-id="${esc(d.step)}">Открыть</button>` : `<button data-gd="goto" data-key="${esc(d.key)}">Открыть</button>`}
        <button data-gd="unskip" data-key="${esc(d.key)}">↩️ Вернуть в маршрут</button></li>`).join("")}</ul>
      <div class="toolbar"><button data-gd="unskipall">↩️ Вернуть всё в маршрут</button></div></div>` : "";
  view.innerHTML = `
    <h2>🧭 Гид: от шары до чистого и сжатого архива</h2>
    <p class="sub">Три цели: <b>1)</b> найти мусор, <b>2)</b> посмотреть глазами и удалить одобренное, <b>3)</b> пережать остальное в H.265. Дальше раз в месяц повторять на новых клипах.</p>
    <div class="gdmap">${G.phases.map((p, i) => `${i ? '<span class="gd-arr">➜</span>' : ""}<a class="gd-node ${p.current ? "cur" : ""} ${p.doneN === p.total && p.total ? "done" : ""}" href="#/guide" data-gd="phase" data-id="${p.id}" title="${esc(p.goal)}">
      <i class="gd-ring" style="--p:${p.total ? (100 * p.doneN) / p.total : 0}"><b>${p.ic}</b></i><span>${p.name}</span><small>${p.doneN}/${p.total}</small></a>`).join("")}</div>
    ${cur ? `<div class="gd-next"><div><span class="muted">Сейчас по порядку (${G.doneN + 1} из ${G.total}):</span><br><b style="font-size:1.2rem">${cur.ic} ${cur.t}</b><br><span class="muted">${cur.why}</span>${cur.noteText ? `<br><small class="muted">${esc(cur.noteText)}</small>` : ""}</div>
      <button class="primary" data-gd="show" data-id="${cur.id}">👉 Показать, куда нажимать</button></div>`
      : `<div class="hint ok">🏁 Основной путь пройден (${G.doneN} из ${G.total})${G.skipN || G.deferred.length ? `, кроме отложенного (${G.deferred.length}): список ниже` : ""}. Дальше: «📅 Раз в месяц» на новых клипах.</div>`}
    ${deferHtml}
    <div class="meter" style="height:10px"><i style="width:${pct100}%"></i></div><p class="muted">Выполнено ${G.doneN} из ${G.total} обязательных шагов (${pct100} %)${G.skipN ? `, отложено шагов: ${G.skipN}` : ""}. Шаги отмечаются сами по состоянию программы.</p>
    <div class="hint warn"><b>🚦 Что нельзя пропустить</b><ul class="gd-w">
      <li>🔒 Пока включён «сухой прогон» (по умолчанию), на шаре <b>ничего</b> не создаётся и не двигается. Боевой режим включаете только вы, в ⚙️ Настройках.</li>
      <li>📍 <b>Эпоха без роли не анализируется.</b> Без разметки эпох чистка не начнётся.</li>
      <li>🧪 Любой тяжёлый этап сначала запускайте <b>пробным</b> (100–300 клипов): так видно время и результат.</li>
      <li>👀 Блок с красной зоной (🔴) содержит людей или зверей: отметьте их «✂️ оставить».</li>
      <li>📦 Удалённое уходит в карантин с возвратом; окончательное удаление: только по сроку или с вводом слова. Снапшоты DSM держат файлы до ротации.</li>
      <li>🧸 Детская: кадры никогда не уходят в облако; людей в ИК-картинке смотрите глазами.</li>
    </ul></div>
    ${G.phases.map((p) => `<details class="gd-phase" id="gd-ph-${p.id}" ${p.current || (!cur && p.id === "F") ? "open" : ""}>
      <summary><span class="gd-pi">${p.ic}</span> <b>${p.id}. ${p.name}</b> <span class="muted">· ${p.doneN}/${p.total} · ⏱ ${p.time}</span><br><small class="muted">${p.goal}</small></summary>
      <ol class="gd-steps">${p.steps.map(stepHtml).join("")}</ol></details>`).join("")}
    <div class="toolbar"><button data-act="guidedone">Понятно, больше не показывать при запуске</button>
      <button data-gd="resetseen">↺ Сбросить отметки «просмотрено»</button></div>`;
  gdCoachUpdate();
}

// ---------------------------------------------------------------- spotlight
function gdEnsureLayer() {
  if ($("#gdring")) return;
  const ring = document.createElement("div"); ring.id = "gdring"; ring.className = "gd-ringbox";
  const b = document.createElement("div"); b.id = "gdbubble"; b.className = "gd-bubble";
  document.body.append(ring, b);
}

function gdSpotStop() {
  cancelAnimationFrame(GD.raf);
  GD.spot = null;
  const r = $("#gdring"), b = $("#gdbubble");
  if (r) r.remove();
  if (b) b.remove();
  gdCoachUpdate();
}

async function gdShow(id) {
  const S = await gdLoad(false), step = gdCompute(S).steps.find((s) => s.id === id);
  if (!step) return;
  gdSpotStop();
  let tg = null;
  try { tg = await gdStepTarget(step, S); } catch (e) { tg = null; }
  if (!tg) { toast("ℹ️ " + (step.need || "Пока нечего показывать на этом шаге.")); location.hash = step.fallback || "#/stages"; return; }
  const hash = tg.hash;
  if (step.id === "overview" || step.id === "qdry" || step.id === "learn") gdMark(step.id);
  GD.spot = { step, i: 0, page: gdPage(hash), t0: performance.now(), cur: null, key: "" };
  gdEnsureLayer();
  gdCoachUpdate();
  GD.focus = tg.focus || null;
  if (location.hash !== hash) location.hash = hash;
  GD.raf = requestAnimationFrame(gdLoop);
}

function gdSpotMove(d) {
  const sp = GD.spot;
  if (!sp) return;
  const n = sp.i + d;
  if (n < 0) return;
  if (n >= sp.step.spots.length) {
    const G = gdCompute(GD.S || {}), nxt = G.steps[G.steps.findIndex((s) => s.id === sp.step.id) + 1];
    gdSpotStop();
    toast("✅ Показал." + (nxt ? ` Дальше по маршруту: «${nxt.t}» (🧭 Гид).` : ""));
    return;
  }
  sp.i = n; sp.cur = null; sp.t0 = performance.now(); sp.key = "";
  cancelAnimationFrame(GD.raf);
  GD.raf = requestAnimationFrame(gdLoop);
}

function gdBubbleHtml(sp, missing) {
  const st = sp.step, spot = st.spots[sp.i], last = sp.i === st.spots.length - 1;
  return `<div class="gd-h"><b>${st.ic} ${st.t}</b><span>${sp.i + 1}/${st.spots.length}</span></div>
    <div class="gd-t">${spot.tx}${missing ? `<br><span class="muted">Этого элемента сейчас нет на экране: он появится после предыдущих шагов (или данные ещё не загружены).</span>` : ""}</div>
    ${sp.i === 0 && st.warn && st.warn.length ? `<ul class="gd-w">${st.warn.map((w) => `<li>⚠️ ${w}</li>`).join("")}</ul>` : ""}
    <div class="gd-b"><button data-gd="prev" ${sp.i ? "" : "disabled"}>←</button><button class="primary" data-gd="next">${last ? "✓ Понятно" : "Дальше →"}</button><button data-gd="stop">Закрыть</button></div>`;
}

function gdLoop() {
  const sp = GD.spot;
  if (!sp) return;
  const ring = $("#gdring"), bub = $("#gdbubble");
  if (!ring || !bub) return;
  const spot = sp.step.spots[sp.i], now = performance.now();
  let el = null;
  if (currentRoute().page === sp.page) {
    for (const q of spot.sel.split(",")) { const c = document.querySelector(q.trim()); if (c && c.getClientRects().length) { el = c; break; } }
  }
  const missing = !el && now - sp.t0 > (spot.opt ? 1500 : 8000);
  if (!el && missing && spot.opt) { gdSpotMove(1); return; }
  const key = sp.i + (missing ? "m" : "");
  if (key !== sp.key) { sp.key = key; bub.innerHTML = gdBubbleHtml(sp, missing); }
  if (el) {
    if (el !== sp.cur) { sp.cur = el; el.scrollIntoView({ block: "center", behavior: "smooth" }); }
    const r = el.getBoundingClientRect(), pad = 6;
    ring.style.display = "block";
    ring.style.left = r.left - pad + "px"; ring.style.top = r.top - pad + "px"; ring.style.width = r.width + 2 * pad + "px"; ring.style.height = r.height + 2 * pad + "px";
    const bw = bub.offsetWidth, bh = bub.offsetHeight, W = innerWidth, H = innerHeight;
    let top, left = Math.max(12, Math.min(r.left, W - bw - 12));
    if (H - r.bottom >= bh + 18) top = r.bottom + 12;
    else if (r.top >= bh + 18) top = r.top - bh - 12;
    else { top = H - bh - 16; left = r.left + r.width / 2 > W / 2 ? 12 : W - bw - 12; }
    bub.style.top = Math.max(8, top) + "px"; bub.style.left = left + "px"; bub.style.bottom = "auto";
  } else {
    sp.cur = null; ring.style.display = "none";
    bub.style.left = Math.max(12, (innerWidth - bub.offsetWidth) / 2) + "px"; bub.style.top = Math.max(12, innerHeight / 2 - bub.offsetHeight / 2) + "px";
  }
  GD.raf = requestAnimationFrame(gdLoop);
}

// ---------------------------------------------------------------- coach (floating "next step")
function gdCoachUpdate() {
  let box = $("#gdcoach");
  const page = currentRoute().page;
  const G = GD.S ? gdCompute(GD.S) : null;
  const nav = $("#gdnav");
  if (nav) { nav.textContent = G ? `${G.doneN}/${G.total}${G.deferred.length ? ` ⏭${G.deferred.length}` : ""}` : ""; nav.title = G && G.deferred.length ? `Отложено: ${G.deferred.length}` : ""; }
  if (!G || page === "guide" || page === "overview" || page === "cameras" || page === "confirm" || page === "bridge" || GD.spot) { if (box) box.remove(); return; }
  if (!box) { box = document.createElement("div"); box.id = "gdcoach"; document.body.append(box); }
  const cur = G.cur;
  // in «Просто» the hint is a small button: the same step is already on the Home screen
  if (GD.min || (document.documentElement.classList.contains("simple") && !GD.openNow)) {
    box.className = "gd-coach min";
    box.innerHTML = `<button data-gd="coachopen" title="Развернуть подсказку">🧭 ${cur ? `шаг ${G.doneN + 1}/${G.total}` : "🏁 готово"}</button>`;
    return;
  }
  box.className = "gd-coach";
  const defer = G.deferred.length ? `<small class="muted">⏭ Отложено: <a href="#/guide">${G.deferred.length}</a> (список в гиде)</small>` : "";
  box.innerHTML = cur
    ? `<div class="gd-ch"><b>🧭 Шаг ${G.doneN + 1} из ${G.total}</b><button data-gd="coachmin" title="Свернуть">—</button></div>
       <div><b>${cur.ic} ${cur.t}</b><br><small class="muted">${cur.why}</small>${cur.noteText ? `<br><small class="muted">${esc(cur.noteText)}</small>` : ""}</div>
       <div class="meter"><i style="width:${(100 * G.doneN) / G.total}%"></i></div>
       <div class="gd-b"><button class="primary" data-gd="show" data-id="${cur.id}">👉 Показать</button><button data-gd="skipstep" data-id="${cur.id}" title="Отложить весь этот шаг и перейти к следующему. Вернуть можно в гиде.">⏭ Пропустить</button><a class="btn" href="#/guide">🧭 Маршрут</a></div>${defer}`
    : `<div class="gd-ch"><b>🏁 Основной путь пройден</b><button data-gd="coachmin" title="Свернуть">—</button></div><div><small class="muted">Дальше раз в месяц: «📅 Раз в месяц».</small></div><div class="gd-b"><a class="btn" href="#/monthly">📅 Открыть</a><a class="btn" href="#/guide">🧭 Маршрут</a></div>${defer}`;
}

// called by app.js after every render()
async function gdAfterRender() {
  gdApplyFocus();
  try { await gdLoad(false); gdCoachUpdate(); gdHints(); gdApplyFocus(); } catch (e) { /* guide is optional */ }
}

// ---------------------------------------------------------------- events
document.addEventListener("click", async (e) => {
  const b = e.target.closest("[data-gd]");
  if (!b) return;
  e.preventDefault();
  switch (b.dataset.gd) {
    case "show": await gdShow(b.dataset.id); break;
    case "flow": await gdFlow(b, false); break;
    case "skip": await gdFlow(b, true); break;
    case "skipstep": {
      const st = GD_STEPS.find((s) => s.id === b.dataset.id);
      if (!st) break;
      gdSkipAdd("s:" + st.id, { kind: "step", step: st.id, t: `${st.ic} ${st.t}` });
      toast(`⏭ Шаг «${st.t}» отложен. Вернуть: 🧭 Гид → «Отложенное».`);
      if (currentRoute().page === "guide") await pGuide(); else gdCoachUpdate();
      break;
    }
    case "unskip": case "unskipall": {
      if (b.dataset.gd === "unskipall") gdSkipsPut({}); else gdSkipDel(b.dataset.key);
      toast("↩️ Вернул в маршрут");
      if (currentRoute().page === "guide") await pGuide(); else gdCoachUpdate();
      break;
    }
    case "goto": { const d = gdSkipsGet()[b.dataset.key]; if (d && d.hash) gdNavigate({ hash: d.hash, focus: d.focus || null }); break; }
    case "next": gdSpotMove(1); break;
    case "prev": gdSpotMove(-1); break;
    case "stop": gdSpotStop(); break;
    case "coachmin": GD.min = true; GD.openNow = false; try { localStorage.setItem("gd_coach_min", "1"); } catch (x) { /* ignore */ } gdCoachUpdate(); break;
    case "coachopen": GD.min = false; GD.openNow = true; try { localStorage.setItem("gd_coach_min", "0"); } catch (x) { /* ignore */ } gdCoachUpdate(); break;
    case "phase": { const d = document.getElementById("gd-ph-" + b.dataset.id); if (d) { d.open = true; d.scrollIntoView({ behavior: "smooth", block: "start" }); } break; }
    case "resetseen": ["overview", "qdry", "learn"].forEach((k) => { try { localStorage.removeItem("gd_" + k); } catch (x) { /* ignore */ } }); await pGuide(); break;
  }
}, true);

document.addEventListener("keydown", (e) => {
  if (!GD.spot || e.target.closest("input, textarea, select")) return;
  if (e.key === "Escape") gdSpotStop();
  else if (e.key === "ArrowRight") gdSpotMove(1);
  else if (e.key === "ArrowLeft") gdSpotMove(-1);
});

// leaving the screen of the spotlight closes it (the page of the step was already entered via gdShow)
window.addEventListener("hashchange", () => {
  const sp = GD.spot;
  if (sp && currentRoute().page !== sp.page && performance.now() - sp.t0 > 1500) gdSpotStop();
});
