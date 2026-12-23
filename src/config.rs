//! Configuration loading: a deliberately small TOML subset parser plus the
//! typed configuration model of the gateway.
//!
//! Supported TOML subset (enough for `config.toml`, with clear errors otherwise):
//!   - comments (`# ...`)
//!   - `[table.path]` sections (bare or quoted keys, dots for nesting)
//!   - `key = value` with basic strings ("..."), literal strings ('...'),
//!     integers, booleans, and arrays of those scalars (multi-line allowed)
//!
//! Not supported (rejected with a helpful error): `[[array.of.tables]]`,
//! inline tables `{ ... }`, floats, multi-line strings.
//!
//! Internally the parser flattens keys into a map. Structural separators use
//! `'\u{1}'` (never a real dot), so quoted keys — such as the model alias
//! `llama-3.3-70b` — can contain dots without being mistaken for nesting.

use std::collections::BTreeMap;
use std::fmt;

#[derive(Debug, Clone)]
pub struct ConfigError(pub String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ConfigError {}

type CfgResult<T> = Result<T, ConfigError>;

fn err<T>(msg: impl Into<String>) -> CfgResult<T> {
    Err(ConfigError(msg.into()))
}

/// Structural separator inside flattened keys.
const SEP: &str = "\u{1}";

fn join_key(parts: &[&str]) -> String {
    parts.join(SEP)
}

/// Human-readable form of key parts for error messages.
fn display(parts: &[&str]) -> String {
    parts.join(".")
}

// ---------------------------------------------------------------------------
// Typed configuration
// ---------------------------------------------------------------------------

/// What a quota cooldown skips.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CooldownScope {
    /// Skip only the (provider, model) pair that hit the limit.
    Model,
    /// Skip the ENTIRE provider (all its models) — for account-wide daily
    /// limits.
    Provider,
}

#[derive(Debug, Clone)]
pub struct ServerCfg {
    pub bind: String,
    /// How long a cooldown lasts (seconds). `0` disables cooldowns.
    pub cooldown_secs: u64,
    /// Which entries a quota cooldown skips (see [`CooldownScope`]).
    pub cooldown_scope: CooldownScope,
    /// Per-attempt upstream timeout in seconds (applies to the whole attempt,
    /// including streaming responses).
    pub upstream_timeout_secs: u64,
    /// Maximum accepted request body size, in megabytes.
    pub max_body_mb: usize,
    /// If set, clients must send `Authorization: Bearer <value of this env var>`
    /// on `/v1/*` endpoints.
    pub gateway_api_key_env: Option<String>,
    /// Extra case-insensitive substrings that count as quota errors on
    /// 402/403/429 responses — lets you adapt to a provider's unusual
    /// wording without touching code.
    pub quota_patterns: Vec<String>,
}

impl Default for ServerCfg {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:8080".to_string(),
            cooldown_secs: 3600,
            cooldown_scope: CooldownScope::Model,
            upstream_timeout_secs: 600,
            max_body_mb: 32,
            gateway_api_key_env: None,
            quota_patterns: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProviderCfg {
    pub base_url: String,
    /// Env var that holds the API key (may be empty when `api_key` is used).
    pub api_key_env: String,
    /// Inline API key stored directly in `config.toml` (gitignored). Used
    /// when the env var is unset/empty — see [`ProviderCfg::resolved_key`].
    pub api_key: Option<String>,
    /// Request header the API key is sent in (default `Authorization`).
    pub api_key_header: String,
    /// Prefix before the key value (default `Bearer `). Use `""` for providers
    /// that want the raw key, e.g. `x-goog-api-key`.
    pub api_key_prefix: String,
    /// Extra static headers sent to this provider (e.g. OpenRouter fields).
    pub headers: BTreeMap<String, String>,
}

impl ProviderCfg {
    /// The API key to use for a request: the environment variable wins when
    /// it is set and non-empty (lets you rotate keys without editing config),
    /// otherwise the inline `api_key` from `config.toml`.
    pub fn resolved_key(&self) -> Option<String> {
        if !self.api_key_env.is_empty() {
            if let Ok(k) = std::env::var(&self.api_key_env) {
                if !k.is_empty() {
                    return Some(k);
                }
            }
        }
        self.api_key
            .clone()
            .filter(|k| !k.is_empty())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteEntry {
    pub provider: String,
    pub model: String,
}

impl fmt::Display for RouteEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.provider, self.model)
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub server: ServerCfg,
    pub providers: BTreeMap<String, ProviderCfg>,
    /// Model alias -> ordered fallback list (first entry is tried first).
    pub models: BTreeMap<String, Vec<RouteEntry>>,
}

impl Config {
    pub fn load(path: &std::path::Path) -> CfgResult<Config> {
        let src = std::fs::read_to_string(path).map_err(|e| {
            ConfigError(format!(
                "cannot read config file {}: {e} (copy config.example.toml to config.toml first)",
                path.display()
            ))
        })?;
        Config::parse(&src)
    }

