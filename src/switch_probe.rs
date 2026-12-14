//! `tbcollector switch-probe`: records what the game does when a person switches
//! profile by hand, to see what the automatic switch (session.rs) has to change.
//!
//! It opens the account's Chrome, notes where the page keeps its session (names and
//! types only, never values), asks GetLinkedAccountsInfo the way the switch does (a
//! read: nothing is navigated), then listens to every tab, iframe and worker of that
//! Chrome until Enter is pressed or the time is up: documents, XHR and fetch,
//! redirects, statuses, cookies the browser refused to send, console errors, new
//! targets. Tokens, cookies and anything that looks like one are masked before they
//! are written; the file goes to execution_logs/switch_probe_*.json.

use std::collections::{HashMap, HashSet};
use std::io::BufRead;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Map, Value as Json};

use crate::cdp;
use crate::cli::{EXIT_FAILED, EXIT_MISCONFIGURED, EXIT_OK};
use crate::config::ConfigManager;
use crate::session::SwitchBackend;

const SENSITIVE: &[&str] = &["token", "suid", "auth", "session", "sid", "secret", "pass", "sign", "hash", "jwt", "ticket",
                             "cookie", "code", "key", "device", "nonce", "csrf", "xsrf"];
/// Headers whose values are kept as they are.
const PLAIN_HEADERS: &[&str] = &["content-type", "x-rpc-method", "origin", "referer", "location", "sec-fetch-site",
                                 "sec-fetch-mode", "sec-fetch-dest", "content-length", "server", "cache-control",
                                 "access-control-allow-origin", "access-control-allow-credentials", "cf-ray",
                                 "x-frame-options", "content-security-policy", "cross-origin-opener-policy", "via"];
const SKIPPED_TYPES: &[&str] = &["Image", "Font", "Stylesheet", "Media", "Manifest", "TextTrack", "Ping", "CSPViolationReport"];
const GAME_TRAFFIC: &str = "rubens-";

fn is_sensitive(name: &str) -> bool {
    let n = name.to_lowercase();
    // "state" carries switchAccount and similar words: kept.
    SENSITIVE.iter().any(|s| n.contains(s)) && n != "state"
}

fn tokenish() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Za-z0-9_\-\.%+/=]{28,}").unwrap())
}

/// Text with anything token-like replaced by its length.
pub fn mask_text(text: &str) -> String {
    tokenish().replace_all(text, |c: &regex::Captures| format!("<{} chars>", c[0].len())).into_owned()
}

pub fn mask_value(name: &str, value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    if is_sensitive(name) || value.len() > 40 {
        return format!("<{} chars>", value.len());
    }
    mask_text(value)
}

/// An address with its query values and long path parts masked.
pub fn mask_url(raw: &str) -> String {
    if raw.starts_with("data:") || raw.starts_with("blob:") {
        return format!("{}<{} chars>", &raw[..5], raw.len());
    }
    let Ok(u) = url::Url::parse(raw) else { return mask_text(raw) };
    let pairs: Vec<(String, String)> = u.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
    let path = mask_text(u.path());
    let fragment = u.fragment().map(|f| mask_value("fragment", f));
    let mut out = format!("{}://{}{}", u.scheme(), u.host_str().unwrap_or(""), path);
    if !pairs.is_empty() {
        let q: Vec<String> = pairs.iter().map(|(k, v)| format!("{}={}", k, mask_value(k, v))).collect();
        out.push('?');
        out.push_str(&q.join("&"));
    }
    if let Some(f) = fragment {
        out.push('#');
        out.push_str(&f);
    }
    out
}

/// A JSON value with the strings under sensitive keys, and token-like strings, masked.
pub fn mask_json(v: &Json, key: &str) -> Json {
    match v {
        Json::Object(m) => Json::Object(m.iter().map(|(k, x)| (k.clone(), mask_json(x, k))).collect()),
        Json::Array(a) => Json::Array(a.iter().take(60).map(|x| mask_json(x, key)).collect()),
        Json::String(s) => Json::String(if is_sensitive(key) { format!("<{} chars>", s.len()) } else { mask_text(s) }),
        other => other.clone(),
    }
}

fn mask_headers(headers: &Json) -> Json {
    let Some(h) = headers.as_object() else { return json!({}) };
    let mut out = Map::new();
    for (name, value) in h {
        let n = name.to_lowercase();
        let v = value.as_str().unwrap_or("");
        let shown = if n == "cookie" {
            json!(v.split(';').map(|c| c.split('=').next().unwrap_or("").trim().to_string()).filter(|c| !c.is_empty()).collect::<Vec<_>>())
        } else if n == "set-cookie" {
            json!(v.split('\n').map(|c| {
                let mut parts = c.split(';');
                let name = parts.next().unwrap_or("").split('=').next().unwrap_or("").trim().to_string();
                let attrs: Vec<String> = parts.map(|p| p.trim().split('=').next().unwrap_or("").to_string()).filter(|a| !a.is_empty()).collect();
                format!("{} [{}]", name, attrs.join(","))
            }).collect::<Vec<_>>())
        } else if n == "location" || n == "referer" {
            json!(mask_url(v))
        } else if PLAIN_HEADERS.contains(&n.as_str()) {
            json!(crate::text::head(&mask_text(v), 300))
        } else {
            json!(format!("<{} chars>", v.len()))
        };
        out.insert(name.clone(), shown);
    }
    Json::Object(out)
}

