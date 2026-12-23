//! Interactive `simpleapi setup` wizard: add your own provider (base URL +
//! API key) and model aliases to `config.toml` without editing TOML by hand.
//!
//! The wizard only writes to the config file (never the repository), and the
//! file is gitignored — inline keys stay out of source control.

use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use crate::config::Config;

pub(crate) const HEADER: &str = "# SimpleApi configuration (created by `simpleapi setup`)\n";

pub fn run(config_path: &Path) -> Result<(), String> {
    println!("SimpleApi setup wizard");
    println!("----------------------");
    println!(
        "Add your own provider (any OpenAI-compatible base URL + API key), then list\n\
         the models you want to expose. Nothing is pre-listed — you choose everything.\n"
    );

    let mut src = if config_path.exists() {
        std::fs::read_to_string(config_path)
            .map_err(|e| format!("cannot read {}: {e}", config_path.display()))?
    } else {
        HEADER.to_string()
    };
    if src.trim().is_empty() {
        src = HEADER.to_string();
    }

    loop {
        // --- provider (optional when the config already has some) ---
        let want_provider = if provider_names(&src).is_empty() {
            true
        } else {
            prompt_yes_no("Add a new provider? [Y/n]", true)?
        };
        if want_provider {
            provider_flow(&mut src, config_path)?;
        }

        // --- model aliases ---
        let have_models = Config::parse(&src).is_ok();
        let want_alias = prompt_yes_no("Add a model alias now?", !have_models)?;
        if want_alias {
            alias_flow(&mut src, config_path)?;
        }

        if !want_provider {
            break; // came here only to add model aliases
        }
        if !prompt_yes_no("Add another provider? [y/N]", false)? {
            break;
        }
        println!();
    }
    // Final validation (an intermediate file with providers but no models yet
    // is fine — the message below tells the user what to do next).
    match Config::parse(&src) {
        Ok(_) => println!("Config OK: {}", config_path.display()),
        Err(e) if e.0.contains("no models configured") => {
            println!(
                "Saved. Add at least one model alias before starting \
                 (rerun `simpleapi setup` or edit {}).",
                config_path.display()
            );
        }
        Err(e) => return Err(format!("config problem: {e}")),
    }
    println!("\nNext steps:");
    println!("  simpleapi --check          # validate and print the routing table");
    println!("  simpleapi                  # start the gateway");
    println!(
        "  curl http://127.0.0.1:8080/v1/chat/completions -H 'Content-Type: application/json' \\",
    );
    println!("    -d '{{\"model\":\"<your-alias>\",\"messages\":[{{\"role\":\"user\",\"content\":\"hi\"}}]}}'");
    Ok(())
}

/// Interactive flow: gather one provider (name / base URL / key) and append
/// it to `src`, saving the file after the change.
fn provider_flow(src: &mut String, config_path: &Path) -> Result<(), String> {
    println!("[new provider]");
    let name = loop {
        let v = prompt("  name (e.g. myprovider)")?;
        let v = v.trim().to_string();
        if v.is_empty() {
            println!("  name must not be empty");
            continue;
        }
        if let Err(e) = check_label(&v, "provider name") {
            println!("  {e}");
            continue;
        }
        break v;
    };
    let base_url = loop {
        let v = prompt("  base URL (e.g. https://api.example.com/v1)")?;
        let v = v.trim().trim_end_matches('/').to_string();
        if v.starts_with("http://") || v.starts_with("https://") {
            break v;
        }
        println!("  base URL must start with http:// or https://");
    };
    let key = prompt_secret("  API key (leave empty to use an environment variable)")?;
    let (inline, env) = if key.trim().is_empty() {
        let env_name = loop {
            let v = prompt("  environment variable name (e.g. MYPROVIDER_API_KEY)")?;
            let v = v.trim().to_string();
            if v.is_empty() {
                println!("  provide a variable name, or enter an API key directly");
                continue;
            }
            if let Err(e) = check_label(&v, "environment variable name") {
                println!("  {e}");
                continue;
            }
            break v;
        };
        (None, Some(env_name))
    } else {
        (Some(key.trim().to_string()), None)
    };

    let candidate = add_provider(src, &name, &base_url, inline.as_deref(), env.as_deref())?;
    *src = candidate;
    save(config_path, src)?;
    let key_desc: String = match (&inline, &env) {
        (Some(_), _) => "inline api_key (stored in config.toml, gitignored)".to_string(),
        (_, Some(e)) => format!("env var {e}"),
        _ => unreachable!(),
    };
    println!("  ✓ added provider `{name}` -> {base_url} [{key_desc}]\n");
    Ok(())
}

