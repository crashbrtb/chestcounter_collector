//! The members module: the packets it reads, the files it writes, and a run against a simulated game.

use super::roster::*;
use super::store::*;
use super::*;
use crate::modules::events::api::ApiError;
use crate::tbcodec::Frame;
use chrono::{FixedOffset, TimeZone};
use std::cell::RefCell;
use std::sync::{Arc, Mutex};

const CLAN_ID: i128 = 936302870583;

/// player id -> (name, rank, power, level)
fn players() -> Vec<(i128, &'static str, i128, i128, i128)> {
    vec![(644245120340, "Alok BR", 1, 1660747555, 450), (463856535987, "Ventura", 2, 1874523405, 454),
         (545461058706, "Vida BR", 2, 1601800905, 431), (335007482510, "Vithor", 3, 864258005, 331),
         (597000781537, "Daniela", 5, 242447015, 227)]
}

fn ids() -> Vec<i128> {
    players().iter().map(|p| p.0).collect()
}

fn profile_row(pid: i128, clan: i128) -> Value {
    let (name, power, level) = players().iter().find(|p| p.0 == pid).map(|p| (p.1, p.3, p.4)).unwrap_or(("Stranger", 5, 1));
    arr![arr![pid], "tb:1", name, "BR", 3, 10000054, 10000104, level, 45, 14, power, arr![clan], 1966850, "LPL", 0,
         arr![282, 640, 554], arr![335093746196i64], 26434, 43729967]
}

fn clan_record(members: &[i128]) -> Value {
    let membership: Vec<Value> =
        members.iter().map(|p| arr![arr![*p], players().iter().find(|x| x.0 == *p).unwrap().2, 1790833148i64]).collect();
    arr![arr![CLAN_ID], arr!["LPL", "LION PRIDE LEGION", 1966850, "Bem vindo"], Value::Arr(membership), arr![], Value::Map(vec![]), arr![], 100]
}

fn full() -> RosterCollector {
    let mut c = RosterCollector::default();
    c.feed(CLAN_ROUTE, &[arr![arr![clan_record(&ids())]]]);
    c.feed(PROFILES_ROUTE, &[Value::Arr(vec![Value::Arr(ids().iter().map(|p| profile_row(*p, CLAN_ID)).collect())])]);
    c
}

#[test]
fn a_profile_row_gives_id_name_power_level_and_place() {
    let m = parse_profile_row(&profile_row(644245120340, CLAN_ID)).unwrap();
    assert_eq!((644245120340, "Alok BR", Some(1660747555), Some(450)), (m.player_id, m.name.as_str(), m.power, m.level));
    assert_eq!(Some((282, 640, 554)), m.coordinates);
    assert_eq!(Some(CLAN_ID), m.clan_id);
    assert!(parse_profile_row(&arr![arr![1], "tb:1", ""]).is_none());
    assert!(parse_profile_row(&Value::str("not a row")).is_none());
}

#[test]
fn a_clan_record_counts_only_with_its_membership() {
    let clan = parse_clan_record(&clan_record(&ids())).unwrap();
    assert_eq!((CLAN_ID, "LPL", "LION PRIDE LEGION"), (clan.clan_id, clan.tag.as_str(), clan.name.as_str()));
    assert_eq!(players().iter().map(|p| (p.0, p.2)).collect::<Vec<_>>(), clan.ranks);
    assert!(parse_clan_record(&clan_record(&[])).is_none());
}

#[test]
fn the_roster_is_complete_when_every_member_has_a_profile() {
    let mut c = RosterCollector::default();
    assert!(!c.roster().complete(), "nothing is known before the clan arrives");
    assert!(c.feed(CLAN_ROUTE, &[arr![arr![clan_record(&ids())]]]));
    assert!(c.feed(PROFILES_ROUTE, &[Value::Arr(vec![Value::Arr(ids()[..3].iter().map(|p| profile_row(*p, CLAN_ID)).collect())])]));
    let r = c.roster();
    assert_eq!((5, 3, false), (r.expected(), r.members.len(), r.complete()));
    assert_eq!(vec![335007482510, 597000781537], r.missing);
    c.feed(PROFILES_ROUTE, &[Value::Arr(vec![Value::Arr(ids()[3..].iter().map(|p| profile_row(*p, CLAN_ID)).collect())])]);
    assert!(!c.feed(CLAN_ROUTE, &[arr![arr![clan_record(&[])]]]), "a refresh without members does not undo the membership");
    let r = c.roster();
    assert!(r.complete());
    assert_eq!(vec!["Alok BR", "Ventura", "Vida BR", "Vithor", "Daniela"], r.members.iter().map(|m| m.name.as_str()).collect::<Vec<_>>());
    assert_eq!(vec!["Leader", "Superior", "Superior", "Officer", "Soldier"],
               r.members.iter().map(|m| rank_name(m.rank)).collect::<Vec<_>>());
}

