//! `tbcollector journal-dump`: writes the tournament cards of the Journal as the game
//! sends them, to learn the shape of the cards nothing reads yet.
//!
//! It logs into the account and opens the profile as a run does, walks the Journal
//! back `--days` days (14 by default) and writes, for every card about a tournament
//! or a clan, the entry and the detail the game answers for it. It sends nothing to
//! any site and changes nothing in the game.

use std::collections::BTreeMap;
use std::io::Write;

use crate::cli::{EXIT_FAILED, EXIT_MISCONFIGURED, EXIT_OK};
use crate::config::ConfigManager;
use crate::context::{RealWindows, Windows};
use crate::link::JournalSource;
use crate::modules::events::journal::{self, is_uuid};
use crate::tbcodec::{expand_blobs, py_json, Value};

fn interesting(kind: &str) -> bool {
    ["tournament", "clan", "multistage", "sabotage", "greathunt", "union", "ragnarok", "doom", "olymp"]
        .iter()
        .any(|w| kind.contains(w))
}

pub fn run(config: &ConfigManager, opts: &std::collections::HashMap<String, String>) -> i32 {
    let mut config = config.clone();
    let accounts = config.enabled_accounts();
    let wanted = opts.get("account").map(|a| a.to_lowercase());
    let Some(account) = accounts.iter().find(|a| wanted.as_ref().map(|w| a.name.to_lowercase().contains(w)).unwrap_or(true)).cloned()
    else {
        crate::error!("No enabled account matches.");
        return EXIT_MISCONFIGURED;
    };
    let wanted_profile = opts.get("profile").map(|p| p.to_lowercase());
    let Some(profile) = account
        .active_profiles()
        .into_iter()
        .find(|p| wanted_profile.as_ref().map(|w| p.name.to_lowercase().contains(w)).unwrap_or(true))
    else {
        crate::error!("Account '{}' has no matching profile.", account.name);
        return EXIT_MISCONFIGURED;
    };
    let days: i64 = opts.get("days").and_then(|d| d.parse().ok()).unwrap_or(14);
    let max_pages: usize = opts.get("pages").and_then(|d| d.parse().ok()).unwrap_or(80);

    let windows = RealWindows::new(&mut config);
    let window = windows.for_account(&account);
    let result = (|| -> crate::error::Res<String> {
        window.start_browser()?;
        if window.login_enabled() {
            window.enter_account(&account)?;
        } else {
            window.navigate()?;
        }
        window.wait_for_load();
        if !window.switch_to(&profile)? {
            return Err(crate::error::Error::Session(format!("could not open profile '{}'", profile.name)));
        }
        let mut feed = window.journal().ok_or_else(crate::link::not_started)?;
        walk(feed.as_mut(), days, max_pages)
    })();
    windows.close();
    match result {
        Ok(path) => {
            crate::info!("Journal written to {}", path);
            EXIT_OK
        }
        Err(e) => {
            crate::error!("journal-dump: {}", e);
            EXIT_FAILED
        }
    }
}

