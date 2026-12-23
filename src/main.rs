//! simpleapi binary: argument handling, configuration load, startup checks.

use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;
use std::time::Instant;

use simpleapi::config::Config;
use simpleapi::log;

const USAGE: &str = "\
simpleapi — local OpenAI-compatible API gateway with provider fallback

USAGE:
    simpleapi [OPTIONS]
    simpleapi setup [OPTIONS]
    simpleapi ui [OPTIONS]

SUBCOMMANDS:
    setup               Interactive terminal wizard: add providers and
                        model aliases to the config file
    ui                  Web setup UI: open http://127.0.0.1:8080/ in a
                        browser and fill in providers/models with forms
                        (works even when the config is missing/broken)

OPTIONS:
    -c, --config <PATH>   Path to config file [default: config.toml]
    -b, --bind <ADDR>     Override the listen address (e.g. 127.0.0.1:9090)
        --check           Validate the config (and curl), print a summary, exit
    -h, --help            Print this help
";

struct Args {
    config: PathBuf,
    check: bool,
    setup: bool,
    ui: bool,
    bind: Option<String>,
}

fn parse_args() -> Result<Args, String> {
    let mut config = PathBuf::from("config.toml");
    let mut check = false;
    let mut setup = false;
    let mut ui = false;
    let mut bind = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "-c" | "--config" => {
                let p = args
                    .next()
                    .ok_or_else(|| "--config requires a path".to_string())?;
                config = PathBuf::from(p);
            }
            "-b" | "--bind" => {
                let p = args
                    .next()
                    .ok_or_else(|| "--bind requires an address like 127.0.0.1:8080".to_string())?;
                bind = Some(p);
            }
            "--check" => check = true,
            "setup" => setup = true,
            "ui" => ui = true,
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}\n\n{USAGE}")),
        }
    }
    Ok(Args {
        config,
        check,
        setup,
        ui,
        bind,
    })
}

/// Human-friendly URL for a bind address (`0.0.0.0` → `127.0.0.1`).
fn display_url(bind: &str) -> String {
    let host_port = if bind.starts_with("0.0.0.0:") {
        format!("127.0.0.1:{}", &bind["0.0.0.0:".len()..])
    } else if bind.starts_with("[::]:") {
        format!("127.0.0.1:{}", &bind["[::]:".len()..])
    } else {
        bind.to_string()
    };
    format!("http://{host_port}")
}

/// Clean Ctrl+C handling. Without this, pressing Ctrl+C on Windows makes
/// cargo report a scary `STATUS_CONTROL_C_EXIT` (0xC000013A) and Unix kills
/// the process with SIGINT mid-write. SIGINT is 2 on both unix and the
/// Windows CRT.
mod interrupt {
    #[cfg(unix)]
    extern "C" {
        fn signal(signum: i32, handler: extern "C" fn(i32)) -> usize;
        fn write(fd: i32, buf: *const std::os::raw::c_void, count: usize) -> isize;
        fn _exit(code: i32);
    }
    #[cfg(windows)]
    extern "C" {
        fn signal(signum: i32, handler: extern "C" fn(i32)) -> usize;
    }

    extern "C" fn on_sigint(_sig: i32) {
        #[cfg(unix)]
        unsafe {
            // write() is async-signal-safe; _exit avoids running atexit
            // handlers that could deadlock if the signal landed mid-println.
            let msg = b"\nsimpleapi: shutting down (Ctrl+C)\n";
            write(1, msg.as_ptr() as *const std::os::raw::c_void, msg.len());
            _exit(0);
        }
        #[cfg(windows)]
        {
            eprintln!("\nsimpleapi: shutting down (Ctrl+C)");
            std::process::exit(0);
        }
    }

    pub fn install() {
        unsafe {
            signal(2, on_sigint);
        }
    }
}

fn curl_available() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| {
        Command::new("curl")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    })
}

