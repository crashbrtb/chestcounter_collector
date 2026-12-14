//! The players' titles (Senator, Flame Keeper, Secutor...): their names and icons.
//!
//! A player's profile (route 402) only carries the titles' ids (roster.rs). What each id
//! is lives in the game's static data, Table 29 of `_no_duplicates` (measured on
//! 13/12/2026, 248 titles):
//!
//! ```text
//! [id, name (vector), description (vector), icons (string: JSON), ..., duration in seconds at [7],
//!  ..., settings (string: JSON) at [9], ..., source (vector) at [12], previous level at [13], ...]
//! ```
//!
//! The icons' JSON names `smallIcon` (28 px), `bigIcon` (50), `rewardIcon` and `mobileIcon` (72);
//! the small ones are not in the Unity CDN as images of their own, so the first of the others the
//! CDN has is used. The settings say `hideInTitlesHistory` for the titles the game leaves out of
//! a player's history (the King's appointments, the premium ones).
//!
//! The names go in every language of the clan site. What was decoded is kept in
//! `config/module_data/members/game_titles.json` with the versions of the files it came
//! from: the CDN is downloaded from again only when the game publishes a new build.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value as Json};

use crate::config::{read_json, write_json_atomic};
use crate::modules::events::api::{Site, SiteClient};
use crate::static_data::{self, text_at};
use crate::tbcodec::Value;

pub const TITLE_TABLE_INDEX: usize = 29;
/// The languages of the clan site, as the game names them.
pub const LOCALES: [&str; 11] = ["en_US", "pt_BR", "de_DE", "es_ES", "fr_FR", "it_IT", "ja_JP", "ko_KR", "ru_RU", "tr_TR", "zh_CN"];
const FILES: [&str; 3] = ["no_duplicates", "strings", "vectors"];
/// The icons of a title, the one most likely to be an image of its own in the CDN first.
const ICON_KEYS: [&str; 5] = ["bigIcon", "rewardIcon", "mobileIcon", "widgetIcon", "smallIcon"];

#[derive(Debug, Clone, PartialEq, Default)]
pub struct GameTitle {
    pub id: i128,
    /// The game's code name: `titles.title_name.<key>`.
    pub key: String,
    /// locale -> name.
    pub names: BTreeMap<String, String>,
    /// The title's images in the game, best first.
    pub icons: Vec<String>,
    /// How long the title lasts once acquired, in seconds; 0 until the game takes it away.
    pub duration: i64,
    /// False for the titles the game leaves out of a player's history.
    pub in_history: bool,
}

impl GameTitle {
    pub fn name(&self) -> String {
        self.names.get(static_data::LOCALE).cloned().or_else(|| self.names.values().next().cloned()).unwrap_or_default()
    }

    pub fn to_json(&self) -> Json {
        json!({"id": self.id as i64, "key": self.key, "names": self.names, "icons": self.icons,
               "duration": self.duration, "in_history": self.in_history})
    }

    pub fn from_json(v: &Json) -> Option<GameTitle> {
        Some(GameTitle {
            id: v["id"].as_i64()? as i128,
            key: v["key"].as_str().unwrap_or("").to_string(),
            names: v["names"].as_object()?.iter().filter_map(|(k, n)| Some((k.clone(), n.as_str()?.to_string()))).collect(),
            icons: v["icons"].as_array().map(|a| a.iter().filter_map(|i| i.as_str().map(String::from)).collect()).unwrap_or_default(),
            duration: v["duration"].as_i64().unwrap_or(0),
            in_history: v["in_history"].as_bool().unwrap_or(true),
        })
    }
}

pub type Titles = BTreeMap<i128, GameTitle>;

/// The text of a vector of the `.mo` (its key, then placeholder/value pairs), as the game
/// writes it: accents kept, only trimmed.
fn vector_text(index: &Value, vectors: &[Value], strings: &[Value], translations: &HashMap<String, String>) -> String {
    let Some(vec) = index.strict_int().and_then(|i| usize::try_from(i).ok()).and_then(|i| vectors.get(i)).and_then(|v| v.as_arr())
    else {
        return String::new();
    };
    let Some(first) = vec.first() else { return String::new() };
    let key = text_at(strings, first);
    if key.is_empty() {
        return String::new();
    }
    let mut text = translations.get(&key).cloned().unwrap_or(key);
    for pair in vec[1..].chunks(2) {
        if let [placeholder, value] = pair {
            let (placeholder, value_key) = (text_at(strings, placeholder), text_at(strings, value));
            let value = translations.get(&value_key).cloned().unwrap_or(value_key);
            if !placeholder.is_empty() {
                text = text.replace(&placeholder, &value);
            }
        }
    }
    text.trim().to_string()
}

