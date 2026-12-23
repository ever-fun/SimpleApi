//! Built-in web setup UI.
//!
//! `GET /` and `GET /setup` render a single-page form app; `POST
//! /api/setup/provider` and `POST /api/setup/model` append entries to the
//! config file (via [`crate::setup`]'s validated editors) and hot-reload the
//! running gateway, so changes take effect without a restart.
//!
//! The state endpoint never returns key material — only a status string
//! (`inline`, `env NAME`, ...).

use crate::handler::AppState;
use crate::jsonutil;
use crate::setup;

/// GET /api/setup/state — what the page renders from.
pub fn state_json(state: &AppState) -> String {
    let cfg = state.config();
    let mut providers = String::new();
    for (name, p) in &cfg.providers {
        let env_set = !p.api_key_env.is_empty()
            && std::env::var(&p.api_key_env)
                .map(|v| !v.is_empty())
                .unwrap_or(false);
        let key_status = match p.resolved_key() {
            Some(_) if env_set => format!("env {}", p.api_key_env),
            Some(_) => "inline".to_string(),
            None if !p.api_key_env.is_empty() => format!("env {} (not set)", p.api_key_env),
            None => "no key".to_string(),
        };
        providers.push_str(&format!(
            "{{\"name\":{},\"base_url\":{},\"key_status\":{}}},",
            jsonutil::escape_json(name),
            jsonutil::escape_json(&p.base_url),
            jsonutil::escape_json(&key_status)
        ));
    }
    if providers.ends_with(',') {
        providers.pop();
    }

    let mut models = String::new();
    for (alias, entries) in &cfg.models {
        let list = entries
            .iter()
            .map(|e| format!("{}", jsonutil::escape_json(&format!("{}:{}", e.provider, e.model))))
            .collect::<Vec<_>>()
            .join(",");
        models.push_str(&format!(
            "{{\"alias\":{},\"entries\":[{}]}}",
            jsonutil::escape_json(alias),
            list
        ));
        models.push(',');
    }
    if models.ends_with(',') {
        models.pop();
    }

    let err = match state.config_error() {
        Some(e) => format!("{}", jsonutil::escape_json(&e)),
        None => "null".to_string(),
    };
    let scope = match cfg.server.cooldown_scope {
        crate::config::CooldownScope::Model => "model",
        crate::config::CooldownScope::Provider => "provider",
    };

    format!(
        "{{\"config_path\":{},\"config_error\":{},\"bind\":{},\"cooldown_scope\":{},\
         \"providers\":[{}],\"models\":[{}]}}",
        jsonutil::escape_json(&state.config_path().display().to_string()),
        err,
        jsonutil::escape_json(&cfg.server.bind),
        jsonutil::escape_json(scope),
        providers,
        models
    )
}

/// POST /api/setup/provider — body: {name, base_url, api_key?, api_key_env?}.
pub fn add_provider(state: &AppState, body: &[u8]) -> (u16, String) {
    let Some(name) = jsonutil::top_level_string(body, "name") else {
        return bad("missing field `name`");
    };
    let Some(base_url) = jsonutil::top_level_string(body, "base_url") else {
        return bad("missing field `base_url`");
    };
    let key = jsonutil::top_level_string(body, "api_key")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let env = jsonutil::top_level_string(body, "api_key_env")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if key.is_none() && env.is_none() {
        return bad("provide `api_key` or `api_key_env`");
    }

    let src = current_src(state);
    match setup::add_provider(&src, &name, &base_url, key.as_deref(), env.as_deref()) {
        Ok(new) => save_and_reload(state, new, &format!("provider `{name}` added")),
        Err(e) => bad(&e),
    }
}

/// POST /api/setup/model — body: {alias, entries: ["provider:model", ...]}.
pub fn add_model(state: &AppState, body: &[u8]) -> (u16, String) {
    let Some(alias) = jsonutil::top_level_string(body, "alias") else {
        return bad("missing field `alias`");
    };
    let Some(entries) = jsonutil::top_level_string_array(body, "entries") else {
        return bad("missing field `entries` (array of \"provider:model\" strings)");
    };
    let entries: Vec<String> = entries
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if entries.is_empty() {
        return bad("the fallback chain needs at least one `provider:model` entry");
    }

    let src = current_src(state);
    match setup::add_model(&src, &alias, &entries) {
        Ok(new) => save_and_reload(state, new, &format!("model alias `{alias}` added")),
        Err(e) => bad(&e),
    }
}