/// Interactive flow: append one or more model aliases to `src`.
fn alias_flow(src: &mut String, config_path: &Path) -> Result<(), String> {
    loop {
        println!("[new model alias]");
        let alias = loop {
            let v = prompt("  alias clients will send as `model` (e.g. my-free-model)")?;
            let v = v.trim().to_string();
            if v.is_empty() {
                println!("  alias must not be empty");
                continue;
            }
            if let Err(e) = check_label(&v, "model alias") {
                println!("  {e}");
                continue;
            }
            break v;
        };
        // Build the example from the providers that actually exist, so the
        // required `provider:` prefix is impossible to miss.
        let known = provider_names(src);
        let example = match known.first() {
            Some(p) => format!("{p}:their-model-id, {p}:another-model-id"),
            None => "their-provider:their-model-id".to_string(),
        };
        let entries = loop {
            let v = prompt(&format!(
                "  fallback chain: EVERY entry is provider:model (prefix required)\n    e.g. {example}"
            ))?;
            let parts: Vec<String> = v
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if parts.is_empty() {
                println!("  enter at least one provider:model entry");
                continue;
            }
            let mut bad = None;
            for p in &parts {
                match p.split_once(':') {
                    Some((prov, model)) if !prov.is_empty() && !model.is_empty() => {
                        if !provider_exists(src, prov) && bad.is_none() {
                            bad = Some(format!(
                                "unknown provider `{prov}` — add it first (known: {})",
                                provider_names(src).join(", ")
                            ));
                        }
                    }
                    _ => {
                        bad = Some(format!(
                            "`{p}` needs a provider prefix — write it as {example}"
                        ));
                    }
                }
            }
            match bad {
                Some(m) => {
                    println!("  {m}");
                    continue;
                }
                None => break parts,
            }
        };

        let candidate = add_model(src, &alias, &entries)?;
        *src = candidate;
        save(config_path, src)?;
        println!("  ✓ added alias `{alias}` -> {}\n", entries.join(" -> "));

        if !prompt_yes_no("Add another alias? [y/N]", false)? {
            break;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Config-file editing (validated against the real parser before saving)
// ---------------------------------------------------------------------------

/// Append a `[providers.<name>]` section. Returns the new file content.
pub fn add_provider(
    src: &str,
    name: &str,
    base_url: &str,
    inline_key: Option<&str>,
    env_name: Option<&str>,
) -> Result<String, String> {
    check_label(name, "provider name")?;
    if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
        return Err(format!("base URL must start with http:// or https:// (got `{base_url}`)"));
    }
    if inline_key.is_none() && env_name.is_none() {
        return Err("provide either an inline api_key or an api_key_env name".into());
    }

    let mut body = format!("base_url = \"{}\"\n", escape_toml(base_url));
    if let Some(k) = inline_key {
        if k.is_empty() {
            return Err("inline API key must not be empty".into());
        }
        body.push_str(&format!("api_key = \"{}\"\n", escape_toml(k)));
    }
    if let Some(e) = env_name {
        check_label(e, "environment variable name")?;
        body.push_str(&format!("api_key_env = \"{}\"\n", escape_toml(e)));
    }

    let header = format!("[providers.{}]", quote_key(name));
    let candidate = append_section(src, &header, &body);
    validate(&candidate)?;
    Ok(candidate)
}

/// Insert an alias line into `[models]` (creating the section if needed).
/// Returns the new file content.
pub fn add_model(src: &str, alias: &str, entries: &[String]) -> Result<String, String> {
    check_label(alias, "model alias")?;
    if entries.is_empty() {
        return Err("the fallback list must not be empty".into());
    }
    for e in entries {
        match e.split_once(':') {
            Some((p, m)) if !p.is_empty() && !m.is_empty() => {
                if !provider_exists(src, p) {
                    return Err(format!(
                        "unknown provider `{p}` (known: {})",
                        provider_names(src).join(", ")
                    ));
                }
            }
            _ => return Err(format!("`{e}` must look like provider:model")),
        }
    }

    let line = format!(
        "{} = [{}]",
        quote_key(alias),
        entries
            .iter()
            .map(|e| format!("\"{}\"", escape_toml(e)))
            .collect::<Vec<_>>()
            .join(", ")
    );

    let candidate = insert_into_models(src, &line)?;
    validate(&candidate)?;
    Ok(candidate)
}

/// Validate candidate content with the real config parser. A file with
/// providers but no models yet is acceptable mid-wizard (the caller treats
/// that case separately); everything else must parse.
fn validate(candidate: &str) -> Result<(), String> {
    match Config::parse(candidate) {
        Ok(_) => Ok(()),
        Err(e) if e.0.contains("no models configured") => Ok(()),
        Err(e) if e.0.contains("no providers configured") => Err(e.0),
        Err(e) => Err(e.0),
    }
}

fn save(path: &Path, content: &str) -> Result<(), String> {
    std::fs::write(path, content)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

fn append_section(src: &str, header: &str, body: &str) -> String {
    let mut out = src.trim_end().to_string();
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    out.push_str(header);
    out.push('\n');
    out.push_str(body);
    out.push('\n');
    out
}

fn insert_into_models(src: &str, line: &str) -> Result<String, String> {
    let lines: Vec<String> = src.lines().map(|l| l.to_string()).collect();
    let models_idx = lines.iter().position(|l| is_table_header(l, "models"));
    match models_idx {
        Some(idx) => {
            // Duplicate alias? (compare the key text before '=')
            let key_text = line.split('=').next().unwrap_or("").trim();
            for l in &lines[idx + 1..] {
                if l.trim_start().starts_with('[') {
                    break;
                }
                let k = l.split('=').next().unwrap_or("").trim();
                if k == key_text {
                    return Err(format!("model alias {key_text} already exists in config"));
                }
            }
            // Insert before the next table header (or at end of file).
            let insert_at = lines[idx + 1..]
                .iter()
                .position(|l| l.trim_start().starts_with('['))
                .map(|p| idx + 1 + p)
                .unwrap_or(lines.len());
            let mut out = lines;
            out.insert(insert_at, line.to_string());
            Ok(out.join("\n") + "\n")
        }
        None => Ok(append_section(src, "[models]", &format!("{line}\n"))),
    }
}

fn is_table_header(line: &str, table: &str) -> bool {
    let t = line.trim();
    if !t.starts_with('[') || !t.ends_with(']') {
        return false;
    }
    let inner = t[1..t.len() - 1].trim();
    inner == table || inner == format!("\"{table}\"")
}

fn provider_names(src: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in src.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("[providers.") {
            if let Some(inner) = rest.strip_suffix(']') {
                let name = inner.trim().trim_matches('"').to_string();
                if !name.is_empty() && !out.contains(&name) {
                    out.push(name);
                }
            }
        }
    }
    out
}

fn provider_exists(src: &str, name: &str) -> bool {
    provider_names(src).iter().any(|n| n == name)
}

fn check_label(v: &str, what: &str) -> Result<(), String> {
    if v.is_empty() {
        return Err(format!("{what} must not be empty"));
    }
    // No whitespace, quotes, backslashes, control characters, or colons
    // (colons separate provider:model in fallback entries).
    if v.chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '"' || c == '\\' || c == ':')
    {
        return Err(format!(
            "{what} may only contain letters, digits, `_`, `-`, `.` and similar punctuation \
             (no spaces, quotes, backslashes, or `:`)"
        ));
    }
    Ok(())
}

fn quote_key(k: &str) -> String {
    if !k.is_empty()
        && k.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        k.to_string()
    } else {
        format!("\"{}\"", escape_toml(k))
    }
}