fn walk(feed: &mut dyn JournalSource, days: i64, max_pages: usize) -> crate::error::Res<String> {
    let dir = crate::paths::base_dir().join("execution_logs");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!("journal_dump_{}.txt", chrono::Local::now().format("%Y%m%d_%H%M%S")));
    let mut out = std::fs::File::create(&path).map_err(|e| crate::error::Error::Other(e.to_string()))?;
    let oldest = chrono::Utc::now().timestamp() as i128 - days as i128 * 86400;
    let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
    let mut clan_cards: Vec<journal::ClanCard> = Vec::new();
    let clan_id = feed.clan_id().unwrap_or(None);
    let mut cursor: Option<Value> = None;
    'pages: for page_number in 0..max_pages {
        crate::cancel::check()?;
        let page = feed.journal_page(cursor.as_ref())?;
        if page.is_empty() {
            break;
        }
        crate::info!("Journal page {}: {} entries", page_number + 1, page.len());
        for raw in &page {
            let entry = expand_blobs(raw);
            let kind = entry.at(3).and_then(|k| k.as_str()).unwrap_or("?").to_string();
            let at = entry.at(1).and_then(|v| v.py_int()).unwrap_or(0);
            if at < oldest {
                break 'pages;
            }
            *kinds.entry(kind.clone()).or_default() += 1;
            if !interesting(&kind) {
                continue;
            }
            let _ = writeln!(out, "=== ENTRY {} at {} ===\n{}", kind, at, py_json(&entry, false));
            let mut card = journal::parse_clan_entry(&entry);
            let entry_uid = entry.at(0).and_then(|v| v.as_str()).unwrap_or("").to_string();
            let result_uid = entry.as_arr().and_then(|a| a.last()).and_then(|v| v.as_str()).filter(|s| is_uuid(s));
            if let Some(result_uid) = result_uid {
                match feed.ranking(&entry_uid, result_uid) {
                    Ok(answer) => {
                        let answer = expand_blobs(&Value::Arr(answer));
                        if let Some(c) = card.as_mut() {
                            journal::read_stages_detail(c, &answer);
                        }
                        let _ = writeln!(out, "--- DETAIL {} ---\n{}", result_uid, py_json(&answer, false));
                    }
                    Err(e) => {
                        let _ = writeln!(out, "--- DETAIL {} failed: {} ---", result_uid, e);
                    }
                }
                crate::cancel::sleep(0.4)?;
            }
            if let Some(c) = card {
                clan_cards.push(c);
            }
        }
        cursor = page.last().and_then(|e| e.at(2)).cloned();
        crate::cancel::sleep(0.4)?;
    }
    let _ = writeln!(out, "=== CLAN RESULTS (clan {:?}) ===", clan_id);
    let mut items: Vec<i128> = Vec::new();
    let mut rewards: Vec<i128> = Vec::new();
    for c in &clan_cards {
        items.extend(c.received.iter().flatten().map(|(i, _)| *i));
        rewards.extend(c.reward_ids());
    }
    let (names, gives) = crate::modules::events::items::lookup(&items, &rewards);
    for c in &clan_cards {
        let p = journal::clan_result_payload(c, clan_id, &names, &gives);
        crate::info!("Clan result: {}", p);
        let _ = writeln!(out, "{}", p);
    }
    let _ = writeln!(out, "=== KINDS ===");
    for (k, n) in &kinds {
        let _ = writeln!(out, "{}\t{}", n, k);
    }
    Ok(path.display().to_string())
}