/// The code name of a vector: its key, `titles.title_name.senator` -> `senator`.
fn vector_key(index: &Value, vectors: &[Value], strings: &[Value]) -> String {
    let key = index
        .strict_int()
        .and_then(|i| usize::try_from(i).ok())
        .and_then(|i| vectors.get(i))
        .and_then(|v| v.at(0))
        .map(|k| text_at(strings, k))
        .unwrap_or_default();
    key.strip_prefix("titles.title_name.").unwrap_or(&key).to_string()
}

/// Every title of Table 29. `translations` is (locale, .mo bytes).
pub fn decode(strings_raw: &[u8], vectors_raw: &[u8], nodup_raw: &[u8], translations: &[(String, Vec<u8>)]) -> Result<Titles, String> {
    let strings = static_data::first_list(strings_raw)?;
    let vectors = static_data::first_list(vectors_raw)?;
    let mut languages = Vec::new();
    for (locale, mo) in translations {
        languages.push((locale.clone(), static_data::translations(mo)?));
    }
    let mut tables = static_data::tables(nodup_raw, &[TITLE_TABLE_INDEX])?;
    let Some(Value::Map(rows)) = tables.remove(&TITLE_TABLE_INDEX) else {
        return Err("the game's static data has no table of titles".into());
    };
    let mut titles = Titles::new();
    for (_, row) in rows {
        let Some(r) = row.as_arr() else { continue };
        let (Some(id), Some(name)) = (r.first().and_then(|v| v.strict_int()), r.get(1)) else { continue };
        let names: BTreeMap<String, String> = languages
            .iter()
            .map(|(locale, tr)| (locale.clone(), vector_text(name, &vectors, &strings, tr)))
            .filter(|(_, n)| !n.is_empty() && !n.starts_with("titles."))
            .collect();
        let icons_json: Json = r.get(3).map(|i| text_at(&strings, i)).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Json::Null);
        let mut icons: Vec<String> = Vec::new();
        for k in ICON_KEYS {
            if let Some(icon) = icons_json[k].as_str().filter(|i| !i.is_empty()) {
                if !icons.iter().any(|i| i == icon) {
                    icons.push(icon.to_string());
                }
            }
        }
        let settings: Json = r.get(9).map(|i| text_at(&strings, i)).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Json::Null);
        titles.insert(id, GameTitle {
            id,
            key: vector_key(name, &vectors, &strings),
            names,
            icons,
            duration: r.get(7).and_then(|d| d.strict_int()).unwrap_or(0) as i64,
            in_history: settings["hideInTitlesHistory"].as_i64().unwrap_or(0) == 0,
        });
    }
    Ok(titles)
}

pub type VersionFn = Box<dyn Fn() -> Result<Map<String, Json>, String> + Send>;
pub type DownloadFn = Box<dyn Fn(&Map<String, Json>) -> Result<Titles, String> + Send>;

fn cdn_version() -> Result<Map<String, Json>, String> {
    static_data::fetch_cdn_version_in(&FILES, &LOCALES)
}

fn cdn_download(version: &Map<String, Json>) -> Result<Titles, String> {
    let get = |k: &str| version.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let mut translations = Vec::new();
    for locale in LOCALES {
        if version.contains_key(locale) {
            translations.push((locale.to_string(), static_data::fetch_translation(&get(locale))?));
        }
    }
    decode(&static_data::fetch_static(&get("strings"))?, &static_data::fetch_static(&get("vectors"))?,
           &static_data::fetch_static(&get("no_duplicates"))?, &translations)
}

/// The titles' catalogue, from the file when it is of the game's current build.
pub struct TitleCatalog {
    pub path: PathBuf,
    version: VersionFn,
    download: DownloadFn,
}

impl TitleCatalog {
    pub fn new(path: &Path) -> Self {
        Self::with_fetchers(path, Box::new(cdn_version), Box::new(cdn_download))
    }

    pub fn with_fetchers(path: &Path, version: VersionFn, download: DownloadFn) -> Self {
        TitleCatalog { path: path.to_path_buf(), version, download }
    }

    fn cached(&self) -> Option<(Map<String, Json>, Titles)> {
        let data = read_json(&self.path)?;
        let version = data["version"].as_object()?.clone();
        let titles = data["titles"].as_array()?.iter().filter_map(GameTitle::from_json).map(|t| (t.id, t)).collect();
        Some((version, titles))
    }