fn mask_body(body: &str, mime: &str) -> Json {
    if let Ok(v) = serde_json::from_str::<Json>(body) {
        return mask_json(&v, "");
    }
    if mime.contains("x-www-form-urlencoded") || (!body.contains(' ') && body.contains('=') && body.len() < 4000) {
        let pairs: Vec<String> = url::form_urlencoded::parse(body.as_bytes())
            .map(|(k, v)| format!("{}={}", k, mask_value(&k, &v)))
            .collect();
        return json!(pairs);
    }
    if body.chars().take(200).any(|c| (c as u32) < 9) {
        return json!(format!("<binary {} bytes>", body.len()));
    }
    json!(crate::text::head(&mask_text(body), 1500))
}

// ------------------------------------------------------------ in the page

/// Where the page keeps its session: paths, types and lengths, never values.
const SNAPSHOT_JS: &str = r#"
(() => {
  const SENS = /token|suid|auth|session|sid|secret|pass|sign|hash|jwt|ticket|device|uid|user|account|tether|linked/i;
  const desc = (v) => {
    if (v === null) return 'null';
    if (v === undefined) return 'undefined';
    const t = typeof v;
    if (t === 'string') return 'string(' + v.length + ')';
    if (t === 'number' || t === 'boolean' || t === 'bigint') return t;
    if (Array.isArray(v)) return 'array(' + v.length + ')';
    if (t === 'function') return 'function';
    try { return 'object{' + Object.keys(v).slice(0, 12).join(',') + '}'; } catch (e) { return 'object'; }
  };
  const found = [];
  const seen = new WeakSet();
  const walk = (o, path, depth) => {
    if (!o || (typeof o !== 'object' && typeof o !== 'function') || depth > 4 || found.length > 400) return;
    if (seen.has(o)) return;
    seen.add(o);
    if (o instanceof Node || o === window) return;
    let keys;
    try { keys = Object.keys(o); } catch (e) { return; }
    if (keys.length > 500) return;
    for (const k of keys) {
      let v;
      try { v = o[k]; } catch (e) { continue; }
      if (SENS.test(k)) found.push(path + '.' + k + ' = ' + desc(v));
      if (v && typeof v === 'object') walk(v, path + '.' + k, depth + 1);
    }
  };
  const app = window.app;
  if (app) walk(app, 'app', 0);
  const standard = new Set(Object.getOwnPropertyNames(Object.getPrototypeOf(window) || {}));
  const globals = Object.keys(window).filter(k => !standard.has(k) && !/^(webkit|on)/.test(k));
  for (const g of globals) {
    if (g === 'app') continue;
    if (/app|game|config|auth|user|tb|platform|pf|sdk|plarium|session|account/i.test(g)) {
      let v; try { v = window[g]; } catch (e) { continue; }
      if (SENS.test(g)) found.push('window.' + g + ' = ' + desc(v));
      if (v && typeof v === 'object') walk(v, 'window.' + g, 1);
    }
  }
  const store = (s) => { try { return Object.keys(s).map(k => k + ' = ' + desc(s.getItem(k))); } catch (e) { return ['<' + e.message + '>']; } };
  return {
    page: location.origin + location.pathname,
    query_names: Array.from(new URLSearchParams(location.search).keys()),
    title: document.title,
    ready_state: document.readyState,
    in_frame: window !== window.top,
    has_app: !!app,
    app_keys: app ? Object.keys(app).slice(0, 300) : [],
    config_keys: app && app.config ? Object.keys(app.config).slice(0, 300) : [],
    rest_api_url: app && typeof app.restApiUrl === 'string' ? app.restApiUrl : desc(app && app.restApiUrl),
    site_url: app && app.config && typeof app.config.site_url === 'string' ? app.config.site_url : null,
    what_the_switch_reads: {
      'app.config.suid': desc(app && app.config && app.config.suid),
      'app.config.user_auth_token': desc(app && app.config && app.config.user_auth_token),
      'app.getGameStartDataResponse.new_token': desc(app && app.getGameStartDataResponse && app.getGameStartDataResponse.new_token),
      'app.deviceIdentifier': desc(app && app.deviceIdentifier),
    },
    auth_paths: found,
    globals: globals.slice(0, 200),
    cookie_names: document.cookie.split(';').map(c => c.split('=')[0].trim()).filter(Boolean),
    local_storage: store(localStorage),
    session_storage: store(sessionStorage),
    iframes: Array.from(document.querySelectorAll('iframe')).map(f => { try { const u = new URL(f.src, location.href); return u.origin + u.pathname; } catch (e) { return String(f.src).slice(0, 80); } }),
    canvas: document.querySelectorAll('canvas').length,
  };
})()
"#;