/// `tbcollector live-tournaments`: what the Tournaments window shows, read over the network
/// and written to a file, nothing sent anywhere.
pub fn live(config: &ConfigManager, opts: &std::collections::HashMap<String, String>) -> i32 {
    let mut config = config.clone();
    let accounts = config.enabled_accounts();
    let wanted = opts.get("account").map(|a| a.to_lowercase());
    let Some(account) = accounts.iter().find(|a| wanted.as_ref().map(|w| a.name.to_lowercase().contains(w)).unwrap_or(true)).cloned()
    else {
        crate::error!("No enabled account matches.");
        return EXIT_MISCONFIGURED;
    };
    let windows = RealWindows::new(&mut config);
    let window = windows.for_account(&account);
    let result = (|| -> crate::error::Res<String> {
        window.start_browser()?;
        if window.login_enabled() {
            window.enter_account(&account)?;
        } else {
            window.navigate()?;
        }
        window.wait_for_load();
        let data_dir = crate::paths::module_data_dir().join("events");
        let catalog = crate::modules::events::live::LiveCatalog::current(&crate::modules::events::live::cache_path(&data_dir))
            .map_err(crate::error::Error::Other)?;
        let api = window.game_link().ok_or_else(crate::link::not_started)?;
        let now = chrono::Utc::now().timestamp() as i128;
        let schedule: Vec<serde_json::Value> = crate::modules::events::live::raw_schedule(api.as_ref())?
            .iter()
            .map(|r| {
                let key = r.at(0).map(|k| format!("{}:{}", k.at(0).and_then(|v| v.py_int()).unwrap_or(0), k.at(1).and_then(|v| v.py_int()).unwrap_or(0)));
                let name = key.as_ref().and_then(|k| catalog.tournaments.get(k)).map(|t| t.name.clone()).unwrap_or_default();
                serde_json::json!({"key": key, "name": name, "row": format!("{:?}", r)})
            })
            .collect();
        let (clan, live, clans, names) = crate::modules::events::live::read(api.as_ref(), &catalog, now)?;
        let (body, images) = crate::modules::events::live::payload(clan, &live, &catalog, &clans, &names, now);
        let dir = crate::paths::base_dir().join("execution_logs");
        let path = dir.join(format!("live_tournaments_{}.json", chrono::Local::now().format("%Y%m%d_%H%M%S")));
        let text = serde_json::to_string_pretty(&serde_json::json!({"schedule": schedule, "payload": body, "images": images})).unwrap_or_default();
        std::fs::write(&path, text).map_err(|e| crate::error::Error::Other(e.to_string()))?;
        Ok(path.display().to_string())
    })();
    windows.close();
    match result {
        Ok(path) => {
            crate::info!("Written to {}", path);
            EXIT_OK
        }
        Err(e) => {
            crate::error!("live-tournaments: {}", e);
            EXIT_FAILED
        }
    }
}

// ------------------------------------------------------------ tournament-csv

/// `tbcollector tournament-csv`: a test of the tournament reading, on the game already
/// open. Walks the Journal back `--days` days (7 by default), reads every tournament
/// with the clan's members picked out of every division, and writes one CSV line per
/// tournament and member, "N/D" where the member's score was not found. It sends
/// nothing to any site, does not switch profiles and leaves the browser open.
pub fn tournament_csv(config: &ConfigManager, opts: &std::collections::HashMap<String, String>) -> i32 {
    let mut config = config.clone();
    // Every account, one with no enabled profile too: this only reads.
    let accounts = config.accounts();
    let wanted = opts.get("account").map(|a| a.to_lowercase());
    let wanted_profile = opts.get("profile").map(|p| p.to_lowercase());
    let found = accounts.iter().find_map(|a| {
        if !wanted.as_ref().map(|w| a.name.to_lowercase().contains(w)).unwrap_or(true) {
            return None;
        }
        // Any profile, a disabled one too: this only reads.
        a.profiles
            .iter()
            .find(|p| wanted_profile.as_ref().map(|w| p.name.to_lowercase().contains(w)).unwrap_or(true))
            .map(|p| (a.clone(), p.clone()))
    });
    let Some((account, profile)) = found else {
        crate::error!("No enabled account and profile match.");
        return EXIT_MISCONFIGURED;
    };
    let days: i64 = opts.get("days").and_then(|d| d.parse().ok()).unwrap_or(7);
    let path = opts.get("out").map(std::path::PathBuf::from).unwrap_or_else(|| {
        let dir = crate::paths::base_dir().join("execution_logs");
        let _ = std::fs::create_dir_all(&dir);
        dir.join(format!("torneios_{}d_{}.csv", days, chrono::Local::now().format("%Y%m%d_%H%M%S")))
    });

    let windows = RealWindows::new(&mut config);
    let window = windows.for_account(&account);
    let result = (|| -> crate::error::Res<String> {
        window.start_browser()?;
        if window.active_among(std::slice::from_ref(&profile.name))?.is_empty() {
            return Err(crate::error::Error::Session(format!(
                "the game open is not on profile '{}': open it there and run again", profile.name)));
        }
        let mut feed = window.journal().ok_or_else(crate::link::not_started)?;
        write_tournament_csv(feed.as_mut(), days, &path)
    })();
    // The game stays as it was: no logout, no closing.
    window.disconnect();
    match result {
        Ok(summary) => {
            crate::info!("{}", summary);
            crate::info!("CSV written to {}", path.display());
            EXIT_OK
        }
        Err(e) => {
            crate::error!("tournament-csv: {}", e);
            EXIT_FAILED
        }
    }
}