    /// Every title the game has. The file serves when the game's build is the same, or
    /// when the CDN does not answer; Err only when neither has them.
    pub fn titles(&self) -> Result<Titles, String> {
        let cached = self.cached();
        let version = match (self.version)() {
            Ok(v) => v,
            Err(e) => return cached.map(|(_, t)| t).ok_or(e),
        };
        if let Some((v, t)) = &cached {
            if *v == version && !t.is_empty() {
                return Ok(t.clone());
            }
        }
        match (self.download)(&version) {
            Ok(titles) => {
                let data = json!({"version": version, "titles": titles.values().map(GameTitle::to_json).collect::<Vec<_>>()});
                if let Err(e) = write_json_atomic(&self.path, &data, 0) {
                    crate::warn!("Could not write the titles' catalogue {}: {}", self.path.display(), e);
                }
                Ok(titles)
            }
            Err(e) => cached.map(|(_, t)| t).ok_or(e),
        }
    }
}

/// What the members module needs for the titles beyond the game: their catalogue, and
/// their images on the clan site. The real one is `GameTitles`; `NoTitles` has neither.
pub trait TitleSupport {
    /// The titles of these ids, as far as the game's static data says.
    fn lookup(&self, ids: &[i128]) -> Vec<GameTitle>;
    /// Makes sure the site has an image of each title: title id -> the name of the image it has.
    fn icons(&self, site: &str, token: &str, titles: &[GameTitle]) -> HashMap<i128, String>;
}

pub struct NoTitles;

impl TitleSupport for NoTitles {
    fn lookup(&self, _ids: &[i128]) -> Vec<GameTitle> {
        vec![]
    }
    fn icons(&self, _site: &str, _token: &str, _titles: &[GameTitle]) -> HashMap<i128, String> {
        HashMap::new()
    }
}

pub struct GameTitles {
    pub catalog: TitleCatalog,
    pub client_version: String,
}

impl TitleSupport for GameTitles {
    fn lookup(&self, ids: &[i128]) -> Vec<GameTitle> {
        match self.catalog.titles() {
            Ok(all) => ids.iter().filter_map(|i| all.get(i).cloned()).collect(),
            Err(e) => {
                crate::warn!("The titles' names were not read from the game's CDN: {}", e);
                vec![]
            }
        }
    }

    fn icons(&self, site: &str, token: &str, titles: &[GameTitle]) -> HashMap<i128, String> {
        let client = SiteClient::new(site, token, &self.client_version);
        let known = match client.known_images() {
            Ok(k) => k,
            Err(e) => {
                if e.status != 404 {
                    crate::warn!("Could not ask the site {} which images it has: {}", site, e.message);
                }
                return HashMap::new();
            }
        };
        let index = match crate::unity::ImageIndex::current() {
            Ok(i) => i,
            Err(e) => {
                crate::warn!("The game's image index could not be read: {}", e);
                return HashMap::new();
            }
        };
        let empty = Map::new();
        let have = known["images"].as_object().unwrap_or(&empty);
        let (chosen, fresh) = choose_icons(titles, have, &|n| index.file_of(n).cloned(), &mut |n| index.png(n));
        for chunk in fresh.chunks(20) {
            if let Err(e) = client.send_images(chunk) {
                crate::warn!("The titles' images were not sent to {}: {}", site, e.describe());
                // Only the images the site already had can be shown.
                return chosen.into_iter().filter(|(_, n)| have.contains_key(n)).collect();
            }
        }
        if !fresh.is_empty() {
            crate::info!("{} image(s) of the titles sent to {}.", fresh.len(), site);
        }
        chosen
    }
}

/// For each title, the first of its icons the CDN has that the site already holds as it is
/// or that could be read; and the images to send (`[{name, file_id, png}]`).
pub fn choose_icons(titles: &[GameTitle], have: &Map<String, Json>, file_of: &dyn Fn(&str) -> Option<String>,
                    png: &mut dyn FnMut(&str) -> Result<(String, Vec<u8>), String>) -> (HashMap<i128, String>, Vec<Json>) {
    use base64::Engine;
    let mut chosen = HashMap::new();
    let mut fresh: Vec<Json> = Vec::new();
    for title in titles {
        for icon in &title.icons {
            let Some(file) = file_of(icon) else { continue };
            if have.get(icon).and_then(|v| v.as_str()) == Some(file.as_str()) || fresh.iter().any(|f| f["name"] == json!(icon)) {
                chosen.insert(title.id, icon.clone());
                break;
            }
            match png(icon) {
                Ok((file, bytes)) => {
                    fresh.push(json!({"name": icon, "file_id": file, "png": base64::engine::general_purpose::STANDARD.encode(bytes)}));
                    chosen.insert(title.id, icon.clone());
                    break;
                }
                Err(e) => crate::warn!("Image {} of the title {} not read: {}", icon, title.id, e),
            }
        }
    }
    (chosen, fresh)
}