    /// Strict parse: syntax + semantics, and the config must be complete
    /// (at least one provider and one model) — what startup and the wizards
    /// validate against.
    pub fn parse(src: &str) -> CfgResult<Config> {
        let cfg = Config::parse_partial(src)?;
        if cfg.providers.is_empty() {
            return err("no providers configured — add at least one [providers.<name>] section");
        }
        if cfg.models.is_empty() {
            return err("no models configured — add at least one entry under [models]");
        }
        Ok(cfg)
    }

    /// Lenient parse: syntax + semantics only. Mid-setup states (providers
    /// with no models yet, or vice versa) are valid — used by the setup UI's
    /// hot-reload so partial configs still apply.
    pub fn parse_partial(src: &str) -> CfgResult<Config> {
        let flat = parse_toml(src)?;
        build_config(&flat)
    }

    /// A config with default server settings and no providers/models — used
    /// by `simpleapi ui` before anything has been configured yet.
    pub fn empty() -> Config {
        Config {
            server: ServerCfg::default(),
            providers: BTreeMap::new(),
            models: BTreeMap::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Interpretation of the flat key/value map
// ---------------------------------------------------------------------------

fn get_str<'a>(flat: &'a BTreeMap<String, Val>, parts: &[&str]) -> CfgResult<&'a str> {
    match flat.get(&join_key(parts)) {
        Some(Val::Str(s)) => Ok(s),
        Some(_) => err(format!("config key `{}` must be a string", display(parts))),
        None => err(format!("missing required config key `{}`", display(parts))),
    }
}

fn get_opt_str<'a>(flat: &'a BTreeMap<String, Val>, parts: &[&str]) -> CfgResult<Option<&'a str>> {
    match flat.get(&join_key(parts)) {
        Some(Val::Str(s)) => Ok(Some(s)),
        Some(_) => err(format!("config key `{}` must be a string", display(parts))),
        None => Ok(None),
    }
}

fn get_opt_int(flat: &BTreeMap<String, Val>, parts: &[&str]) -> CfgResult<Option<i64>> {
    match flat.get(&join_key(parts)) {
        Some(Val::Int(i)) => Ok(Some(*i)),
        Some(_) => err(format!("config key `{}` must be an integer", display(parts))),
        None => Ok(None),
    }
}

#[allow(dead_code)] // part of the value grammar; used by tests today
fn get_opt_bool(flat: &BTreeMap<String, Val>, parts: &[&str]) -> CfgResult<Option<bool>> {
    match flat.get(&join_key(parts)) {
        Some(Val::Bool(b)) => Ok(Some(*b)),
        Some(_) => err(format!("config key `{}` must be a boolean", display(parts))),
        None => Ok(None),
    }
}

/// All leaf entries nested under `prefix`, each with its remaining key parts.
fn sub_keys<'a>(
    flat: &'a BTreeMap<String, Val>,
    prefix: &[&str],
) -> Vec<(Vec<String>, &'a Val)> {
    let p = format!("{}{}", prefix.join(SEP), SEP);
    flat
        .iter()
        .filter_map(|(k, v)| {
            k.strip_prefix(&p).map(|rest| {
                (
                    rest.split(SEP).map(|s| s.to_string()).collect::<Vec<_>>(),
                    v,
                )
            })
        })
        .collect()
}

