//! camclean — cleanup and H.265 re-encode of a camera archive. See docs/design.md.

mod ai;
mod ai_api;
mod ai_status;
mod ailog;
mod ailog_api;
mod alarm;
mod analysis;
mod applybatch;
mod applybatch_api;
mod backup;
mod backup_api;
mod blocks;
mod boundaries;
mod config;
mod convert;
mod convert_api;
mod db;
mod detect;
mod empty_api;
mod emptygate;
mod epochs;
mod epochs_api;
mod escalate;
mod events_api;
mod exchange;
mod exchange_api;
mod findings;
mod grid;
mod indexer;
mod learn;
mod learn_api;
mod method;
mod monthly;
mod monthly_api;
mod motion;
mod mp4fix;
mod pathway;
mod pic;
mod profiles;
mod providers;
mod quarantine;
mod resume;
mod review;
mod review_api;
mod scene;
mod shift;
mod stage;
mod stage_api;
mod sys;
mod timeparse;
mod web;
mod yolo;
mod zones_api;
mod zonescout;
mod zonesuggest;

use std::env;
use std::process::ExitCode;
use std::sync::Arc;

/// (command, status, description). Status: true = implemented.
const STAGES: &[(&str, bool, &str)] = &[
    ("serve", true, "👀 Интерфейс в браузере (по умолчанию)"),
    ("index", true, "📂 Индекс: листинг шары, время каждого клипа (без интерфейса)"),
    ("epochs", true, "📍 Эпохи: где и как стояла камера в каждый период"),
    ("profile", true, "🎚️ Профиль: шумовые маски и яркость по эпохам (только эпохи с ролью)"),
    ("motion", true, "🏃 Движение: motion по клипам [dense|all] [limit]"),
    ("blocks", true, "🗂️ Блоки: мусор склеен в куски, от самых тяжёлых"),
    ("detect", true, "🔍 Люди и звери (YOLO) на клипах с движением [limit]"),
    ("escalate", true, "🤖 Спорное в ИИ: Ollama, затем облако по бюджету [limit]"),
    ("apply", true, "🗑️ Карантин: перенос одобренного — только в интерфейсе"),
    ("learn", true, "🧠 Обучение: сводка точности по эпохам (JSON); правки методики — в интерфейсе"),
    ("convert", true, "🎞️ Пережатие оставшегося в H.265 [--trial] [--limit N]; боевой режим — только в настройках"),
    ("monthly", true, "📅 Раз в месяц: новые клипы по цепочке [--plan] [--cloud]"),
    ("backup", true, "💾 Копия всего, что введено руками (настройки, эпохи, зоны, вердикты)"),
    ("shift-bench", true, "📐 Мерка сдвига: сверка с эталоном (локально): <камера> [эталон.json]"),
    ("restore", true, "↩️ Восстановление из копии: <файл> — показать, что изменится; <файл> --apply — выполнить"),
];

fn help() {
    println!("🧹 camclean {} — чистка и пережатие архива камер\n", env!("CARGO_PKG_VERSION"));
    println!("Запуск без команды открывает интерфейс в браузере.\n");
    for (cmd, done, text) in STAGES {
        println!("  {} {cmd:<8} {text}", if *done { "✅" } else { "⏳" });
    }
    println!("\nНастройки: camclean.toml (шаблон: config/camclean.example.toml). План: docs/design.md");
}

fn load_config() -> Result<(config::Config, std::path::PathBuf), String> {
    let path = web::default_cfg_path();
    Ok((config::Config::load(&path)?, path))
}

fn main() -> ExitCode {
    sys::lower_priority();
    let cmd = env::args().nth(1).unwrap_or_else(|| "serve".into());
    match cmd.as_str() {
        "help" | "-h" | "--help" => {
            help();
            ExitCode::SUCCESS
        }
        "serve" | "ui" => finish(serve()),
        "index" => finish(index_cli()),
        "epochs" => finish(epochs_cli()),
        "profile" => finish(analysis_cli("profile")),
        "motion" => finish(analysis_cli("motion")),
        "detect" => finish(analysis_cli("detect")),
        "escalate" => finish(escalate_cli()),
        "blocks" => finish(blocks_cli()),
        "learn" => finish(learn_cli()),
        "convert" => finish(convert_cli()),
        "monthly" => finish(monthly_cli()),
        "backup" => finish(backup_cli()),
        "restore" => finish(restore_cli()),
        "shift-bench" => finish(shift_bench_cli()),
        other if STAGES.iter().any(|(c, ..)| *c == other) => {
            eprintln!("⚠️  «{other}» ещё не реализовано (см. docs/design.md §10)");
            ExitCode::from(2)
        }
        other => {
            eprintln!("❌ неизвестная команда «{other}»");
            help();
            ExitCode::from(1)
        }
    }
}

fn finish(r: Result<(), String>) -> ExitCode {
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("❌ {e}");
            ExitCode::from(1)
        }
    }
}

fn serve() -> Result<(), String> {
    let (cfg, cfg_path) = load_config()?;
    let app = Arc::new(web::App::new(cfg, cfg_path));
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().map_err(|e| e.to_string())?;
    rt.block_on(web::serve(app))
}

fn index_cli() -> Result<(), String> {
    let (cfg, _) = load_config()?;
    indexer::run_blocking(&cfg, std::path::Path::new(&cfg.storage.db))
}

fn epochs_cli() -> Result<(), String> {
    let (cfg, _) = load_config()?;
    epochs::run_blocking(&cfg, std::path::Path::new(&cfg.storage.db))
}

