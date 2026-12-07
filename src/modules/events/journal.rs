//! Reads tournament results out of what the game answers.
//!
//! - Journal list: one entry per message, among them
//!   `[uuid, ended_at, n, "global_tournament_user_result", [{blob: [[kind, null, [type, variant], clanmates_card]]}], ..., result_uid]`.
//!   clanmates_card is 1 for the clanmates' card and 0 for the player's own result, whose
//!   detail holds the divisions (or the world's top 1000): both are read.
//! - Detail: `{result_uid: [{blob: [["global_tournament_user_result", [type, variant], n, [[1, 1, [[[player_id], points], ...], [], []]]]]}]}`.
//!   With one group of up to 100 rows it is the clanmates' card: in order, players with 0 points included.
//!   A tournament in divisions has one group per division instead, `[league, 1, rows, reward tiers, []]`,
//!   with players of every clan (hundreds per group, over a hundred groups) and nobody with 0 points.
//!   Nothing of that is taken by position or by name: every list of `[[id], points]` rows, at
//!   any depth and in any message, is a group (`find_divisions`); once the clan is known only its
//!   members' rows are kept, and every member of the clan gets a row, 0 when in no group.
//! - Other rankings (the Dark Omens, the Trials of Olympus): one tournament can have
//!   several, told apart by the entry's kind (and a statistic, "omens_damage"); their
//!   rows come as a list of `[[player_id], points]` or keyed by position.
//! - Player profiles (route 402): `[[player_id], account, name, ..., power at [10], [clan_id] at [11], clan tag at [13]]`.
//!   Membership goes by the clan id, never by the tag: several clans share a tag.
//!   Every profile seen is kept on disk (ProfileCache), since the game only sends a
//!   profile it has not sent since the page was loaded.
//!
//! The game never sends the tournament's name. The site remembers it per type.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value as Json};

use crate::config::{read_json, write_json_atomic};
use crate::tbcodec::Value;

pub const USER_RESULT: &str = "global_tournament_user_result";
pub const ITEM_GAIN_TRACKER: &str = "clan_members_item_gain_tracking_final_tracker_statistic_entry";
pub const POINTS_MINING: &str = "clan_points_mining_tournament_clan_statistics_entry";
pub const MULTISTAGE: &str = "multistage_tournament_clan_statistics_entry";
pub const RANKING_KINDS: [&str; 4] = [USER_RESULT, ITEM_GAIN_TRACKER, POINTS_MINING, MULTISTAGE];
pub const SAMPLE_CHARS: usize = 400;
pub const PROFILES_ROUTE: i128 = 402;
pub const UNKNOWN_NAME_PREFIX: &str = "id:";