fn build_config(flat: &BTreeMap<String, Val>) -> CfgResult<Config> {
    // --- [server] ---
    let mut server = ServerCfg::default();
    if let Some(v) = get_opt_str(flat, &["server", "bind"])? {
        server.bind = v.to_string();
    }
    if let Some(v) = get_opt_int(flat, &["server", "cooldown_secs"])? {
        if v < 0 {
            return err("`server.cooldown_secs` must be >= 0");
        }
        server.cooldown_secs = v as u64;
    }
    if let Some(v) = get_opt_int(flat, &["server", "upstream_timeout_secs"])? {
        if v <= 0 {
            return err("`server.upstream_timeout_secs` must be > 0");
        }
        server.upstream_timeout_secs = v as u64;
    }
    if let Some(v) = get_opt_int(flat, &["server", "max_body_mb"])? {
        if v <= 0 || v > 1024 {
            return err("`server.max_body_mb` must be between 1 and 1024");
        }
        server.max_body_mb = v as usize;
    }
    server.gateway_api_key_env =
        get_opt_str(flat, &["server", "gateway_api_key_env"])?.map(str::to_string);

    server.cooldown_scope = match get_opt_str(flat, &["server", "cooldown_scope"])? {
        Some("model") => CooldownScope::Model,
        Some("provider") => CooldownScope::Provider,
        Some(other) => {
            return err(format!(
                "server.cooldown_scope must be \"model\" or \"provider\" (got `{other}`)"
            ))
        }
        None => CooldownScope::Model,
    };

    server.quota_patterns = match flat.get(&join_key(&["server", "quota_patterns"])) {
        None => Vec::new(),
        Some(Val::Arr(items)) => {
            let mut out = Vec::new();
            for item in items {
                match item {
                    Val::Str(s) if !s.trim().is_empty() => out.push(s.clone()),
                    Val::Str(_) => {
                        return err("server.quota_patterns entries must not be empty strings")
                    }
                    _ => {
                        return err("server.quota_patterns must be an array of strings")
                    }
                }
            }
            out
        }
        Some(_) => return err("server.quota_patterns must be an array of strings"),
    };

    // Unknown [server] keys are likely typos -> reject.
    for (parts, _) in sub_keys(flat, &["server"]) {
        let strs: Vec<&str> = parts.iter().map(String::as_str).collect();
        match strs.as_slice() {
            ["bind"]
            | ["cooldown_secs"]
            | ["cooldown_scope"]
            | ["upstream_timeout_secs"]
            | ["max_body_mb"]
            | ["gateway_api_key_env"]
            | ["quota_patterns"] => {}
            other => {
                return err(format!(
                    "unknown config key `server.{}` (known: bind, cooldown_secs, cooldown_scope, \
                     upstream_timeout_secs, max_body_mb, gateway_api_key_env, quota_patterns)",
                    other.join(".")
                ))
            }
        }
    }

    // --- [providers.<name>] ---
    let mut provider_names: Vec<String> = Vec::new();
    for (parts, _) in sub_keys(flat, &["providers"]) {
        if let Some(name) = parts.first() {
            if !name.is_empty() && !provider_names.contains(name) {
                provider_names.push(name.clone());
            }
        }
    }

    let mut providers: BTreeMap<String, ProviderCfg> = BTreeMap::new();
    for name in provider_names {
        let base_url = get_str(flat, &["providers", &name, "base_url"])?.to_string();
        if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
            return err(format!(
                "providers.{name}.base_url must start with http:// or https:// (got `{base_url}`)"
            ));
        }
        let api_key_env = get_opt_str(flat, &["providers", &name, "api_key_env"])?
            .unwrap_or("")
            .to_string();
        let api_key = get_opt_str(flat, &["providers", &name, "api_key"])?.map(str::to_string);
        if api_key_env.is_empty() && api_key.as_deref().unwrap_or("").is_empty() {
            return err(format!(
                "providers.{name} needs a key: set `api_key = \"...\"` (stored in the gitignored \
                 config.toml) or `api_key_env = \"ENV_VAR_NAME\"`"
            ));
        }
        let api_key_header = get_opt_str(flat, &["providers", &name, "api_key_header"])?
            .unwrap_or("Authorization")
            .to_string();
        let api_key_prefix =
            get_opt_str(flat, &["providers", &name, "api_key_prefix"])?.unwrap_or("Bearer ").to_string();

        // Validate keys under providers.<name> and collect [providers.<name>.headers].
        let mut headers = BTreeMap::new();
        for (parts, v) in sub_keys(flat, &["providers", &name]) {
            let strs: Vec<&str> = parts.iter().map(String::as_str).collect();
            match strs.as_slice() {
                ["base_url"] | ["api_key_env"] | ["api_key"] | ["api_key_header"]
                | ["api_key_prefix"] => {}
                ["headers", header_name] => match v {
                    Val::Str(s) => {
                        headers.insert(header_name.to_string(), s.clone());
                    }
                    _ => {
                        return err(format!(
                            "providers.{name}.headers.{header_name} must be a string"
                        ))
                    }
                },
                other => {
                    return err(format!(
                        "unknown config key `providers.{name}.{}` (known: base_url, api_key, \
                         api_key_env, api_key_header, api_key_prefix, headers)",
                        other.join(".")
                    ))
                }
            }
        }

        providers.insert(
            name,
            ProviderCfg {
                base_url,
                api_key_env,
                api_key,
                api_key_header,
                api_key_prefix,
                headers,
            },
        );
    }

    // --- [models] ---
    let mut models: BTreeMap<String, Vec<RouteEntry>> = BTreeMap::new();
    for (parts, val) in sub_keys(flat, &["models"]) {
        if parts.len() != 1 {
            return err(format!(
                "unexpected nested key under [models]: `models.{}` — model aliases must be \
                 single keys mapping to an array of \"provider:model\" strings, e.g. \
                 \"gpt-4o\" = [\"openai:gpt-4o\"]",
                parts.join(".")
            ));
        }
        let alias = &parts[0];
        let entries = match val {
            Val::Arr(items) => {
                let mut out = Vec::new();
                for item in items {
                    let s = match item {
                        Val::Str(s) => s,
                        _ => {
                            return err(format!(
                                "models.\"{alias}\" must be an array of \"provider:model\" strings"
                            ))
                        }
                    };
                    let (p, m) = match s.split_once(':') {
                        Some((p, m)) if !p.is_empty() && !m.is_empty() => (p, m),
                        _ => {
                            return err(format!(
                                "invalid fallback entry {s:?} for model \"{alias}\": expected \
                                 \"provider:model\" (e.g. \"deepseek:deepseek-chat\")"
                            ))
                        }
                    };
                    if !providers.contains_key(p) {
                        return err(format!(
                            "model \"{alias}\" references unknown provider `{p}` (known providers: \
                             {})",
                            providers.keys().cloned().collect::<Vec<_>>().join(", ")
                        ));
                    }
                    out.push(RouteEntry {
                        provider: p.to_string(),
                        model: m.to_string(),
                    });
                }
                if out.is_empty() {
                    return err(format!(
                        "model \"{alias}\" has an empty fallback list — add at least one \
                         \"provider:model\" entry"
                    ));
                }
                out
            }
            _ => {
                return err(format!(
                    "models.\"{alias}\" must be an array of \"provider:model\" strings, e.g. \
                     \"{alias}\" = [\"openai:{alias}\"]"
                ))
            }
        };
        models.insert(alias.clone(), entries);
    }

    // --- top-level typos ---
    for k in flat.keys() {
        let root = k.split(SEP).next().unwrap_or("");
        match root {
            "server" | "providers" | "models" => {}
            _ => {
                return err(format!(
                    "unknown config section `{root}` (expected [server], [providers.<name>], [models])"
                ))
            }
        }
    }

    Ok(Config {
        server,
        providers,
        models,
    })
}