fn analysis_cli(what: &str) -> Result<(), String> {
    let (cfg, _) = load_config()?;
    let args: Vec<String> = env::args().skip(2).collect();
    if what == "detect" {
        let limit = args.iter().find_map(|a| a.parse::<usize>().ok()).filter(|n| *n > 0);
        return detect::run_blocking(&cfg, std::path::Path::new(&cfg.storage.db), limit);
    }
    let scope = analysis::Scope::parse(args.iter().find(|a| matches!(a.as_str(), "dense" | "all")).map(String::as_str).unwrap_or("dense"));
    let limit = args.iter().find_map(|a| a.parse::<usize>().ok()).filter(|n| *n > 0);
    analysis::run_blocking(&cfg, std::path::Path::new(&cfg.storage.db), what, scope, limit)
}

fn escalate_cli() -> Result<(), String> {
    let (cfg, _) = load_config()?;
    let limit = env::args().skip(2).find_map(|a| a.parse::<usize>().ok()).filter(|n| *n > 0);
    escalate::run_blocking(&cfg, std::path::Path::new(&cfg.storage.db), limit)
}

fn convert_cli() -> Result<(), String> {
    let (cfg, _) = load_config()?;
    let args: Vec<String> = env::args().skip(2).collect();
    let trial = args.iter().any(|a| a == "--trial");
    let limit = args.iter().position(|a| a == "--limit").and_then(|i| args.get(i + 1)).and_then(|s| s.parse::<usize>().ok()).filter(|n| *n > 0);
    if trial {
        // a trial needs the epochs: all that are switched on in the profiles
        let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
        let ids: Vec<i64> = convert::epoch_ranges(&conn, &cfg, None).map_err(|e| e.to_string())?.into_iter().filter(|e| e.q.enabled).map(|e| e.id).collect();
        if ids.is_empty() {
            return Err("Нет эпох в очереди пережатия: включите их в интерфейсе".into());
        }
        return convert::run_blocking(&cfg, std::path::Path::new(&cfg.storage.db), convert::ConvOpts { epochs: Some(ids), limit, trial: true, since: None });
    }
    eprintln!("🎞️ режим: {}", if cfg.convert.is_live() { "БОЕВОЙ (файлы будут заменены, оригиналы уйдут в карантин)" } else { "сухой прогон (на шаре ничего не меняется)" });
    convert::run_blocking(&cfg, std::path::Path::new(&cfg.storage.db), convert::ConvOpts { epochs: None, limit, trial: false, since: None })
}

fn monthly_cli() -> Result<(), String> {
    let (cfg, _) = load_config()?;
    let args: Vec<String> = env::args().skip(2).collect();
    monthly::run_blocking(&cfg, std::path::Path::new(&cfg.storage.db), args.iter().any(|a| a == "--plan"), args.iter().any(|a| a == "--cloud"))
}

fn backup_cli() -> Result<(), String> {
    let (cfg, _) = load_config()?;
    let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
    let (path, meta) = backup::write(&conn, &cfg, "manual")?;
    println!("💾 копия записана: {}", path.display());
    println!("{}", serde_json::to_string_pretty(&meta["summary"]).unwrap_or_default());
    Ok(())
}

/// `restore <file|name>`: a preview (nothing changes); with `--apply` the restore itself.
fn restore_cli() -> Result<(), String> {
    let (cfg, cfg_path) = load_config()?;
    let args: Vec<String> = env::args().skip(2).collect();
    let apply = args.iter().any(|a| a == "--apply");
    let target = args.iter().find(|a| !a.starts_with("--")).ok_or("укажите файл копии: camclean restore <файл> [--apply]")?;
    let path = if std::path::Path::new(target).is_file() { std::path::PathBuf::from(target) } else { backup::dir(&cfg).join(target) };
    let doc = backup::read_file(&path)?;
    let conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
    let out = backup::restore(&conn, &cfg, &doc, !apply)?;
    println!("{}", serde_json::to_string_pretty(&out.report).unwrap_or_default());
    if let Some(c) = out.config {
        c.save(&cfg_path)?;
        eprintln!("↩️ готово. Настройки записаны в {}; запущенная программа подхватит их после перезапуска.", cfg_path.display());
    } else if !apply {
        eprintln!("👀 Это только просмотр: ничего не изменено. Чтобы восстановить, добавьте --apply (перед этим состояние сохранится в отдельную копию).");
    }
    Ok(())
}

/// `shift-bench <camera> [reference.json]`: compares the shift measure with the reference scan in `local/research`.
fn shift_bench_cli() -> Result<(), String> {
    let (cfg, _) = load_config()?;
    let args: Vec<String> = env::args().skip(2).collect();
    let camera = args.first().ok_or("укажите камеру: camclean shift-bench <камера> [эталон.json]")?;
    let reference = args.get(1).cloned().unwrap_or_else(|| "local/research/shift-scan/shift.json".into());
    shift::bench(&cfg, camera, std::path::Path::new(&reference))
}

fn learn_cli() -> Result<(), String> {
    let (cfg, _) = load_config()?;
    learn::run_blocking(&cfg, std::path::Path::new(&cfg.storage.db))
}

fn blocks_cli() -> Result<(), String> {
    let (cfg, _) = load_config()?;
    let mut conn = db::open(std::path::Path::new(&cfg.storage.db)).map_err(|e| e.to_string())?;
    let stats = blocks::build(&mut conn, None)?;
    println!("{}", serde_json::to_string_pretty(&stats).unwrap_or_default());
    Ok(())
}
