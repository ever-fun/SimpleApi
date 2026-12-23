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

SUBCOMMANDS:
    setup               Interactive wizard: add your own provider
                        (base URL + API key) and model aliases to the
                        config file — nothing is pre-listed

OPTIONS:
    -c, --config <PATH>   Path to config file [default: config.toml]
        --check           Validate the config (and curl), print a summary, exit
    -h, --help            Print this help
";

struct Args {
    config: PathBuf,
    check: bool,
    setup: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut config = PathBuf::from("config.toml");
    let mut check = false;
    let mut setup = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "-c" | "--config" => {
                let p = args
                    .next()
                    .ok_or_else(|| "--config requires a path".to_string())?;
                config = PathBuf::from(p);
            }
            "--check" => check = true,
            "setup" => setup = true,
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
    })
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
    let start = Instant::now();

    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };

    // `simpleapi setup` works even when the config does not exist yet.
    if args.setup {
        if let Err(e) = simpleapi::setup::run(&args.config) {
            eprintln!("setup error: {e}");
            std::process::exit(2);
        }
        return;
    }

    let config = match Config::load(&args.config) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("config error: {e}");
            std::process::exit(2);
        }
    };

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
    if let Err(e) = simpleapi::bind_and_serve(config) {
        eprintln!("failed to bind {bind}: {e}");
        std::process::exit(1);
    }
}