pub fn is_uuid(text: &str) -> bool {
    let parts: Vec<&str> = text.split('-').collect();
    parts.len() == 5
        && [8, 4, 4, 4, 12].iter().zip(&parts).all(|(n, p)| p.len() == *n && p.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    pub player_id: i128,
    pub name: String,
    pub power: Option<i128>,
    pub clan_tag: Option<String>,
    /// The clan the profile was in when the game sent it (row[11][0]). The tag is
    /// not enough to tell a clan: several clans share one.
    pub clan_id: Option<i128>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RankingRow {
    /// Place among the clan's members, by points: what the site ranks and rewards by.
    pub position: usize,
    pub player_id: i128,
    pub points: i128,
    pub name: Option<String>,
    pub power: Option<i128>,
    /// The league of the division the player was ranked in; None when in no division
    /// (0 points) or when the ranking is the clanmates' card, which has no divisions.
    pub league_level: Option<i128>,
    /// Place inside that division, among players of every clan. Not a place in the clan.
    pub division_position: Option<usize>,
    /// Found in some group (a division or the card); false when the member's score was not found.
    pub placed: bool,
}

impl RankingRow {
    pub fn new(position: usize, player_id: i128, points: i128, name: Option<&str>) -> Self {
        RankingRow { position, player_id, points, name: name.map(String::from), power: None, league_level: None,
                     division_position: None, placed: true }
    }

    pub fn display_name(&self) -> String {
        match &self.name {
            Some(n) if !n.is_empty() => n.clone(),
            _ => format!("{}{}", UNKNOWN_NAME_PREFIX, self.player_id),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Tournament {
    pub result_uid: String,
    pub tournament_key: Option<String>,
    pub ended_at: Option<i128>,
    pub clanmates_card: bool,
    pub rows: Vec<RankingRow>,
    pub seen_at: f64,
    /// Which ranking of the tournament; "" for the classic result.
    pub ranking: String,
    /// Every result uid whose groups were joined into this one (itself included).
    pub result_uids: Vec<String>,
    /// Groups (divisions, realms' groups, the clanmates' card) read for it.
    pub groups: usize,
    /// Players found in more than one group; the latest one was kept.
    pub conflicts: usize,
    /// Divisions came, but the clan's members are not known, so none could be picked.
    pub needs_clan: bool,
    /// Members whose score came from the clan tab of the Tournaments window.
    pub from_clan_tab: usize,
    /// The ranking is only the game's world top of this many players (one list cut
    /// there, no clanmates' card), and some members are not in it.
    pub top_only: Option<usize>,
}

impl Tournament {
    pub fn new(uid: &str, key: Option<&str>, ended_at: Option<i128>) -> Self {
        Tournament { result_uid: uid.into(), tournament_key: key.map(String::from), ended_at, clanmates_card: true,
                     ..Default::default() }
    }

    pub fn has_ranking(&self) -> bool {
        !self.rows.is_empty()
    }

    fn utc(&self) -> Option<DateTime<Utc>> {
        DateTime::from_timestamp(self.ended_at? as i64, 0)
    }

    pub fn ended_at_iso(&self) -> Option<String> {
        self.utc().map(|d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string())
    }

    pub fn ended_at_text(&self) -> String {
        self.utc().map(|d| d.format("%d/%m/%Y %H:%M").to_string()).unwrap_or_default()
    }

    pub fn unnamed(&self) -> usize {
        self.rows.iter().filter(|r| r.name.as_deref().map(|n| n.is_empty()).unwrap_or(true)).count()
    }

    /// Members with 0 points, as the game gave them.
    pub fn without_points(&self) -> usize {
        self.rows.iter().filter(|r| r.placed && r.points == 0).count()
    }

    /// Members the game gave no score for (N/D): in no group it sent.
    pub fn not_found(&self) -> usize {
        self.rows.iter().filter(|r| !r.placed).count()
    }
}

/// Every list and map in a tree, parents before children.
pub fn iter_nodes(node: &Value) -> Vec<&Value> {
    let mut out = Vec::new();
    let mut stack = vec![(node, 0usize)];
    while let Some((current, level)) = stack.pop() {
        if level > 60 {
            continue;
        }
        match current {
            Value::Arr(items) => {
                out.push(current);
                for c in items {
                    if c.is_list() || c.is_map() {
                        stack.push((c, level + 1));
                    }
                }
            }
            Value::Map(pairs) => {
                out.push(current);
                for (_, c) in pairs {
                    if c.is_list() || c.is_map() {
                        stack.push((c, level + 1));
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// The messages inside a `{"blob": [...]}` wrapper, or [] when it is not one.
fn blob_messages(node: &Value) -> Vec<&Value> {
    if let Value::Map(pairs) = node {
        if pairs.len() == 1 && pairs[0].0.as_str() == Some("blob") {
            if let Some(a) = pairs[0].1.as_arr() {
                return a.iter().collect();
            }
        }
    }
    vec![]
}

fn type_key(value: &Value) -> Option<String> {
    let a = value.as_arr()?;
    if a.is_empty() || !a.iter().all(|v| v.strict_int().is_some()) {
        return None;
    }
    Some(a.iter().take(3).map(|v| v.strict_int().unwrap().to_string()).collect::<Vec<_>>().join(":"))
}

/// The first message inside the first blob of a list, if any.
fn first_blob(node: &Value) -> Option<&Value> {
    for item in node.as_arr()? {
        for message in blob_messages(item) {
            if message.is_list() {
                return Some(message);
            }
        }
    }
    None
}

/// Which ranking a Journal message is: "" for the classic result, None when it is not a ranking.
pub fn ranking_name(message: Option<&Value>) -> Option<String> {
    let m = message?.as_arr()?;
    let kind = m.first()?.as_str()?;
    if !RANKING_KINDS.contains(&kind) {
        return None;
    }
    if kind == USER_RESULT {
        return Some(String::new());
    }
    let statistic = m.get(2).and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty());
    Some(match statistic {
        Some(s) => format!("{}:{}", kind, s),
        None => kind.to_string(),
    })
}

/// Short name of a ranking for the screen.
pub fn ranking_label(ranking: &str) -> String {
    if ranking.is_empty() {
        return String::new();
    }
    if let Some((_, statistic)) = ranking.split_once(':') {
        if !statistic.is_empty() {
            return statistic.to_string();
        }
    }
    ranking.strip_suffix("_entry").unwrap_or(ranking).to_string()
}

/// The shape of a message, to report one nobody reads yet: kinds of values, sizes
/// and depth, never the values themselves (no ids, no names). The message's kind,
/// its first item, is told apart by whoever reports it.
pub fn shape_of(message: &Value) -> String {
    fn walk(v: &Value, depth: usize, out: &mut String) {
        if out.len() > SAMPLE_CHARS {
            return;
        }
        match v {
            Value::Nil => out.push_str("nil"),
            Value::Bool(_) => out.push_str("bool"),
            Value::Int(i) if is_game_id(*i) => out.push_str("id"),
            Value::Int(_) => out.push_str("int"),
            Value::Float(_) => out.push_str("float"),
            Value::Str(_) => out.push_str("str"),
            Value::Bin(b) => out.push_str(&format!("bin({})", b.len())),
            Value::Arr(items) => {
                out.push_str(&format!("list({})", items.len()));
                if depth >= 8 || items.is_empty() {
                    return;
                }
                out.push('[');
                for (i, c) in items.iter().take(4).enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    walk(c, depth + 1, out);
                }
                if items.len() > 4 {
                    out.push_str(", ...");
                }
                out.push(']');
            }
            Value::Map(pairs) => {
                out.push_str(&format!("map({})", pairs.len()));
                if depth >= 8 || pairs.is_empty() {
                    return;
                }
                out.push('{');
                for (i, (k, c)) in pairs.iter().take(3).enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    walk(k, depth + 1, out);
                    out.push_str(": ");
                    walk(c, depth + 1, out);
                }
                if pairs.len() > 3 {
                    out.push_str(", ...");
                }
                out.push('}');
            }
        }
    }
    let mut out = String::new();
    walk(message, 0, &mut out);
    if out.chars().count() > SAMPLE_CHARS {
        out = format!("{}...", out.chars().take(SAMPLE_CHARS).collect::<String>());
    }
    out
}

// ------------------------------------------------------------ rankings in groups

/// The most players a clan has: a single group up to this size is read as the
/// clanmates' card (`[[1, 1, rows, [], []]]`, players with 0 included).
pub const MAX_CLAN_ROWS: usize = 100;
/// The size the game cuts its world rankings at.
pub const WORLD_TOP: usize = 1000;

/// Player and clan ids are `realm << 32 | number`, with a realm above 0.
pub fn is_game_id(x: i128) -> bool {
    x > 0 && (x >> 32) > 0
}

/// `[[player_id], points]` with a game id and points from 0 -> (player_id, points).
fn ranking_row(row: &Value) -> Option<(i128, i128)> {
    let r = row.as_arr().filter(|r| r.len() == 2)?;
    let id = r[0].as_arr().filter(|i| i.len() == 1)?[0].strict_int().filter(|i| is_game_id(*i))?;
    let points = r[1].strict_int().filter(|p| *p >= 0)?;
    Some((id, points))
}

/// A list of ranking rows, or rows keyed by place ("1", "2", ...). None otherwise.
fn ranking_rows(node: &Value) -> Option<Vec<(i128, i128)>> {
    match node {
        Value::Arr(rows) if !rows.is_empty() => rows.iter().map(ranking_row).collect(),
        Value::Map(m) if !m.is_empty() => {
            let mut keyed: Vec<(u64, (i128, i128))> = Vec::new();
            for (k, v) in m {
                let k = k.as_str().filter(|k| !k.is_empty() && k.bytes().all(|b| b.is_ascii_digit()))?;
                keyed.push((k.parse().ok()?, ranking_row(v)?));
            }
            keyed.sort_by_key(|(k, _)| *k);
            Some(keyed.into_iter().map(|(_, r)| r).collect())
        }
        _ => None,
    }
}

/// One group of a ranking: a division, a realm's group, or the clanmates' card.
#[derive(Debug, Clone, PartialEq)]
pub struct Division {
    /// The first small whole number of the node holding the rows (the league), if any.
    pub level: Option<i128>,
    /// Order of the group in its message, from 0.
    pub index: usize,
    /// Players the group listed, before keeping only the clan's.
    pub size: usize,
    /// (place in the group, player id, points), in the game's order.
    pub rows: Vec<(usize, i128, i128)>,
    /// The only group of its message, small enough to be the clanmates' card.
    pub card: bool,
    /// Which message it came in, in order of arrival: the later one wins a conflict.
    pub message: usize,
}

impl Division {
    /// The league: the level the game gave, or the group's order when it gave none.
    pub fn league_level(&self) -> i128 {
        self.level.unwrap_or(self.index as i128 + 1)
    }
}

/// Every list of ranking rows in a tree, at any depth, in the order they come.
pub fn find_divisions(root: &Value) -> Vec<Division> {
    let mut out: Vec<Division> = Vec::new();
    let mut stack: Vec<(&Value, Option<&Value>, usize)> = vec![(root, None, 0)];
    while let Some((node, parent, depth)) = stack.pop() {
        if depth > 60 {
            continue;
        }
        if let Some(rows) = ranking_rows(node) {
            let level = parent
                .and_then(|p| p.as_arr())
                .and_then(|items| items.iter().filter_map(|v| v.strict_int()).find(|v| !is_game_id(*v)));
            out.push(Division {
                level,
                index: out.len(),
                size: rows.len(),
                rows: rows.into_iter().enumerate().map(|(i, (p, pts))| (i + 1, p, pts)).collect(),
                card: false,
                message: 0,
            });
            continue;
        }
        let children: Vec<&Value> = match node {
            Value::Arr(items) => items.iter().collect(),
            Value::Map(pairs) => pairs.iter().map(|(_, v)| v).collect(),
            _ => continue,
        };
        for c in children.into_iter().rev() {
            if c.is_list() || c.is_map() {
                stack.push((c, Some(node), depth + 1));
            }
        }
    }
    if out.len() == 1 && out[0].size <= MAX_CLAN_ROWS {
        out[0].card = true;
    }
    out
}

/// A Journal list entry for a tournament ranking.
pub fn parse_journal_entry(entry: &Value) -> Option<Tournament> {
    let e = entry.as_arr()?;
    if e.len() < 6 {
        return None;
    }
    let kind = e[3].as_str()?;
    if !RANKING_KINDS.contains(&kind) || e[0].as_str().is_none() {
        return None;
    }
    let ended_at = e[1].py_int()?;
    let result_uid = e.last()?.as_str().filter(|s| is_uuid(s))?;
    let message = e.get(4).and_then(first_blob);
    let mut key = None;
    let mut clanmates_card = true;
    let ranking = match ranking_name(message) {
        None => {
            if kind == USER_RESULT {
                String::new()
            } else {
                kind.to_string()
            }
        }
        Some(r) => {
            let m = message.unwrap().as_arr().unwrap();
            if m[0].as_str() == Some(USER_RESULT) {
                key = m.iter().skip(1).take(2).find_map(type_key);
                if let Some(d) = m.get(3).and_then(|v| v.py_int()) {
                    clanmates_card = d != 0;
                }
            } else {
                key = m.get(1).and_then(type_key);
            }
            r
        }
    };
    Some(Tournament { result_uid: result_uid.into(), tournament_key: key, ended_at: Some(ended_at), clanmates_card, ranking,
                      ..Default::default() })
}

/// `[[player_id], points]` -> (player_id, points).
fn pair(row: &Value) -> Option<(i128, i128)> {
    let r = row.as_arr()?;
    if r.len() != 2 {
        return None;
    }
    let player = r[0].as_arr()?.first()?.py_int()?;
    Some((player, r[1].strict_int()?))
}

/// A ranking as a list of rows, or as rows keyed by position ("1", "2", ...); [] otherwise.
fn pairs(node: &Value) -> Vec<(i128, i128)> {
    match node {
        Value::Arr(rows) if !rows.is_empty() => rows.iter().map(pair).collect::<Option<Vec<_>>>().unwrap_or_default(),
        Value::Map(m) if !m.is_empty() => {
            let mut keyed: Vec<(u64, &Value)> = Vec::new();
            for (k, v) in m {
                let Some(k) = k.as_str().filter(|k| !k.is_empty() && k.bytes().all(|b| b.is_ascii_digit())) else { return vec![] };
                keyed.push((k.parse().unwrap_or(u64::MAX), v));
            }
            keyed.sort_by_key(|(k, _)| *k);
            keyed.iter().map(|(_, v)| pair(v)).collect::<Option<Vec<_>>>().unwrap_or_default()
        }
        _ => vec![],
    }
}

/// What a ranking detail says.
#[derive(Debug, Clone, PartialEq)]
pub struct RankingMessage {
    /// The tournament's type and variant, "type:variant".
    pub key: Option<String>,
    /// Which ranking of the tournament; "" for the classic result.
    pub ranking: String,
    /// The message's name, as the game wrote it.
    pub kind: String,
    /// Whether the name is one this reads by name (else it was read by its shape alone).
    pub known_kind: bool,
    pub divisions: Vec<Division>,
}

/// A ranking detail, whatever its name: every group of `[[player_id], points]` rows
/// in it, at any depth. None when it has no such rows, or is a clans' ranking.
pub fn parse_ranking_message(message: Option<&Value>) -> Option<RankingMessage> {
    let m = message?.as_arr()?;
    let kind = m.first()?.as_str()?;
    if m.len() < 2 || CLAN_RESULT_KINDS.contains(&kind) {
        return None;
    }
    let divisions = find_divisions(&Value::Arr(m[1..].to_vec()));
    if divisions.is_empty() {
        return None;
    }
    let known_kind = RANKING_KINDS.contains(&kind);
    let ranking = if known_kind {
        ranking_name(message)?
    } else {
        // A name nothing knows: kept apart from the known rankings by its name.
        kind.to_string()
    };
    let key = m.iter().skip(1).take(2).find_map(type_key);
    Some(RankingMessage { key, ranking, kind: kind.to_string(), known_kind, divisions })
}

pub fn parse_profile_row(row: &Value) -> Option<Profile> {
    let r = row.as_arr()?;
    if r.len() <= 10 {
        return None;
    }
    let player_id = r[0].as_arr()?.first()?.py_int()?;
    let name = r[2].as_str().filter(|n| !n.trim().is_empty())?;
    Some(Profile {
        player_id,
        name: name.to_string(),
        power: r[10].strict_int(),
        clan_tag: r.get(13).and_then(|v| v.as_str()).map(String::from),
        clan_id: r.get(11).and_then(|v| v.as_arr()).and_then(|c| c.first()).and_then(|c| c.strict_int()).filter(|c| is_game_id(*c)),
    })
}

// ------------------------------------------------------------ the clan's results

/// The card with the clans' ranking of most tournaments, whole in the Journal list:
/// `[kind, [type, variant], n, [[1, 1, [[[clan_id], points], ...top 100], [[places, [reward_id, ...]], ...], []]]]`.
pub const CLAN_RESULT: &str = "global_tournament_clan_result";
/// The results of a tournament in stages (the Trials of Olympus, the Dark Omens). Its
/// detail, asked like a ranking's: `[kind, [type, variant], true,
/// [[[hash, {blob: [[item_id, amount]]}], ...]] (what the clan received), {"1": [[clan_id], points], ...},
/// [[places, [reward_id, ...]], ...]]`.
pub const STAGES_RESULT: &str = "multistage_tournament_results_entry";
pub const CLAN_RESULT_KINDS: [&str; 2] = [CLAN_RESULT, STAGES_RESULT];

/// How the clan did in one tournament, from the card with the clans' ranking.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ClanCard {
    pub entry_uid: String,
    pub result_uid: Option<String>,
    pub kind: String,
    pub tournament_key: Option<String>,
    pub ended_at: Option<i128>,
    /// The clans the card lists, best first: (clan id, points).
    pub ranking: Vec<(i128, i128)>,
    /// The reward tiers: how many places each covers and the rewards of those places.
    pub tiers: Vec<(usize, Vec<i128>)>,
    /// What the clan received, when the card says so: (item id, amount).
    pub received: Option<Vec<(i128, i128)>>,
    /// Whether everything the card has was read (a stages card needs its detail).
    pub complete: bool,
}

impl ClanCard {
    /// The clan's place and points, when the card lists it.
    pub fn position_of(&self, clan_id: i128) -> Option<(usize, i128)> {
        self.ranking.iter().position(|(c, _)| *c == clan_id).map(|i| (i + 1, self.ranking[i].1))
    }

    /// The rewards of a place, from the tiers.
    pub fn tier_of(&self, position: usize) -> Option<&Vec<i128>> {
        let mut last = 0;
        for (places, rewards) in &self.tiers {
            last += places;
            if position <= last {
                return Some(rewards);
            }
        }
        None
    }

    pub fn ended_at_iso(&self) -> Option<String> {
        DateTime::from_timestamp(self.ended_at? as i64, 0).map(|d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string())
    }

    /// Every reward id of the tiers, for the catalogue lookup.
    pub fn reward_ids(&self) -> Vec<i128> {
        self.tiers.iter().flat_map(|(_, r)| r.iter().copied()).collect()
    }
}

/// `[[places, [reward_id, ...]], ...]`, or [] when it is not that.
fn parse_tiers(node: Option<&Value>) -> Vec<(usize, Vec<i128>)> {
    let Some(rows) = node.and_then(|n| n.as_arr()) else { return vec![] };
    rows.iter()
        .map(|r| {
            let r = r.as_arr()?;
            let places = usize::try_from(r.first()?.strict_int()?).ok()?;
            let rewards = r.get(1)?.as_arr()?.iter().map(|v| v.strict_int()).collect::<Option<Vec<i128>>>()?;
            Some((places, rewards))
        })
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default()
}

/// What the clan received: every `[item_id, amount]` inside the blobs of the list, in order.
fn parse_received(node: Option<&Value>) -> Vec<(i128, i128)> {
    let mut out = Vec::new();
    let Some(Value::Arr(groups)) = node else { return out };
    for group in groups {
        let Some(items) = group.as_arr() else { continue };
        for item in items {
            let Some(pair) = item.as_arr() else { continue };
            for part in pair {
                for message in blob_messages(part) {
                    if let Some(m) = message.as_arr() {
                        if let (Some(id), Some(amount)) = (m.first().and_then(|v| v.strict_int()), m.get(1).and_then(|v| v.strict_int())) {
                            if m.len() == 2 {
                                out.push((id, amount));
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

/// A Journal list entry with the clans' ranking (complete) or pointing to it (to be asked for).
pub fn parse_clan_entry(entry: &Value) -> Option<ClanCard> {
    let e = entry.as_arr()?;
    if e.len() < 6 {
        return None;
    }
    let kind = e[3].as_str()?;
    if !CLAN_RESULT_KINDS.contains(&kind) {
        return None;
    }
    let entry_uid = e[0].as_str()?.to_string();
    let ended_at = e[1].py_int();
    let result_uid = e.last().and_then(|v| v.as_str()).filter(|s| is_uuid(s)).map(String::from);
    let message = e.get(4).and_then(first_blob)?.as_arr()?;
    let mut card = ClanCard { entry_uid, result_uid, kind: kind.into(), tournament_key: message.get(1).and_then(type_key), ended_at,
                              ..Default::default() };
    if kind == CLAN_RESULT {
        let body = message.get(3)?.as_arr()?.first()?.as_arr()?;
        card.ranking = body.get(2).map(pairs).unwrap_or_default();
        card.tiers = parse_tiers(body.get(3));
        card.complete = true;
    }
    Some(card)
}

/// Fills a stages card from its detail. False when the answer is not its detail.
pub fn read_stages_detail(card: &mut ClanCard, answer: &Value) -> bool {
    let Some(uid) = card.result_uid.clone() else { return false };
    for node in iter_nodes(answer) {
        let Value::Map(entries) = node else { continue };
        for (key, value) in entries {
            if key.as_str() != Some(uid.as_str()) {
                continue;
            }
            let Some(m) = first_blob(value).and_then(|m| m.as_arr()) else { continue };
            if m.first().and_then(|k| k.as_str()) != Some(STAGES_RESULT) || m.len() < 6 {
                continue;
            }
            if card.tournament_key.is_none() {
                card.tournament_key = type_key(&m[1]);
            }
            card.received = Some(parse_received(m.get(3)));
            card.ranking = pairs(&m[4]);
            card.tiers = parse_tiers(m.get(5));
            card.complete = true;
            return true;
        }
    }
    false
}

/// The body of one result for POST /api/v1/clan-results. `names` names the items,
/// `rewards` says what each reward id hands out (for the cards that only list tiers).
pub fn clan_result_payload(card: &ClanCard, clan_id: Option<i128>, names: &HashMap<i128, String>,
                           rewards: &HashMap<i128, Vec<(i128, i128)>>) -> Json {
    let place = clan_id.and_then(|c| card.position_of(c));
    let received: Vec<(i128, i128)> = match &card.received {
        Some(r) => r.clone(),
        None => place
            .and_then(|(p, _)| card.tier_of(p))
            .map(|ids| {
                let mut sum: indexmap::IndexMap<i128, i128> = indexmap::IndexMap::new();
                for id in ids {
                    for (item, amount) in rewards.get(id).cloned().unwrap_or_default() {
                        *sum.entry(item).or_default() += amount;
                    }
                }
                sum.into_iter().collect()
            })
            .unwrap_or_default(),
    };
    json!({
        "entry_uid": card.entry_uid,
        "result_uid": card.result_uid,
        "kind": card.kind,
        "tournament_key": card.tournament_key.clone().unwrap_or_else(|| "0".into()),
        "ended_at": card.ended_at_iso(),
        "clan_id": clan_id.map(|c| c as i64),
        "position": place.map(|(p, _)| p),
        "points": place.map(|(_, pts)| pts as i64),
        "clans_listed": card.ranking.len(),
        "rewards": received.iter().map(|(item, amount)| json!({
            "item_id": *item as i64,
            "name": names.get(item).cloned().unwrap_or_default(),
            "amount": *amount as i64,
        })).collect::<Vec<_>>(),
    })
}

/// Every player profile ever seen, in a JSON file: player id -> name, power, clan tag.
pub struct ProfileCache {
    pub path: PathBuf,
}

impl ProfileCache {
    pub fn new(path: &Path) -> Self {
        ProfileCache { path: path.to_path_buf() }
    }

    pub fn load(&self) -> HashMap<i128, Profile> {
        let mut out = HashMap::new();
        let Some(data) = read_json(&self.path) else { return out };
        let Some(profiles) = data.get("profiles").and_then(|p| p.as_object()) else { return out };
        for (key, value) in profiles {
            let Ok(id) = key.parse::<i128>() else { continue };
            if let Some(name) = value.get("name").and_then(|n| n.as_str()).filter(|n| !n.trim().is_empty()) {
                out.insert(id, Profile {
                    player_id: id,
                    name: name.to_string(),
                    power: value.get("power").and_then(|p| p.as_i64()).map(|p| p as i128),
                    clan_tag: value.get("clan_tag").and_then(|t| t.as_str()).map(String::from),
                    clan_id: value.get("clan_id").and_then(|c| c.as_i64()).map(|c| c as i128),
                });
            }
        }
        out
    }

    pub fn save(&self, profiles: &HashMap<i128, Profile>) -> std::io::Result<()> {
        let mut map = Map::new();
        for p in profiles.values() {
            map.insert(p.player_id.to_string(), json!({"name": p.name, "power": p.power.map(|v| v as i64), "clan_tag": p.clan_tag,
                                                          "clan_id": p.clan_id.map(|c| c as i64)}));
        }
        write_json_atomic(&self.path, &json!({"profiles": map}), 0)
    }
}

/// What was read for one result uid: every group, from one message or several.
#[derive(Debug, Clone, PartialEq)]
pub struct RankingDetail {
    pub key: Option<String>,
    pub ranking: String,
    /// The name of the message it came in.
    pub kind: String,
    pub divisions: Vec<Division>,
    pub seen_at: f64,
}

impl RankingDetail {
    pub fn has_card(&self) -> bool {
        self.divisions.iter().any(|d| d.card)
    }
}

/// What the clan tab of the game's Tournaments window says of a tournament's last
/// edition (route 38003): when it ended and every member's score, 0 included.
#[derive(Debug, Clone, PartialEq)]
pub struct ClanTab {
    pub ended_at: i128,
    pub scores: HashMap<i128, i128>,
}

/// How far apart the Journal's end and the schedule's may be and still be one edition.
pub const SAME_EDITION_SECONDS: i128 = 30 * 60;

/// The clan whose members are picked out of the divisions.
#[derive(Debug, Clone, PartialEq)]
pub struct ClanScope {
    pub clan_id: i128,
    /// The profiles in the clan, and the player the game is on.
    pub members: HashSet<i128>,
}

/// Where a player was found, while a tournament is assembled.
struct Placed {
    level: Option<i128>,
    position: Option<usize>,
    points: i128,
    card_place: Option<usize>,
    message: usize,
}

/// Accumulates what the game reveals and assembles whole tournaments.
pub struct JournalCollector {
    pub entries: indexmap::IndexMap<String, Tournament>,
    /// result uid -> every group read for it
    pub rankings: indexmap::IndexMap<String, RankingDetail>,
    /// result uid -> (kind, shape), for details in a shape not read here yet
    pub unknown_details: HashMap<String, (String, String)>,
    pub profiles: HashMap<i128, Profile>,
    /// Once known, only the clan's rows are kept of what comes: the divisions of a
    /// tournament can hold tens of thousands of players.
    pub clan: Option<ClanScope>,
    /// Lines for the log, for whoever walks the Journal to take (take_notes).
    pub notes: Vec<String>,
    /// tournament key -> its clan tab, to fill in members no group lists.
    pub clan_tabs: HashMap<String, ClanTab>,
    cache: Option<ProfileCache>,
    saved: HashMap<i128, Profile>,
    pub packets: usize,
    messages: usize,
}

impl JournalCollector {
    pub fn new(cache: Option<ProfileCache>) -> Self {
        let profiles = cache.as_ref().map(|c| c.load()).unwrap_or_default();
        JournalCollector { entries: Default::default(), rankings: Default::default(), unknown_details: HashMap::new(),
                           saved: profiles.clone(), profiles, clan: None, notes: Vec::new(), clan_tabs: HashMap::new(), cache, packets: 0,
                           messages: 0 }
    }

    /// The objects of an answer to route 402.
    pub fn take_profiles(&mut self, objects: &Value) -> bool {
        self.packets += 1;
        let mut learned = false;
        for node in iter_nodes(objects) {
            let Some(rows) = node.as_arr() else { continue };
            for row in rows {
                if let Some(p) = parse_profile_row(row) {
                    self.profiles.insert(p.player_id, p);
                    learned = true;
                }
            }
        }
        learned
    }

    /// Players whose last profile seen was in this clan.
    pub fn profiles_in(&self, clan_id: i128) -> Vec<i128> {
        let mut ids: Vec<i128> = self.profiles.values().filter(|p| p.clan_id == Some(clan_id)).map(|p| p.player_id).collect();
        ids.sort();
        ids
    }

    /// Which clan's members to keep: the profiles in that clan (by id, never by tag)
    /// and the player the game is on. What was already read is cut down to them.
    /// Returns how many members; with none known, nothing is cut and the clan stays unknown.
    pub fn set_clan(&mut self, clan_id: i128, me: Option<i128>) -> usize {
        let mut members: HashSet<i128> = self.profiles_in(clan_id).into_iter().collect();
        members.extend(me);
        if members.is_empty() {
            self.clan = None;
            return 0;
        }
        for detail in self.rankings.values_mut() {
            for d in &mut detail.divisions {
                d.rows.retain(|(_, p, _)| members.contains(p));
            }
        }
        let n = members.len();
        self.clan = Some(ClanScope { clan_id, members });
        n
    }

    /// The clan tab of a finished tournament (route 38003).
    pub fn take_clan_tab(&mut self, key: &str, ended_at: i128, scores: &[(i128, i128)]) {
        self.clan_tabs.insert(key.to_string(), ClanTab { ended_at, scores: scores.iter().copied().collect() });
    }

    /// The tournaments with members whose score no group gave: (type, variant), once each.
    pub fn keys_to_complete(&self) -> Vec<(i128, i128)> {
        let mut keys = Vec::new();
        for t in self.tournaments() {
            if !t.has_ranking() || t.not_found() == 0 || t.ended_at.is_none() {
                continue;
            }
            let Some((a, b)) = t.tournament_key.as_deref().and_then(|k| k.split_once(':')) else { continue };
            if let (Ok(a), Ok(b)) = (a.parse(), b.split(':').next().unwrap_or("").parse()) {
                if !keys.contains(&(a, b)) {
                    keys.push((a, b));
                }
            }
        }
        keys
    }

    /// The lines for the log gathered since the last call.
    pub fn take_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
    }

    fn note(&mut self, text: String) {
        if !self.notes.contains(&text) {
            self.notes.push(text);
        }
    }

    /// What came on the Journal's socket (blobs already expanded).
    pub fn take_stream(&mut self, stream: &Value, seen_at: f64) -> bool {
        self.packets += 1;
        let mut learned = false;
        let mut details: Vec<(String, Vec<Value>)> = Vec::new();
        for node in iter_nodes(stream) {
            match node {
                Value::Arr(_) => {
                    if let Some(mut entry) = parse_journal_entry(node) {
                        entry.seen_at = seen_at;
                        self.entries.insert(entry.result_uid.clone(), entry);
                        learned = true;
                    }
                }
                Value::Map(pairs) => {
                    for (key, value) in pairs {
                        let Some(key) = key.as_str().filter(|k| is_uuid(k)) else { continue };
                        let messages: Vec<Value> = value
                            .as_arr()
                            .map(|items| items.iter().flat_map(blob_messages).filter(|m| m.is_list()).cloned().collect())
                            .unwrap_or_default();
                        if !messages.is_empty() {
                            details.push((key.to_string(), messages));
                        }
                    }
                }
                _ => {}
            }
        }
        for (key, messages) in details {
            let mut read = false;
            for message in &messages {
                if let Some(parsed) = parse_ranking_message(Some(message)) {
                    self.take_ranking(&key, parsed, seen_at);
                    read = true;
                }
            }
            if read {
                self.unknown_details.remove(&key);
                learned = true;
            } else if !self.rankings.contains_key(&key) {
                let m = messages[0].as_arr().unwrap();
                if let Some(kind) = m.first().and_then(|k| k.as_str()) {
                    // An answer in a shape nobody has taught this yet: worth saying so, with
                    // its shape (never its values), which is enough to learn the shape from.
                    let key_text = m.iter().skip(1).take(2).find_map(type_key).unwrap_or_else(|| "unknown".into());
                    let shape = shape_of(&Value::Arr(m[1..].to_vec()));
                    self.unknown_details.insert(key.clone(), (kind.to_string(), format!("type {} · {}", key_text, shape)));
                    learned = true;
                }
            }
        }
        learned
    }

    /// Keeps the groups of one message, only the clan's rows once the clan is known.
    fn take_ranking(&mut self, uid: &str, parsed: RankingMessage, seen_at: f64) {
        if !parsed.known_kind {
            self.note(format!("A ranking came in a message nothing knew by name: {} (type {}); it was read by its shape.",
                              parsed.kind, parsed.key.as_deref().unwrap_or("unknown")));
        }
        self.messages += 1;
        let message = self.messages;
        let scope = self.clan.clone();
        let detail = self.rankings.entry(uid.to_string()).or_insert_with(|| RankingDetail {
            key: None,
            ranking: parsed.ranking.clone(),
            kind: parsed.kind.clone(),
            divisions: Vec::new(),
            seen_at,
        });
        if detail.key.is_none() {
            detail.key = parsed.key;
        }
        detail.ranking = parsed.ranking;
        detail.kind = parsed.kind;
        detail.seen_at = detail.seen_at.max(seen_at);
        for mut d in parsed.divisions {
            if let Some(scope) = &scope {
                d.rows.retain(|(_, p, _)| scope.members.contains(p));
            }
            // The same group asked again is not a second group.
            let again = detail.divisions.iter().any(|o| (o.level, o.index, o.size, o.card, &o.rows) == (d.level, d.index, d.size, d.card, &d.rows));
            if !again {
                d.message = message;
                detail.divisions.push(d);
            }
        }
    }

    /// The result uids that are one tournament: same type, ranking and end in the Journal.
    /// Without a type or an end date a result uid stands alone.
    fn ranking_groups(&self) -> Vec<Vec<String>> {
        // (type, ranking, end) -> its result uids
        type Tag = Option<(String, String, i128)>;
        let mut groups: Vec<(Tag, Vec<String>)> = Vec::new();
        for (uid, d) in &self.rankings {
            let entry = self.entries.get(uid);
            let key = d.key.clone().or_else(|| entry.and_then(|e| e.tournament_key.clone()));
            let tag = match (key, entry.and_then(|e| e.ended_at)) {
                (Some(k), Some(end)) => Some((k, d.ranking.clone(), end)),
                _ => None,
            };
            if tag.is_some() {
                if let Some(g) = groups.iter_mut().find(|g| g.0 == tag) {
                    g.1.push(uid.clone());
                    continue;
                }
            }
            groups.push((tag, vec![uid.clone()]));
        }
        groups.into_iter().map(|(_, mut uids)| {
            uids.sort();
            uids
        }).collect()
    }

    /// The clan's rows of a tournament, from every group of every message read for it.
    fn assemble(&self, t: &mut Tournament, details: &[&RankingDetail]) {
        let mut divisions: Vec<&Division> = details.iter().flat_map(|d| d.divisions.iter()).collect();
        divisions.sort_by_key(|d| d.message);
        let has_divisions = divisions.iter().any(|d| !d.card);
        t.groups = divisions.len();
        if has_divisions && self.clan.is_none() {
            // Players of every clan, and no way to tell the clan's: nothing to index.
            t.needs_clan = true;
            t.rows = Vec::new();
            return;
        }
        let mut index: HashMap<i128, Placed> = HashMap::new();
        let mut conflicts = 0;
        for d in divisions.iter().filter(|d| !d.card) {
            for &(place, player, points) in &d.rows {
                let found = Placed { level: Some(d.league_level()), position: Some(place), points, card_place: None, message: d.message };
                match index.get(&player) {
                    // The later message wins; in the same message, the higher score.
                    Some(old) => {
                        conflicts += 1;
                        if old.message != d.message || points > old.points {
                            index.insert(player, found);
                        }
                    }
                    None => {
                        index.insert(player, found);
                    }
                }
            }
        }
        // The clanmates' card only fills in who no division has (it lists the zeros).
        for d in divisions.iter().rev().filter(|d| d.card) {
            for &(place, player, points) in &d.rows {
                index.entry(player).or_insert(Placed { level: None, position: None, points, card_place: Some(place), message: d.message });
            }
        }
        // Then the clan tab of the Tournaments window, for the same edition only: it must
        // have ended when the Journal says, have someone with points (it is all zeros in
        // the tournaments it does not keep) and agree with every score already read.
        t.from_clan_tab = 0;
        let tab = t.tournament_key.as_ref().and_then(|k| self.clan_tabs.get(k)).filter(|tab| {
            t.ended_at.map(|e| (e - tab.ended_at).abs() <= SAME_EDITION_SECONDS).unwrap_or(false)
                && tab.scores.values().any(|p| *p > 0)
                && index.iter().all(|(p, x)| tab.scores.get(p).map(|s| *s == x.points).unwrap_or(true))
        });
        if let Some(tab) = tab {
            let wanted = |p: &i128| self.clan.as_ref().map(|c| c.members.contains(p)).unwrap_or(true);
            for (player, points) in tab.scores.iter().filter(|(p, _)| wanted(p)) {
                if !index.contains_key(player) {
                    index.insert(*player, Placed { level: None, position: None, points: *points, card_place: None, message: 0 });
                    t.from_clan_tab += 1;
                }
            }
        }
        let ids: Vec<i128> = match &self.clan {
            Some(scope) => scope.members.iter().copied().collect(),
            None => index.keys().copied().collect(),
        };
        let mut rows: Vec<(RankingRow, usize)> = ids
            .into_iter()
            .map(|p| {
                let placed = index.get(&p);
                let profile = self.profiles.get(&p);
                (RankingRow {
                    position: 0,
                    player_id: p,
                    points: placed.map(|x| x.points).unwrap_or(0),
                    name: profile.map(|x| x.name.clone()),
                    power: profile.and_then(|x| x.power),
                    league_level: placed.and_then(|x| x.level),
                    division_position: placed.and_then(|x| x.position),
                    placed: placed.is_some(),
                }, placed.and_then(|x| x.card_place).unwrap_or(usize::MAX))
            })
            .collect();
        if has_divisions {
            rows.sort_by_key(|(r, card)| (-r.points, *card, r.player_id));
        } else {
            // The card's own order, as the game gave it; members it lacks go last.
            rows.sort_by_key(|(r, card)| (*card, -r.points, r.player_id));
        }
        t.rows = rows.into_iter().enumerate().map(|(i, (r, _))| RankingRow { position: i + 1, ..r }).collect();
        t.conflicts = conflicts;
        // One list of exactly the world top and nothing else: who is not in it is not in the game's answer.
        let lists: Vec<&&Division> = divisions.iter().filter(|d| !d.card).collect();
        t.top_only = (lists.len() == 1 && divisions.len() == 1 && lists[0].size == WORLD_TOP && t.not_found() > 0)
            .then_some(WORLD_TOP);
    }

    /// Every tournament with a ranking, plus Journal entries still to be opened.
    pub fn tournaments(&self) -> Vec<Tournament> {
        let mut out: indexmap::IndexMap<String, Tournament> = indexmap::IndexMap::new();
        for (uid, e) in &self.entries {
            out.insert(uid.clone(), Tournament { rows: vec![], result_uids: vec![uid.clone()], ..e.clone() });
        }
        for group in self.ranking_groups() {
            let details: Vec<&RankingDetail> = group.iter().map(|u| &self.rankings[u]).collect();
            // The card's uid when there is one: it is the one the earlier versions sent.
            let canonical = group.iter().find(|u| self.rankings[*u].has_card()).unwrap_or(&group[0]).clone();
            let mut t = out.get(&canonical).cloned().unwrap_or_else(|| Tournament {
                result_uid: canonical.clone(),
                clanmates_card: true,
                ..Default::default()
            });
            for uid in &group {
                if let Some(e) = self.entries.get(uid) {
                    t.ended_at = t.ended_at.or(e.ended_at);
                    t.tournament_key = t.tournament_key.clone().or(e.tournament_key.clone());
                }
                if *uid != canonical {
                    out.shift_remove(uid);
                }
            }
            if t.tournament_key.is_none() {
                t.tournament_key = details.iter().find_map(|d| d.key.clone());
            }
            t.ranking = details[0].ranking.clone();
            t.seen_at = details.iter().map(|d| d.seen_at).fold(t.seen_at, f64::max);
            t.result_uids = group.clone();
            self.assemble(&mut t, &details);
            out.insert(canonical, t);
        }
        let mut list: Vec<Tournament> = out.into_values().collect();
        list.sort_by(|a, b| {
            let ka = (!a.has_ranking(), -(a.ended_at.map(|e| e as f64).filter(|e| *e != 0.0).unwrap_or(a.seen_at)));
            let kb = (!b.has_ranking(), -(b.ended_at.map(|e| e as f64).filter(|e| *e != 0.0).unwrap_or(b.seen_at)));
            ka.partial_cmp(&kb).unwrap_or(std::cmp::Ordering::Equal)
        });
        list
    }

    /// Players of a ranking whose name is still unknown, in ranking order.
    pub fn missing_profiles(&self, result_uid: &str) -> Vec<i128> {
        self.tournaments()
            .into_iter()
            .find(|t| t.result_uids.iter().any(|u| u == result_uid))
            .map(|t| t.rows.iter().map(|r| r.player_id).filter(|p| !self.profiles.contains_key(p)).collect())
            .unwrap_or_default()
    }

    /// Writes the profiles to the cache when any changed. True when written.
    pub fn save_profiles(&mut self) -> bool {
        let Some(cache) = &self.cache else { return false };
        if self.profiles == self.saved {
            return false;
        }
        if cache.save(&self.profiles).is_ok() {
            self.saved = self.profiles.clone();
            return true;
        }
        false
    }

    /// Forget the tournaments. Profiles and the clan stay: they do not depend on the tournament.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.rankings.clear();
        self.unknown_details.clear();
        self.notes.clear();
        self.packets = 0;
    }
}

/// What to look at before sending.
pub fn checks(t: &Tournament) -> Vec<(bool, String)> {
    let rows = &t.rows;
    let mut out = Vec::new();
    if t.needs_clan {
        out.push((false, format!("{} group(s) read, but the clan's members are not known: none could be picked out", t.groups)));
    }
    out.push((!rows.is_empty() && rows.len() <= MAX_CLAN_ROWS,
              format!("{} clan member(s) in the ranking (expected: 1 to {})", rows.len(), MAX_CLAN_ROWS)));
    out.push((true, format!("{} group(s)/division(s) read", t.groups)));
    let zero = t.without_points();
    if zero > 0 {
        out.push((true, format!("{} member(s) with 0 points", zero)));
    }
    let missing = t.not_found();
    out.push((true, if missing == 0 { "every member's score was found".into() } else {
        format!("{} member(s) whose score the game did not give: sent as N/D", missing)
    }));
    if t.conflicts > 0 {
        out.push((true, format!("{} player(s) found in more than one group: the latest was kept", t.conflicts)));
    }
    out.push((rows.windows(2).all(|w| w[0].points >= w[1].points), "points in decreasing order".into()));
    let mut ids: Vec<i128> = rows.iter().map(|r| r.player_id).collect();
    let n = ids.len();
    ids.sort();
    ids.dedup();
    out.push((ids.len() == n, "no repeated players".into()));
    let missing = t.unnamed();
    out.push((missing == 0, if missing == 0 { "every player has a name".into() } else {
        format!("{} player(s) without a name: the game did not send their profiles", missing)
    }));
    out.push((t.ended_at.is_some(), if t.ended_at.is_some() { "end date known".into() } else {
        "end date unknown: the Journal list was not seen in this session".into()
    }));
    out.push((t.tournament_key.is_some(), format!("tournament type: {}", t.tournament_key.as_deref().unwrap_or("unknown"))));
    out
}

/// The body of POST /api/v1/tournaments. `auto_publish` is only asked for when
/// every player has a name; the site checks again. "position" is the place in the
/// clan, by points; "league_level" and "division_position" say where the game ranked
/// the player among every clan's players, and are null for whoever was in no division.
pub fn build_payload(t: &Tournament, name: &str, ended_at_iso: Option<&str>, client_version: &str, auto_publish: bool) -> Json {
    let name = name.trim();
    json!({
        "result_uid": t.result_uid,
        "tournament_key": t.tournament_key.clone().unwrap_or_else(|| "0".into()),
        "ranking": t.ranking,
        "name": if name.is_empty() { Json::Null } else { json!(name) },
        "ended_at": ended_at_iso,
        "capture_method": "packet",
        "client_version": client_version,
        "auto_publish": auto_publish && t.unnamed() == 0,
        "groups_read": t.groups,
        "members_without_points": t.without_points(),
        "members_not_found": t.not_found(),
        // Only the world top came: the site says that who is not in it has 0.
        "top_only": t.top_only,
        // A member the game gave no score for goes with no points (N/D on the site, 0 for its goals).
        "rows": t.rows.iter().map(|r| json!({
            "position": r.position, "name": crate::text::head(&r.display_name(), 60),
            "points": if r.placed { json!(r.points as i64) } else { Json::Null },
            "player_id": r.player_id as i64, "power": r.power.map(|p| p as i64),
            "league_level": r.league_level.map(|l| l as i64), "division_position": r.division_position})).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::arr;
    use crate::tbcodec::{expand_blobs, pack};

    pub const RESULT_UID: &str = "eede1d1c-3f13-481a-819d-51fdcebb1e54";
    pub const ENDED_AT: i128 = 1789232426; // 2026-09-12 17:00:26 UTC

    pub fn players() -> Vec<(i128, &'static str, i128)> {
        vec![(300647954111, "Naughtius Maximus", 1703103642), (438086712193, "Lion", 873578580),
             (4307852203038, "Lion", 503945198), (622770520040, "BENAR", 0)]
    }

    fn bin(v: &Value) -> Value {
        Value::Bin(pack(v))
    }

    pub fn journal_list(clanmates_card: i64, key: (i64, i64)) -> Value {
        let summary = bin(&arr![USER_RESULT, Value::Nil, arr![key.0, key.1], clanmates_card]);
        let entry = arr!["3cd16678-5f7b-44f8-847e-0bee495480d9", ENDED_AT, 1876146181246441i64, USER_RESULT, arr![summary], true,
                         false, false, RESULT_UID];
        let noise = arr!["4285e683-78b8-4f1d-a6b9-8ab18d5f9af3", ENDED_AT - 50, 1, "treasury_buy",
                         arr![Value::Bin(vec![0x94, 1, 2, 3, 4])], true, false, false, Value::Nil];
        expand_blobs(&arr![arr![Value::Map(vec![(Value::str("733765024"), Value::Bin(vec![0x93, 0xcd, 0x5e, 0x02, 0x00, 0xa0]))])],
                           arr![arr![noise, entry]]])
    }

    pub fn journal_detail(players: &[(i128, &str, i128)]) -> Value {
        let ranking: Vec<Value> = players.iter().map(|(p, _, pts)| arr![arr![*p], *pts]).collect();
        let inner = bin(&arr![USER_RESULT, arr![1024, 1], 1, arr![arr![1, 1, Value::Arr(ranking), arr![], arr![]]]]);
        expand_blobs(&arr![arr![Value::Map(vec![(Value::str("733765024"), Value::Bin(vec![0x93, 6, 0, 0xa0]))])],
                           arr![Value::Map(vec![(Value::str(RESULT_UID), arr![inner, true])])]])
    }

    pub fn profiles(players: &[(i128, &str, i128)]) -> Value {
        let rows: Vec<Value> = players
            .iter()
            .enumerate()
            .map(|(i, (p, name, _))| arr![arr![*p], format!("tb:{}", p), *name, "BR", 3, 1, 2, 444, 45, 25,
                                          1_000_000 + i as i64, arr![4410931413044i64], 528144, "KOK"])
            .collect();
        arr![Value::Arr(rows)]
    }

    #[test]
    fn assembles_a_tournament_from_list_detail_and_profiles() {
        let mut c = JournalCollector::new(None);
        assert!(c.take_stream(&journal_list(1, (1024, 1)), 101.0));
        assert!(c.take_stream(&journal_detail(&players()), 102.0));
        assert!(c.take_profiles(&profiles(&players())));
        let ts = c.tournaments();
        assert_eq!(1, ts.len());
        let t = &ts[0];
        assert_eq!(RESULT_UID, t.result_uid);
        assert_eq!(Some("1024:1".to_string()), t.tournament_key);
        assert_eq!(Some("2026-09-12T17:00:26Z".to_string()), t.ended_at_iso());
        assert_eq!(vec!["Naughtius Maximus", "Lion", "Lion", "BENAR"], t.rows.iter().map(|r| r.name.clone().unwrap()).collect::<Vec<_>>());
        assert_eq!(vec![1, 2, 3, 4], t.rows.iter().map(|r| r.position).collect::<Vec<_>>());
        assert_eq!(0, t.rows[3].points);
        assert_eq!(0, t.unnamed());
        assert!(checks(t).iter().all(|(ok, _)| *ok));
        let payload = build_payload(t, " Rise of the Ancients ", t.ended_at_iso().as_deref(), "1.0.0", false);
        assert_eq!("Rise of the Ancients", payload["name"]);
        assert_eq!("1024:1", payload["tournament_key"]);
        assert_eq!(json!({"position": 3, "name": "Lion", "points": 503945198, "player_id": 4307852203038i64, "power": 1000002,
                          "league_level": null, "division_position": null}),
                   payload["rows"][2], "the clanmates' card has no divisions");
        assert_eq!((json!(1), json!(1)), (payload["groups_read"].clone(), payload["members_without_points"].clone()));
    }

    #[test]
    fn order_of_arrival_does_not_matter() {
        let mut c = JournalCollector::new(None);
        c.take_profiles(&profiles(&players()));
        c.take_stream(&journal_detail(&players()), 2.0);
        c.take_stream(&journal_list(1, (1024, 1)), 1.0);
        let t = &c.tournaments()[0];
        assert_eq!(Some("2026-09-12T17:00:26Z".to_string()), t.ended_at_iso());
        assert_eq!(4, t.rows.len());
    }

    #[test]
    fn detail_without_list_or_profiles_is_still_usable_but_flagged() {
        let mut c = JournalCollector::new(None);
        c.take_stream(&journal_detail(&players()), 2.0);
        let t = &c.tournaments()[0];
        assert_eq!(Some("1024:1".to_string()), t.tournament_key, "the detail carries the type too");
        assert_eq!(None, t.ended_at);
        assert_eq!(4, t.unnamed());
        assert_eq!("id:622770520040", t.rows[3].display_name());
        assert_eq!(2, checks(t).iter().filter(|(ok, _)| !ok).count());
    }

    #[test]
    fn list_entries_wait_for_their_details_the_players_own_result_too() {
        let mut c = JournalCollector::new(None);
        c.take_stream(&journal_list(0, (1024, 1)), 1.0);
        let ts = c.tournaments();
        assert_eq!(1, ts.len(), "the player's own result carries the divisions");
        assert!(!ts[0].clanmates_card);
        assert!(!ts[0].has_ranking());
        c.take_stream(&journal_list(1, (1024, 1)), 1.0);
        let ts = c.tournaments();
        assert_eq!(1, ts.len());
        assert!(ts[0].clanmates_card);
        assert!(!ts[0].has_ranking());
    }

    #[test]
    fn profiles_seen_once_name_a_ranking_reopened_in_a_later_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("perfis.json");
        let mut first = JournalCollector::new(Some(ProfileCache::new(&path)));
        first.take_stream(&journal_detail(&players()), 2.0);
        assert_eq!(players().iter().map(|p| p.0).collect::<Vec<_>>(), first.missing_profiles(RESULT_UID));
        first.take_profiles(&profiles(&players()[..3]));
        assert_eq!(vec![players()[3].0], first.missing_profiles(RESULT_UID));
        assert!(first.save_profiles());
        assert!(!first.save_profiles(), "nothing new to write");
        first.clear();
        assert_eq!(3, first.profiles.len());

        let mut later = JournalCollector::new(Some(ProfileCache::new(&path)));
        later.take_stream(&journal_detail(&players()), 3.0);
        let t = &later.tournaments()[0];
        assert_eq!(vec![Some("Naughtius Maximus".to_string()), Some("Lion".into()), Some("Lion".into()), None],
                   t.rows.iter().map(|r| r.name.clone()).collect::<Vec<_>>());
        assert_eq!(Some(1_000_000), t.rows[0].power);
        assert_eq!(1, t.unnamed());
    }

    fn entry(uid: &str, message: Value, result_uid: &str) -> Value {
        let kind = message.at(0).unwrap().clone();
        arr![uid, ENDED_AT, 1, kind, arr![bin(&message)], true, false, false, result_uid]
    }

    #[test]
    fn the_dark_omens_rankings_are_read_and_told_apart() {
        let (damage_uid, essence_uid) = ("efa2484f-e61d-41e2-9c7f-25fac121b1df", "f553b1cf-3cde-4f2d-9ea3-2e9d0e96c8d1");
        let p = players();
        let listing = expand_blobs(&arr![arr![Value::Map(vec![])], arr![arr![
            entry("d4f94d3a-d11d-41e2-9c7f-25fac121b1df", arr![ITEM_GAIN_TRACKER, arr![1033, 1], "omens_damage"], damage_uid),
            entry("3980ca1e-e66d-4aa1-8a6e-c9f5ae6d2ca3", arr![POINTS_MINING, arr![1033, 1]], essence_uid)]]]);
        let damage = bin(&arr![ITEM_GAIN_TRACKER, arr![1033, 1], "omens_damage",
                               arr![arr![arr![arr![p[0].0], 16331921], arr![arr![p[1].0], 12880697]]]]);
        let essence = bin(&arr![POINTS_MINING, arr![1033, 1], Value::Map(vec![
            (Value::str("2"), arr![arr![p[0].0], 3122000]), (Value::str("1"), arr![arr![p[2].0], 3122001])])]);
        let details = expand_blobs(&arr![arr![Value::Map(vec![])], arr![Value::Map(vec![
            (Value::str(damage_uid), arr![damage, true]), (Value::str(essence_uid), arr![essence, true])])]]);
        let mut c = JournalCollector::new(None);
        c.take_stream(&listing, 1.0);
        c.take_stream(&details, 2.0);
        c.take_profiles(&profiles(&p));
        let by: HashMap<String, Tournament> = c.tournaments().into_iter().map(|t| (t.result_uid.clone(), t)).collect();
        let omens = &by[damage_uid];
        assert_eq!((Some("1033:1".to_string()), format!("{}:omens_damage", ITEM_GAIN_TRACKER)),
                   (omens.tournament_key.clone(), omens.ranking.clone()));
        assert_eq!(vec![("Naughtius Maximus".to_string(), 16331921), ("Lion".to_string(), 12880697)],
                   omens.rows.iter().map(|r| (r.name.clone().unwrap(), r.points)).collect::<Vec<_>>());
        assert_eq!(Some(ENDED_AT), omens.ended_at);
        let e = &by[essence_uid];
        assert_eq!(POINTS_MINING, e.ranking);
        assert_eq!(vec![p[2].0, p[0].0], e.rows.iter().map(|r| r.player_id).collect::<Vec<_>>());
        assert_eq!(POINTS_MINING, build_payload(e, "Omen Essence", None, "t", false)["ranking"]);
        assert_eq!("", build_payload(&Tournament::new("x", None, None), "", None, "t", false)["ranking"]);
    }

    #[test]
    fn the_trials_of_olympus_ranking_is_read() {
        let uid = "38509dc8-d8fa-4614-a4c0-fdc03336f6cf";
        let rows: Vec<(Value, Value)> =
            players().iter().enumerate().map(|(i, (p, _, _))| (Value::str((i + 1).to_string()), arr![arr![*p], 900 - i as i64])).collect();
        let detail = bin(&arr![MULTISTAGE, arr![1040, 1], Value::Map(rows)]);
        let mut c = JournalCollector::new(None);
        c.take_stream(&expand_blobs(&arr![arr![Value::Map(vec![])], arr![Value::Map(vec![(Value::str(uid), arr![detail, true])])]]), 4.0);
        c.take_profiles(&profiles(&players()));
        let t = &c.tournaments()[0];
        assert_eq!((Some("1040:1".to_string()), MULTISTAGE.to_string()), (t.tournament_key.clone(), t.ranking.clone()));
        assert_eq!(vec![900, 899, 898, 897], t.rows.iter().map(|r| r.points).collect::<Vec<_>>());
        assert_eq!(Some("Naughtius Maximus".to_string()), t.rows[0].name);
        assert!(c.unknown_details.is_empty());
    }

    #[test]
    fn an_unknown_detail_is_remembered_with_a_sketch_of_its_shape() {
        let uid = "11111111-2222-4333-8444-555555555555";
        let detail = bin(&arr!["some_new_tournament_entry", arr![1050, 2], arr![arr![arr![arr![42], 7]]]]);
        let mut c = JournalCollector::new(None);
        c.take_stream(&expand_blobs(&arr![arr![Value::Map(vec![])], arr![Value::Map(vec![(Value::str(uid), arr![detail, true])])]]), 5.0);
        let (kind, shape) = &c.unknown_details[uid];
        assert_eq!("some_new_tournament_entry", kind);
        assert!(shape.contains("type 1050:2"), "{}", shape);
        assert!(shape.len() <= SAMPLE_CHARS + 30);
        assert!(c.tournaments().is_empty());
    }

    pub const OUR_CLAN: i128 = 936302870583;

    /// A clans' ranking card as the Journal list carries it (shape of 2026-11-07, Rise of the Ancients).
    pub fn clan_card_entry(entry_uid: &str, ended_at: i128, key: (i64, i64), clans: &[(i128, i128)]) -> Value {
        let ranking: Vec<Value> = clans.iter().map(|(c, p)| arr![arr![*c], *p]).collect();
        let tiers = arr![arr![1, arr![2004282, 2004290]], arr![1, arr![2004283]], arr![1, arr![2004284]], arr![3, arr![2004285]],
                         arr![4, arr![2004286]]];
        let message = arr![CLAN_RESULT, arr![key.0, key.1], 1, arr![arr![1, 1, Value::Arr(ranking), tiers, arr![]]]];
        arr![entry_uid, ended_at, ended_at * 1000, CLAN_RESULT, arr![bin(&message)], true, false, false, Value::Nil]
    }

    /// A stages tournament's results entry, and its detail (shape of 2026-11-07, Trials of Olympus).
    pub fn stages_entry(entry_uid: &str, result_uid: &str, ended_at: i128) -> Value {
        arr![entry_uid, ended_at, ended_at * 1000, STAGES_RESULT, arr![bin(&arr![STAGES_RESULT, arr![1032, 1]])], true, false, false,
             result_uid]
    }

    pub fn stages_detail_message(our_place: usize) -> Value {
        let hash = 987815103534332535i64;
        let received = arr![arr![arr![hash, bin(&arr![702059, 1680])], arr![hash, bin(&arr![20, 500000000])],
                                 arr![hash, bin(&arr![31, 4000000])], arr![hash, bin(&arr![701216, 1320])]]];
        let mut clans = vec![(523986010945i128, 48291725i64), (210453398529, 35238057)];
        clans.insert(our_place - 1, (OUR_CLAN, 43043175));
        let ranking: Vec<(Value, Value)> =
            clans.iter().enumerate().map(|(i, (c, p))| (Value::str((i + 1).to_string()), arr![arr![*c], *p])).collect();
        arr![STAGES_RESULT, arr![1032, 1], true, received, Value::Map(ranking),
             arr![arr![1, arr![3000110, 3000610]], arr![1, arr![3000620]], arr![1, arr![3000630]]]]
    }

    #[test]
    fn the_clans_ranking_card_gives_the_clans_place_and_its_rewards() {
        let mut clans: Vec<(i128, i128)> = (1..=100).map(|i| (1_000_000 + i, 1000 - i)).collect();
        clans[4] = (OUR_CLAN, 995);
        let card = parse_clan_entry(&expand_blobs(&clan_card_entry("c7943f88-2856-4c50-9ec6-aa99929223c8", ENDED_AT, (1024, 1), &clans)))
            .unwrap();
        assert!(card.complete, "the list carries the whole card");
        assert_eq!(None, card.result_uid);
        assert_eq!(Some("1024:1".to_string()), card.tournament_key);
        assert_eq!(100, card.ranking.len());
        assert_eq!(Some((5, 995)), card.position_of(OUR_CLAN));
        assert_eq!(Some(&vec![2004285]), card.tier_of(5), "places 4 to 6 share the fourth tier");
        assert_eq!(Some(&vec![2004282, 2004290]), card.tier_of(1));
        assert_eq!(None, card.tier_of(11), "past the last tier there is nothing");

        let names: HashMap<i128, String> = [(31, "Dragon Coins".to_string())].into_iter().collect();
        let rewards: HashMap<i128, Vec<(i128, i128)>> = [(2004285, vec![(31, 2_000_000)])].into_iter().collect();
        let payload = clan_result_payload(&card, Some(OUR_CLAN), &names, &rewards);
        assert_eq!(json!(5), payload["position"]);
        assert_eq!(json!(995), payload["points"]);
        assert_eq!(json!([{"item_id": 31, "name": "Dragon Coins", "amount": 2000000}]), payload["rewards"]);
        assert_eq!("2026-09-12T17:00:26Z", payload["ended_at"]);

        let outside = clan_result_payload(&card, Some(42), &names, &rewards);
        assert_eq!((Json::Null, Json::Null, json!([]), json!(100)),
                   (outside["position"].clone(), outside["points"].clone(), outside["rewards"].clone(), outside["clans_listed"].clone()));
    }

    #[test]
    fn the_results_of_a_tournament_in_stages_say_what_the_clan_received() {
        let entry = expand_blobs(&stages_entry("c16a5e54-15d4-447c-8e9d-d05486620e29", RESULT_UID, ENDED_AT));
        let mut card = parse_clan_entry(&entry).unwrap();
        assert!(!card.complete, "its detail has to be asked for");
        assert_eq!(Some(RESULT_UID.to_string()), card.result_uid);
        let answer = expand_blobs(&arr![arr![Value::Map(vec![(Value::str(RESULT_UID), arr![bin(&stages_detail_message(2)), true])])]]);
        assert!(read_stages_detail(&mut card, &answer));
        assert!(card.complete);
        assert_eq!(Some((2, 43043175)), card.position_of(OUR_CLAN));
        assert_eq!(Some(vec![(702059, 1680), (20, 500000000), (31, 4000000), (701216, 1320)]), card.received);
        let names: HashMap<i128, String> = [(702059, "Olympus Elite Chest".to_string())].into_iter().collect();
        let payload = clan_result_payload(&card, Some(OUR_CLAN), &names, &HashMap::new());
        assert_eq!(json!(2), payload["position"]);
        assert_eq!(json!({"item_id": 702059, "name": "Olympus Elite Chest", "amount": 1680}), payload["rewards"][0]);
        assert_eq!(json!(4), json!(payload["rewards"].as_array().unwrap().len()));
        assert_eq!(STAGES_RESULT, payload["kind"]);
        assert_eq!(RESULT_UID, payload["result_uid"]);

        let mut other = parse_clan_entry(&entry).unwrap();
        assert!(!read_stages_detail(&mut other, &expand_blobs(&journal_detail(&players()))), "a ranking is not its detail");
    }

    #[test]
    fn a_broken_cache_file_is_an_empty_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("perfis.json");
        std::fs::write(&path, "{not json").unwrap();
        assert!(ProfileCache::new(&path).load().is_empty());
    }

    // ------------------------------------------------ rankings in divisions

    const CLAN: i128 = 4410931413044;
    /// Another clan with the same tag.
    const OTHER_CLAN: i128 = (5 << 32) | 77;

    fn pid(realm: i128, n: i128) -> i128 {
        (realm << 32) | n
    }

    fn profile_rows(players: &[(i128, &str, i128)]) -> Value {
        let rows: Vec<Value> = players
            .iter()
            .map(|(p, name, clan)| arr![arr![*p], "acc", *name, "BR", 3, 1, 2, 444, 45, 25, 1000, arr![*clan], 528144, "KOK"])
            .collect();
        arr![Value::Arr(rows)]
    }

    /// `size` players of a division, best first, with `ours` at their places (place, player).
    fn division_rows(realm: i128, size: usize, top: i128, ours: &[(usize, i128)]) -> Value {
        let rows: Vec<Value> = (1..=size)
            .map(|place| {
                let player = ours.iter().find(|(p, _)| *p == place).map(|(_, id)| *id).unwrap_or(pid(realm, 100_000 + place as i128));
                arr![arr![player], top - place as i128 * 10]
            })
            .collect();
        Value::Arr(rows)
    }

    fn group(level: i64, rows: Value) -> Value {
        arr![level, 1, rows, arr![arr![10, arr![2004285]]], arr![]]
    }

    fn answer(uid: &str, messages: &[Value]) -> Value {
        let mut list: Vec<Value> = messages.iter().map(bin).collect();
        list.push(Value::Bool(true));
        expand_blobs(&arr![arr![Value::Map(vec![])], arr![Value::Map(vec![(Value::str(uid), Value::Arr(list))])]])
    }

    fn by_id(t: &Tournament) -> HashMap<i128, RankingRow> {
        t.rows.iter().map(|r| (r.player_id, r.clone())).collect()
    }

    #[test]
    fn every_division_is_read_and_only_the_clans_members_are_kept() {
        let (a, b, c, zero, me) = (pid(7, 1), pid(7, 2), pid(9, 3), pid(7, 4), pid(7, 5));
        let stranger = pid(5, 6); // same tag, another clan
        let mut col = JournalCollector::new(None);
        col.take_profiles(&profile_rows(&[(a, "Ana", CLAN), (b, "Bia", CLAN), (c, "Caio", CLAN), (zero, "Zeca", CLAN),
                                          (stranger, "Intruso", OTHER_CLAN)]));
        assert_eq!(5, col.set_clan(CLAN, Some(me)), "the clan's profiles and the player");
        let message = arr![USER_RESULT, arr![1024, 1], 1, arr![
            group(3, division_rows(7, 300, 900_000, &[(5, a)])),
            group(2, division_rows(8, 400, 500_000, &[(1, c), (120, b), (121, stranger)])),
            group(1, division_rows(9, 350, 90_000, &[]))]];
        assert!(col.take_stream(&answer(RESULT_UID, &[message]), 1.0));
        let kept: usize = col.rankings[RESULT_UID].divisions.iter().map(|d| d.rows.len()).sum();
        assert_eq!(3, kept, "only the clan's rows are kept of the 1050 players");
        assert_eq!(vec![300, 400, 350], col.rankings[RESULT_UID].divisions.iter().map(|d| d.size).collect::<Vec<_>>());

        let t = &col.tournaments()[0];
        assert_eq!(3, t.groups);
        assert_eq!(None, t.top_only, "divisions, not the world top");
        assert_eq!(5, t.rows.len(), "every member, the ones without points too");
        let rows = by_id(t);
        assert_eq!((Some(3), Some(5), 899_950), (rows[&a].league_level, rows[&a].division_position, rows[&a].points));
        assert_eq!((Some(2), Some(1), 499_990), (rows[&c].league_level, rows[&c].division_position, rows[&c].points));
        assert_eq!((Some(2), Some(120)), (rows[&b].league_level, rows[&b].division_position));
        for missing in [zero, me] {
            assert_eq!((None, None, false), (rows[&missing].league_level, rows[&missing].division_position, rows[&missing].placed));
        }
        assert!(!rows.contains_key(&stranger), "a tag is not a clan");
        assert_eq!(vec![1, 2, 3, 4, 5], t.rows.iter().map(|r| r.position).collect::<Vec<_>>());
        assert_eq!(vec![a, c, b], t.rows[..3].iter().map(|r| r.player_id).collect::<Vec<_>>(), "the place in the clan goes by points");
        assert_eq!((0, 2), (t.without_points(), t.not_found()), "in no division: N/D, not 0");
        let report = checks(t);
        assert!(report.iter().any(|(ok, m)| *ok && m == "5 clan member(s) in the ranking (expected: 1 to 100)"));
        assert!(report.iter().any(|(_, m)| m == "3 group(s)/division(s) read"));
        assert!(report.iter().any(|(_, m)| m.starts_with("2 member(s) whose score the game did not give")));
        let payload = build_payload(t, "Epic", None, "t", false);
        assert_eq!(json!({"position": 1, "name": "Ana", "points": 899_950, "player_id": a as i64, "power": 1000,
                          "league_level": 3, "division_position": 5}), payload["rows"][0]);
        assert_eq!(json!(3), payload["groups_read"]);
    }

    /// A list of 1000 with Ana in it and Bia, Zeca and the player outside it.
    fn capped_ranking() -> (JournalCollector, [i128; 4]) {
        let (a, b, zero, me) = (pid(7, 1), pid(7, 2), pid(7, 4), pid(7, 5));
        let mut col = JournalCollector::new(None);
        col.take_profiles(&profile_rows(&[(a, "Ana", CLAN), (b, "Bia", CLAN), (zero, "Zeca", CLAN)]));
        col.set_clan(CLAN, Some(me));
        col.take_stream(&journal_list(0, (1024, 1)), 1.0);
        let message = arr![USER_RESULT, arr![1024, 1], 1, arr![group(1, division_rows(9, 1000, 900_000, &[(10, a)]))]];
        assert!(col.take_stream(&answer(RESULT_UID, &[message]), 2.0));
        (col, [a, b, zero, me])
    }

    #[test]
    fn the_clan_tab_of_the_same_edition_completes_who_no_list_has() {
        let (mut col, [a, b, zero, me]) = capped_ranking();
        assert_eq!(3, col.tournaments()[0].not_found());
        assert_eq!(Some(WORLD_TOP), col.tournaments()[0].top_only, "one list of the world top");
        assert_eq!(json!(1000), build_payload(&col.tournaments()[0], "Epic", None, "t", false)["top_only"]);
        assert_eq!(vec![(1024, 1)], col.keys_to_complete());
        let ended = ENDED_AT + 600;
        col.take_clan_tab("1024:1", ended, &[(a, 899_900), (b, 1_234), (zero, 0), (pid(5, 6), 77)]);
        let t = &col.tournaments()[0];
        let rows = by_id(t);
        assert_eq!(2, t.from_clan_tab);
        assert_eq!((true, 1_234), (rows[&b].placed, rows[&b].points));
        assert_eq!((true, 0), (rows[&zero].placed, rows[&zero].points), "a zero of the tab is a real 0");
        assert!(!rows[&me].placed, "not in the tab either: N/D");
        assert!(!rows.contains_key(&pid(5, 6)), "only the clan's members");
        assert_eq!((1, 1), (t.without_points(), t.not_found()));
        assert_eq!(json!(1_234), build_payload(t, "Epic", None, "t", false)["rows"][1]["points"]);
        assert_eq!(Json::Null, build_payload(t, "Epic", None, "t", false)["rows"][3]["points"]);
    }

    #[test]
    fn a_clan_tab_of_another_edition_all_zeros_or_disagreeing_is_not_used() {
        let [a, b] = [pid(7, 1), pid(7, 2)];
        let other_edition = ENDED_AT + SAME_EDITION_SECONDS + 1;
        let tabs: [(i128, Vec<(i128, i128)>); 3] = [(other_edition, vec![(a, 899_900), (b, 5)]),
                                                    (ENDED_AT, vec![(a, 0), (b, 0)]),
                                                    (ENDED_AT, vec![(a, 1), (b, 5)])];
        for (ended, scores) in tabs {
            let (mut col, _) = capped_ranking();
            col.take_clan_tab("1024:1", ended, &scores);
            let t = &col.tournaments()[0];
            assert_eq!((0, 3), (t.from_clan_tab, t.not_found()), "tab {:?} at {}", scores, ended);
        }
    }

    #[test]
    fn rankings_with_other_names_and_types_are_read_too() {
        let a = pid(3, 1);
        let mut col = JournalCollector::new(None);
        col.take_profiles(&profile_rows(&[(a, "Ana", CLAN)]));
        col.set_clan(CLAN, None);
        let other_uid = "22222222-3333-4444-8555-666666666666";
        let invented = arr!["galactic_cup_user_result_v2", arr![9999, 7], Value::Map(vec![
            (Value::str("divisions"), arr![arr!["x", group(4, division_rows(3, 150, 10_000, &[(2, a)]))]])])];
        col.take_stream(&answer(RESULT_UID, &[arr![USER_RESULT, arr![1024, 1], 1, arr![group(6, division_rows(3, 200, 70_000, &[(9, a)]))]]]), 1.0);
        col.take_stream(&answer(other_uid, &[invented]), 2.0);
        let notes = col.take_notes();
        assert_eq!(1, notes.len());
        assert!(notes[0].contains("galactic_cup_user_result_v2") && notes[0].contains("9999:7"), "{}", notes[0]);
        let ts: HashMap<String, Tournament> = col.tournaments().into_iter().map(|t| (t.result_uid.clone(), t)).collect();
        assert_eq!((Some("1024:1".to_string()), String::new()), (ts[RESULT_UID].tournament_key.clone(), ts[RESULT_UID].ranking.clone()));
        assert_eq!((Some(6), Some(9)), (ts[RESULT_UID].rows[0].league_level, ts[RESULT_UID].rows[0].division_position));
        let t = &ts[other_uid];
        assert_eq!((Some("9999:7".to_string()), "galactic_cup_user_result_v2".to_string()), (t.tournament_key.clone(), t.ranking.clone()));
        assert_eq!((Some(4), Some(2), 9_980), (t.rows[0].league_level, t.rows[0].division_position, t.rows[0].points));
    }

    #[test]
    fn groups_are_found_at_any_depth_and_place() {
        let rows = |n: i128| division_rows(4, 120, 50_000 + n, &[]);
        let message = arr![USER_RESULT, arr![1024, 1], Value::Map(vec![(Value::str("a"), arr![group(2, rows(0))])]),
                           arr![arr![arr![arr!["deep", 5, rows(1)]]]], arr![rows(2)]];
        let found = parse_ranking_message(Some(&message)).unwrap();
        assert_eq!(vec![Some(2), Some(5), None], found.divisions.iter().map(|d| d.level).collect::<Vec<_>>());
        assert_eq!(vec![2, 5, 3], found.divisions.iter().map(|d| d.league_level()).collect::<Vec<_>>(),
                   "without a level of its own, a group is known by its order");
        assert!(found.divisions.iter().all(|d| d.size == 120 && !d.card));
    }

    #[test]
    fn members_split_between_messages_and_results_are_joined_once() {
        let (a, b, c) = (pid(2, 1), pid(2, 2), pid(2, 3));
        let mut col = JournalCollector::new(None);
        col.take_profiles(&profile_rows(&[(a, "Ana", CLAN), (b, "Bia", CLAN), (c, "Caio", CLAN)]));
        col.set_clan(CLAN, None);
        // One result uid, its divisions in two messages; Ana is in both, the later one counts.
        let first = arr![USER_RESULT, arr![1024, 1], 1, arr![group(2, division_rows(2, 300, 9_000, &[(3, a)]))]];
        let second = arr![USER_RESULT, arr![1024, 1], 1, arr![group(1, division_rows(2, 300, 5_000, &[(7, b), (8, a)]))]];
        col.take_stream(&answer(RESULT_UID, std::slice::from_ref(&first)), 1.0);
        col.take_stream(&answer(RESULT_UID, &[second]), 2.0);
        col.take_stream(&answer(RESULT_UID, &[first]), 3.0); // asked again: not a new group
        // The clanmates' card of the same tournament, under another result uid, fills in Caio.
        let card_uid = "00000000-1111-4222-8333-444444444444";
        let card = arr![USER_RESULT, arr![1024, 1], 1, arr![arr![1, 1, arr![arr![arr![a], 1], arr![arr![c], 0]], arr![], arr![]]]];
        col.take_stream(&answer(card_uid, &[card]), 4.0);
        let list = |entry_uid: &str, result_uid: &str| {
            let summary = bin(&arr![USER_RESULT, Value::Nil, arr![1024, 1], 1]);
            arr![entry_uid, ENDED_AT, 1, USER_RESULT, arr![summary], true, false, false, result_uid]
        };
        col.take_stream(&expand_blobs(&arr![arr![Value::Map(vec![])], arr![arr![
            list("3cd16678-5f7b-44f8-847e-0bee495480d9", RESULT_UID), list("4cd16678-5f7b-44f8-847e-0bee495480d9", card_uid)]]]), 5.0);

        let ts = col.tournaments();
        assert_eq!(1, ts.len(), "one tournament, not one per result");
        let t = &ts[0];
        assert_eq!(card_uid, t.result_uid, "the card's uid, the one earlier versions sent");
        assert_eq!(vec![card_uid.to_string(), RESULT_UID.to_string()], t.result_uids);
        assert_eq!(3, t.groups);
        assert_eq!(1, t.conflicts);
        let rows = by_id(t);
        assert_eq!(3, t.rows.len());
        assert_eq!((Some(1), Some(8), 4_920), (rows[&a].league_level, rows[&a].division_position, rows[&a].points),
                   "the later message wins, and a division beats the card");
        assert_eq!((None, None, 0), (rows[&c].league_level, rows[&c].division_position, rows[&c].points));
        assert_eq!(Vec::<i128>::new(), col.missing_profiles(RESULT_UID));
        assert!(checks(t).iter().any(|(_, m)| m.starts_with("1 player(s) found in more than one group")));
    }

    #[test]
    fn the_clanmates_card_reads_the_same_with_the_clan_known() {
        let mut without = JournalCollector::new(None);
        without.take_stream(&journal_detail(&players()), 1.0);
        without.take_profiles(&profiles(&players()));
        let mut with = JournalCollector::new(None);
        with.take_profiles(&profiles(&players()));
        assert_eq!(4, with.set_clan(CLAN, None));
        with.take_stream(&journal_detail(&players()), 1.0);
        let (a, b) = (&without.tournaments()[0], &with.tournaments()[0]);
        assert_eq!(a.rows, b.rows);
        assert_eq!(vec![1703103642, 873578580, 503945198, 0], b.rows.iter().map(|r| r.points).collect::<Vec<_>>());
        assert!(b.rows.iter().all(|r| r.league_level.is_none() && r.division_position.is_none()));
    }

    #[test]
    fn divisions_without_the_clan_known_are_held_and_said_why() {
        let mut col = JournalCollector::new(None);
        col.take_stream(&answer(RESULT_UID, &[arr![USER_RESULT, arr![1024, 1], 1,
            arr![group(2, division_rows(2, 300, 9_000, &[])), group(1, division_rows(3, 300, 900, &[]))]]]), 1.0);
        let t = &col.tournaments()[0];
        assert!(t.needs_clan && !t.has_ranking());
        assert!(checks(t).iter().any(|(ok, m)| !ok && m.contains("clan's members are not known")));
        assert_eq!(Vec::<i128>::new(), col.missing_profiles(RESULT_UID), "no profile asked for 600 strangers");
    }

    #[test]
    fn an_unknown_format_is_reported_by_its_shape_without_ids_or_names() {
        let uid = "11111111-2222-4333-8444-555555555555";
        let detail = arr!["brand_new_result", arr![1060, 3], arr![arr![pid(8, 123456), "Fulano", 77, Value::Float(1.5)]]];
        let mut col = JournalCollector::new(None);
        assert!(col.take_stream(&answer(uid, &[detail]), 1.0));
        let (kind, shape) = &col.unknown_details[uid];
        assert_eq!("brand_new_result", kind);
        assert!(shape.starts_with("type 1060:3 · "), "{}", shape);
        assert!(shape.contains("list(4)[id, str, int, float]"), "{}", shape);
        assert!(!shape.contains("Fulano") && !shape.contains(&pid(8, 123456).to_string()) && !shape.contains("77"), "{}", shape);
        assert!(col.tournaments().is_empty());
    }
}
