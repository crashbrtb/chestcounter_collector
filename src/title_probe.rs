//! `tbcollector title-probe`: learns where the game keeps the players' titles.
//!
//! It asks the profiles (route 402) of `--players` (the account's own player when
//! none is given) and writes each row item by item, then listens to the game tab for
//! `--seconds` (120 by default) and writes every request of the game and every frame
//! of its answers, decoded, while a person opens a player's titles and their history
//! by hand. The session and the token in the headers are never written. It sends
//! nothing to any site and changes nothing in the game.

use std::collections::HashMap;
use std::io::Write;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde_json::{json, Value as Json};

use crate::cdp;
use crate::cli::{EXIT_FAILED, EXIT_MISCONFIGURED, EXIT_OK};
use crate::config::ConfigManager;
use crate::link::{GameApi, GameLink};
use crate::tbcodec::{self, py_json, LEUnpacker, Value};

const LONGEST: usize = 40_000;

fn cut(s: String) -> String {
    if s.len() > LONGEST {
        format!("{}...<{} chars>", crate::text::head(&s, LONGEST), s.len())
    } else {
        s
    }
}

/// The objects of a request body (raw or base64), its header left out.
fn request_route_objects(body: &[u8]) -> Option<(i128, Vec<Value>)> {
    let data = if crate::link::parse_request(body).is_some() { body.to_vec() } else { B64.decode(body).ok()? };
    let (route, ..) = crate::link::parse_request(&data)?;
    let inner = u32::from_le_bytes(data[4..8].try_into().ok()?) as usize;
    let mut u = LEUnpacker::new(&data[..inner], 8);
    u.read().ok()?;
    let mut objects = Vec::new();
    while u.p < inner {
        match u.read() {
            Ok(v) => objects.push(v),
            Err(_) => break,
        }
    }
    Some((route, objects))
}