// ---------------------------------------------------------------------------
// Minimal TOML subset parser -> flat key map (parts joined with SEP)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Str(String),
    Int(i64),
    Bool(bool),
    Arr(Vec<Val>),
}

fn parse_toml(src: &str) -> CfgResult<BTreeMap<String, Val>> {
    let mut out: BTreeMap<String, Val> = BTreeMap::new();
    let mut table_path: Vec<String> = Vec::new();

    let raw_lines: Vec<&str> = src.split('\n').collect();
    let mut i = 0usize;
    while i < raw_lines.len() {
        let line_no = i + 1;
        let line = strip_comment(raw_lines[i]);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        if trimmed.starts_with('[') {
            if trimmed.starts_with("[[") {
                return err(format!(
                    "line {line_no}: array-of-tables `[[...]]` is not supported by simpleapi's \
                     config parser — use `[models]` with arrays of \"provider:model\" strings"
                ));
            }
            if !trimmed.ends_with(']') {
                return err(format!("line {line_no}: unterminated table header"));
            }
            let inner = &trimmed[1..trimmed.len() - 1];
            table_path = parse_key_path(inner, line_no)?;
            i += 1;
            continue;
        }

        // key = value  (value may span multiple lines for arrays)
        let eq = find_top_level_eq(trimmed).ok_or_else(|| {
            ConfigError(format!("line {line_no}: expected `key = value`, got: {trimmed}"))
        })?;
        let key_part = trimmed[..eq].trim();
        let mut val_part = trimmed[eq + 1..].trim().to_string();
        let key_path = parse_key_path(key_part, line_no)?;

        // Extend the value across lines while brackets are unbalanced.
        while !value_complete(&val_part) {
            i += 1;
            if i >= raw_lines.len() {
                return err(format!("line {line_no}: unterminated value (missing `]`)"));
            }
            let next = strip_comment(raw_lines[i]);
            val_part.push('\n');
            val_part.push_str(next.trim());
        }

        let val = parse_value(&val_part, line_no)?;
        let mut full = table_path.clone();
        full.extend(key_path);
        let full_key = full.join(SEP);
        if out.contains_key(&full_key) {
            return err(format!(
                "line {line_no}: duplicate key `{}`",
                full.join(".")
            ));
        }
        out.insert(full_key, val);
        i += 1;
    }

    Ok(out)
}

/// Remove a trailing `# comment`, respecting quoted strings.
fn strip_comment(line: &str) -> &str {
    let mut in_str: Option<char> = None; // '\'' or '"'
    let chars: Vec<char> = line.chars().collect();
    let mut idx = 0;
    while idx < chars.len() {
        let c = chars[idx];
        match in_str {
            Some(q) => {
                if q == '"' && c == '\\' {
                    idx += 1; // skip the escaped character
                } else if c == q {
                    in_str = None;
                }
            }
            None => {
                if c == '"' || c == '\'' {
                    in_str = Some(c);
                } else if c == '#' {
                    let byte_pos = line
                        .char_indices()
                        .nth(idx)
                        .map(|(p, _)| p)
                        .unwrap_or(line.len());
                    return &line[..byte_pos];
                }
            }
        }
        idx += 1;
    }
    line
}

/// Find the `=` that separates key from value at bracket depth 0 outside strings.
fn find_top_level_eq(s: &str) -> Option<usize> {
    let mut in_str: Option<char> = None;
    let mut depth = 0i32;
    for (p, c) in s.char_indices() {
        match in_str {
            Some(q) => {
                if q == '"' && c == '\\' {
                    continue;
                }
                if c == q {
                    in_str = None;
                }
            }
            None => match c {
                '"' | '\'' => in_str = Some(c),
                '[' | '{' => depth += 1,
                ']' | '}' => depth -= 1,
                '=' if depth == 0 => return Some(p),
                _ => {}
            },
        }
    }
    None
}