/// GetLinkedAccountsInfo asked exactly as SWITCH_JS asks it; what comes back is
/// the status and the shape of the tethers, no token.
const LINKED_JS: &str = r#"
(async () => {
  const app = window.app;
  const suid = app && app.config ? app.config.suid : null;
  const token = app && app.config ? (app.config.user_auth_token || (app.getGameStartDataResponse && app.getGameStartDataResponse.new_token)) : null;
  const out = {has_suid: !!suid, has_token: !!token};
  if (!suid || !token) { out.status = 'no_auth'; return out; }
  const restUrl = (app && app.restApiUrl) || "https://totalbattle.com/restapi/totalbattle/web/";
  out.rest_url = restUrl;
  out.page_origin = location.origin;
  let resp;
  try {
    resp = await fetch(restUrl, {
      method: "POST",
      headers: {"Content-Type": "application/json", "x-rpc-method": "GetLinkedAccountsInfo"},
      body: JSON.stringify({jsonrpc: "2.0", id: "switch-probe", method: "GetLinkedAccountsInfo",
                            params: [{suid: suid, token: token}], deviceIdentifier: (app && app.deviceIdentifier) || ""})
    });
  } catch (err) { out.status = 'fetch_failed: ' + (err && err.message); return out; }
  out.http = resp.status;
  let text = '';
  try { text = await resp.text(); } catch (e) {}
  let data = null;
  try { data = JSON.parse(text); } catch (e) { out.body_head = text.replace(/[A-Za-z0-9_\-.%+\/=]{28,}/g, m => '<' + m.length + ' chars>').slice(0, 600); }
  if (data && data.error) out.rpc_error = {code: data.error.code, message: String(data.error.message || '').slice(0, 200)};
  const tethers = data && data.result && data.result.tethers;
  if (tethers) {
    out.result_keys = Object.keys(data.result);
    out.tethers = tethers.map(t => ({
      keys: Object.keys(t),
      nickname: t.progress_short_info && t.progress_short_info.nickname,
      info_keys: t.progress_short_info ? Object.keys(t.progress_short_info) : [],
      has_token: !!t.token, token_len: t.token ? String(t.token).length : 0,
      has_suid: !!t.suid,
      has_game_uid: !!(t.progress_short_info && t.progress_short_info.gameUid),
    }));
  }
  out.status = resp.ok ? 'ok' : 'http_error_' + resp.status;
  return out;
})()
"#;

// ------------------------------------------------------------ the recorder

struct Recorder {
    ws: cdp::Ws,
    next_id: u64,
    started: Instant,
    events: Vec<Json>,
    /// sessionId -> url of the target it belongs to.
    sessions: HashMap<String, String>,
    attached: HashSet<String>,
    requests: HashMap<String, Json>,
    /// ExtraInfo that came before its request.
    early_extra: HashMap<String, Json>,
    /// command id -> (requestId, what it asked).
    pending: HashMap<u64, (String, &'static str)>,
    snapshots: HashMap<u64, String>,
    snapshot_out: Vec<Json>,
    game_samples: Vec<Json>,
    game_posts: u64,
}

impl Recorder {
    fn t(&self) -> f64 {
        (self.started.elapsed().as_secs_f64() * 10.0).round() / 10.0
    }

    fn send(&mut self, method: &str, params: Json, session: Option<&str>) -> u64 {
        self.next_id += 1;
        let _ = cdp::send(&mut self.ws, cdp::command(self.next_id, method, params, session));
        self.next_id
    }

    fn note(&mut self, kind: &str, session: Option<&str>, mut data: Json) {
        data["t"] = json!(self.t());
        data["kind"] = json!(kind);
        if let Some(s) = session {
            if let Some(u) = self.sessions.get(s) {
                data["target"] = json!(mask_url(u));
            }
        }
        self.events.push(data);
    }

    fn snapshot_all(&mut self) {
        let sessions: Vec<String> = self.sessions.keys().cloned().collect();
        for s in sessions {
            let id = self.send("Runtime.evaluate", json!({"expression": SNAPSHOT_JS, "returnByValue": true}), Some(&s));
            self.snapshots.insert(id, s);
        }
    }

    fn pump(&mut self, until: Instant) {
        while Instant::now() < until {
            match cdp::recv(&mut self.ws, Duration::from_millis(200)) {
                Ok(Some(text)) => self.handle(&text),
                Ok(None) => {}
                Err(e) => {
                    let t = self.t();
                    self.events.push(json!({"t": t, "kind": "socket_lost", "error": e}));
                    return;
                }
            }
        }
    }