fn bad(msg: &str) -> (u16, String) {
    (400, format!("{{\"ok\":false,\"error\":{}}}", jsonutil::escape_json(msg)))
}

fn ok(msg: &str) -> (u16, String) {
    (200, format!("{{\"ok\":true,\"message\":{}}}", jsonutil::escape_json(msg)))
}

fn current_src(state: &AppState) -> String {
    std::fs::read_to_string(state.config_path()).unwrap_or_else(|_| setup::HEADER.to_string())
}

fn save_and_reload(state: &AppState, new_src: String, msg: &str) -> (u16, String) {
    let path = state.config_path();
    if let Err(e) = std::fs::write(path, &new_src) {
        return (
            500,
            format!(
                "{{\"ok\":false,\"error\":{}}}",
                jsonutil::escape_json(&format!("cannot write {}: {e}", path.display()))
            ),
        );
    }
    match state.reload_config() {
        Ok(()) => ok(msg),
        Err(e) => (
            500,
            format!(
                "{{\"ok\":false,\"error\":{}}}",
                jsonutil::escape_json(&format!("saved, but reload failed: {e}"))
            ),
        ),
    }
}

// ---------------------------------------------------------------------------
// The page
// ---------------------------------------------------------------------------

pub fn page() -> &'static str {
    r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>SimpleApi — Setup</title>