/// Parse a dotted key path like `providers.openrouter.headers` or `"my key".x`.
fn parse_key_path(s: &str, line_no: usize) -> CfgResult<Vec<String>> {
    let mut parts = Vec::new();
    let mut rest = s.trim();
    loop {
        if rest.is_empty() {
            break;
        }
        let (key, after) = if rest.starts_with('"') {
            let (str_val, after) = parse_basic_string(rest, line_no)?;
            (str_val, after.trim_start())
        } else if rest.starts_with('\'') {
            let (str_val, after) = parse_literal_string(rest, line_no)?;
            (str_val, after.trim_start())
        } else {
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
                .unwrap_or(rest.len());
            if end == 0 {
                return err(format!("line {line_no}: invalid key near `{rest}`"));
            }
            (rest[..end].to_string(), &rest[end..])
        };
        parts.push(key);
        let after = after.trim_start();
        if after.is_empty() {
            break;
        }
        if let Some(stripped) = after.strip_prefix('.') {
            rest = stripped.trim_start();
        } else {
            return err(format!("line {line_no}: invalid key path near `{after}`"));
        }
    }
    if parts.is_empty() {
        return err(format!("line {line_no}: empty key"));
    }
    Ok(parts)
}

/// Is the accumulated value text syntactically complete?
fn value_complete(v: &str) -> bool {
    let mut in_str: Option<char> = None;
    let mut depth = 0i32;
    let mut chars = v.chars().peekable();
    while let Some(c) = chars.next() {
        match in_str {
            Some(q) => {
                if q == '"' && c == '\\' {
                    chars.next(); // skip escaped character
                    continue;
                }
                if c == q {
                    in_str = None;
                }
            }
            None => match c {
                '"' | '\'' => in_str = Some(c),
                '[' => depth += 1,
                ']' => depth -= 1,
                _ => {}
            },
        }
    }
    in_str.is_none() && depth <= 0
}

fn parse_value(s: &str, line_no: usize) -> CfgResult<Val> {
    let s = s.trim();
    if s.is_empty() {
        return err(format!("line {line_no}: missing value"));
    }
    if s.starts_with('"') {
        if s.starts_with("\"\"\"") {
            return err(format!(
                "line {line_no}: multi-line strings (\"\"\"...\"\"\") are not supported"
            ));
        }
        let (v, rest) = parse_basic_string(s, line_no)?;
        if !rest.trim().is_empty() {
            return err(format!("line {line_no}: trailing characters after string: `{rest}`"));
        }
        return Ok(Val::Str(v));
    }
    if s.starts_with('\'') {
        if s.starts_with("'''") {
            return err(format!(
                "line {line_no}: multi-line literal strings ('''...''') are not supported"
            ));
        }
        let (v, rest) = parse_literal_string(s, line_no)?;
        if !rest.trim().is_empty() {
            return err(format!("line {line_no}: trailing characters after string: `{rest}`"));
        }
        return Ok(Val::Str(v));
    }
    if s.starts_with('[') {
        return parse_array(s, line_no);
    }
    if s.starts_with('{') {
        return err(format!(
            "line {line_no}: inline tables `{{ ... }}` are not supported — use a \
             [table] section or an array of strings"
        ));
    }
    if s == "true" {
        return Ok(Val::Bool(true));
    }
    if s == "false" {
        return Ok(Val::Bool(false));
    }
    // integer (allow underscores; reject floats explicitly for a clear message)
    let cleaned: String = s.chars().filter(|c| *c != '_').collect();
    let digits = cleaned.strip_prefix('-').unwrap_or(&cleaned);
    if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
        let n: i64 = cleaned
            .parse()
            .map_err(|_| ConfigError(format!("line {line_no}: integer out of range: {s}")))?;
        return Ok(Val::Int(n));
    }
    if s.contains('.') || s.contains('e') || s.contains('E') {
        return err(format!(
            "line {line_no}: floats are not supported (got `{s}`) — use an integer"
        ));
    }
    err(format!("line {line_no}: cannot parse value `{s}`"))
}

fn parse_array(s: &str, line_no: usize) -> CfgResult<Val> {
    debug_assert!(s.starts_with('['));
    let inner_all = &s[1..];
    let mut items = Vec::new();
    let mut rest = inner_all;
    loop {
        rest = skip_ws_comments(rest);
        if let Some(stripped) = rest.strip_prefix(']') {
            rest = stripped;
            break;
        }
        if rest.is_empty() {
            return err(format!("line {line_no}: unterminated array"));
        }
        // Each element: scalar only.
        let (elem, after) = split_array_element(rest, line_no)?;
        let v = parse_value(elem, line_no)?;
        match v {
            Val::Str(_) | Val::Int(_) | Val::Bool(_) => items.push(v),
            Val::Arr(_) => {
                return err(format!(
                    "line {line_no}: nested arrays are not supported in this config"
                ))
            }
        }
        rest = skip_ws_comments(after);
        if let Some(stripped) = rest.strip_prefix(',') {
            rest = stripped;
            continue;
        }
        if let Some(stripped) = rest.strip_prefix(']') {
            rest = stripped;
            break;
        }
        // split_array_element leaves the delimiter in place; anything else
        // here means the array is malformed.
        return err(format!(
            "line {line_no}: expected `,` or `]` in array near `{}`",
            &rest[..rest.len().min(40)]
        ));
    }
    rest = skip_ws_comments(rest);
    if !rest.trim().is_empty() {
        return err(format!("line {line_no}: trailing characters after array: `{rest}`"));
    }
    Ok(Val::Arr(items))
}

