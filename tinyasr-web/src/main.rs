#![windows_subsystem = "windows"]

use std::sync::Arc;
use std::thread;

use tinyasr_tool::config::{Config, Mode};
use tinyasr_tool::jobs::JobManager;
use tinyasr_tool::json::{JsonValue, escape_json};
use tinyasr_tool::lang::tr;
use tinyasr_tool::server::{self, Server};
use tinyasr_tool::storage::Storage;
use tinyasr_tool::{platform, window};

fn main() {
    let cfg = match Config::from_env_and_args() {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    let quiet = cfg.mode == Mode::Serve;
    if let Err(e) = run(cfg) {
        eprintln!("{e}");
        if !quiet {
            platform::show_error(tr("TinyASR Tool did not start", "TinyASR Tool не запустился"), &e);
        }
        std::process::exit(1);
    }
}

fn run(cfg: Config) -> Result<(), String> {
    if cfg.mode != Mode::Serve && !cfg.strict_port && hand_over(&cfg) {
        return Ok(());
    }
    platform::disable_power_throttling();

    let storage = Storage::open(&cfg.data_dir)
        .map(Arc::new)
        .map_err(|e| format!("{} {}: {e}", tr("Could not open the data folder", "Не удалось открыть папку с данными"), cfg.data_dir.display()))?;
    let (listener, port) = server::bind(cfg.port, cfg.strict_port)?;
    let jobs = JobManager::start(cfg.clone(), Arc::clone(&storage));
    let server = Server::new(cfg.clone(), port, storage, Arc::clone(&jobs));
    if !cfg.files.is_empty() {
        server.add_files(&cfg.files, "auto");
    }

    let url = server.url();
    println!("TinyASR Tool: {url}");
    let accept = {
        let server = Arc::clone(&server);
        thread::spawn(move || server.run(listener))
    };

    match cfg.mode {
        Mode::Window => {
            if let Err(e) = window::run(&server, jobs, &cfg.data_dir) {
                eprintln!("{e}");
                // Without WebView2 there is still an ordinary browser.
                platform::open_url(&url);
                let _ = accept.join();
            }
        }
        Mode::Browser => {
            platform::open_url(&url);
            let _ = accept.join();
        }
        Mode::Serve => {
            let _ = accept.join();
        }
    }
    Ok(())
}

/// The program is already running: hand the files over to it and show its window.
fn hand_over(cfg: &Config) -> bool {
    let Some(health) = server::call_running(cfg.port, "GET", "/api/health", "") else {
        return false;
    };
    if health.get("app").and_then(JsonValue::as_str) != Some(server::APP_ID) {
        return false;
    }
    platform::allow_foreground_handover();
    if !cfg.files.is_empty() {
        let paths: Vec<String> = cfg.files.iter().map(|p| escape_json(&p.to_string_lossy())).collect();
        server::call_running(cfg.port, "POST", "/api/jobs/local", &format!("{{\"paths\":[{}]}}", paths.join(",")));
    }
    let shown = server::call_running(cfg.port, "POST", "/api/show", "");
    if shown.and_then(|r| r.get("window").and_then(JsonValue::as_bool)) != Some(true) {
        platform::open_url(&format!("http://127.0.0.1:{}/", cfg.port));
    }
    true
}