    fn handle(&mut self, text: &str) {
        let Ok(msg) = serde_json::from_str::<Json>(text) else { return };
        if let Some(id) = msg["id"].as_u64() {
            self.answer(id, &msg);
            return;
        }
        let method = msg["method"].as_str().unwrap_or("").to_string();
        let p = &msg["params"];
        let sid = msg["sessionId"].as_str().map(String::from);
        let sid = sid.as_deref();
        match method.as_str() {
            "Target.targetCreated" | "Target.targetInfoChanged" => {
                let info = &p["targetInfo"];
                let kind = info["type"].as_str().unwrap_or("");
                let id = info["targetId"].as_str().unwrap_or("").to_string();
                self.note(&method, None, json!({"type": kind, "url": mask_url(info["url"].as_str().unwrap_or("")),
                                                 "opener": info["openerId"].is_string()}));
                if kind == "page" && !self.attached.contains(&id) {
                    self.attached.insert(id.clone());
                    self.send("Target.attachToTarget", json!({"targetId": id, "flatten": true}), None);
                }
            }
            "Target.targetDestroyed" => self.note("Target.targetDestroyed", None, json!({})),
            "Target.attachedToTarget" => {
                let info = &p["targetInfo"];
                let child = p["sessionId"].as_str().unwrap_or("").to_string();
                self.sessions.insert(child.clone(), info["url"].as_str().unwrap_or("").to_string());
                self.note("attached", None, json!({"type": info["type"], "url": mask_url(info["url"].as_str().unwrap_or(""))}));
                for (m, params) in [
                    ("Network.enable", json!({"maxPostDataSize": 65536})),
                    ("Page.enable", json!({})),
                    ("Log.enable", json!({})),
                    ("Runtime.enable", json!({})),
                    ("Target.setAutoAttach", json!({"autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true})),
                    ("Runtime.runIfWaitingForDebugger", json!({})),
                ] {
                    self.send(m, params, Some(&child));
                }
            }
            "Target.detachedFromTarget" => {
                if let Some(s) = p["sessionId"].as_str() {
                    self.sessions.remove(s);
                }
            }
            "Page.frameNavigated" => {
                let f = &p["frame"];
                let url = f["url"].as_str().unwrap_or("").to_string();
                if f["parentId"].is_null() {
                    if let Some(s) = sid {
                        self.sessions.insert(s.to_string(), url.clone());
                    }
                }
                self.note("navigated", sid, json!({"url": mask_url(&url), "main": f["parentId"].is_null()}));
            }
            "Network.requestWillBeSent" => self.request(sid, p),
            "Network.requestWillBeSentExtraInfo" => {
                let id = p["requestId"].as_str().unwrap_or("").to_string();
                if !self.requests.contains_key(&id) {
                    self.early_extra.insert(id, p.clone());
                    return;
                }
                self.extra_info(&id, p);
            }
            "Network.responseReceived" => {
                let id = p["requestId"].as_str().unwrap_or("").to_string();
                let res = &p["response"];
                let status = res["status"].as_i64().unwrap_or(0);
                let mime = res["mimeType"].as_str().unwrap_or("").to_string();
                if let Some(r) = self.requests.get_mut(&id) {
                    r["status"] = json!(status);
                    r["mime"] = json!(mime);
                    r["response_headers"] = mask_headers(&res["headers"]);
                    r["remote"] = res["remoteIPAddress"].clone();
                    r["from_cache"] = res["fromDiskCache"].clone();
                }
            }
            "Network.responseReceivedExtraInfo" => {
                let id = p["requestId"].as_str().unwrap_or("");
                if let Some(r) = self.requests.get_mut(id) {
                    let blocked = p["blockedCookies"].as_array().cloned().unwrap_or_default();
                    if !blocked.is_empty() {
                        r["set_cookie_blocked"] = json!(blocked.iter().map(|b| json!({"name": b["cookie"]["name"], "reasons": b["blockedReasons"]})).collect::<Vec<_>>());
                    }
                    if r.get("response_headers").is_none() {
                        r["response_headers"] = mask_headers(&p["headers"]);
                    }
                }
            }
            "Network.loadingFinished" => {
                let id = p["requestId"].as_str().unwrap_or("").to_string();
                let wants = self.requests.get(&id).map(|r| {
                    let status = r["status"].as_i64().unwrap_or(0);
                    let url = r["url"].as_str().unwrap_or("");
                    let ty = r["type"].as_str().unwrap_or("");
                    status >= 300 || url.contains("restapi") || url.contains("/login") || url.contains("oauth")
                        || url.contains("account") || ((ty == "XHR" || ty == "Fetch") && !url.contains(GAME_TRAFFIC))
                }).unwrap_or(false);
                if wants {
                    let cmd = self.send("Network.getResponseBody", json!({"requestId": id}), sid);
                    self.pending.insert(cmd, (id, "body"));
                }
            }
            "Network.loadingFailed" => {
                let id = p["requestId"].as_str().unwrap_or("");
                if let Some(r) = self.requests.get_mut(id) {
                    r["failed"] = json!({"error": p["errorText"], "blocked": p["blockedReason"], "cors": p["corsErrorStatus"],
                                         "canceled": p["canceled"]});
                }
            }
            "Network.webSocketCreated" => {
                self.note("websocket", sid, json!({"url": mask_url(p["url"].as_str().unwrap_or(""))}));
            }
            "Log.entryAdded" => {
                let e = &p["entry"];
                let level = e["level"].as_str().unwrap_or("");
                if level == "error" || level == "warning" {
                    self.note("log", sid, json!({"level": level, "source": e["source"],
                                                 "text": crate::text::head(&mask_text(e["text"].as_str().unwrap_or("")), 400),
                                                 "url": mask_url(e["url"].as_str().unwrap_or(""))}));
                }
            }
            "Runtime.consoleAPICalled" => {
                let ty = p["type"].as_str().unwrap_or("");
                if ty == "error" || ty == "warning" {
                    let text: Vec<String> = p["args"].as_array().cloned().unwrap_or_default().iter()
                        .map(|a| a["value"].as_str().map(String::from).or_else(|| a["description"].as_str().map(String::from)).unwrap_or_default())
                        .collect();
                    self.note("console", sid, json!({"type": ty, "text": crate::text::head(&mask_text(&text.join(" ")), 400)}));
                }
            }
            "Runtime.exceptionThrown" => {
                let d = &p["exceptionDetails"];
                let text = d["exception"]["description"].as_str().or(d["text"].as_str()).unwrap_or("");
                self.note("exception", sid, json!({"text": crate::text::head(&mask_text(text), 400)}));
            }
            _ => {}
        }
    }

    fn extra_info(&mut self, id: &str, p: &Json) {
        let Some(r) = self.requests.get_mut(id) else { return };
        let cookies: Vec<Json> = p["associatedCookies"].as_array().cloned().unwrap_or_default().iter().map(|c| {
            let reasons = c["blockedReasons"].as_array().cloned().unwrap_or_default();
            json!({"name": c["cookie"]["name"], "domain": c["cookie"]["domain"], "sameSite": c["cookie"]["sameSite"],
                   "blocked": reasons})
        }).collect();
        let unblocked = |c: &&Json| c["blocked"].as_array().map(|a| a.is_empty()).unwrap_or(true);
        r["cookies_sent"] = json!(cookies.iter().filter(unblocked).map(|c| c["name"].clone()).collect::<Vec<_>>());
        let blocked: Vec<Json> = cookies.iter().filter(|c| !unblocked(c)).cloned().collect();
        if !blocked.is_empty() {
            r["cookies_blocked"] = json!(blocked);
        }
        r["wire_headers"] = mask_headers(&p["headers"]);
    }

    fn request(&mut self, sid: Option<&str>, p: &Json) {
        let req = &p["request"];
        let url = req["url"].as_str().unwrap_or("");
        let method = req["method"].as_str().unwrap_or("");
        let ty = p["type"].as_str().unwrap_or("Other");
        let id = p["requestId"].as_str().unwrap_or("").to_string();
        // A redirect arrives as a new requestWillBeSent carrying the previous answer.
        if let Some(prev) = p.get("redirectResponse").filter(|r| r.is_object()) {
            if let Some(mut r) = self.requests.remove(&id) {
                r["status"] = prev["status"].clone();
                r["response_headers"] = mask_headers(&prev["headers"]);
                r["redirected"] = json!(true);
                self.events.push(r);
            }
        }
        if url.contains(GAME_TRAFFIC) && method == "POST" {
            self.game_posts += 1;
            if self.game_samples.len() < 8 {
                let entries = req["postDataEntries"].as_array().cloned().unwrap_or_default();
                let joined: String = entries.iter().map(|e| e["bytes"].as_str().unwrap_or("")).collect();
                let host = mask_url(url);
                if !joined.is_empty() {
                    if let Ok(body) = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &joined) {
                        self.game_samples.push(game_sample(&host, "postDataEntries", &body));
                    }
                } else if req["hasPostData"].as_bool() == Some(true) {
                    let cmd = self.send("Network.getRequestPostData", json!({"requestId": id}), sid);
                    self.pending.insert(cmd, (format!("game:{}", host), "game"));
                } else {
                    self.game_samples.push(json!({"url": host, "note": "no post data offered"}));
                }
            }
            return;
        }
        if SKIPPED_TYPES.contains(&ty) || url.starts_with("data:") || url.starts_with("chrome-extension:") {
            return;
        }
        if ty == "Script" && !url.contains("totalbattle") {
            return;
        }
        let mut r = json!({
            "t": self.t(), "kind": "request", "type": ty, "method": method, "url": mask_url(url),
            "headers": mask_headers(&req["headers"]),
            "initiator": p["initiator"]["type"],
            "initiator_url": mask_url(p["initiator"]["url"].as_str()
                .or_else(|| p["initiator"]["stack"]["callFrames"][0]["url"].as_str()).unwrap_or("")),
        });
        if let Some(s) = sid.and_then(|s| self.sessions.get(s)) {
            r["target"] = json!(mask_url(s));
        }
        if let Some(post) = req["postData"].as_str() {
            r["post"] = mask_body(post, req["headers"]["Content-Type"].as_str().unwrap_or(""));
        } else if req["hasPostData"].as_bool() == Some(true) {
            let cmd = self.send("Network.getRequestPostData", json!({"requestId": id}), sid);
            self.pending.insert(cmd, (id.clone(), "post"));
        }
        // Keeps the record in order of arrival; the answer fills it in place later.
        self.events.push(json!({"kind": "slot", "request": id}));
        self.requests.insert(id.clone(), r);
        if let Some(extra) = self.early_extra.remove(&id) {
            self.extra_info(&id, &extra);
        }
    }

    fn answer(&mut self, id: u64, msg: &Json) {
        if let Some(session) = self.snapshots.remove(&id) {
            let url = self.sessions.get(&session).cloned().unwrap_or_default();
            let value = msg["result"]["result"]["value"].clone();
            let value = if value.is_null() { json!({"error": msg["result"]["exceptionDetails"]["text"]}) } else { value };
            self.snapshot_out.push(json!({"target": mask_url(&url), "snapshot": value}));
            return;
        }
        let Some((rid, what)) = self.pending.remove(&id) else { return };
        if what == "game" {
            if let Some(body) = msg["result"]["postData"].as_str() {
                let raw: Vec<u8> = body.chars().map(|c| if (c as u32) < 256 { c as u32 as u8 } else { b'?' }).collect();
                let s = game_sample(rid.trim_start_matches("game:"), "getRequestPostData", &raw);
                self.game_samples.push(s);
            } else {
                self.game_samples.push(json!({"url": rid, "error": msg["error"]}));
            }
            return;
        }
        let Some(r) = self.requests.get_mut(&rid) else { return };
        match what {
            "post" => {
                if let Some(body) = msg["result"]["postData"].as_str() {
                    let ct = r["headers"]["Content-Type"].as_str().unwrap_or("").to_string();
                    r["post"] = mask_body(body, &ct);
                }
            }
            _ => {
                if let Some(body) = msg["result"]["body"].as_str() {
                    let mime = r["mime"].as_str().unwrap_or("").to_string();
                    r["body"] = if msg["result"]["base64Encoded"].as_bool() == Some(true) {
                        json!(format!("<base64 {} chars>", body.len()))
                    } else if mime.contains("html") {
                        json!(crate::text::head(&mask_text(&html_text(body)), 1500))
                    } else {
                        mask_body(body, &mime)
                    };
                } else if let Some(e) = msg["error"]["message"].as_str() {
                    r["body"] = json!(format!("<{}>", e));
                }
            }
        }
    }

    /// The events in order, each request with everything learned about it.
    fn finish(mut self) -> (Vec<Json>, Vec<Json>, u64, Vec<Json>) {
        let mut out = Vec::new();
        for e in std::mem::take(&mut self.events) {
            if e["kind"] == "slot" {
                if let Some(r) = self.requests.remove(e["request"].as_str().unwrap_or("")) {
                    out.push(r);
                }
            } else {
                out.push(e);
            }
        }
        out.sort_by(|a, b| a["t"].as_f64().unwrap_or(0.0).partial_cmp(&b["t"].as_f64().unwrap_or(0.0)).unwrap());
        (out, self.snapshot_out, self.game_posts, self.game_samples)
    }
}

/// The shape of one request of the game: size, first bytes, and what the link's parser
/// makes of it. The session inside is not written.
fn game_sample(url: &str, via: &str, body: &[u8]) -> Json {
    let head: String = body.iter().take(24).map(|b| format!("{:02x}", b)).collect::<Vec<_>>().join(" ");
    let parsed = crate::link::parse_request(body);
    let either = crate::link::request_bytes(body);
    let decoded = if body.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'+' || *b == b'/' || *b == b'=') {
        base64::Engine::decode(&base64::engine::general_purpose::STANDARD, body).ok()
    } else {
        Some(body.to_vec())
    };
    let header = decoded.as_ref().filter(|d| d.len() > 8).map(|d| {
        let mut u = crate::tbcodec::LEUnpacker::new(d, 8);
        let h = u.read().ok();
        let objects = u.read().ok();
        let ints: Vec<String> = h.as_ref().and_then(|h| h.as_arr().cloned()).unwrap_or_default().iter()
            .map(|x| match x {
                crate::tbcodec::Value::Int(i) => i.to_string(),
                crate::tbcodec::Value::Str(t) => format!("str({})", t.len()),
                other => crate::modules::events::journal::shape_of(other),
            }).collect();
        json!({"decoded_len": d.len(),
               "header_items": ints,
               "objects_shape": objects.as_ref().map(crate::modules::events::journal::shape_of)})
    });
    let (total, inner) = if body.len() >= 8 {
        (u32::from_le_bytes(body[0..4].try_into().unwrap()), u32::from_le_bytes(body[4..8].try_into().unwrap()))
    } else {
        (0, 0)
    };
    json!({
        "url": url, "via": via, "len": body.len(), "head_hex": head,
        "le_total": total, "le_inner": inner,
        "parse_request": parsed.as_ref().map(|p| json!({"route": p.0.to_string(), "seq": p.1.to_string(), "tail": p.3.len()})),
        "header": header,
        "request_bytes": either.as_ref().map(|p| json!({"route": p.0.to_string(), "seq": p.1.to_string(), "tail": p.3.len()})),
    })
}

/// The words of an HTML page: title, visible text, script sources and forms.
fn html_text(html: &str) -> String {
    let title = Regex::new(r"(?is)<title[^>]*>(.*?)</title>").unwrap().captures(html).map(|c| c[1].trim().to_string()).unwrap_or_default();
    let forms: Vec<String> = Regex::new(r#"(?is)<form[^>]*action=["']([^"']*)["']"#).unwrap().captures_iter(html).map(|c| mask_url(&c[1])).collect();
    let no_script = Regex::new(r"(?is)<(script|style)[^>]*>.*?</(script|style)>").unwrap().replace_all(html, " ");
    let text = Regex::new(r"(?s)<[^>]+>").unwrap().replace_all(&no_script, " ");
    let text = Regex::new(r"\s+").unwrap().replace_all(&text, " ");
    format!("[{} bytes] title: {} | forms: {:?} | text: {}", html.len(), title, forms, text.trim())
}

// ------------------------------------------------------------------- tool

pub fn run(config: &ConfigManager, opts: &HashMap<String, String>) -> i32 {
    let accounts = config.accounts();
    let wanted = opts.get("account").map(|a| a.to_lowercase());
    let Some(account) = accounts.iter().find(|a| wanted.as_ref().map(|w| a.name.to_lowercase().contains(w)).unwrap_or(true)).cloned()
    else {
        crate::error!("No account matches.");
        return EXIT_MISCONFIGURED;
    };
    let seconds: f64 = opts.get("seconds").and_then(|s| s.parse().ok()).unwrap_or(300.0);
    let browser = crate::context::browser_for(config, &account);
    crate::info!("switch-probe on account '{}' (CDP port {})", account.name, browser.port);
    if let Err(e) = browser.start() {
        crate::error!("switch-probe: {}", e);
        return EXIT_FAILED;
    }
    browser.wait_for_load(None);
    let page_before = browser.evaluate(SNAPSHOT_JS).unwrap_or(Json::Null);
    let auth = &page_before["what_the_switch_reads"];
    crate::info!("What the switch reads now: {}", auth);

    let Some(ws_url) = cdp::http_get(&browser.host, browser.port, "/json/version", Duration::from_secs(3)).ok()
        .and_then(|(_, body)| serde_json::from_str::<Json>(&body).ok())
        .and_then(|v| v["webSocketDebuggerUrl"].as_str().map(String::from))
    else {
        crate::error!("switch-probe: the browser's own DevTools socket is not offered.");
        return EXIT_FAILED;
    };
    let ws = match cdp::connect(&ws_url, Duration::from_secs(10)) {
        Ok(ws) => ws,
        Err(e) => {
            crate::error!("switch-probe: {}", e);
            return EXIT_FAILED;
        }
    };
    let mut rec = Recorder {
        ws, next_id: 0, started: Instant::now(), events: vec![], sessions: HashMap::new(), attached: HashSet::new(),
        requests: HashMap::new(), early_extra: HashMap::new(), pending: HashMap::new(), snapshots: HashMap::new(), snapshot_out: vec![], game_samples: vec![], game_posts: 0,
    };
    rec.send("Target.setDiscoverTargets", json!({"discover": true}), None);
    rec.pump(Instant::now() + Duration::from_secs(3));

    // The read the switch starts with, now that it is being listened to.
    let linked = browser.evaluate_async(LINKED_JS);
    crate::info!("GetLinkedAccountsInfo as the switch asks it: {}", linked);
    rec.pump(Instant::now() + Duration::from_secs(2));

    let stop = Arc::new(AtomicBool::new(false));
    {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut line = String::new();
            // No console (stdin closed): only the time or the stop file end it.
            if matches!(std::io::stdin().lock().read_line(&mut line), Ok(n) if n > 0) {
                stop.store(true, Ordering::SeqCst);
            }
        });
    }
    crate::info!("Recording. Switch profile by hand in the game now; press Enter when the new profile is up \
                  (or wait {:.0}s).", seconds);
    let stop_file = crate::paths::base_dir().join("execution_logs").join("switch_probe.stop");
    let _ = std::fs::remove_file(&stop_file);
    crate::info!("(Or create {} to stop it.)", stop_file.display());
    let deadline = Instant::now() + Duration::from_secs_f64(seconds);
    let mut last_tick = Instant::now();
    while Instant::now() < deadline && !stop.load(Ordering::SeqCst) && !stop_file.exists() {
        rec.pump(Instant::now() + Duration::from_millis(500));
        if last_tick.elapsed() > Duration::from_secs(30) {
            last_tick = Instant::now();
            crate::info!("... {:.0}s recorded, {} event(s)", rec.started.elapsed().as_secs_f64(), rec.events.len());
        }
    }
    crate::info!("Stopped; asking every page where it keeps its session now...");
    let _ = std::fs::remove_file(&stop_file);
    rec.snapshot_all();
    rec.pump(Instant::now() + Duration::from_secs(6));
    let (events, after, game_posts, game_samples) = rec.finish();
    browser.disconnect();
    let page_after = browser.evaluate(SNAPSHOT_JS).unwrap_or(Json::Null);
    browser.disconnect();