fn skip_ws_comments(s: &str) -> &str {
    let mut out = s;
    loop {
        let t = out.trim_start();
        if let Some(rest) = t.strip_prefix('#') {
            out = match rest.find('\n') {
                Some(p) => &rest[p..],
                None => "",
            };
        } else {
            return t;
        }
    }
}

/// Split one array element from the remainder, honoring nested brackets and
/// strings. The returned remainder starts AT the delimiter (`,` or the
/// array-closing `]`), which the caller consumes.
fn split_array_element<'a>(s: &'a str, line_no: usize) -> CfgResult<(&'a str, &'a str)> {
    let mut in_str: Option<char> = None;
    let mut depth = 0i32;
    for (p, c) in s.char_indices() {
        match in_str {
            Some(q) => {
                if q == '"' && c == '\\' {
                    continue;
                }
                if c == q {
                    in_str = None;
                }
            }
            None => match c {
                '"' | '\'' => in_str = Some(c),
                '[' | '{' => depth += 1,
                // A closer at depth 0 is the array's own `]` (or the end of
                // an inline table): the element stops here, delimiter stays.
                ',' | ']' | '}' if depth == 0 => return Ok((&s[..p], &s[p..])),
                ']' | '}' => depth -= 1,
                _ => {}
            },
        }
    }
    if in_str.is_some() {
        return err(format!("line {line_no}: unterminated string in array"));
    }
    Ok((s, ""))
}

/// Parse a basic string starting with `"`. Returns (value, remainder).
fn parse_basic_string(s: &str, line_no: usize) -> CfgResult<(String, &str)> {
    let bytes: Vec<(usize, char)> = s.char_indices().collect();
    if bytes.is_empty() || bytes[0].1 != '"' {
        return err(format!("line {line_no}: expected string"));
    }
    let mut out = String::new();
    let mut i = 1;
    while i < bytes.len() {
        let (p, c) = bytes[i];
        match c {
            '"' => return Ok((out, &s[p + 1..])),
            '\\' => {
                let (_, esc) = bytes.get(i + 1).ok_or_else(|| {
                    ConfigError(format!("line {line_no}: unterminated escape in string"))
                })?;
                match esc {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    'b' => out.push('\u{8}'),
                    'f' => out.push('\u{c}'),
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    'u' | 'U' => {
                        let width = if *esc == 'u' { 4 } else { 8 };
                        let hex: String = bytes
                            .get(i + 2..i + 2 + width)
                            .map(|slice| slice.iter().map(|(_, c)| *c).collect())
                            .unwrap_or_default();
                        if hex.len() != width || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
                            return err(format!("line {line_no}: invalid unicode escape"));
                        }
                        let cp = u32::from_str_radix(&hex, 16)
                            .map_err(|_| ConfigError(format!("line {line_no}: invalid \\u escape")))?;
                        out.push(
                            char::from_u32(cp).ok_or_else(|| {
                                ConfigError(format!("line {line_no}: invalid code point"))
                            })?,
                        );
                        i += 1 + width;
                    }
                    other => {
                        return err(format!(
                            "line {line_no}: unknown escape `\\{other}` in string"
                        ))
                    }
                }
                i += 1;
            }
            _ => out.push(c),
        }
        i += 1;
    }
    err(format!("line {line_no}: unterminated string"))
}