pub fn run(config: &ConfigManager, opts: &HashMap<String, String>) -> i32 {
    let accounts = config.accounts();
    let wanted = opts.get("account").map(|a| a.to_lowercase());
    let Some(account) = accounts.iter().find(|a| wanted.as_ref().map(|w| a.name.to_lowercase().contains(w)).unwrap_or(true)).cloned()
    else {
        crate::error!("No account matches.");
        return EXIT_MISCONFIGURED;
    };
    let seconds: f64 = opts.get("seconds").and_then(|s| s.parse().ok()).unwrap_or(120.0);
    let browser = crate::context::browser_for(config, &account);
    if let Err(e) = browser.start() {
        crate::error!("title-probe: {}", e);
        return EXIT_FAILED;
    }
    let dir = crate::paths::base_dir().join("execution_logs");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!("title_probe_{}.txt", chrono::Local::now().format("%Y%m%d_%H%M%S")));
    let Ok(mut out) = std::fs::File::create(&path) else {
        crate::error!("title-probe: could not write {}", path.display());
        return EXIT_FAILED;
    };

    // ---- the profiles
    let mut link = GameLink::new(browser.target(), None);
    if !link.start() {
        crate::error!("title-probe: could not listen to the game tab");
        return EXIT_FAILED;
    }
    let mut players: Vec<i128> =
        opts.get("players").map(|p| p.split(',').filter_map(|x| x.trim().parse().ok()).collect()).unwrap_or_default();
    if players.is_empty() {
        players.extend(link.player_id());
    }
    let ids = Value::Arr(players.iter().map(|p| crate::arr![*p]).collect());
    match link.call(crate::modules::members::roster::PROFILES_ROUTE, crate::arr![ids]) {
        Ok(frames) => {
            for f in frames {
                let tree = Value::Arr(f.objects.clone());
                let _ = writeln!(out, "=== 402 answer ===\n{}", cut(py_json(&tbcodec::expand_blobs(&tree), false)));
                for node in crate::modules::members::roster::iter_lists(&tree) {
                    for row in node.as_arr().unwrap() {
                        if crate::modules::members::roster::parse_profile_row(row).is_some() {
                            let _ = writeln!(out, "--- profile row ---");
                            for (i, item) in row.as_arr().unwrap().iter().enumerate() {
                                let _ = writeln!(out, "  [{}] {}", i, cut(py_json(&tbcodec::expand_blobs(item), false)));
                            }
                        }
                    }
                }
            }
        }
        Err(e) => {
            let _ = writeln!(out, "=== 402 failed: {} ===", e);
        }
    }
    link.stop();
    drop(link);

    // ---- what the game does while a person opens the titles
    let Some(tab) = cdp::find_game_tab(&browser.host, browser.port, None, "totalbattle") else {
        crate::error!("title-probe: no game tab");
        return EXIT_FAILED;
    };
    let Some(url) = tab["webSocketDebuggerUrl"].as_str() else { return EXIT_FAILED };
    let Ok(mut ws) = cdp::connect(url, Duration::from_secs(10)) else {
        crate::error!("title-probe: could not attach to the game tab");
        return EXIT_FAILED;
    };
    let mut next_id: u64 = 0;
    let mut send = |ws: &mut cdp::Ws, method: &str, params: Json, session: Option<&str>| -> u64 {
        next_id += 1;
        let _ = cdp::send(ws, cdp::command(next_id, method, params, session));
        next_id
    };
    send(&mut ws, "Target.setAutoAttach", json!({"autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true}), None);
    send(&mut ws, "Network.enable", json!({"maxPostDataSize": 1 << 20}), None);
    crate::info!("Recording for {:.0}s: open a player's titles and the titles' history in the game now.", seconds);
    let started = Instant::now();
    let deadline = started + Duration::from_secs_f64(seconds);
    // requestId -> (session, url); command id -> requestId.
    let mut posts: HashMap<String, Option<String>> = HashMap::new();
    let mut bodies: HashMap<u64, (String, &'static str)> = HashMap::new();
    let mut frames_seen = 0usize;
    while Instant::now() < deadline {
        let Ok(Some(text)) = cdp::recv(&mut ws, Duration::from_millis(200)) else { continue };
        let Ok(msg) = serde_json::from_str::<Json>(&text) else { continue };
        let t = started.elapsed().as_secs_f64();
        let sid = msg["sessionId"].as_str().map(String::from);
        let p = &msg["params"];
        if let Some(id) = msg["id"].as_u64() {
            let Some((_rid, what)) = bodies.remove(&id) else { continue };
            let raw: Vec<u8> = match (what, msg["result"]["body"].as_str(), msg["result"]["postData"].as_str()) {
                ("answer", Some(b), _) if msg["result"]["base64Encoded"].as_bool() == Some(true) => B64.decode(b).unwrap_or_default(),
                ("answer", Some(b), _) => b.as_bytes().to_vec(),
                ("post", _, Some(b)) => b.chars().map(|c| if (c as u32) < 256 { c as u32 as u8 } else { b'?' }).collect(),
                _ => continue,
            };
            if what == "post" {
                if let Some((route, objects)) = request_route_objects(&raw) {
                    let _ = writeln!(out, "[{:.1}] >>> request {} {}", t, route, cut(py_json(&Value::Arr(objects), false)));
                }
            } else {
                for f in tbcodec::iter_frames(&tbcodec::decompress(&raw)) {
                    frames_seen += 1;
                    let tree = tbcodec::expand_blobs(&Value::Arr(f.objects.clone()));
                    let _ = writeln!(out, "[{:.1}] <<< answer {:?} {}", t, f.route, cut(py_json(&tree, false)));
                }
            }
            continue;
        }
        match msg["method"].as_str().unwrap_or("") {
            "Target.attachedToTarget" => {
                if let Some(child) = p["sessionId"].as_str() {
                    send(&mut ws, "Network.enable", json!({"maxPostDataSize": 1 << 20}), Some(child));
                    send(&mut ws, "Runtime.runIfWaitingForDebugger", json!({}), Some(child));
                }
            }
            "Network.requestWillBeSent" => {
                let req = &p["request"];
                let url = req["url"].as_str().unwrap_or("");
                if !url.contains("rubens-") || req["method"].as_str() != Some("POST") {
                    continue;
                }
                let rid = p["requestId"].as_str().unwrap_or("").to_string();
                let entries = req["postDataEntries"].as_array().cloned().unwrap_or_default();
                let joined: String = entries.iter().map(|e| e["bytes"].as_str().unwrap_or("")).collect();
                if let Some((route, objects)) = B64.decode(&joined).ok().and_then(|b| request_route_objects(&b)) {
                    let _ = writeln!(out, "[{:.1}] >>> request {} {}", t, route, cut(py_json(&Value::Arr(objects), false)));
                } else if req["hasPostData"].as_bool() == Some(true) {
                    let id = send(&mut ws, "Network.getRequestPostData", json!({"requestId": rid}), sid.as_deref());
                    bodies.insert(id, (rid.clone(), "post"));
                }
                posts.insert(rid, sid.clone());
            }
            "Network.loadingFinished" => {
                let rid = p["requestId"].as_str().unwrap_or("").to_string();
                if let Some(session) = posts.remove(&rid) {
                    let id = send(&mut ws, "Network.getResponseBody", json!({"requestId": rid}), session.as_deref());
                    bodies.insert(id, (rid, "answer"));
                }
            }
            "Network.webSocketFrameReceived" => {
                let r = &p["response"];
                let data = if r["opcode"].as_i64() == Some(2) {
                    B64.decode(r["payloadData"].as_str().unwrap_or("")).unwrap_or_default()
                } else {
                    r["payloadData"].as_str().unwrap_or("").as_bytes().to_vec()
                };
                let shown = match tbcodec::unpack_stream(&data) {
                    Some(items) => py_json(&tbcodec::expand_blobs(&Value::Arr(items)), false),
                    None => format!("<{} bytes>", data.len()),
                };
                let _ = writeln!(out, "[{:.1}] <<< socket {}", t, cut(shown));
            }
            _ => {}
        }
    }
    let _ = ws.close(None);
    browser.disconnect();
    crate::info!("title-probe written to {} ({} answer frame(s)).", path.display(), frames_seen);
    EXIT_OK
}