    let report = json!({
        "version": crate::VERSION,
        "account": account.name,
        "profiles_configured": account.profiles.iter().map(|p| p.name.clone()).collect::<Vec<_>>(),
        "page_before": page_before,
        "linked_accounts_read": linked,
        "events": events,
        "game_binary_posts_seen": game_posts,
        "game_post_samples": game_samples,
        "pages_after": after,
        "game_tab_after": page_after,
    });
    let dir = crate::paths::base_dir().join("execution_logs");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!("switch_probe_{}.json", chrono::Local::now().format("%Y%m%d_%H%M%S")));
    match std::fs::write(&path, serde_json::to_string_pretty(&report).unwrap_or_default()) {
        Ok(()) => {
            let statuses: Vec<String> = report["events"].as_array().unwrap().iter()
                .filter(|e| e["kind"] == "request" && e["status"].as_i64().map(|s| s >= 300).unwrap_or(false))
                .map(|e| format!("{} {}", e["status"], crate::text::head(e["url"].as_str().unwrap_or(""), 100)))
                .collect();
            for s in statuses.iter().take(30) {
                crate::info!("  {}", s);
            }
            crate::info!("switch-probe written to {} ({} event(s)). The browser is left open.", path.display(),
                         report["events"].as_array().map(|a| a.len()).unwrap_or(0));
            EXIT_OK
        }
        Err(e) => {
            crate::error!("switch-probe: could not write {}: {}", path.display(), e);
            EXIT_FAILED
        }
    }
}