#[test]
fn players_of_other_clans_and_other_answers_are_left_out() {
    let mut c = full();
    c.feed(PROFILES_ROUTE, &[arr![arr![profile_row(999, 5)]]]);
    assert!(!c.feed(318, &[arr![arr![profile_row(998, CLAN_ID)]]]));
    let mut got: Vec<i128> = c.roster().members.iter().map(|m| m.player_id).collect();
    got.sort();
    let mut want = ids();
    want.sort();
    assert_eq!(want, got);
}

#[test]
fn the_roster_is_saved_as_json_and_as_a_spreadsheet() {
    let dir = tempfile::tempdir().unwrap();
    let roster = full().roster();
    let when = crate::schedule::parse_iso("2026-10-11T10:00:00").unwrap();
    let (json_path, csv_path) = save_roster(&roster, when, "Main / Alpha", dir.path()).unwrap();
    assert_eq!(roster_paths(roster.clan.as_ref().unwrap(), dir.path()), (json_path.clone(), csv_path.clone()));
    assert!(json_path.to_string_lossy().ends_with(&format!("LPL_{}.json", CLAN_ID)));
    let data = crate::config::read_json(&json_path).unwrap();
    assert_eq!(json!({"id": CLAN_ID as i64, "tag": "LPL", "name": "LION PRIDE LEGION"}), data["clan"]);
    assert_eq!("2026-10-11T10:00:00", data["read_at"]);
    assert_eq!(json!({"player_id": 644245120340i64, "name": "Alok BR", "power": 1660747555, "rank": 1, "rank_name": "Leader",
                      "level": 450, "kingdom": 282, "x": 640, "y": 554}), data["members"][0]);
    let csv = std::fs::read_to_string(&csv_path).unwrap();
    assert!(csv.starts_with('\u{feff}'));
    let lines: Vec<&str> = csv.trim_start_matches('\u{feff}').lines().collect();
    assert_eq!("player_id,name,power,rank,rank_name,level,kingdom,x,y", lines[0]);
    assert_eq!(6, lines.len());
    assert!(lines[2].starts_with("463856535987,Ventura,1874523405,"));
}

#[test]
fn the_time_of_the_reading_travels_in_utc() {
    let brasilia = FixedOffset::west_opt(3 * 3600).unwrap();
    let at = brasilia.with_ymd_and_hms(2026, 10, 11, 10, 9, 5).unwrap().with_timezone(&chrono::Local);
    assert_eq!("2026-10-11T13:09:05Z", build_payload(&full().roster(), at, CLIENT_VERSION)["read_at"]);
}

// ------------------------------------------------------------- the module

#[derive(Clone)]
struct ClanGame {
    batches: Vec<Vec<i128>>,
    state: Arc<Mutex<(Vec<Vec<i128>>, usize, Vec<Vec<i128>>)>>, // pending, clan requests, profile requests
    sends_membership: bool,
    fails: bool,
}

impl ClanGame {
    fn new(batches: Vec<Vec<i128>>) -> Self {
        ClanGame { batches, state: Arc::new(Mutex::new((vec![], 0, vec![]))), sends_membership: true, fails: false }
    }
}