<style>
:root{
  --bg:#0d1117;--card:#161b22;--border:#30363d;--fg:#e6edf3;--muted:#8b949e;
  --accent:#4d9fec;--ok:#3fb950;--err:#f85149;--chip:#21262d;
  --mono:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;
}
*{box-sizing:border-box}
body{margin:0;background:var(--bg);color:var(--fg);font:15px/1.5 system-ui,-apple-system,"Segoe UI",Roboto,sans-serif}
header{padding:18px 24px;border-bottom:1px solid var(--border);display:flex;align-items:center;gap:14px;flex-wrap:wrap}
header h1{margin:0;font-size:19px;letter-spacing:-.01em}
header .sub{color:var(--muted);font-size:13px}
header .spacer{flex:1}
main{max-width:1100px;margin:0 auto;padding:22px 16px 70px;display:grid;gap:18px;grid-template-columns:1fr 1fr;align-items:start}
@media(max-width:900px){main{grid-template-columns:1fr}}
.card{background:var(--card);border:1px solid var(--border);border-radius:10px;padding:20px}
.card h2{margin:0 0 2px;font-size:16px}
.card .hint{color:var(--muted);font-size:13px;margin:2px 0 14px}
.wide{grid-column:1/-1}
label{display:block;font-size:11px;color:var(--muted);margin:12px 0 4px;text-transform:uppercase;letter-spacing:.05em}
input,select{width:100%;padding:8px 10px;background:var(--bg);border:1px solid var(--border);border-radius:6px;color:var(--fg);font-size:14px}
input:focus,select:focus{outline:none;border-color:var(--accent)}
input::placeholder{color:#484f58}
.row{display:flex;gap:8px;align-items:center;margin-bottom:8px}
.row select{flex:0 0 38%;font-family:var(--mono);font-size:13px}
.row .colon{color:var(--muted);font-family:var(--mono)}
.row input{flex:1;font-family:var(--mono);font-size:13px}
button{background:var(--accent);border:0;color:#fff;font-weight:600;padding:9px 15px;border-radius:6px;cursor:pointer;font-size:14px}
button:hover{filter:brightness(1.12)}
button.ghost{background:transparent;border:1px solid var(--border);color:var(--muted);font-weight:500;padding:6px 11px;font-size:13px}
button.del{background:transparent;border:0;color:var(--muted);font-size:15px;padding:2px 8px}
button.del:hover{color:var(--err);filter:none}
.radios{display:flex;gap:16px;margin-top:12px;font-size:14px}
.radios label{text-transform:none;margin:0;color:var(--fg);font-size:14px;display:flex;gap:6px;align-items:center;cursor:pointer}
.radios input{width:auto}
table{width:100%;border-collapse:collapse;font-size:14px;margin-top:6px}
th,td{text-align:left;padding:8px 6px;border-bottom:1px solid var(--border);vertical-align:top}
th{color:var(--muted);font-size:11px;text-transform:uppercase;letter-spacing:.05em}
tr:last-child td{border-bottom:0}
.mono{font-family:var(--mono);font-size:13px}
.muted{color:var(--muted)}
.chip{display:inline-block;background:var(--chip);border:1px solid var(--border);border-radius:20px;padding:2px 10px;font-family:var(--mono);font-size:12px;margin:3px 0}
.arrow{color:var(--muted);margin:0 6px;font-size:12px}
#banner{display:none;max-width:1100px;margin:14px auto -8px;padding:10px 16px;border-radius:8px;font-size:14px;width:calc(100% - 32px)}
#banner.okb{display:block;background:#0f2e1a;border:1px solid #2ea04366;color:#3fb950}
#banner.badb{display:block;background:#2d1214;border:1px solid #f8514966;color:#f85149}
.empty{color:var(--muted);font-style:italic;font-size:13px;padding:4px 0}
.foot{color:var(--muted);font-size:12.5px;margin-top:14px;border-top:1px solid var(--border);padding-top:10px}
code{background:var(--chip);padding:1px 6px;border-radius:4px;font-family:var(--mono);font-size:12.5px}
pre{background:var(--bg);border:1px solid var(--border);border-radius:6px;padding:12px;overflow:auto;font-size:12.5px;font-family:var(--mono);margin:8px 0 0;color:#c9d1d9}
.errbox{background:#2d1214;border:1px solid #f8514966;color:#f85149;border-radius:6px;padding:10px 12px;font-size:13.5px;margin-bottom:12px;white-space:pre-wrap}
.steps{display:grid;gap:10px;grid-template-columns:repeat(auto-fit,minmax(240px,1fr));margin-top:6px}
.step{background:var(--bg);border:1px solid var(--border);border-radius:8px;padding:12px 14px;font-size:13.5px}
.step b{display:block;font-size:12px;color:var(--muted);text-transform:uppercase;letter-spacing:.05em;margin-bottom:6px}
.badge{display:inline-block;font-size:11px;border:1px solid var(--border);border-radius:20px;padding:1px 9px;color:var(--muted)}
</style>
</head>
<body>
<header>
  <h1>SimpleApi</h1>
  <span class="sub">setup — add your providers and models; nothing is pre-listed</span>
  <span class="spacer"></span>
  <span class="badge" id="bindbadge"></span>
  <button class="ghost" onclick="refresh()">&#8635; Refresh</button>
</header>
<div id="banner"></div>
<main>

<section class="card">
  <h2>Provider</h2>
  <p class="hint">Any OpenAI-compatible endpoint: its base URL plus your API key.</p>
  <div class="errbox" id="perr" style="display:none"></div>
  <form id="pform" autocomplete="off">
    <label>Name</label>
    <input id="pname" placeholder="e.g. amd-token" required>
    <label>Base URL</label>
    <input id="purl" placeholder="https://api.example.com/v1" required>
    <div class="radios">
      <label><input type="radio" name="km" value="inline" checked> API key</label>
      <label><input type="radio" name="km" value="env"> Env variable</label>
    </div>
    <div id="keyin">
      <label>API key</label>
      <input id="pkey" type="password" placeholder="paste your key (stored in config.toml — gitignored)">
    </div>
    <div id="envin" style="display:none">
      <label>Environment variable name</label>
      <input id="penv" placeholder="e.g. MY_PROVIDER_KEY">
    </div>
    <p style="margin:16px 0 0"><button type="submit">Add provider</button></p>
  </form>
  <h2 style="margin-top:24px">Configured providers</h2>
  <div id="plist"></div>
  <p class="foot">To remove or edit an entry, change <code id="cpath1"></code> directly — or re-run <code>simpleapi setup</code>.</p>
</section>

<section class="card">
  <h2>Model alias</h2>
  <p class="hint">What clients send as <code>model</code>, plus the order to try when a
  provider hits a rate limit or daily quota. Steps run top to bottom.</p>
  <div class="errbox" id="merr" style="display:none"></div>
  <form id="mform" autocomplete="off">
    <label>Alias</label>
    <input id="malias" placeholder="e.g. free-chat" required>
    <label>Fallback chain</label>
    <div id="mrows"></div>
    <p style="margin:6px 0 0">
      <button type="button" class="ghost" onclick="addRow()">+ Add step</button>
    </p>
    <p style="margin:14px 0 0"><button type="submit">Add model alias</button></p>
  </form>
  <h2 style="margin-top:24px">Configured aliases</h2>
  <div id="mlist"></div>
  <p class="foot">A daily-limit or rate-limit error on a step cools it down
  (<span class="mono" id="scope"></span> scope) and the next request moves to the next step.</p>
</section>

<section class="card wide">
  <h2>Try it</h2>
  <p class="hint">Send a real request through your fallback chain — no terminal or curl needed.</p>
  <div class="row" style="gap:10px;flex-wrap:wrap;margin-bottom:10px">
    <select id="tmodel" style="flex:0 1 260px;width:auto;min-width:200px;font-family:var(--mono)"></select>
    <input id="tmsg" value="hi" style="flex:1 1 300px" placeholder="message to send">
    <button type="button" onclick="sendTest()">Send test request</button>
  </div>
  <div id="tresult" class="empty">nothing sent yet</div>
</section>

<section class="card wide">
  <h2>Gateway status</h2>
  <p class="hint">Live counters since start — attempts, errors, latency percentiles and
  active cooldowns, from <code>GET /v1/stats</code>.</p>
  <div id="statsbox" class="empty">loading&hellip;</div>
</section>

<section class="card wide">
  <h2>Next steps</h2>
  <div id="cfgerr"></div>
  <div class="steps">
    <div class="step"><b>1 &middot; Validate</b><code>simpleapi --check</code></div>
    <div class="step"><b>2 &middot; Run</b><code>simpleapi</code><div class="muted" style="margin-top:6px">changes made here apply immediately — no restart needed</div></div>
    <div class="step"><b>3 &middot; Try it</b><pre id="curl"></pre></div>
  </div>
</section>

</main>
<script>
let S = {providers:[], models:[]};

function $(id){ return document.getElementById(id); }
function esc(s){ return String(s).replace(/[&<>"]/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;'}[c])); }

function banner(ok, msg){
  const b = $('banner');
  b.className = ok ? 'okb' : 'badb';
  b.textContent = msg;
  clearTimeout(banner._t);
  banner._t = setTimeout(() => { b.className = ''; }, 4000);
}

async function api(path, method, body){
  const opts = {method: method || 'GET'};
  if (body !== undefined){ opts.headers = {'Content-Type':'application/json'}; opts.body = JSON.stringify(body); }
  const r = await fetch(path, opts);
  let j = null;
  try { j = await r.json(); } catch(e) {}
  if (!r.ok) throw new Error((j && j.error) || ('HTTP ' + r.status));
  return j;
}

function providerOptions(sel){
  if (!S.providers.length) return '<option value="">(add a provider first)</option>';
  return S.providers.map(p =>
    '<option value="' + esc(p.name) + '"' + (sel === p.name ? ' selected' : '') + '>' + esc(p.name) + '</option>'
  ).join('');
}

function addRow(prov, model){
  const d = document.createElement('div');
  d.className = 'row';
  d.innerHTML = '<select>' + providerOptions(prov || '') + '</select>' +
    '<span class="colon">:</span>' +
    '<input placeholder="model id upstream" value="' + esc(model || '') + '">' +
    '<button type="button" class="del" title="remove" onclick="delRow(this)">&#10005;</button>';
  $('mrows').appendChild(d);
}
function delRow(btn){
  const rows = $('mrows').children;
  if (rows.length > 1) btn.parentNode.remove();
}
function firstRowValues(){
  const row = $('mrows').children[0];
  if (!row) return ['', ''];
  return [row.children[0].value, row.children[2].value];
}

function render(){
  // Rebuild the provider dropdowns in existing fallback-chain rows — rows
  // are created before the first state load, so without this they would
  // keep showing "(add a provider first)" forever.
  document.querySelectorAll('#mrows .row').forEach(row => {
    const sel = row.children[0];
    const cur = sel.value;
    sel.innerHTML = providerOptions(S.providers.some(p => p.name === cur) ? cur : '');
  });
  fillTestModels();
  // providers
  if (!S.providers.length){
    $('plist').innerHTML = '<div class="empty">none yet — add your first provider above</div>';
  } else {
    $('plist').innerHTML = '<table><tr><th>Name</th><th>Base URL</th><th>Key</th></tr>' +
      S.providers.map(p =>
        '<tr><td class="mono">' + esc(p.name) + '</td><td class="mono muted">' + esc(p.base_url) +
        '</td><td class="mono">' + esc(p.key_status) + '</td></tr>').join('') + '</table>';
  }
  // models
  if (!S.models.length){
    $('mlist').innerHTML = '<div class="empty">none yet — add your first alias above</div>';
  } else {
    $('mlist').innerHTML = S.models.map(m =>
      '<div style="margin:8px 0"><span class="chip">' + esc(m.alias) + '</span><br>' +
      m.entries.map((e, i) => (i ? '<span class="arrow">&#9656;</span>' : '') +
        '<span class="chip">' + esc(e) + '</span>').join('') + '</div>').join('');
  }
  // header badge + scope + path
  $('bindbadge').textContent = S.bind || '';
  $('scope').textContent = S.cooldown_scope || '';
  $('cpath1').textContent = S.config_path || 'config.toml';
  // config error banner
  $('cfgerr').innerHTML = S.config_error ?
    '<div class="errbox">Config file problem: ' + esc(S.config_error) +
    '<br>Fix it below or in the file — the gateway is running with defaults until then.</div>' : '';
  // curl example
  const alias = S.models.length ? S.models[0].alias : 'YOUR-ALIAS';
  const origin = location.origin;
  const json = '{"model":"' + alias + '","messages":[{"role":"user","content":"hi"}]}';
  if (/Win/i.test(navigator.userAgent || '')) {
    // cmd.exe: double quotes, no single quotes, no backslash continuations.
    $('curl').textContent = 'curl ' + origin + '/v1/chat/completions' +
      ' -H "Content-Type: application/json"' +
      ' -d "' + json.replace(/"/g, '\\"') + '"';
  } else {
    $('curl').textContent = 'curl ' + origin + '/v1/chat/completions' +
      " -H 'Content-Type: application/json'" +
      " -d '" + json + "'";
  }
}

async function refresh(){
  try { S = await api('/api/setup/state'); render(); }
  catch(e){ banner(false, 'Cannot reach gateway: ' + e.message); }
  await refreshStats();
}

function fillTestModels(){
  const el = $('tmodel');
  if (!el) return;
  const cur = el.value;
  el.innerHTML = S.models.length
    ? S.models.map(m => '<option value="' + esc(m.alias) + '"' + (m.alias === cur ? ' selected' : '') + '>' + esc(m.alias) + '</option>').join('')
    : '<option value="">(add a model alias first)</option>';
}

async function sendTest(){
  const model = $('tmodel').value;
  if (!model){ banner(false, 'Add a model alias first — then pick it here.'); return; }
  const box = $('tresult');
  box.className = '';
  box.innerHTML = 'sending\u2026';
  const t0 = performance.now();
  try {
    const r = await fetch('/v1/chat/completions', {
      method: 'POST',
      headers: {'Content-Type':'application/json'},
      body: JSON.stringify({model: model, messages: [{role:'user', content: $('tmsg').value || 'hi'}]})
    });
    const ms = Math.round(performance.now() - t0);
    const via = r.headers.get('x-simpleapi-via') || '';
    const rid = r.headers.get('x-request-id') || '';
    let text = '';
    try {
      const j = await r.json();
      text = (j.choices && j.choices[0] && j.choices[0].message && j.choices[0].message.content)
        || (j.error && j.error.message) || JSON.stringify(j);
    } catch(e) { text = '(could not parse response)'; }
    const head = (r.ok ? '\u2713 ' : '\u2717 ') + r.status + ' \u00b7 ' + ms + 'ms';
    const meta = (via ? ' \u00b7 via ' + esc(via) : '') + (rid ? ' \u00b7 id ' + esc(rid) : '');
    box.innerHTML = '<div style="font-weight:600;color:' + (r.ok ? 'var(--ok)' : 'var(--err)') + '">' +
      head + '</div>' + (meta ? '<div class="mono muted" style="font-size:12.5px">' + meta + '</div>' : '') +
      '<pre>' + esc(String(text).slice(0, 1200)) + '</pre>';
  } catch(e) {
    box.innerHTML = '<div style="color:var(--err);font-weight:600">\u2717 ' + esc(e.message) + '</div>';
  }
}

function renderStats(st){
  let head = '<div class="muted" style="font-size:12.5px;margin-bottom:6px">uptime ' +
    st.uptime_secs + 's &middot; chat requests ' + st.requests + '</div>';
  if (!st.providers || !st.providers.length){
    $('statsbox').innerHTML = head +
      '<div class="empty">no upstream attempts yet — send a chat request, then Refresh</div>';
    return;
  }
  let html = head + '<table><tr><th>Provider</th><th>OK / attempts</th><th>Errors</th>' +
    '<th>Latency p50 / p95</th><th>Cooldown</th></tr>';
  for (const p of st.providers){
    const errs = Object.entries(p.errors || {}).map(([k,v]) => esc(k) + ' &times;' + v).join(', ') || '&mdash;';
    const cd = p.cooldown_secs > 0
      ? '<span class="chip" style="border-color:#d29922;color:#d29922">cooling ' + p.cooldown_secs + 's</span>'
      : '&mdash;';
    html += '<tr><td class="mono">' + esc(p.name) + '</td><td>' + p.ok + ' / ' + p.attempts +
      '</td><td class="muted">' + errs + '</td><td class="mono">' + p.p50_ms + ' / ' + p.p95_ms +
      'ms</td><td>' + cd + '</td></tr>';
  }
  html += '</table>';
  $('statsbox').innerHTML = html;
}

async function refreshStats(){
  try {
    renderStats(await api('/v1/stats'));
  } catch(e){
    $('statsbox').innerHTML = '<div class="empty">stats unavailable: ' + esc(e.message) + '</div>';
  }
}

document.querySelectorAll('input[name=km]').forEach(r => r.addEventListener('change', () => {
  const inline = document.querySelector('input[name=km]:checked').value === 'inline';
  $('keyin').style.display = inline ? '' : 'none';
  $('envin').style.display = inline ? 'none' : '';
}));

$('pform').addEventListener('submit', async (ev) => {
  ev.preventDefault();
  $('perr').style.display = 'none';
  const inline = document.querySelector('input[name=km]:checked').value === 'inline';
  const body = {name: $('pname').value.trim(), base_url: $('purl').value.trim()};
  if (inline) body.api_key = $('pkey').value.trim();
  else body.api_key_env = $('penv').value.trim();
  try {
    const r = await api('/api/setup/provider', 'POST', body);
    banner(true, r.message);
    $('pform').reset();
    await refresh();
  } catch(e){
    $('perr').textContent = e.message;
    $('perr').style.display = 'block';
  }
});

$('mform').addEventListener('submit', async (ev) => {
  ev.preventDefault();
  $('merr').style.display = 'none';
  const entries = Array.from($('mrows').children).map(row => {
    const p = row.children[0].value, m = row.children[2].value.trim();
    return p && m ? p + ':' + m : null;
  }).filter(Boolean);
  if (!entries.length){
    $('merr').textContent = 'Fill in at least one provider + model id row.';
    $('merr').style.display = 'block';
    return;
  }
  try {
    const r = await api('/api/setup/model', 'POST', {alias: $('malias').value.trim(), entries: entries});
    banner(true, r.message);
    $('mform').reset();
    $('mrows').innerHTML = '';
    addRow(); addRow();
    await refresh();
  } catch(e){
    $('merr').textContent = e.message;
    $('merr').style.display = 'block';
  }
});

addRow(); addRow();
refresh();
</script>
</body>
</html>
"##
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::path::PathBuf;

    fn temp_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("simpleapi-ui-{tag}-{}.toml", std::process::id()))
    }

    fn state_for(path: &PathBuf) -> AppState {
        AppState::new(Config::empty(), path.clone(), None)
    }

    #[test]
    fn add_provider_then_state_reflects_it_without_key_leak() {
        let path = temp_path("prov");
        let _ = std::fs::remove_file(&path);
        let state = state_for(&path);

        let body = br#"{"name":"p1","base_url":"https://a.example/v1","api_key":"sk-super-secret"}"#;
        let (status, resp) = add_provider(&state, body);
        assert_eq!(status, 200, "resp: {resp}");
        assert!(resp.contains("\"ok\":true"));

        let json = state_json(&state);
        assert!(json.contains("\"name\":\"p1\""), "json: {json}");
        assert!(json.contains("\"key_status\":\"inline\""), "json: {json}");
        assert!(!json.contains("sk-super-secret"), "key must never be in state: {json}");

        // File written and reloadable.
        let file = std::fs::read_to_string(&path).unwrap();
        assert!(file.contains("api_key = \"sk-super-secret\""));
        assert!(state.config().providers.contains_key("p1"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn add_provider_env_style_and_validation_errors() {
        let path = temp_path("env");
        let _ = std::fs::remove_file(&path);
        let state = state_for(&path);

        let (s, _) = add_provider(&state, br#"{"name":"p2","base_url":"https://b.example/v1"}"#);
        assert_eq!(s, 400, "missing key must be rejected");

        let (s, r) = add_provider(
            &state,
            br#"{"name":"p2","base_url":"https://b.example/v1","api_key_env":"P2_KEY"}"#,
        );
        assert_eq!(s, 200, "r: {r}");
        let json = state_json(&state);
        assert!(json.contains("env P2_KEY"), "json: {json}");

        // Duplicate rejected with 400, not a crash.
        let (s, r) = add_provider(
            &state,
            br#"{"name":"p2","base_url":"https://c.example/v1","api_key":"k"}"#,
        );
        assert_eq!(s, 400, "r: {r}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn add_model_roundtrip_and_hot_reload() {
        let path = temp_path("model");
        let _ = std::fs::remove_file(&path);
        let state = state_for(&path);

        add_provider(&state, br#"{"name":"p","base_url":"https://x.example/v1","api_key":"k"}"#);
        let (s, r) = add_model(
            &state,
            br#"{"alias":"my-alias","entries":["p:model-a","p:model-b"]}"#,
        );
        assert_eq!(s, 200, "r: {r}");

        let cfg = state.config();
        let entries = &cfg.models["my-alias"];
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].model, "model-a");

        // Unknown provider -> 400.
        let (s, _) = add_model(&state, br#"{"alias":"x","entries":["nope:m"]}"#);
        assert_eq!(s, 400);
        // Not an array -> 400.
        let (s, _) = add_model(&state, br#"{"alias":"x","entries":"p:m"}"#);
        assert_eq!(s, 400);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn state_reports_startup_config_error() {
        let path = temp_path("err");
        let state = AppState::new(Config::empty(), path, Some("line 3: bad syntax".into()));
        let json = state_json(&state);
        assert!(json.contains("\"config_error\":\"line 3: bad syntax\""), "json: {json}");
    }

    #[test]
    fn page_is_served_as_one_html_document() {
        let p = page();
        assert!(p.starts_with("<!doctype html>"));
        assert!(p.contains("/api/setup/provider"));
        assert!(p.contains("/api/setup/state"));
        // No accidental raw-string termination or unescaped script breakage.
        assert!(!p.contains("\"##"));
    }
}