/// `tbcollector switch-test`: switches the account's open window to a profile the way a
/// run does (session::switch_to), and nothing else: no module runs.
pub fn switch_test(config: &ConfigManager, opts: &HashMap<String, String>) -> i32 {
    let accounts = config.accounts();
    let wanted = opts.get("account").map(|a| a.to_lowercase());
    let Some(account) = accounts.iter().find(|a| wanted.as_ref().map(|w| a.name.to_lowercase().contains(w)).unwrap_or(true)).cloned()
    else {
        crate::error!("No account matches.");
        return EXIT_MISCONFIGURED;
    };
    let browser = crate::context::browser_for(config, &account);
    if let Err(e) = browser.start() {
        crate::error!("switch-test: {}", e);
        return EXIT_FAILED;
    }
    browser.wait_for_load(None);
    let active = crate::session::active_profile_name(&browser);
    crate::info!("The game is on profile '{}'.", active);
    let target = match opts.get("profile") {
        Some(p) => p.clone(),
        None => match account.profiles.iter().map(|p| p.name.clone())
            .find(|n| crate::text::normalize_name(n) != crate::text::normalize_name(&active)) {
            Some(n) => n,
            None => {
                crate::error!("No other profile configured to switch to.");
                return EXIT_MISCONFIGURED;
            }
        },
    };
    let profile = crate::config::ProfileConfig::named(&target, &account.name);
    let started = Instant::now();
    let ok = crate::session::switch_to(&browser, &profile);
    browser.disconnect();
    match ok {
        Ok(true) => {
            crate::info!("switch-test: OK, on profile '{}' after {:.0}s.", target, started.elapsed().as_secs_f64());
            EXIT_OK
        }
        Ok(false) => {
            crate::error!("switch-test: FAILED to switch to '{}'.", target);
            EXIT_FAILED
        }
        Err(e) => {
            crate::error!("switch-test: {}", e);
            EXIT_FAILED
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_in_an_address_are_masked_and_the_rest_is_kept() {
        let u = mask_url("https://totalbattle.com/login/bytokenoauth/?token=abcdefghijklmnopqrstuvwxyz0123456789&suid=12345&state=switchAccount");
        assert_eq!("https://totalbattle.com/login/bytokenoauth/?token=<36 chars>&suid=<5 chars>&state=switchAccount", u);
    }

    #[test]
    fn a_json_body_keeps_its_shape_and_loses_its_secrets() {
        let v = json!({"method": "GetLinkedAccountsInfo", "params": [{"suid": "999", "token": "secret"}],
                       "result": {"tethers": [{"token": "x".repeat(50), "progress_short_info": {"nickname": "Crash BR"}}]}});
        let m = mask_json(&v, "");
        assert_eq!("GetLinkedAccountsInfo", m["method"]);
        assert_eq!("<3 chars>", m["params"][0]["suid"]);
        assert_eq!("<6 chars>", m["params"][0]["token"]);
        assert_eq!("<50 chars>", m["result"]["tethers"][0]["token"]);
        assert_eq!("Crash BR", m["result"]["tethers"][0]["progress_short_info"]["nickname"]);
    }

    #[test]
    fn cookies_go_out_as_names_only() {
        let h = mask_headers(&json!({"Cookie": "a=1; PHPSESSID=zzz", "Content-Type": "application/json", "Authorization": "Bearer q"}));
        assert_eq!(json!(["a", "PHPSESSID"]), h["Cookie"]);
        assert_eq!("application/json", h["Content-Type"]);
        assert_eq!("<8 chars>", h["Authorization"]);
    }
}