impl GameApi for ClanGame {
    fn player_id(&self) -> Option<i128> {
        Some(1)
    }
    fn call(&self, route: i128, objects: Value) -> Res<Vec<Frame>> {
        if self.fails {
            return Err(crate::error::game("the game did not answer route 15000"));
        }
        let mut st = self.state.lock().unwrap();
        if route == PROFILES_ROUTE && objects.at(0).and_then(|o| o.at(0)) == Some(&arr![1]) {
            // The player's own profile: the clan.
            return Ok(vec![Frame::of(vec![arr![arr![profile_row(1, CLAN_ID)]]])]);
        }
        if route == CLAN_ROUTE {
            st.1 += 1;
            st.0 = self.batches.clone();
            let members = if self.sends_membership { ids() } else { vec![] };
            return Ok(vec![Frame::of(vec![arr![arr![clan_record(&members)]]])]);
        }
        let asked: Vec<i128> = objects.at(0).unwrap().as_arr().unwrap().iter().map(|p| p.at(0).unwrap().strict_int().unwrap()).collect();
        st.2.push(asked);
        let batch = if st.0.is_empty() { vec![] } else { st.0.remove(0) };
        Ok(vec![Frame::of(vec![Value::Arr(vec![Value::Arr(batch.iter().map(|p| profile_row(*p, CLAN_ID)).collect())])])])
    }
}

fn alpha(site: bool) -> ProfileConfig {
    let mut p = ProfileConfig::named("Alpha", "Main");
    p.modules.insert("members".into(), json!({"enabled": true}));
    if site {
        p.modules.insert("events".into(), json!({"site_url": "https://clan-a.example.com", "api_token": "cct_a"}));
    }
    p
}

fn module(send: bool) -> MembersModule {
    MembersModule { options: json!({"send_to_site": send}).as_object().unwrap().clone() }
}

fn no_site(_s: &str, _t: &str, _p: &Json) -> Result<Json, ApiError> {
    panic!("nothing should be sent")
}

fn saved(dir: &std::path::Path) -> Option<Json> {
    crate::config::read_json(&dir.join(format!("LPL_{}.json", CLAN_ID)))
}

#[test]
fn it_runs_only_where_it_was_turned_on() {
    assert!(configured_for(&alpha(false)));
    assert!(!configured_for(&ProfileConfig::named("Beta", "Main")));
    assert_eq!("members", crate::modules::Kind::Members.profile_summary(&alpha(false)));
}

#[test]
fn the_whole_clan_is_saved_from_the_games_answers() {
    let dir = tempfile::tempdir().unwrap();
    let game = ClanGame::new(vec![ids()]);
    let r = module(true).run_with(Some(Box::new(game.clone())), &alpha(false), dir.path(), &no_site).unwrap();
    assert!(r.success, "{:?}", r);
    assert_eq!((json!(5), json!("LPL"), json!(CLAN_ID as i64)), (r.extra["members"].clone(), r.extra["clan_tag"].clone(), r.extra["clan_id"].clone()));
    assert_eq!(vec![ids()], game.state.lock().unwrap().2);
    let s = saved(dir.path()).unwrap();
    assert_eq!("Main / Alpha", s["read_by"]);
    assert_eq!("Alok BR", s["members"][0]["name"]);
}

#[test]
fn a_list_that_comes_short_is_asked_for_again_and_then_given_up() {
    let dir = tempfile::tempdir().unwrap();
    let game = ClanGame::new(vec![ids()[..4].to_vec()]);
    let r = module(true).run_with(Some(Box::new(game.clone())), &alpha(true), dir.path(), &no_site).unwrap();
    assert_eq!((false, true), (r.success, r.retry));
    assert!(r.reason.contains("4 of 5"));
    assert_eq!(2, game.state.lock().unwrap().1);
    assert!(saved(dir.path()).is_none(), "a roster with members missing is not saved, nor sent");
}

#[test]
fn without_the_membership_nothing_is_saved() {
    let dir = tempfile::tempdir().unwrap();
    let mut game = ClanGame::new(vec![ids()]);
    game.sends_membership = false;
    let r = module(true).run_with(Some(Box::new(game)), &alpha(false), dir.path(), &no_site).unwrap();
    assert_eq!((false, true), (r.success, r.retry));
    assert!(r.reason.contains("membership"));
    assert!(saved(dir.path()).is_none());
}

#[test]
fn a_game_that_cannot_be_asked_is_tried_again_later() {
    let dir = tempfile::tempdir().unwrap();
    let r = module(true).run_with(None, &alpha(false), dir.path(), &no_site).unwrap();
    assert_eq!((false, true), (r.success, r.retry));
    let mut failing = ClanGame::new(vec![]);
    failing.fails = true;
    let r = module(true).run_with(Some(Box::new(failing)), &alpha(false), dir.path(), &no_site).unwrap();
    assert_eq!((false, true), (r.success, r.retry));
}

