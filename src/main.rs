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

OPTIONS:
    -c, --config <PATH>   Path to config file [default: config.toml]
        --check           Validate the config (and curl), print a summary, exit
    -h, --help            Print this help
";

struct Args {
    config: PathBuf,
    check: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut config = PathBuf::from("config.toml");
    let mut check = false;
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
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}\n\n{USAGE}")),
        }
    }
    Ok(Args { config, check })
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

    // Report missing provider keys early (non-fatal: keys may be exported
    // later, and a request to a keyless provider is skipped gracefully).
    let key_present = |env_name: &str| {
        std::env::var(env_name)
            .map(|v| !v.is_empty())
            .unwrap_or(false)
    };
    let mut missing: Vec<String> = Vec::new();
    for (name, p) in &config.providers {
        if !key_present(&p.api_key_env) {
            missing.push(format!("{name} ({})", p.api_key_env));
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
        let state = if key_present(&p.api_key_env) {
            "key ok"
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
        eprintln!(
            "  warning: missing API key environment variables: {}",
            missing.join(", ")
        );
        eprintln!("           (export them before starting, or those providers are skipped)");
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