/// Parse a literal string starting with `'`. Returns (value, remainder).
fn parse_literal_string(s: &str, line_no: usize) -> CfgResult<(String, &str)> {
    let end = s[1..]
        .find('\'')
        .map(|p| p + 1)
        .ok_or_else(|| ConfigError(format!("line {line_no}: unterminated literal string")))?;
    Ok((s[1..end].to_string(), &s[end + 1..]))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
# sample configuration
[server]
bind = "127.0.0.1:9000"
cooldown_secs = 600
upstream_timeout_secs = 120

[providers.deepseek]
base_url = "https://api.deepseek.com/v1"
api_key_env = "DEEPSEEK_API_KEY"

[providers.openrouter]
base_url = "https://openrouter.ai/api/v1"   # trailing comment
api_key_env = "OPENROUTER_API_KEY"
api_key_header = "Authorization"
api_key_prefix = "Bearer "
[providers.openrouter.headers]
HTTP-Referer = "https://example.com"
X-Title = "SimpleApi"

[models]
"gpt-4o" = [
  "openrouter:openai/gpt-4o",
  "deepseek:deepseek-chat",   # inline comment inside array
]
deepseek-chat = ["deepseek:deepseek-chat"]
"llama-3.3-70b" = ["deepseek:deepseek-chat"]
"#;

    #[test]
    fn parses_sample_config() {
        let cfg = Config::parse(SAMPLE).unwrap();
        assert_eq!(cfg.server.bind, "127.0.0.1:9000");
        assert_eq!(cfg.server.cooldown_secs, 600);
        assert_eq!(cfg.server.upstream_timeout_secs, 120);
        assert_eq!(cfg.providers.len(), 2);
        let ds = &cfg.providers["deepseek"];
        assert_eq!(ds.base_url, "https://api.deepseek.com/v1");
        assert_eq!(ds.api_key_env, "DEEPSEEK_API_KEY");
        assert_eq!(ds.api_key_header, "Authorization");
        let or = &cfg.providers["openrouter"];
        assert_eq!(or.headers["HTTP-Referer"], "https://example.com");
        assert_eq!(or.headers["X-Title"], "SimpleApi");
        let gpt = &cfg.models["gpt-4o"];
        assert_eq!(gpt.len(), 2);
        assert_eq!(gpt[0].provider, "openrouter");
        assert_eq!(gpt[0].model, "openai/gpt-4o");
        assert_eq!(gpt[1].provider, "deepseek");
        assert_eq!(cfg.models["deepseek-chat"][0].model, "deepseek-chat");
        // Aliases containing dots must survive intact.
        assert_eq!(cfg.models["llama-3.3-70b"][0].model, "deepseek-chat");
    }

    #[test]
    fn defaults_applied() {
        let cfg = Config::parse(
            r#"
[providers.p]
base_url = "http://localhost:1234/v1"
api_key_env = "P_KEY"
[models]
m = ["p:x"]
"#,
        )
        .unwrap();
        assert_eq!(cfg.server.bind, "127.0.0.1:8080");
        assert_eq!(cfg.server.cooldown_secs, 3600);
        assert_eq!(cfg.server.max_body_mb, 32);
        assert!(cfg.server.gateway_api_key_env.is_none());
        assert_eq!(cfg.providers["p"].api_key_prefix, "Bearer ");
    }

    #[test]
    fn rejects_unknown_provider_in_route() {
        let e = Config::parse(
            r#"
[providers.p]
base_url = "http://x/v1"
api_key_env = "K"
[models]
m = ["nope:x"]
"#,
        )
        .unwrap_err();
        assert!(e.0.contains("unknown provider `nope`"), "got: {}", e.0);
    }

    #[test]
    fn rejects_bad_fallback_format() {
        let e = Config::parse(
            r#"
[providers.p]
base_url = "http://x/v1"
api_key_env = "K"
[models]
m = ["just-a-model-name"]
"#,
        )
        .unwrap_err();
        assert!(e.0.contains("provider:model"), "got: {}", e.0);
    }

    #[test]
    fn rejects_inline_table_with_hint() {
        let e = Config::parse(
            r#"
[providers.p]
base_url = "http://x/v1"
api_key_env = "K"
[models]
m = [{ provider = "p", model = "x" }]
"#,
        )
        .unwrap_err();
        assert!(e.0.contains("inline tables"), "got: {}", e.0);
    }

    #[test]
    fn rejects_array_of_tables_with_hint() {
        let e = Config::parse(
            r#"
[providers.p]
base_url = "http://x/v1"
api_key_env = "K"
[[models]]
name = "m"
"#,
        )
        .unwrap_err();
        assert!(e.0.contains("array-of-tables"), "got: {}", e.0);
    }

    #[test]
    fn rejects_bad_base_url_scheme() {
        let e = Config::parse(
            r#"
[providers.p]
base_url = "ftp://x"
api_key_env = "K"
[models]
m = ["p:x"]
"#,
        )
        .unwrap_err();
        assert!(e.0.contains("http"), "got: {}", e.0);
    }

    #[test]
    fn rejects_empty_models() {
        let e = Config::parse(
            r#"
[providers.p]
base_url = "http://x/v1"
api_key_env = "K"
[models]
"#,
        )
        .unwrap_err();
        assert!(e.0.contains("no models"), "got: {}", e.0);
    }

    #[test]
    fn rejects_unknown_server_key() {
        let e = Config::parse(
            r#"
[server]
bindd = "127.0.0.1:1"
[providers.p]
base_url = "http://x/v1"
api_key_env = "K"
[models]
m = ["p:x"]
"#,
        )
        .unwrap_err();
        assert!(e.0.contains("server.bindd"), "got: {}", e.0);
    }

    #[test]
    fn rejects_unknown_top_level_section() {
        let e = Config::parse(
            r#"
[servers]
bind = "x"
[providers.p]
base_url = "http://x/v1"
api_key_env = "K"
[models]
m = ["p:x"]
"#,
        )
        .unwrap_err();
        assert!(e.0.contains("unknown config section"), "got: {}", e.0);
    }

    #[test]
    fn handles_escaped_strings_and_hash_in_string() {
        let cfg = Config::parse(
            r#"
[providers.p]
base_url = "http://x/v1"
api_key_env = "K"
[providers.p.headers]
X-Note = "a \"quoted\" value # not a comment"
[models]
m = ["p:x"]
"#,
        )
        .unwrap();
        assert_eq!(
            cfg.providers["p"].headers["X-Note"],
            "a \"quoted\" value # not a comment"
        );
    }

    #[test]
    fn literal_strings_supported() {
        let cfg = Config::parse(
            r#"
[providers.p]
base_url = 'http://x/v1'
api_key_env = 'K'
[models]
m = ['p:x']
"#,
        )
        .unwrap();
        assert_eq!(cfg.providers["p"].base_url, "http://x/v1");
    }

    #[test]
    fn duplicate_key_is_an_error() {
        let e = Config::parse(
            r#"
[server]
bind = "a:1"
bind = "b:2"
[providers.p]
base_url = "http://x/v1"
api_key_env = "K"
[models]
m = ["p:x"]
"#,
        )
        .unwrap_err();
        assert!(e.0.contains("duplicate"), "got: {}", e.0);
    }

    #[test]
    fn gateway_api_key_env_parsed() {
        let cfg = Config::parse(
            r#"
[server]
gateway_api_key_env = "SIMPLEAPI_KEY"
[providers.p]
base_url = "http://x/v1"
api_key_env = "K"
[models]
m = ["p:x"]
"#,
        )
        .unwrap();
        assert_eq!(cfg.server.gateway_api_key_env.as_deref(), Some("SIMPLEAPI_KEY"));
    }

    #[test]
    fn dotted_model_alias_supported() {
        let cfg = Config::parse(
            r#"
[providers.p]
base_url = "http://x/v1"
api_key_env = "K"
[models]
"gpt.4o-mini" = ["p:x"]
"qwen2.5-coder-32b" = ["p:y"]
"#,
        )
        .unwrap();
        assert_eq!(cfg.models["gpt.4o-mini"][0].model, "x");
        assert_eq!(cfg.models["qwen2.5-coder-32b"][0].model, "y");
    }

    #[test]
    fn nested_models_key_rejected() {
        let e = Config::parse(
            r#"
[providers.p]
base_url = "http://x/v1"
api_key_env = "K"
[models]
"outer" = ["p:x"]
[models.inner]
x = ["p:y"]
"#,
        )
        .unwrap_err();
        assert!(e.0.contains("nested"), "got: {}", e.0);
    }

    #[test]
    fn cooldown_scope_and_quota_patterns_parsed() {
        let cfg = Config::parse(
            r#"
[server]
cooldown_scope = "provider"
quota_patterns = ["plumbus budget", "zork limit"]
[providers.p]
base_url = "http://x/v1"
api_key_env = "K"
[models]
m = ["p:x"]
"#,
        )
        .unwrap();
        assert_eq!(cfg.server.cooldown_scope, CooldownScope::Provider);
        assert_eq!(
            cfg.server.quota_patterns,
            vec!["plumbus budget".to_string(), "zork limit".to_string()]
        );
        // Defaults when omitted.
        let cfg = Config::parse(
            r#"
[providers.p]
base_url = "http://x/v1"
api_key_env = "K"
[models]
m = ["p:x"]
"#,
        )
        .unwrap();
        assert_eq!(cfg.server.cooldown_scope, CooldownScope::Model);
        assert!(cfg.server.quota_patterns.is_empty());
    }

    #[test]
    fn rejects_invalid_cooldown_scope() {
        let e = Config::parse(
            r#"
[server]
cooldown_scope = "everything"
[providers.p]
base_url = "http://x/v1"
api_key_env = "K"
[models]
m = ["p:x"]
"#,
        )
        .unwrap_err();
        assert!(e.0.contains("cooldown_scope"), "got: {}", e.0);
    }

    #[test]
    fn rejects_non_string_quota_patterns() {
        let e = Config::parse(
            r#"
[server]
quota_patterns = ["ok", 42]
[providers.p]
base_url = "http://x/v1"
api_key_env = "K"
[models]
m = ["p:x"]
"#,
        )
        .unwrap_err();
        assert!(e.0.contains("quota_patterns"), "got: {}", e.0);
    }

    #[test]
    fn bool_value_parsed() {
        // Booleans are accepted by the parser even though current keys don't
        // use them — guards the value grammar.
        let flat = parse_toml("flag = true\n").unwrap();
        assert_eq!(flat["flag"], Val::Bool(true));
        let flat = parse_toml("n = -42\n").unwrap();
        assert_eq!(flat["n"], Val::Int(-42));
        let flat = parse_toml("n = 1_000\n").unwrap();
        assert_eq!(flat["n"], Val::Int(1000));
    }

    #[test]
    fn get_opt_bool_works() {
        let mut m = BTreeMap::new();
        m.insert("x".to_string(), Val::Bool(false));
        assert_eq!(get_opt_bool(&m, &["x"]).unwrap(), Some(false));
        assert_eq!(get_opt_bool(&m, &["y"]).unwrap(), None);
    }
}