#[test]
fn a_profile_with_a_clan_site_sends_it_the_whole_list() {
    let dir = tempfile::tempdir().unwrap();
    let sent: RefCell<Vec<(String, String, Json)>> = RefCell::new(vec![]);
    let send = |s: &str, t: &str, p: &Json| -> Result<Json, ApiError> {
        sent.borrow_mut().push((s.into(), t.into(), p.clone()));
        Ok(json!({"members": {"created": 1, "activated": 0, "deactivated": 2, "renamed": 0, "ambiguous": []},
                  "active_members": p["members"].as_array().unwrap().len()}))
    };
    let r = module(true).run_with(Some(Box::new(ClanGame::new(vec![ids()]))), &alpha(true), dir.path(), &send).unwrap();
    assert!(r.success);
    assert_eq!((json!(true), json!(5), json!(2)), (r.extra["sent"].clone(), r.extra["active_on_site"].clone(), r.extra["deactivated"].clone()));
    let calls = sent.borrow();
    assert_eq!(1, calls.len());
    assert_eq!(("https://clan-a.example.com", "cct_a"), (calls[0].0.as_str(), calls[0].1.as_str()));
    let payload = &calls[0].2;
    assert_eq!(json!({"id": CLAN_ID as i64, "tag": "LPL", "name": "LION PRIDE LEGION"}), payload["clan"]);
    assert!(regex::Regex::new(r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ$").unwrap().is_match(payload["read_at"].as_str().unwrap()));
    assert_eq!(json!({"player_id": 644245120340i64, "name": "Alok BR", "power": 1660747555, "rank": 1, "level": 450}), payload["members"][0]);
}

#[test]
fn a_site_that_refuses_the_list_fails_the_module_but_keeps_the_files() {
    let dir = tempfile::tempdir().unwrap();
    let send = |_s: &str, _t: &str, _p: &Json| -> Result<Json, ApiError> { Err(ApiError::new(409, "The site already has a newer list of the clan.")) };
    let r = module(true).run_with(Some(Box::new(ClanGame::new(vec![ids()]))), &alpha(true), dir.path(), &send).unwrap();
    assert_eq!((false, false), (r.success, r.retry));
    assert!(r.reason.contains("newer list"));
    assert_eq!(5, saved(dir.path()).unwrap()["members"].as_array().unwrap().len());
}

#[test]
fn a_site_from_before_this_api_or_the_switch_off_leaves_only_the_files() {
    let dir = tempfile::tempdir().unwrap();
    let count = RefCell::new(0);
    let send = |_s: &str, _t: &str, _p: &Json| -> Result<Json, ApiError> {
        *count.borrow_mut() += 1;
        Err(ApiError::new(404, "Not Found"))
    };
    let r = module(true).run_with(Some(Box::new(ClanGame::new(vec![ids()]))), &alpha(true), dir.path(), &send).unwrap();
    assert_eq!((true, json!(false)), (r.success, r.extra["sent"].clone()));
    let r = module(false).run_with(Some(Box::new(ClanGame::new(vec![ids()]))), &alpha(true), dir.path(), &send).unwrap();
    assert_eq!((true, json!(false)), (r.success, r.extra["sent"].clone()));
    assert_eq!(1, *count.borrow(), "nothing more was sent");
    let mut half = alpha(false);
    half.modules.insert("events".into(), json!({"site_url": "https://clan-a.example.com"}));
    assert_eq!((String::new(), String::new()), site_of(&half), "a site address without its token is no site at all");
}

// ------------------------------------------------------------- the titles

/// Crash BR's profile as the game sent it on 13/12/2026: Senator, Flame Keeper, Light Keeper,
/// Forge Master and Secutor level 9 held, and how many times each title was obtained.
fn titled_row() -> Value {
    arr![arr![485331363759i64], "gpgs2:1", "Crash BR", "", 9, 176, 10000052, 418, 45, 25, 1577379755i64, arr![CLAN_ID],
         1966850, "LPL", 0, arr![282, 643, 545], arr![485390815746i64], 1521500, 78959676,
         arr![arr![2, 1797094938i64], arr![204, 1794620054i64], arr![206, 1795107653i64], arr![222, 1795629603i64],
              arr![377, 1797181293i64]],
         arr![arr![2, 65], arr![204, 1], arr![160, 525], arr![377, 1]], "", arr![0]]
}

#[test]
fn a_profile_row_gives_the_titles_held_and_their_history() {
    let m = parse_profile_row(&titled_row()).unwrap();
    assert_eq!(vec![(2, 1797094938), (204, 1794620054), (206, 1795107653), (222, 1795629603), (377, 1797181293)], m.titles);
    assert_eq!(vec![(2, 65), (204, 1), (160, 525), (377, 1)], m.title_history);
    // A row from before the titles, or with something else there, has none.
    let plain = parse_profile_row(&profile_row(644245120340, CLAN_ID)).unwrap();
    assert!(plain.titles.is_empty() && plain.title_history.is_empty());
    let mut odd = titled_row().as_arr().unwrap().clone();
    odd[19] = arr![arr!["x", 1], 7];
    assert!(parse_profile_row(&Value::Arr(odd)).unwrap().titles.is_empty());
}

fn senator() -> titles::GameTitle {
    titles::GameTitle {
        id: 2,
        key: "n0013".into(),
        names: [("en_US".to_string(), "Senator".to_string()), ("pt_BR".to_string(), "Senador".to_string())].into_iter().collect(),
        icons: vec!["senator_50".into(), "bonus_senator_72".into(), "senator_28".into()],
        duration: 0,
        in_history: true,
    }
}

#[test]
fn the_list_carries_each_members_titles_and_what_they_are() {
    let mut roster = full().roster();
    roster.members[0].titles = vec![(2, 1797094938)];
    roster.members[0].title_history = vec![(2, 65), (160, 525)];
    assert_eq!(vec![2, 160], title_ids(&roster));
    let at = chrono::Local::now();
    let icons: std::collections::HashMap<i128, String> = [(2, "senator_50".to_string())].into_iter().collect();
    let body = build_payload_with_titles(&roster, at, CLIENT_VERSION, &[senator()], &icons);
    assert_eq!(json!([{"id": 2, "acquired_at": "2026-12-12T17:02:18Z"}]), body["members"][0]["titles"]);
    assert_eq!(json!([{"id": 2, "count": 65}, {"id": 160, "count": 525}]), body["members"][0]["title_history"]);
    assert!(body["members"][1].get("titles").is_none(), "a member without titles goes as before");
    assert_eq!(json!([{"id": 2, "key": "n0013", "name": "Senator", "names": {"en_US": "Senator", "pt_BR": "Senador"},
                       "icon": "senator_50", "duration": 0, "in_history": true}]), body["titles"]);
    assert!(build_payload(&roster, at, CLIENT_VERSION).get("titles").is_none());
}

#[test]
fn an_icon_is_the_first_the_cdn_has_and_is_sent_only_when_the_site_lacks_it() {
    let mut flame = senator();
    flame.id = 204;
    flame.icons = vec!["title_armageddon_2_28".into(), "title_armageddon_2_72".into()];
    let mut broken = senator();
    broken.id = 377;
    broken.icons = vec!["title_ladder_2_72".into()];
    let files: std::collections::HashMap<&str, &str> =
        [("senator_50", "f1"), ("title_armageddon_2_72", "f2"), ("title_ladder_2_72", "f3")].into_iter().collect();
    let have = json!({"senator_50": "f1"}).as_object().unwrap().clone();
    let mut read: Vec<String> = vec![];
    let (chosen, fresh) = titles::choose_icons(&[senator(), flame, broken], &have, &|n| files.get(n).map(|f| f.to_string()),
                                               &mut |n| {
                                                   read.push(n.to_string());
                                                   if n == "title_ladder_2_72" { Err("no texture".into()) } else { Ok((files[n].to_string(), vec![1, 2])) }
                                               });
    assert_eq!(Some(&"senator_50".to_string()), chosen.get(&2), "the site has it as it is: not read again");
    assert_eq!(Some(&"title_armageddon_2_72".to_string()), chosen.get(&204), "the small icon is not in the CDN");
    assert_eq!(None, chosen.get(&377), "no image could be read");
    assert_eq!(vec!["title_armageddon_2_72", "title_ladder_2_72"], read);
    assert_eq!(1, fresh.len());
    assert_eq!(json!({"name": "title_armageddon_2_72", "file_id": "f2", "png": "AQI="}), fresh[0]);
}

#[test]
fn the_titles_catalogue_is_downloaded_again_only_for_a_new_build() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("game_titles.json");
    let downloads = Arc::new(Mutex::new(0));
    let build = Arc::new(Mutex::new("b1".to_string()));
    let catalog = || {
        let (d, b) = (downloads.clone(), build.clone());
        titles::TitleCatalog::with_fetchers(&path,
            Box::new(move || Ok(json!({"strings": b.lock().unwrap().clone()}).as_object().unwrap().clone())),
            Box::new(move |_| {
                *d.lock().unwrap() += 1;
                Ok([(2, senator())].into_iter().collect())
            }))
    };
    assert_eq!("Senador", catalog().titles().unwrap()[&2].names["pt_BR"]);
    assert_eq!(senator(), catalog().titles().unwrap()[&2]);
    assert_eq!(1, *downloads.lock().unwrap(), "the same build comes from the file");
    *build.lock().unwrap() = "b2".into();
    catalog().titles().unwrap();
    assert_eq!(2, *downloads.lock().unwrap());
    // The CDN down: the file still serves.
    let offline = titles::TitleCatalog::with_fetchers(&path, Box::new(|| Err("offline".into())), Box::new(|_| Err("offline".into())));
    assert_eq!(senator(), offline.titles().unwrap()[&2]);
}

struct FakeTitles {
    asked: RefCell<Vec<Vec<i128>>>,
}

impl titles::TitleSupport for FakeTitles {
    fn lookup(&self, ids: &[i128]) -> Vec<titles::GameTitle> {
        self.asked.borrow_mut().push(ids.to_vec());
        ids.iter().filter(|i| **i == 2).map(|_| senator()).collect()
    }
    fn icons(&self, site: &str, _token: &str, titles: &[titles::GameTitle]) -> std::collections::HashMap<i128, String> {
        assert_eq!("https://clan-a.example.com", site);
        titles.iter().map(|t| (t.id, t.icons[0].clone())).collect()
    }
}

/// A clan where the first member is Crash BR, with his titles.
#[derive(Clone)]
struct TitledGame(ClanGame);

impl GameApi for TitledGame {
    fn player_id(&self) -> Option<i128> {
        Some(1)
    }
    fn call(&self, route: i128, objects: Value) -> Res<Vec<Frame>> {
        let mut frames = self.0.call(route, objects)?;
        if route == PROFILES_ROUTE {
            let mut rows = frames[0].objects[0].at(0).unwrap().as_arr().unwrap().clone();
            if let Some(first) = rows.iter_mut().find(|r| r.at(0) == Some(&arr![644245120340i64])) {
                let mut t = titled_row().as_arr().unwrap().clone();
                t[0] = arr![644245120340i64];
                t[2] = Value::str("Alok BR");
                *first = Value::Arr(t);
            }
            frames[0].objects = vec![Value::Arr(vec![Value::Arr(rows)])];
        }
        Ok(frames)
    }
}

#[test]
fn the_titles_go_to_the_site_with_their_names_and_icons() {
    let dir = tempfile::tempdir().unwrap();
    let sent: RefCell<Vec<Json>> = RefCell::new(vec![]);
    let send = |_s: &str, _t: &str, p: &Json| -> Result<Json, ApiError> {
        sent.borrow_mut().push(p.clone());
        Ok(json!({"members": {}, "active_members": 5, "titles": {"members_with_titles": 1, "acquired": 5}}))
    };
    let fake = FakeTitles { asked: RefCell::new(vec![]) };
    let r = module(true)
        .run_with_titles(Some(Box::new(TitledGame(ClanGame::new(vec![ids()])))), &alpha(true), dir.path(), &send, &fake)
        .unwrap();
    assert!(r.success, "{:?}", r);
    assert_eq!(vec![vec![2, 160, 204, 206, 222, 377]], *fake.asked.borrow());
    let payload = &sent.borrow()[0];
    assert_eq!(5, payload["members"][0]["titles"].as_array().unwrap().len());
    assert_eq!("senator_50", payload["titles"][0]["icon"]);
    assert_eq!(json!(1), r.extra["titles_named"]);
    // Kept in the files too.
    assert_eq!(json!([2, 1797094938i64]), saved(dir.path()).unwrap()["members"][0]["titles"][0]);
}