fn csv_text(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

fn write_tournament_csv(feed: &mut dyn JournalSource, days: i64, path: &std::path::Path) -> crate::error::Res<String> {
    use crate::modules::events::{autosend, catalog, mapper};
    let mut collector = journal::JournalCollector::new(None);
    let mut log = |t: &str| crate::info!("{}", t);
    let clan = feed.clan_id()?;
    crate::info!("Clan of the open profile: {:?}", clan);
    autosend::learn_clan(feed, &mut collector, clan, &mut log)?;
    // The game's own catalogue names each type:variant (1007:1 Doomsday, 1007:14 Arachne's
    // Swarm); the name by type alone is only the fallback, as it is the same for every variant.
    let live = crate::modules::events::live::LiveCatalog::current(&crate::modules::events::live::cache_path(
        &crate::paths::module_data_dir().join("events")))
        .map_err(|e| crate::warn!("The game's catalogue is unavailable ({}): names by type only.", e))
        .unwrap_or_default();
    let name_of = |key: Option<&str>, ranking: &str| {
        if let Some(n) = key.and_then(|k| live.tournaments.get(k)).map(|t| t.name.clone()).filter(|n| !n.trim().is_empty()) {
            return n;
        }
        let game_type = key.and_then(|k| k.split(':').next()).and_then(|g| g.parse().ok());
        catalog::lookup_tournament_name(game_type, if ranking.is_empty() { None } else { Some(ranking) })
    };
    let mut known = |t: &journal::Tournament| name_of(t.tournament_key.as_deref(), &t.ranking);
    let options = mapper::MapperOptions { max_age_days: Some(days), ..Default::default() };
    let cards = {
        let mut m = mapper::JournalMapper::new(feed, &mut collector, options, &mut known, &mut log);
        let cards = m.run()?;
        crate::info!("Journal walked: {} ranking card(s), end: {}", cards.len(), m.finish_reason);
        cards
    };

    autosend::complete_from_clan_tabs(feed, &mut collector, &mut log)?;

    // Everyone of the clan, for the tournaments whose ranking could not be read.
    let mut members: Vec<(i128, String)> = collector
        .clan
        .as_ref()
        .map(|c| c.members.iter().map(|p| (*p, collector.profiles.get(p).map(|x| x.name.clone()).unwrap_or_default())).collect())
        .unwrap_or_default();
    members.sort_by_key(|m| m.1.to_lowercase());

    let mut out = String::from("\u{feff}torneio;tipo;ranking;termino_utc;result_uid;posicao_no_cla;jogador;player_id;pontos;nivel_liga;\
                                posicao_na_divisao;grupos_lidos;observacao\r\n");
    let tournaments = collector.tournaments();
    let (mut lines, mut nd, mut read) = (0usize, 0usize, 0usize);
    for t in &tournaments {
        let name = name_of(t.tournament_key.as_deref(), &t.ranking);
        let head = format!("{};{};{};{};{}", csv_text(&name), csv_text(t.tournament_key.as_deref().unwrap_or("")),
                           csv_text(&journal::ranking_label(&t.ranking)), csv_text(&t.ended_at_text()), csv_text(&t.result_uid));
        let card = cards.iter().find(|c| t.result_uids.contains(&c.result_uid));
        let why = if t.needs_clan {
            "divisões lidas, mas os membros do clã não são conhecidos".to_string()
        } else if !t.has_ranking() {
            card.map(|c| c.status.clone()).unwrap_or_else(|| "ranking não lido".into())
        } else {
            String::new()
        };
        if t.has_ranking() {
            read += 1;
            for r in &t.rows {
                let (points, level, place) = if r.placed {
                    (r.points.to_string(), r.league_level.map(|l| l.to_string()).unwrap_or_else(|| "-".into()),
                     r.division_position.map(|p| p.to_string()).unwrap_or_else(|| "-".into()))
                } else {
                    nd += 1;
                    ("N/D".into(), "N/D".into(), "N/D".into())
                };
                out.push_str(&format!("{};{};{};{};{};{};{};{};{}\r\n", head, r.position, csv_text(&r.display_name()), r.player_id,
                                      points, level, place, t.groups, csv_text(&why)));
                lines += 1;
            }
        } else {
            crate::warn!("{} ({}): {}", name, t.ended_at_text(), why);
            for (p, n) in &members {
                nd += 1;
                out.push_str(&format!("{};;{};{};N/D;N/D;N/D;{};{}\r\n", head, csv_text(n), p, t.groups, csv_text(&why)));
                lines += 1;
            }
        }
    }
    std::fs::write(path, out).map_err(|e| crate::error::Error::Other(e.to_string()))?;
    Ok(format!("{} tournament(s), {} with a ranking read; {} line(s), {} N/D; {} member(s) of the clan.",
               tournaments.len(), read, lines, nd, members.len()))
}

// ------------------------------------------------------------ rating-probe

/// `tbcollector rating-probe --keys 1006:1[,...]`: a read-only probe of the Tournaments
/// window's routes for some tournaments, on the game already open: the schedule row,
/// the clan's players (38003), my and the clan's points (24201) and pages of the
/// rankings (24003). Logs shapes, sizes and the clan's members found; no raw answers.
pub fn rating_probe(config: &ConfigManager, opts: &std::collections::HashMap<String, String>) -> i32 {
    use crate::modules::events::live;
    let mut config = config.clone();
    let accounts = config.accounts();
    let wanted = opts.get("account").map(|a| a.to_lowercase());
    let Some(account) = accounts.iter().find(|a| wanted.as_ref().map(|w| a.name.to_lowercase().contains(w)).unwrap_or(true)).cloned()
    else {
        crate::error!("No account matches.");
        return EXIT_MISCONFIGURED;
    };
    let keys: Vec<(i128, i128)> = opts
        .get("keys")
        .map(|k| k.split(',').filter_map(|p| { let (a, b) = p.trim().split_once(':')?; Some((a.parse().ok()?, b.parse().ok()?)) }).collect())
        .unwrap_or_default();
    let windows = RealWindows::new(&mut config);
    let window = windows.for_account(&account);
    let result = (|| -> crate::error::Res<()> {
        window.start_browser()?;
        let api = window.game_link().ok_or_else(crate::link::not_started)?;
        let (me, clan, kingdom) = live::identity(api.as_ref())?;
        crate::info!("Me {} clan {:?} kingdom {:?}", me, clan, kingdom);
        let members: std::collections::HashSet<i128> = match clan {
            Some(c) => crate::link::clan_members(api.as_ref(), c)?.into_iter().collect(),
            None => Default::default(),
        };
        crate::info!("{} member(s) in the clan's record", members.len());
        let names = crate::link::player_names(api.as_ref(), &members.iter().copied().collect::<Vec<_>>()).unwrap_or_default();
        let who = crate::arr![crate::arr![me], crate::arr![clan.unwrap_or(0)], kingdom.unwrap_or(0)];
        let schedule = live::raw_schedule(api.as_ref())?;
        let mut keys = keys.clone();
        if opts.contains_key("running") {
            // Every tournament the schedule says is running now (state 1).
            for row in &schedule {
                let int = |i: usize| row.at(i).and_then(|x| x.py_int());
                let (Some(t), Some(v)) = (row.at(0).and_then(|k| k.at(0)).and_then(|x| x.py_int()), row.at(0).and_then(|k| k.at(1)).and_then(|x| x.py_int()))
                else { continue };
                if int(2) == Some(1) && !keys.contains(&(t, v)) {
                    keys.push((t, v));
                }
            }
            crate::info!("Running now: {:?}", keys);
        }
        let first = |frames: &[crate::tbcodec::Frame], route: i128| -> Option<Value> {
            frames.iter().find(|f| f.route == Some(route)).map(|f| Value::Arr(f.objects.clone()))
        };
        let summarize = |label: &str, tree: Option<&Value>| {
            let Some(tree) = tree else { crate::info!("{}: no answer", label); return };
            let divisions = journal::find_divisions(tree);
            crate::info!("{}: shape {}", label, journal::shape_of(tree));
            // Rows of [[id], points, place...] too, which find_divisions does not take.
            let mut found: Vec<(i128, i128, String)> = Vec::new();
            for node in journal::iter_nodes(tree) {
                if let Some(r) = node.as_arr() {
                    if r.len() >= 2 {
                        if let (Some(id), Some(pts)) = (r[0].as_arr().and_then(|i| i.first()).and_then(|v| v.strict_int()), r[1].strict_int()) {
                            if members.contains(&id) {
                                let rest: Vec<String> = r[2..].iter().map(|v| journal::shape_of(v).replace("int", &v.strict_int().map(|i| i.to_string()).unwrap_or_default())).collect();
                                found.push((id, pts, rest.join(",")));
                            }
                        }
                    }
                }
            }
            found.sort_by_key(|f| -f.1);
            found.dedup_by_key(|f| f.0);
            crate::info!("{}: {} group(s) {:?}; {} clan member(s) found", label, divisions.len(),
                         divisions.iter().map(|d| d.size).collect::<Vec<_>>(), found.len());
            for (id, pts, rest) in found.iter().take(200) {
                crate::info!("    {:<24} {:>14} {}", names.get(id).cloned().unwrap_or_else(|| id.to_string()), pts, rest);
            }
        };
        for (t, v) in &keys {
            crate::info!("===== {}:{} =====", t, v);
            for row in schedule.iter().filter(|r| r.at(0).and_then(|k| k.at(0)).and_then(|x| x.py_int()) == Some(*t)
                                              && r.at(0).and_then(|k| k.at(1)).and_then(|x| x.py_int()) == Some(*v)) {
                let ints: Vec<String> = row.as_arr().map(|a| a[1..].iter().map(|x| x.py_int().map(|i| i.to_string()).unwrap_or_else(|| journal::shape_of(x))).collect()).unwrap_or_default();
                crate::info!("schedule row: {}", ints.join(" | "));
            }
            let key = crate::arr![*t, *v];
            match api.call(live::MEMBERS_ROUTE, crate::arr![key.clone()]) {
                Ok(f) => summarize("38003 clan players", first(&f, live::MEMBERS_ROUTE).as_ref()),
                Err(e) => crate::info!("38003: {}", e),
            }
            match api.call(live::SCORES_ROUTE, crate::arr![crate::arr![key.clone()]]) {
                Ok(f) => crate::info!("24201: {}", first(&f, live::SCORES_ROUTE).map(|v| py_json(&v, false)).unwrap_or_default()),
                Err(e) => crate::info!("24201: {}", e),
            }
            for page in [[1, 1], [2, 1], [1, 2], [11, 1]] {
                let objects = crate::arr![who.clone(), crate::arr![key.clone(), crate::arr![page[0], page[1]]]];
                match api.call_rating(live::RATINGS_ROUTE, objects) {
                    Ok(f) => summarize(&format!("24003 page {:?}", page), first(&f, live::RATINGS_ROUTE).as_ref()),
                    Err(e) => crate::info!("24003 page {:?}: {}", page, e),
                }
                crate::cancel::sleep(0.3)?;
            }
        }
        Ok(())
    })();
    window.disconnect();
    match result {
        Ok(()) => EXIT_OK,
        Err(e) => {
            crate::error!("rating-probe: {}", e);
            EXIT_FAILED
        }
    }
}