fn escape_toml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Prompting
// ---------------------------------------------------------------------------

fn prompt(label: &str) -> Result<String, String> {
    print!("{label}: ");
    io::stdout().flush().map_err(|e| e.to_string())?;
    let mut line = String::new();
    let n = io::stdin()
        .read_line(&mut line)
        .map_err(|e| format!("failed reading input: {e}"))?;
    if n == 0 {
        return Err("input closed".into());
    }
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

fn prompt_secret(label: &str) -> Result<String, String> {
    print!("{label}: ");
    io::stdout().flush().map_err(|e| e.to_string())?;
    // Best-effort: hide echo when we are attached to a real terminal.
    let _ = Command::new("stty")
        .arg("-echo")
        .stdin(Stdio::inherit())
        .status();
    let mut line = String::new();
    let read = io::stdin().read_line(&mut line);
    let _ = Command::new("stty")
        .arg("echo")
        .stdin(Stdio::inherit())
        .status();
    println!();
    read.map_err(|e| format!("failed reading input: {e}"))?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

fn prompt_yes_no(label: &str, default_yes: bool) -> Result<bool, String> {
    let v = prompt(label)?;
    match v.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Ok(true),
        "n" | "no" => Ok(false),
        "" => Ok(default_yes),
        _ => Ok(default_yes),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_provider_appends_and_validates() {
        let src = "";
        let out = add_provider(src, "myprov", "https://api.example.com/v1", Some("sk-test"), None)
            .unwrap();
        assert!(out.contains("[providers.myprov]"));
        assert!(out.contains("base_url = \"https://api.example.com/v1\""));
        assert!(out.contains("api_key = \"sk-test\""));
        // Parses on its own (no models yet -> tolerated).
        assert!(Config::parse(&out).is_err());
    }

    #[test]
    fn add_provider_with_env_var() {
        let out = add_provider("", "p2", "https://x.example/v1", None, Some("P2_KEY")).unwrap();
        assert!(out.contains("api_key_env = \"P2_KEY\""));
        assert!(!out.contains("api_key ="));
    }

    #[test]
    fn add_provider_rejects_bad_input() {
        assert!(add_provider("", "p", "ftp://x", Some("k"), None).is_err());
        assert!(add_provider("", "p", "https://x", None, None).is_err());
        assert!(add_provider("", "p", "https://x", Some(""), None).is_err());
        assert!(add_provider("", "bad name", "https://x", Some("k"), None).is_err());
        assert!(add_provider("", "ba\"d", "https://x", Some("k"), None).is_err());
    }

    #[test]
    fn add_provider_rejects_duplicates() {
        let src = add_provider("", "dup", "https://a.example/v1", Some("k1"), None).unwrap();
        let err = add_provider(&src, "dup", "https://b.example/v1", Some("k2"), None);
        assert!(err.is_err(), "duplicate provider must be rejected");
    }

    #[test]
    fn add_model_creates_models_section() {
        let src = add_provider("", "p", "https://x.example/v1", Some("k"), None).unwrap();
        let out = add_model(&src, "my-alias", &["p:cool-model".to_string()]).unwrap();
        assert!(out.contains("[models]"));
        assert!(out.contains("my-alias = [\"p:cool-model\"]"));
        assert!(Config::parse(&out).is_ok(), "full config must parse");
    }

    #[test]
    fn add_model_inserts_into_existing_models_section() {
        let src = "[providers.p]\nbase_url = \"https://x/v1\"\napi_key = \"k\"\n\n[models]\nfirst = [\"p:m1\"]\n\n[server]\nbind = \"127.0.0.1:9\"\n";
        let out = add_model(src, "second", &["p:m2".to_string()]).unwrap();
        // Inserted before [server], not appended after it.
        let models_pos = out.find("second").unwrap();
        let server_pos = out.find("[server]").unwrap();
        assert!(models_pos < server_pos, "alias must land inside [models]:\n{out}");
        assert!(out.contains("bind = \"127.0.0.1:9\""), "other sections preserved");
        assert!(Config::parse(&out).is_ok(), "out: {out}");
    }

    #[test]
    fn add_model_rejects_unknown_provider_and_duplicates() {
        let src = add_provider("", "p", "https://x.example/v1", Some("k"), None).unwrap();
        assert!(add_model(&src, "a", &["nope:m".to_string()]).is_err());
        assert!(add_model(&src, "a", &["bad-format".to_string()]).is_err());
        let src = add_model(&src, "a", &["p:m".to_string()]).unwrap();
        assert!(add_model(&src, "a", &["p:m2".to_string()]).is_err(), "duplicate alias");
    }

    #[test]
    fn keys_with_quotes_are_escaped() {
        let out = add_provider("", "p", "https://x.example/v1", Some("a\"b\\c"), None).unwrap();
        assert!(out.contains("api_key = \"a\\\"b\\\\c\""), "out: {out}");
        assert!(Config::parse(&out).is_ok() || Config::parse(&out).unwrap_err().0.contains("no models"));
        // And the parsed value round-trips.
        // (parse fails with "no models" -> use a full config)
        let full = add_model(&out, "m", &["p:z".to_string()]).unwrap();
        let cfg = Config::parse(&full).unwrap();
        assert_eq!(cfg.providers["p"].api_key.as_deref(), Some("a\"b\\c"));
    }

    #[test]
    fn provider_names_scanning() {
        let src = "[providers.aaa]\nbase_url = \"https://x/v1\"\napi_key = \"k\"\n\n[providers.\"weird name\"]\nbase_url = \"https://y/v1\"\napi_key = \"k\"\n";
        let names = provider_names(src);
        assert!(names.contains(&"aaa".to_string()));
        assert!(names.contains(&"weird name".to_string()));
        assert!(provider_exists(src, "aaa"));
        assert!(!provider_exists(src, "bbb"));
    }
}