fn main() {
    log::init();
    interrupt::install();
    let start = Instant::now();

    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };

    // `simpleapi setup` (terminal wizard) works even without a config file.
    if args.setup {
        if let Err(e) = simpleapi::setup::run(&args.config) {
            eprintln!("setup error: {e}");
            std::process::exit(2);
        }
        return;
    }

    // `simpleapi ui` (web setup UI): starts even when the config is missing
    // or broken — the page shows the problem and lets you add entries.
    if args.ui {
        let (mut config, config_error) = match Config::load(&args.config) {
            Ok(c) => (c, None),
            Err(e) => (Config::empty(), Some(e.to_string())),
        };
        if let Some(b) = &args.bind {
            config.server.bind = b.clone();
        }
        println!("SimpleApi setup UI:  {}", display_url(&config.server.bind));
        println!("config file:         {}", args.config.display());
        if let Some(e) = &config_error {
            println!("note: current config problem: {e}");
        }
        println!("press Ctrl+C to stop");
        if let Err(e) = simpleapi::bind_and_serve_from(config, args.config.clone(), config_error) {
            eprintln!("failed to bind: {e}");
            std::process::exit(1);
        }
        return;
    }

    let mut config = match Config::load(&args.config) {
        Ok(c) => c,
        Err(e) => {
            // Incomplete-but-valid files (e.g. a provider with no model
            // alias yet) still parse partially — show what DID load so the
            // user can see their entries were saved.
            if let Ok(src) = std::fs::read_to_string(&args.config) {
                if let Ok(partial) = Config::parse_partial(&src) {
                    eprintln!("config file: {} (incomplete)", args.config.display());
                    eprintln!("  providers: {}", partial.providers.len());
                    for (n, p) in &partial.providers {
                        eprintln!("    - {n}: {}", p.base_url);
                    }
                    eprintln!("  model aliases: {}", partial.models.len());
                    for (a, es) in &partial.models {
                        let chain = es
                            .iter()
                            .map(|e| e.to_string())
                            .collect::<Vec<_>>()
                            .join(" -> ");
                        eprintln!("    - {a}: {chain}");
                    }
                }
            }
            eprintln!("config error: {e}");
            eprintln!("hint: run `simpleapi ui` and add the missing entries with the web form, or edit the file");
            std::process::exit(2);
        }
    };
    if let Some(b) = &args.bind {
        config.server.bind = b.clone();
    }

    if !curl_available() {
        eprintln!(
            "error: `curl` was not found on PATH.\n\
             simpleapi uses the system curl to talk to providers (HTTPS support).\n\
             Install curl and try again."
        );
        std::process::exit(2);
    }

    // Report providers without a usable key early (non-fatal: keys may be
    // added later, and a keyless provider is skipped gracefully per request).
    let env_set = |p: &simpleapi::config::ProviderCfg| {
        !p.api_key_env.is_empty()
            && std::env::var(&p.api_key_env)
                .map(|v| !v.is_empty())
                .unwrap_or(false)
    };
    let mut missing: Vec<String> = Vec::new();
    for (name, p) in &config.providers {
        if p.resolved_key().is_none() {
            let how = if p.api_key_env.is_empty() {
                "set api_key in config.toml".to_string()
            } else {
                format!("export {} (or set api_key inline)", p.api_key_env)
            };
            missing.push(format!("{name}: {how}"));
        }
    }

    let scope = match config.server.cooldown_scope {
        simpleapi::config::CooldownScope::Model => "model",
        simpleapi::config::CooldownScope::Provider => "provider",
    };
    println!("simpleapi config: {}", args.config.display());
    println!(
        "  server:          bind={}  cooldown={}s (scope={})  timeout={}s  max_body={}MB",
        config.server.bind,
        config.server.cooldown_secs,
        scope,
        config.server.upstream_timeout_secs,
        config.server.max_body_mb
    );
    if !config.server.quota_patterns.is_empty() {
        println!(
            "  quota_patterns:  {} custom phrase(s)",
            config.server.quota_patterns.len()
        );
    }
    println!("  providers:       {}", config.providers.len());
    for (name, p) in &config.providers {
        let state = if env_set(p) {
            "key ok"
        } else if p.api_key.as_deref().map(|k| !k.is_empty()).unwrap_or(false) {
            "inline key"
        } else {
            "KEY MISSING"
        };
        println!("    - {name}: {} [{state}]", p.base_url);
    }
    println!("  model aliases:   {}", config.models.len());
    for (alias, entries) in &config.models {
        let chain = entries
            .iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
            .join(" -> ");
        println!("    - {alias}: {chain}");
    }
    if !missing.is_empty() {
        eprintln!("  warning: providers without a usable API key: {}", missing.join("; "));
        eprintln!("           (add the key, or those providers are skipped on every request)");
    }

    if args.check {
        println!("config OK (checked in {:?})", start.elapsed());
        return;
    }

    let bind = config.server.bind.clone();
    // Pass the real config path so the setup UI can save + hot-reload.
    if let Err(e) = simpleapi::bind_and_serve_from(config, args.config.clone(), None) {
        eprintln!("failed to bind {bind}: {e}");
        std::process::exit(1);
    }
}
