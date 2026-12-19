use crate::polygon::MultiPolygon;
use crate::simplify::{
    decimals_for_quant, fmt_bytes, fmt_num, gzip_size, load_geojson_features, put_varint,
    write_geojson_geom, zigzag, LevelTopology, Pt,
};
use anyhow::{bail, Context, Result};
use clap::ValueEnum;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

const Q: f64 = 10_000.0;
const HEADER_LEN: usize = 80;
const NONE_CELL: u32 = u32::MAX;
const BOUNDARY_BIT: u32 = 0x8000_0000;
const TOOL_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DisplayLang {
    /// Prefer Japanese (`name_ja` -> `name_en` -> `name`)
    Ja,
    /// Prefer English (`name_en` -> `name`)
    En,
    /// Keep OSM native `name`
    Native,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PackSchema {
    /// Neutral mgc input schema v1 (external `mgc` header, `names`/`parents`/`source_id`/`flags`, full-resolution by default)
    MgcV1,
    /// Legacy flat GeoJSON schema (simplified by default)
    Legacy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PackLevel {
    /// Admin2 (`municipality`) features only — each carries resolved country & admin1 parents
    Municipality,
    /// Admin1 (`prefecture`) features + `country` fallback for single-tier city-states without Admin1 (e.g. SG)
    Admin1,
    /// Country (`country`) features only
    Country,
    /// All 3 levels (`country` + `prefecture` + `municipality`)
    All,
}

impl PackLevel {
    fn schema_level_str(self) -> &'static str {
        match self {
            PackLevel::Country => "country",
            PackLevel::Admin1 => "admin1",
            PackLevel::Municipality => "admin2",
            PackLevel::All => "mixed",
        }
    }
}

#[derive(Debug, Clone)]
pub struct PackSpec {
    pub id: String,
    pub label: String,
    pub profiles: Vec<String>,
    pub level: PackLevel,
    pub tol_m: f64,
    pub cell_deg: f64,
}

pub fn regional_pack_presets() -> Vec<PackSpec> {
    let s = |arr: &[&str]| arr.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
    let asia_45 = s(&[
        "JP", "CN", "KR", "KP", "TW", "MN", "TH", "VN", "ID", "MY", "SG", "BN", "PH", "KH", "LA",
        "MM", "TL", "IN", "BD", "PK", "NP", "LK", "BT", "MV", "AF", "KZ", "UZ", "KG", "TJ", "TM",
        "IR", "IQ", "SA", "AE", "OM", "KW", "QA", "BH", "YE", "SY", "JO", "LB", "IL", "AM", "AZ",
    ]);
    let oceania_islands = s(&[
        "PG", "FJ", "SB", "VU", "TO", "WS", "FM", "MH", "KI", "PW", "NR", "TV", "CK", "NU", "TK",
        "PN", "NC", "PF", "WF", "FR-CP", "GU", "MP", "AS",
    ]);
    let mut oceania_25 = s(&["AU", "NZ"]);
    oceania_25.extend(oceania_islands.clone());
    let europe_west = s(&[
        "FR", "DE", "GB", "IE", "NL", "BE", "LU", "CH", "AT", "AD", "MC", "LI", "IM", "GG", "JE",
    ]);
    let europe_south = s(&["IT", "ES", "PT", "GR", "MT", "CY", "TR"]);
    let europe_north = s(&["SE", "NO", "FI", "DK", "IS", "EE", "LV", "LT", "FO"]);
    let europe_east = s(&[
        "PL", "CZ", "SK", "HU", "RO", "BG", "UA", "BY", "MD", "HR", "SI", "RS", "BA", "ME", "AL",
        "MK", "XK", "GE",
    ]);
    let mut europe_49 = Vec::new();
    europe_49.extend(europe_west.clone());
    europe_49.extend(europe_south.clone());
    europe_49.extend(europe_north.clone());
    europe_49.extend(europe_east.clone());
    vec![
        PackSpec {
            id: "jp".into(),
            label: "Japan (Admin2)".into(),
            profiles: s(&["JP"]),
            level: PackLevel::Municipality,
            tol_m: 50.0,
            cell_deg: 0.05,
        },
        PackSpec {
            id: "asia-east".into(),
            label: "East Asia ex-JP (Admin2)".into(),
            profiles: s(&["CN", "KR", "KP", "TW", "MN"]),
            level: PackLevel::Municipality,
            tol_m: 100.0,
            cell_deg: 0.10,
        },
        PackSpec {
            id: "asia-se".into(),
            label: "Southeast Asia (Admin2)".into(),
            profiles: s(&[
                "TH", "VN", "ID", "MY", "SG", "BN", "PH", "KH", "LA", "MM", "TL",
            ]),
            level: PackLevel::Municipality,
            tol_m: 100.0,
            cell_deg: 0.10,
        },
        PackSpec {
            id: "asia-south".into(),
            label: "South Asia (Admin2)".into(),
            profiles: s(&["IN", "BD", "PK", "NP", "LK", "BT", "MV", "AF"]),
            level: PackLevel::Municipality,
            tol_m: 100.0,
            cell_deg: 0.10,
        },
        PackSpec {
            id: "asia-central".into(),
            label: "Central Asia (Admin2)".into(),
            profiles: s(&["KZ", "UZ", "KG", "TJ", "TM"]),
            level: PackLevel::Municipality,
            tol_m: 100.0,
            cell_deg: 0.10,
        },
        PackSpec {
            id: "asia-west".into(),
            label: "West Asia / Middle East (Admin2)".into(),
            profiles: s(&[
                "IR", "IQ", "SA", "AE", "OM", "KW", "QA", "BH", "YE", "SY", "JO", "LB", "IL", "AM",
                "AZ",
            ]),
            level: PackLevel::Municipality,
            tol_m: 100.0,
            cell_deg: 0.10,
        },
        PackSpec {
            id: "ru-fe".into(),
            label: "Russia Far East (Admin2)".into(),
            profiles: s(&["RU-FE"]),
            level: PackLevel::Municipality,
            tol_m: 100.0,
            cell_deg: 0.25,
        },
        PackSpec {
            id: "asia-admin1".into(),
            label: "Asia 45 Countries (Admin1 core)".into(),
            profiles: asia_45.clone(),
            level: PackLevel::Admin1,
            tol_m: 200.0,
            cell_deg: 0.25,
        },
        PackSpec {
            id: "asia-country".into(),
            label: "Asia 45 Countries (Country)".into(),
            profiles: asia_45,
            level: PackLevel::Country,
            tol_m: 200.0,
            cell_deg: 0.25,
        },
        // --- Oceania ---
        PackSpec {
            id: "oceania-au-nz".into(),
            label: "Australia & New Zealand (Admin2)".into(),
            profiles: s(&["AU", "NZ"]),
            level: PackLevel::Municipality,
            tol_m: 100.0,
            cell_deg: 0.25,
        },
        PackSpec {
            id: "oceania-islands".into(),
            label: "Pacific Islands (Admin2)".into(),
            profiles: oceania_islands,
            level: PackLevel::Municipality,
            tol_m: 100.0,
            cell_deg: 0.25,
        },
        PackSpec {
            id: "oceania-admin1".into(),
            label: "Oceania 25 Countries/Territories (Admin1 core)".into(),
            profiles: oceania_25.clone(),
            level: PackLevel::Admin1,
            tol_m: 200.0,
            cell_deg: 0.25,
        },
        PackSpec {
            id: "oceania-country".into(),
            label: "Oceania 25 Countries/Territories (Country)".into(),
            profiles: oceania_25,
            level: PackLevel::Country,
            tol_m: 200.0,
            cell_deg: 0.25,
        },
        // --- Europe ---
        PackSpec {
            id: "europe-west".into(),
            label: "Western Europe (Admin2)".into(),
            profiles: europe_west,
            level: PackLevel::Municipality,
            tol_m: 100.0,
            cell_deg: 0.10,
        },
        PackSpec {
            id: "europe-south".into(),
            label: "Southern Europe (Admin2)".into(),
            profiles: europe_south,
            level: PackLevel::Municipality,
            tol_m: 100.0,
            cell_deg: 0.10,
        },
        PackSpec {
            id: "europe-north".into(),
            label: "Northern Europe (Admin2)".into(),
            profiles: europe_north,
            level: PackLevel::Municipality,
            tol_m: 100.0,
            cell_deg: 0.25,
        },
        PackSpec {
            id: "europe-east".into(),
            label: "Central & Eastern Europe (Admin2)".into(),
            profiles: europe_east,
            level: PackLevel::Municipality,
            tol_m: 100.0,
            cell_deg: 0.10,
        },
        PackSpec {
            id: "europe-admin1".into(),
            label: "Europe 49 Countries/Territories (Admin1 core)".into(),
            profiles: europe_49.clone(),
            level: PackLevel::Admin1,
            tol_m: 200.0,
            cell_deg: 0.25,
        },
        PackSpec {
            id: "europe-country".into(),
            label: "Europe 49 Countries/Territories (Country)".into(),
            profiles: europe_49,
            level: PackLevel::Country,
            tol_m: 200.0,
            cell_deg: 0.25,
        },
    ]
}

// ---------- Geofabrik download manifest / snapshot metadata ----------

#[derive(Debug, Deserialize)]
struct GeofabrikManifest {
    #[serde(default)]
    records: BTreeMap<String, GeofabrikManifestEntry>,
}

#[derive(Debug, Deserialize)]
struct GeofabrikManifestEntry {
    #[serde(default)]
    rel_path: String,
    #[serde(default)]
    size_bytes: u64,
    #[serde(default)]
    md5: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InputPbfInfo {
    pub id: String,
    pub file: String,
    pub snapshot: Option<String>,
    pub size_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub md5: Option<String>,
}

/// Extract `YYYY-MM-DD` from Geofabrik dated filename like `japan-261209.osm.pbf`.
pub fn parse_snapshot_from_pbf_name(name: &str) -> Option<String> {
    let stem = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(name)
        .strip_suffix(".osm.pbf")?;
    let (_, date_part) = stem.rsplit_once('-')?;
    if date_part.len() == 6 && date_part.chars().all(|c| c.is_ascii_digit()) {
        let yy = &date_part[0..2];
        let mm = &date_part[2..4];
        let dd = &date_part[4..6];
        return Some(format!("20{yy}-{mm}-{dd}"));
    }
    None
}

fn load_geofabrik_inputs(geofabrik_dir: Option<&Path>) -> Vec<InputPbfInfo> {
    let Some(dir) = geofabrik_dir else {
        return Vec::new();
    };
    let path = dir.join("_downloads.json");
    let Ok(f) = File::open(&path) else {
        return Vec::new();
    };
    let Ok(m) = serde_json::from_reader::<_, GeofabrikManifest>(BufReader::new(f)) else {
        return Vec::new();
    };
    m.records
        .into_iter()
        .map(|(id, e)| {
            let snap = parse_snapshot_from_pbf_name(&e.rel_path);
            InputPbfInfo {
                id,
                file: e.rel_path,
                snapshot: snap,
                size_bytes: e.size_bytes,
                md5: e.md5,
            }
        })
        .collect()
}

fn profile_to_geofabrik_id(code: &str) -> &'static str {
    match code {
        "JP" => "asia/japan",
        "CN" => "asia/china",
        "KR" => "asia/south-korea",
        "KP" => "asia/north-korea",
        "TW" => "asia/taiwan",
        "MN" => "asia/mongolia",
        "TH" => "asia/thailand",
        "VN" => "asia/vietnam",
        "ID" => "asia/indonesia",
        "MY" | "SG" | "BN" => "asia/malaysia-singapore-brunei",
        "PH" => "asia/philippines",
        "KH" => "asia/cambodia",
        "LA" => "asia/laos",
        "MM" => "asia/myanmar",
        "TL" => "asia/east-timor",
        "IN" => "asia/india",
        "BD" => "asia/bangladesh",
        "PK" => "asia/pakistan",
        "NP" => "asia/nepal",
        "LK" => "asia/sri-lanka",
        "BT" => "asia/bhutan",
        "MV" => "asia/maldives",
        "AF" => "asia/afghanistan",
        "KZ" => "asia/kazakhstan",
        "UZ" => "asia/uzbekistan",
        "KG" => "asia/kyrgyzstan",
        "TJ" => "asia/tajikistan",
        "TM" => "asia/turkmenistan",
        "IR" => "asia/iran",
        "IQ" => "asia/iraq",
        "SA" | "AE" | "OM" | "KW" | "QA" | "BH" => "asia/gcc-states",
        "YE" => "asia/yemen",
        "SY" => "asia/syria",
        "JO" => "asia/jordan",
        "LB" => "asia/lebanon",
        "IL" => "asia/israel-and-palestine",
        "AM" => "asia/armenia",
        "AZ" => "asia/azerbaijan",
        "RU-FE" => "russia/far-eastern-fed-district",
        // Australia & Oceania
        "AU" => "australia-oceania/australia",
        "NZ" => "australia-oceania/new-zealand",
        "PG" => "australia-oceania/papua-new-guinea",
        "FJ" => "australia-oceania/fiji",
        "SB" => "australia-oceania/solomon-islands",
        "VU" => "australia-oceania/vanuatu",
        "TO" => "australia-oceania/tonga",
        "WS" => "australia-oceania/samoa",
        "FM" => "australia-oceania/micronesia",
        "MH" => "australia-oceania/marshall-islands",
        "KI" => "australia-oceania/kiribati",
        "PW" => "australia-oceania/palau",
        "NR" => "australia-oceania/nauru",
        "TV" => "australia-oceania/tuvalu",
        "CK" => "australia-oceania/cook-islands",
        "NU" => "australia-oceania/niue",
        "TK" => "australia-oceania/tokelau",
        "PN" => "australia-oceania/pitcairn-islands",
        "NC" => "australia-oceania/new-caledonia",
        "PF" => "australia-oceania/polynesie-francaise",
        "WF" => "australia-oceania/wallis-et-futuna",
        "FR-CP" => "australia-oceania/ile-de-clipperton",
        "GU" | "MP" | "AS" => "australia-oceania/american-oceania",
        // Europe
        "FR" => "europe/france",
        "DE" => "europe/germany",
        "GB" => "europe/united-kingdom",
        "IE" => "europe/ireland-and-northern-ireland",
        "NL" => "europe/netherlands",
        "BE" => "europe/belgium",
        "LU" => "europe/luxembourg",
        "CH" => "europe/switzerland",
        "AT" => "europe/austria",
        "AD" => "europe/andorra",
        "MC" => "europe/monaco",
        "LI" => "europe/liechtenstein",
        "IM" => "europe/isle-of-man",
        "GG" | "JE" => "europe/guernsey-jersey",
        "IT" => "europe/italy",
        "ES" => "europe/spain",
        "PT" => "europe/portugal",
        "GR" => "europe/greece",
        "MT" => "europe/malta",
        "CY" => "europe/cyprus",
        "TR" => "europe/turkey",
        "SE" => "europe/sweden",
        "NO" => "europe/norway",
        "FI" => "europe/finland",
        "DK" => "europe/denmark",
        "IS" => "europe/iceland",
        "EE" => "europe/estonia",
        "LV" => "europe/latvia",
        "LT" => "europe/lithuania",
        "FO" => "europe/faroe-islands",
        "PL" => "europe/poland",
        "CZ" => "europe/czech-republic",
        "SK" => "europe/slovakia",
        "HU" => "europe/hungary",
        "RO" => "europe/romania",
        "BG" => "europe/bulgaria",
        "UA" => "europe/ukraine",
        "BY" => "europe/belarus",
        "MD" => "europe/moldova",
        "HR" => "europe/croatia",
        "SI" => "europe/slovenia",
        "RS" => "europe/serbia",
        "BA" => "europe/bosnia-herzegovina",
        "ME" => "europe/montenegro",
        "AL" => "europe/albania",
        "MK" => "europe/macedonia",
        "XK" => "europe/kosovo",
        "GE" => "europe/georgia",
        _ => "",
    }
}

fn pack_input_pbfs(profiles: &[String], all_inputs: &[InputPbfInfo]) -> Vec<InputPbfInfo> {
    let wanted: FxHashSet<&str> = profiles
        .iter()
        .map(|p| profile_to_geofabrik_id(p.as_str()))
        .filter(|id| !id.is_empty())
        .collect();
    all_inputs
        .iter()
        .filter(|i| wanted.contains(i.id.as_str()))
        .cloned()
        .collect()
}

// ---------- Multilingual name catalog ----------

type NameTriple = (String, Option<String>, Option<String>);

/// Name table built from `country` and `prefecture` features so child municipalities get resolved display names.
struct NameCatalog {
    /// key: (iso1, native_name) -> (name, name_en, name_ja)
    countries: HashMap<(String, String), NameTriple>,
    /// key: iso1 -> (name, name_en, name_ja) fallback
    countries_by_iso: HashMap<String, NameTriple>,
    /// key: (iso1, pref_code) -> (name, name_en, name_ja)
    prefs_by_code: HashMap<(String, String), NameTriple>,
    /// key: (iso1, native_name) -> (name, name_en, name_ja)
    prefs_by_name: HashMap<(String, String), NameTriple>,
}

fn opt_str(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn pick_lang(lang: DisplayLang, native: &str, en: Option<&str>, ja: Option<&str>) -> String {
    match lang {
        DisplayLang::Ja => ja.or(en).unwrap_or(native).to_string(),
        DisplayLang::En => en.unwrap_or(native).to_string(),
        DisplayLang::Native => native.to_string(),
    }
}

fn names_object(local: &str, en: Option<&str>, ja: Option<&str>) -> Value {
    let mut m = Map::new();
    m.insert("local".into(), Value::String(local.to_string()));
    if let Some(e) = en.map(str::trim).filter(|s| !s.is_empty()) {
        m.insert("en".into(), Value::String(e.to_string()));
    }
    if let Some(j) = ja.map(str::trim).filter(|s| !s.is_empty()) {
        m.insert("ja".into(), Value::String(j.to_string()));
    }
    Value::Object(m)
}

impl NameCatalog {
    fn from_props(props: &[Value]) -> Self {
        let mut countries = HashMap::new();
        let mut countries_by_iso = HashMap::new();
        let mut prefs_by_code = HashMap::new();
        let mut prefs_by_name = HashMap::new();

        for p in props {
            let lvl = p["level"].as_str().unwrap_or("");
            let iso1 = opt_str(p, "iso3166_1").unwrap_or_default();
            let native = opt_str(p, "name").unwrap_or_default();
            let en = opt_str(p, "name_en");
            let ja = opt_str(p, "name_ja");
            let entry = (native.clone(), en, ja);
            match lvl {
                "country" => {
                    countries.insert((iso1.clone(), native), entry.clone());
                    countries_by_iso.entry(iso1).or_insert(entry);
                }
                "prefecture" => {
                    if let Some(code) = opt_str(p, "pref_code") {
                        prefs_by_code.insert((iso1.clone(), code), entry.clone());
                    }
                    prefs_by_name.insert((iso1, native), entry);
                }
                _ => {}
            }
        }
        Self {
            countries,
            countries_by_iso,
            prefs_by_code,
            prefs_by_name,
        }
    }

    fn country_triple(&self, p: &Value) -> NameTriple {
        let iso1 = opt_str(p, "iso3166_1").unwrap_or_default();
        let raw_c = opt_str(p, "country").unwrap_or_default();
        if let Some(t) = self
            .countries
            .get(&(iso1.clone(), raw_c.clone()))
            .or_else(|| self.countries_by_iso.get(&iso1))
        {
            return t.clone();
        }
        (raw_c, None, None)
    }

    fn prefecture_triple(&self, p: &Value) -> Option<NameTriple> {
        let iso1 = opt_str(p, "iso3166_1").unwrap_or_default();
        let raw_pref = opt_str(p, "prefecture")?;
        if let Some(code) = opt_str(p, "pref_code") {
            if let Some(t) = self.prefs_by_code.get(&(iso1.clone(), code)) {
                return Some(t.clone());
            }
        }
        if let Some(t) = self.prefs_by_name.get(&(iso1, raw_pref.clone())) {
            return Some(t.clone());
        }
        Some((raw_pref, None, None))
    }

    fn feature_names(&self, p: &Value) -> NameTriple {
        let native = opt_str(p, "name").unwrap_or_default();
        let en = opt_str(p, "name_en");
        let mut ja = opt_str(p, "name_ja");
        // For Japanese wards (`横浜市中区`), guarantee `ja` is also the completed form (`横浜市中区`), not just `中区`.
        if opt_str(p, "iso3166_1").as_deref() == Some("JP")
            && (opt_str(p, "ward").is_some() || ja.is_none())
        {
            ja = Some(native.clone());
        }
        (native, en, ja)
    }

    fn display_country(&self, p: &Value, lang: DisplayLang) -> String {
        let (n, en, ja) = self.country_triple(p);
        pick_lang(lang, &n, en.as_deref(), ja.as_deref())
    }

    fn display_prefecture(&self, p: &Value, lang: DisplayLang) -> Option<String> {
        let (n, en, ja) = self.prefecture_triple(p)?;
        Some(pick_lang(lang, &n, en.as_deref(), ja.as_deref()))
    }

    fn display_name(&self, p: &Value, lang: DisplayLang) -> String {
        let (n, en, ja) = self.feature_names(p);
        pick_lang(lang, &n, en.as_deref(), ja.as_deref())
    }
}

// ---------- Full mgc.bin benchmark estimator (reference / comparison only) ----------

struct MgcRecord {
    code: String,
    pref: String,
    name: String,
    q_polys: Vec<Vec<Vec<Pt>>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MgcFullStats {
    pub features: usize,
    pub zero_features: usize,
    pub polys: usize,
    pub rings: usize,
    pub vertices: usize,
    pub bounds: [f64; 4], // [min_lat, min_lon, max_lat, max_lon]
    pub grid_rows: usize,
    pub grid_cols: usize,
    pub grid_cells: usize,
    pub boundary_cells: usize,
    pub s_munis_bytes: usize,
    pub s_pidx_bytes: usize,
    pub s_pdata_bytes: usize,
    pub s_grid_bytes: usize,
    pub s_blist_bytes: usize,
    pub strings_bytes: usize,
    pub mgc_total_bytes: usize,
    pub mgc_gz_bytes: usize,
    pub geojson_bytes: usize,
    pub geojson_gz_bytes: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExportStats {
    pub features: usize,
    pub zero_features: usize,
    pub polys: usize,
    pub rings: usize,
    pub vertices: usize,
    pub bounds: [f64; 4],
    pub geojson_bytes: usize,
    pub geojson_gz_bytes: usize,
}

fn seg_hits_rect(a: (f64, f64), b: (f64, f64), min: (f64, f64), max: (f64, f64)) -> bool {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let (mut t0, mut t1) = (0.0f64, 1.0f64);
    for (p, q) in [
        (-dx, a.0 - min.0),
        (dx, max.0 - a.0),
        (-dy, a.1 - min.1),
        (dy, max.1 - a.1),
    ] {
        if p == 0.0 {
            if q < 0.0 {
                return false;
            }
        } else {
            let r = q / p;
            if p < 0.0 {
                if r > t1 {
                    return false;
                }
                t0 = t0.max(r);
            } else {
                if r < t0 {
                    return false;
                }
                t1 = t1.min(r);
            }
        }
    }
    true
}

struct StringTable {
    buf: Vec<u8>,
    map: HashMap<String, u32>,
}

impl StringTable {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            map: HashMap::new(),
        }
    }
    fn add(&mut self, s: &str) -> u32 {
        if let Some(&o) = self.map.get(s) {
            return o;
        }
        let o = self.buf.len() as u32;
        let bytes = &s.as_bytes()[..s.len().min(u16::MAX as usize)];
        self.buf
            .extend_from_slice(&(bytes.len() as u16).to_le_bytes());
        self.buf.extend_from_slice(bytes);
        self.map.insert(s.to_string(), o);
        o
    }
}

/// Estimate `mgc.bin` section sizes (for `--compare` benchmark estimation; authoritative binary output is `mgc-build`).
fn estimate_full_mgc_bin(
    records: &[MgcRecord],
    tol_m: f64,
    cell_deg: f64,
    zero_features: usize,
    geojson_bytes: usize,
    geojson_gz_bytes: usize,
) -> Result<MgcFullStats> {
    let mut strings = StringTable::new();
    let mut s_munis = Vec::with_capacity(records.len() * 12);
    let mut s_pidx = Vec::new();
    let mut s_pdata = Vec::new();

    let mut poly_count = 0usize;
    let mut ring_count = 0usize;
    let mut vertex_count = 0usize;

    let mut g_min_lat = i32::MAX;
    let mut g_min_lon = i32::MAX;
    let mut g_max_lat = i32::MIN;
    let mut g_max_lon = i32::MIN;

    let mut flat_polys: Vec<&Vec<Vec<Pt>>> = Vec::new();

    for (muni_idx, rec) in records.iter().enumerate() {
        let c_off = strings.add(&rec.code);
        let p_off = strings.add(&rec.pref);
        let n_off = strings.add(&rec.name);
        s_munis.extend_from_slice(&c_off.to_le_bytes());
        s_munis.extend_from_slice(&p_off.to_le_bytes());
        s_munis.extend_from_slice(&n_off.to_le_bytes());

        for poly in &rec.q_polys {
            flat_polys.push(poly);
            poly_count += 1;
            let off = s_pdata.len() as u32;
            put_varint(&mut s_pdata, poly.len() as u32);
            let (mut min_lat, mut min_lon, mut max_lat, mut max_lon) =
                (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
            for ring in poly {
                ring_count += 1;
                vertex_count += ring.len();
                put_varint(&mut s_pdata, ring.len() as u32);
                let (mut la, mut lo) = (0i32, 0i32);
                for &(y, x) in ring {
                    min_lat = min_lat.min(y);
                    min_lon = min_lon.min(x);
                    max_lat = max_lat.max(y);
                    max_lon = max_lon.max(x);
                    put_varint(&mut s_pdata, zigzag(y - la));
                    put_varint(&mut s_pdata, zigzag(x - lo));
                    la = y;
                    lo = x;
                }
            }
            g_min_lat = g_min_lat.min(min_lat);
            g_min_lon = g_min_lon.min(min_lon);
            g_max_lat = g_max_lat.max(max_lat);
            g_max_lon = g_max_lon.max(max_lon);

            s_pidx.extend_from_slice(&(muni_idx as u32).to_le_bytes());
            for v in [min_lat, min_lon, max_lat, max_lon] {
                s_pidx.extend_from_slice(&v.to_le_bytes());
            }
            s_pidx.extend_from_slice(&off.to_le_bytes());
        }
    }

    if poly_count == 0 {
        bail!("No non-empty polygons left after simplification");
    }

    let cell = (cell_deg * Q).round() as i32;
    if cell <= 0 {
        bail!("cell_deg too small: {cell_deg}");
    }
    let origin_lat = g_min_lat.div_euclid(cell) * cell;
    let origin_lon = g_min_lon.div_euclid(cell) * cell;
    let rows = ((g_max_lat - origin_lat) / cell + 2) as usize;
    let cols = ((g_max_lon - origin_lon) / cell + 2) as usize;
    let grid_cells = rows * cols;
    if grid_cells > 100_000_000 {
        bail!("Grid too large ({rows}x{cols} = {grid_cells} cells) for cell_deg={cell_deg}");
    }

    let margin = (tol_m / 11.0).ceil() + 1.0;
    let ext = (margin / cell as f64).ceil() as usize;
    let mut touch: FxHashMap<usize, Vec<u32>> = FxHashMap::default();
    for (pi, poly) in flat_polys.iter().enumerate() {
        let pid = pi as u32;
        for ring in *poly {
            let n = ring.len();
            if n < 2 {
                continue;
            }
            for i in 0..n {
                let a = ring[i];
                let b = ring[(i + 1) % n];
                let r0 = (((a.0.min(b.0) - origin_lat) / cell).max(0) as usize).saturating_sub(ext);
                let r1 =
                    ((((a.0.max(b.0) - origin_lat) / cell).max(0) as usize) + ext).min(rows - 1);
                let c0 = (((a.1.min(b.1) - origin_lon) / cell).max(0) as usize).saturating_sub(ext);
                let c1 =
                    ((((a.1.max(b.1) - origin_lon) / cell).max(0) as usize) + ext).min(cols - 1);
                let af = (a.1 as f64, a.0 as f64);
                let bf = (b.1 as f64, b.0 as f64);
                for row in r0..=r1 {
                    let y0 = (origin_lat + row as i32 * cell) as f64 - margin;
                    let y1 = y0 + cell as f64 + 2.0 * margin;
                    for col in c0..=c1 {
                        let x0 = (origin_lon + col as i32 * cell) as f64 - margin;
                        let x1 = x0 + cell as f64 + 2.0 * margin;
                        if seg_hits_rect(af, bf, (x0, y0), (x1, y1)) {
                            let idx = row * cols + col;
                            let v = touch.entry(idx).or_default();
                            if v.last() != Some(&pid) {
                                v.push(pid);
                            }
                        }
                    }
                }
            }
        }
    }

    let boundary_cells = touch.len();
    let mut grid = vec![NONE_CELL; grid_cells];
    let mut list_off: Vec<u32> = Vec::with_capacity(boundary_cells + 1);
    let mut list_ids: Vec<u32> = Vec::new();
    let mut touch_keys: Vec<usize> = touch.keys().copied().collect();
    touch_keys.sort_unstable();
    for cell_idx in touch_keys {
        if let Some(mut pids) = touch.remove(&cell_idx) {
            pids.sort_unstable();
            pids.dedup();
            let b_idx = list_off.len() as u32;
            grid[cell_idx] = BOUNDARY_BIT | b_idx;
            list_off.push(list_ids.len() as u32);
            list_ids.extend_from_slice(&pids);
        }
    }
    list_off.push(list_ids.len() as u32);

    let mut s_grid = Vec::with_capacity(grid.len() * 4);
    for g in &grid {
        s_grid.extend_from_slice(&g.to_le_bytes());
    }
    let mut s_blist = Vec::with_capacity((list_off.len() + list_ids.len()) * 4);
    for o in &list_off {
        s_blist.extend_from_slice(&o.to_le_bytes());
    }
    for id in &list_ids {
        s_blist.extend_from_slice(&id.to_le_bytes());
    }

    let mgc_total_bytes = HEADER_LEN
        + s_munis.len()
        + s_pidx.len()
        + s_pdata.len()
        + s_grid.len()
        + s_blist.len()
        + strings.buf.len();

    let mut full_bin = Vec::with_capacity(mgc_total_bytes);
    full_bin.resize(HEADER_LEN, 0);
    full_bin.extend_from_slice(&s_munis);
    full_bin.extend_from_slice(&s_pidx);
    full_bin.extend_from_slice(&s_pdata);
    full_bin.extend_from_slice(&s_grid);
    full_bin.extend_from_slice(&s_blist);
    full_bin.extend_from_slice(&strings.buf);
    let mgc_gz_bytes = gzip_size(&full_bin);

    Ok(MgcFullStats {
        features: records.len(),
        zero_features,
        polys: poly_count,
        rings: ring_count,
        vertices: vertex_count,
        bounds: [
            g_min_lat as f64 / Q,
            g_min_lon as f64 / Q,
            g_max_lat as f64 / Q,
            g_max_lon as f64 / Q,
        ],
        grid_rows: rows,
        grid_cols: cols,
        grid_cells,
        boundary_cells,
        s_munis_bytes: s_munis.len(),
        s_pidx_bytes: s_pidx.len(),
        s_pdata_bytes: s_pdata.len(),
        s_grid_bytes: s_grid.len(),
        s_blist_bytes: s_blist.len(),
        strings_bytes: strings.buf.len(),
        mgc_total_bytes,
        mgc_gz_bytes,
        geojson_bytes,
        geojson_gz_bytes,
    })
}

/// Load raw GeoJSONs for the requested profile codes from `raw_dir`.
/// When `allow_partial` is true, missing profile files are skipped instead of erroring.
fn load_profiles_raw(
    raw_dir: &Path,
    profiles: &[String],
    allow_partial: bool,
) -> Result<(Vec<Value>, Vec<MultiPolygon>, Vec<String>)> {
    let mut all_props = Vec::new();
    let mut all_geoms = Vec::new();
    let mut loaded_profiles = Vec::new();
    let mut seen: FxHashSet<(String, i64)> = FxHashSet::default();

    for code in profiles {
        let fname = format!("{}-admin-3levels.geojson", code.to_lowercase());
        let path = raw_dir.join(&fname);
        if !path.exists() {
            if allow_partial {
                continue;
            }
            bail!(
                "Missing raw GeoJSON for profile {}: expected {}",
                code,
                path.display()
            );
        }
        loaded_profiles.push(code.clone());
        let (props, geoms) = load_geojson_features(&path)?;
        for (p, g) in props.into_iter().zip(geoms) {
            let lvl = p["level"].as_str().unwrap_or("").to_string();
            let oid = p["osm_id"].as_i64().unwrap_or(0);
            if oid != 0 && !seen.insert((lvl, oid)) {
                continue;
            }
            all_props.push(p);
            all_geoms.push(g);
        }
    }
    Ok((all_props, all_geoms, loaded_profiles))
}

fn feature_code(raw: &Value, iso1: &str, osm_id: i64) -> String {
    if iso1 == "JP" {
        if let Some(jis) = opt_str(raw, "jis_code") {
            return jis;
        }
    }
    format!("{iso1}:{osm_id}")
}

/// Build neutral `mgc` schema v1 properties (+ optional `N03_*` compatibility fields).
fn build_mgc_v1_properties(
    raw: &Value,
    catalog: &NameCatalog,
    lang: DisplayLang,
    is_single_country: bool,
    pack_level: PackLevel,
    mgc_compat: bool,
) -> (Value, String, String, String) {
    let raw_lvl = raw["level"].as_str().unwrap_or("");
    let iso1 = opt_str(raw, "iso3166_1").unwrap_or_default();
    let osm_id = raw["osm_id"].as_i64().unwrap_or(0);
    let native_level = raw["admin_level"].as_u64().unwrap_or(0);

    let out_level = match pack_level {
        PackLevel::Country => "country",
        PackLevel::Admin1 => "admin1",
        PackLevel::Municipality => "admin2",
        PackLevel::All => match raw_lvl {
            "country" => "country",
            "prefecture" => "admin1",
            _ => "admin2",
        },
    };

    let code = feature_code(raw, &iso1, osm_id);
    let (f_local, f_en, f_ja) = catalog.feature_names(raw);
    let (c_local, c_en, c_ja) = catalog.country_triple(raw);

    let mut obj = Map::new();
    obj.insert("code".into(), Value::String(code.clone()));
    obj.insert("country".into(), Value::String(iso1.clone()));
    obj.insert("level".into(), Value::String(out_level.into()));
    if let Some(iso2) = opt_str(raw, "iso3166_2") {
        obj.insert("admin1_code".into(), Value::String(iso2));
    }
    obj.insert(
        "names".into(),
        names_object(&f_local, f_en.as_deref(), f_ja.as_deref()),
    );

    // Parents
    if out_level != "country" {
        let mut parents = Map::new();
        parents.insert(
            "country".into(),
            json!({ "names": names_object(&c_local, c_en.as_deref(), c_ja.as_deref()) }),
        );
        if out_level == "admin2" {
            if let Some((p_local, p_en, p_ja)) = catalog.prefecture_triple(raw) {
                if p_local != c_local {
                    parents.insert(
                        "admin1".into(),
                        json!({ "names": names_object(&p_local, p_en.as_deref(), p_ja.as_deref()) }),
                    );
                }
            }
        }
        obj.insert("parents".into(), Value::Object(parents));
    }

    // Source IDs
    let mut source_id = Map::new();
    if osm_id != 0 {
        source_id.insert("osm_relation".into(), Value::Number(osm_id.into()));
    }
    if let Some(wd) = opt_str(raw, "wikidata") {
        source_id.insert("wikidata".into(), Value::String(wd));
    }
    if let Some(jis) = opt_str(raw, "jis_code") {
        source_id.insert("jis".into(), Value::String(jis));
    }
    if !source_id.is_empty() {
        obj.insert("source_id".into(), Value::Object(source_id));
    }
    if native_level > 0 {
        obj.insert("native_level".into(), Value::Number(native_level.into()));
    }

    // Flags (`maritime`, `disputed`, plus `admin1_fallback_from_country` when a country fills an admin1 pack)
    let mut flags: Vec<String> = raw
        .get("flags")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    if pack_level == PackLevel::Admin1 && raw_lvl == "country" {
        flags.push("admin1_fallback_from_country".into());
    }
    if !flags.is_empty() {
        flags.sort();
        flags.dedup();
        obj.insert(
            "flags".into(),
            Value::Array(flags.into_iter().map(Value::String).collect()),
        );
    }

    // Display labels for N03_* backward compatibility & benchmark meta
    let d_country = pick_lang(lang, &c_local, c_en.as_deref(), c_ja.as_deref());
    let d_pref = match raw_lvl {
        "country" => None,
        "prefecture" => Some(pick_lang(lang, &f_local, f_en.as_deref(), f_ja.as_deref())),
        _ => catalog.display_prefecture(raw, lang),
    };
    let d_name = pick_lang(lang, &f_local, f_en.as_deref(), f_ja.as_deref());
    let (mgc_pref, mgc_name) = match pack_level {
        PackLevel::Admin1 | PackLevel::Country => (d_country.clone(), d_name.clone()),
        _ => {
            let pref_label = if is_single_country {
                d_pref.clone().unwrap_or_else(|| d_country.clone())
            } else {
                match &d_pref {
                    Some(pr) if pr != &d_country => format!("{d_country} / {pr}"),
                    _ => d_country.clone(),
                }
            };
            (pref_label, d_name.clone())
        }
    };

    if mgc_compat {
        obj.insert("N03_007".into(), Value::String(code.clone()));
        obj.insert("N03_001".into(), Value::String(mgc_pref.clone()));
        obj.insert("N03_004".into(), Value::String(mgc_name.clone()));
    }

    (Value::Object(obj), code, mgc_pref, mgc_name)
}

/// Build legacy flat properties (+ optional `N03_*` compatibility fields).
fn build_legacy_properties(
    raw: &Value,
    catalog: &NameCatalog,
    lang: DisplayLang,
    is_single_country: bool,
    pack_level: PackLevel,
    mgc_compat: bool,
) -> (Value, String, String, String) {
    let lvl = raw["level"].as_str().unwrap_or("");
    let iso1 = opt_str(raw, "iso3166_1").unwrap_or_default();
    let osm_id = raw["osm_id"].as_i64().unwrap_or(0);

    let d_country = catalog.display_country(raw, lang);
    let d_pref = match lvl {
        "country" => None,
        "prefecture" => Some(catalog.display_name(raw, lang)),
        _ => catalog.display_prefecture(raw, lang),
    };
    let d_name = catalog.display_name(raw, lang);

    let code = feature_code(raw, &iso1, osm_id);

    let (mgc_pref, mgc_name) = match pack_level {
        PackLevel::Admin1 | PackLevel::Country => (d_country.clone(), d_name.clone()),
        _ => {
            let pref_label = if is_single_country {
                d_pref.clone().unwrap_or_else(|| d_country.clone())
            } else {
                match &d_pref {
                    Some(pr) if pr != &d_country => format!("{d_country} / {pr}"),
                    _ => d_country.clone(),
                }
            };
            (pref_label, d_name.clone())
        }
    };

    let mut obj = match raw.as_object() {
        Some(m) => m.clone(),
        None => Map::new(),
    };
    obj.insert("display_country".into(), Value::String(d_country));
    obj.insert(
        "display_prefecture".into(),
        match d_pref {
            Some(s) => Value::String(s),
            None => Value::Null,
        },
    );
    obj.insert("display_name".into(), Value::String(d_name));
    if mgc_compat {
        obj.insert("N03_007".into(), Value::String(code.clone()));
        obj.insert("N03_001".into(), Value::String(mgc_pref.clone()));
        obj.insert("N03_004".into(), Value::String(mgc_name.clone()));
    }
    (Value::Object(obj), code, mgc_pref, mgc_name)
}

/// Select feature indices according to `PackLevel`.
fn select_feature_indices(props: &[Value], level: PackLevel) -> Vec<usize> {
    match level {
        PackLevel::Country => props
            .iter()
            .enumerate()
            .filter(|(_, p)| p["level"].as_str() == Some("country"))
            .map(|(i, _)| i)
            .collect(),
        PackLevel::Municipality => props
            .iter()
            .enumerate()
            .filter(|(_, p)| p["level"].as_str() == Some("municipality"))
            .map(|(i, _)| i)
            .collect(),
        PackLevel::Admin1 => {
            let mut countries_with_pref: FxHashSet<String> = FxHashSet::default();
            for p in props {
                if p["level"].as_str() == Some("prefecture") {
                    if let Some(iso) = opt_str(p, "iso3166_1") {
                        countries_with_pref.insert(iso);
                    }
                }
            }
            props
                .iter()
                .enumerate()
                .filter(|(_, p)| match p["level"].as_str() {
                    Some("prefecture") => true,
                    Some("country") => {
                        let iso = opt_str(p, "iso3166_1").unwrap_or_default();
                        !countries_with_pref.contains(&iso)
                    }
                    _ => false,
                })
                .map(|(i, _)| i)
                .collect()
        }
        PackLevel::All => (0..props.len()).collect(),
    }
}

struct PreparedPack {
    sel_geoms: Vec<MultiPolygon>,
    enriched_props: Vec<Value>,
    mgc_meta: Vec<(String, String, String)>,
    loaded_profiles: Vec<String>,
}

impl PreparedPack {
    fn build_topology(&self, id: &str) -> LevelTopology {
        let local_indices: Vec<usize> = (0..self.enriched_props.len()).collect();
        LevelTopology::build(id.to_string(), local_indices, &self.sel_geoms)
    }
}

fn prepare_pack(
    raw_dir: &Path,
    spec: &PackSpec,
    schema: PackSchema,
    lang: DisplayLang,
    mgc_compat: bool,
    allow_partial: bool,
) -> Result<PreparedPack> {
    let (all_props, all_geoms, loaded_profiles) =
        load_profiles_raw(raw_dir, &spec.profiles, allow_partial)?;
    let catalog = NameCatalog::from_props(&all_props);
    let selected = select_feature_indices(&all_props, spec.level);
    let is_single_country = spec.profiles.len() == 1;

    let mut sel_props = Vec::with_capacity(selected.len());
    let mut sel_geoms = Vec::with_capacity(selected.len());
    let mut mgc_meta = Vec::with_capacity(selected.len());

    for idx in selected {
        let (ep, code, pref, name) = match schema {
            PackSchema::MgcV1 => build_mgc_v1_properties(
                &all_props[idx],
                &catalog,
                lang,
                is_single_country,
                spec.level,
                mgc_compat,
            ),
            PackSchema::Legacy => build_legacy_properties(
                &all_props[idx],
                &catalog,
                lang,
                is_single_country,
                spec.level,
                mgc_compat,
            ),
        };
        sel_props.push(ep);
        sel_geoms.push(all_geoms[idx].clone());
        mgc_meta.push((code, pref, name));
    }

    Ok(PreparedPack {
        sel_geoms,
        enriched_props: sel_props,
        mgc_meta,
        loaded_profiles,
    })
}

fn build_mgc_header(
    spec: &PackSpec,
    pack_inputs: &[InputPbfInfo],
    snapshot: &str,
    source_tolerance_m: f64,
) -> Value {
    let source = if pack_inputs.is_empty() {
        format!("OpenStreetMap via Geofabrik ({})", spec.profiles.join(", "))
    } else if pack_inputs.len() <= 3 {
        let files: Vec<&str> = pack_inputs
            .iter()
            .map(|i| i.file.rsplit(['/', '\\']).next().unwrap_or(i.file.as_str()))
            .collect();
        format!("OpenStreetMap via Geofabrik ({})", files.join(", "))
    } else {
        format!(
            "OpenStreetMap via Geofabrik ({} PBF files, {} countries/regions)",
            pack_inputs.len(),
            spec.profiles.len()
        )
    };
    json!({
        "schema": 1,
        "source": source,
        "snapshot": snapshot,
        "license": "ODbL-1.0",
        "attribution": "© OpenStreetMap contributors",
        "level": spec.level.schema_level_str(),
        "source_tolerance_m": source_tolerance_m,
        "generator": format!("osm-data-handler {TOOL_VERSION}"),
    })
}

/// Export full-resolution GeoJSON (zero simplification, exact 1e-7 deg shared vertices) with `mgc` schema v1 header.
fn export_full_res_v1(
    prep: &PreparedPack,
    mgc_header: &Value,
    export_path: &Path,
) -> Result<ExportStats> {
    let mut gj_buf: Vec<u8> = Vec::with_capacity(512 * 1024);
    gj_buf.extend_from_slice(b"{\"type\":\"FeatureCollection\",\"mgc\":");
    serde_json::to_writer(&mut gj_buf, mgc_header)?;
    gj_buf.extend_from_slice(b",\"features\":[\n");

    let mut polys = 0usize;
    let mut rings = 0usize;
    let mut vertices = 0usize;
    let mut min_lat = f64::INFINITY;
    let mut min_lon = f64::INFINITY;
    let mut max_lat = f64::NEG_INFINITY;
    let mut max_lon = f64::NEG_INFINITY;
    let mut zero_features = 0usize;
    let mut written = 0usize;

    for (feat_idx, mp) in prep.sel_geoms.iter().enumerate() {
        if mp.is_empty() {
            zero_features += 1;
            continue;
        }
        polys += mp.len();
        for poly in mp {
            rings += poly.len();
            for ring in poly {
                vertices += ring.len();
                for &(lon, lat) in ring {
                    min_lat = min_lat.min(lat);
                    min_lon = min_lon.min(lon);
                    max_lat = max_lat.max(lat);
                    max_lon = max_lon.max(lon);
                }
            }
        }
        if written > 0 {
            gj_buf.extend_from_slice(b",\n");
        }
        gj_buf.extend_from_slice(b"{\"type\":\"Feature\",\"properties\":");
        serde_json::to_writer(&mut gj_buf, &prep.enriched_props[feat_idx])?;
        gj_buf.extend_from_slice(b",\"geometry\":");
        write_geojson_geom(&mut gj_buf, mp, 7)?;
        gj_buf.push(b'}');
        written += 1;
    }
    gj_buf.extend_from_slice(b"\n]}\n");

    if let Some(parent) = export_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let mut w = BufWriter::with_capacity(4 * 1024 * 1024, File::create(export_path)?);
    w.write_all(&gj_buf)?;
    w.flush()?;

    let geojson_bytes = gj_buf.len();
    let geojson_gz_bytes = gzip_size(&gj_buf);
    Ok(ExportStats {
        features: written,
        zero_features,
        polys,
        rings,
        vertices,
        bounds: [min_lat, min_lon, max_lat, max_lon],
        geojson_bytes,
        geojson_gz_bytes,
    })
}

fn evaluate_and_optionally_export(
    prep: &PreparedPack,
    topo: &LevelTopology,
    tol_m: f64,
    cell_deg: f64,
    mgc_header: Option<&Value>,
    export_path: Option<&Path>,
) -> Result<MgcFullStats> {
    let simplified = topo.simplify(tol_m, Q, 0.0);
    let decimals = decimals_for_quant(Q);

    let mut gj_buf: Vec<u8> = Vec::with_capacity(256 * 1024);
    if let Some(hdr) = mgc_header {
        gj_buf.extend_from_slice(b"{\"type\":\"FeatureCollection\",\"mgc\":");
        serde_json::to_writer(&mut gj_buf, hdr)?;
        gj_buf.extend_from_slice(b",\"features\":[\n");
    } else {
        gj_buf.extend_from_slice(b"{\"type\":\"FeatureCollection\",\"features\":[\n");
    }

    let mut records: Vec<MgcRecord> = Vec::with_capacity(simplified.len());
    let mut zero_features = 0usize;
    let mut written = 0usize;

    for (feat_idx, mp_f, mp_q) in simplified {
        if mp_f.is_empty() || mp_q.is_empty() {
            zero_features += 1;
            continue;
        }
        if written > 0 {
            gj_buf.extend_from_slice(b",\n");
        }
        gj_buf.extend_from_slice(b"{\"type\":\"Feature\",\"properties\":");
        serde_json::to_writer(&mut gj_buf, &prep.enriched_props[feat_idx])?;
        gj_buf.extend_from_slice(b",\"geometry\":");
        write_geojson_geom(&mut gj_buf, &mp_f, decimals)?;
        gj_buf.push(b'}');
        written += 1;

        let (code, pref, name) = &prep.mgc_meta[feat_idx];
        records.push(MgcRecord {
            code: code.clone(),
            pref: pref.clone(),
            name: name.clone(),
            q_polys: mp_q,
        });
    }
    gj_buf.extend_from_slice(b"\n]}\n");

    let geojson_bytes = gj_buf.len();
    let geojson_gz_bytes = gzip_size(&gj_buf);

    if let Some(out_path) = export_path {
        if let Some(parent) = out_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let mut w = BufWriter::with_capacity(4 * 1024 * 1024, File::create(out_path)?);
        w.write_all(&gj_buf)?;
        w.flush()?;
    }

    estimate_full_mgc_bin(
        &records,
        tol_m,
        cell_deg,
        zero_features,
        geojson_bytes,
        geojson_gz_bytes,
    )
}

#[derive(Debug, Serialize)]
struct PackManifestEntry {
    id: String,
    label: String,
    file: String,
    schema: String,
    level: String,
    source_tolerance_m: f64,
    recommended_cell_deg: f64,
    profiles: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    inputs: Vec<InputPbfInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    export_stats: Option<ExportStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    estimated_mgc_stats: Option<MgcFullStats>,
}

#[derive(Debug, Serialize)]
struct PackManifest {
    schema: u32,
    generated_at: String,
    generator: String,
    license: String,
    attribution: String,
    snapshot: String,
    packs: Vec<PackManifestEntry>,
}

pub struct PackCliOptions {
    pub raw_dir: PathBuf,
    pub geofabrik_dir: Option<PathBuf>,
    pub out_dir: Option<PathBuf>,
    pub packs_filter: String,
    pub schema: PackSchema,
    pub lang: DisplayLang,
    pub mgc_compat: bool,
    pub compare: bool,
    pub tol_override: Option<f64>,
    pub cell_override: Option<f64>,
    pub snapshot_override: Option<String>,
    pub allow_partial: bool,
}

pub fn run_pack_cli(opts: PackCliOptions) -> Result<()> {
    let t_all = Instant::now();
    let presets = regional_pack_presets();

    let is_oceania_pack = |id: &str| id.starts_with("oceania-");
    let is_europe_pack = |id: &str| id.starts_with("europe-");
    let is_asia_pack = |id: &str| !is_oceania_pack(id) && !is_europe_pack(id);
    let has_any_raw = |p: &PackSpec| {
        p.profiles.iter().any(|code| {
            opts.raw_dir
                .join(format!("{}-admin-3levels.geojson", code.to_lowercase()))
                .exists()
        })
    };

    let selected: Vec<PackSpec> = if opts.packs_filter.eq_ignore_ascii_case("all") {
        // Default `all` skips continents with no extracted raw files yet, and excludes `*-country` in `--compare`
        presets
            .into_iter()
            .filter(|p| (!opts.compare || p.level != PackLevel::Country) && has_any_raw(p))
            .collect()
    } else if opts.packs_filter.eq_ignore_ascii_case("asia") {
        presets
            .into_iter()
            .filter(|p| is_asia_pack(&p.id) && (!opts.compare || p.level != PackLevel::Country))
            .collect()
    } else if opts.packs_filter.eq_ignore_ascii_case("oceania") {
        presets
            .into_iter()
            .filter(|p| is_oceania_pack(&p.id) && (!opts.compare || p.level != PackLevel::Country))
            .collect()
    } else if opts.packs_filter.eq_ignore_ascii_case("europe") {
        presets
            .into_iter()
            .filter(|p| is_europe_pack(&p.id) && (!opts.compare || p.level != PackLevel::Country))
            .collect()
    } else {
        let wanted: Vec<String> = opts
            .packs_filter
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let v: Vec<PackSpec> = presets
            .into_iter()
            .filter(|p| wanted.contains(&p.id))
            .collect();
        if v.is_empty() {
            bail!(
                "No packs matched `{}`. Available: all, asia, oceania, europe, jp, asia-east, asia-se, asia-south, asia-central, asia-west, ru-fe, asia-admin1, asia-country, oceania-au-nz, oceania-islands, oceania-admin1, oceania-country, europe-west, europe-south, europe-north, europe-east, europe-admin1, europe-country",
                opts.packs_filter
            );
        }
        v
    };

    if opts.compare {
        println!(
            "=== Asia Regional Pack & Admin1 Estimated mgc.bin Size Benchmark (authoritative build: mgc-build) ==="
        );
        println!(
            "{:<14} {:>6} {:>6} {:>7} {:>7} {:>10} {:>10} {:>10} {:>10} {:>10} {:>10}",
            "PACK",
            "TOL",
            "CELL",
            "FEATS",
            "POLYS",
            "POLY(bin)",
            "GRID",
            "BLIST+STR",
            "MGC.BIN",
            "MGC.GZ",
            "GEOJSON"
        );
        println!("{}", "-".repeat(115));

        let mut sum_50_mgc = 0usize;
        let mut sum_50_gz = 0usize;
        let mut sum_100_mgc = 0usize;
        let mut sum_100_gz = 0usize;
        let mut sum_opt_mgc = 0usize;
        let mut sum_opt_gz = 0usize;

        for spec in &selected {
            let prep = prepare_pack(
                &opts.raw_dir,
                spec,
                opts.schema,
                opts.lang,
                opts.mgc_compat,
                opts.allow_partial,
            )?;
            if prep.enriched_props.is_empty() {
                continue;
            }
            let topo = prep.build_topology(&spec.id);
            let configs: Vec<(f64, f64)> = match spec.level {
                PackLevel::Admin1 => {
                    vec![(100.0, 0.10), (200.0, 0.10), (200.0, 0.25), (500.0, 0.25)]
                }
                PackLevel::Country => vec![(200.0, 0.25), (500.0, 0.25)],
                _ if spec.id == "jp" => vec![(50.0, 0.05), (100.0, 0.05)],
                _ if spec.id == "ru-fe" || spec.id.starts_with("oceania-") => {
                    vec![(100.0, 0.25), (200.0, 0.25)]
                }
                _ => vec![(50.0, 0.05), (50.0, 0.10), (100.0, 0.10)],
            };

            for (tol, cell) in configs {
                let st = evaluate_and_optionally_export(&prep, &topo, tol, cell, None, None)?;
                let poly_bytes = st.s_pidx_bytes + st.s_pdata_bytes;
                let misc_bytes =
                    st.s_blist_bytes + st.s_munis_bytes + st.strings_bytes + HEADER_LEN;
                println!(
                    "{:<14} {:>5.0}m {:>5.2}° {:>7} {:>7} {:>10} {:>10} {:>10} {:>10} {:>10} {:>10}",
                    spec.id,
                    tol,
                    cell,
                    fmt_num(st.features),
                    fmt_num(st.polys),
                    fmt_bytes(poly_bytes),
                    fmt_bytes(st.s_grid_bytes),
                    fmt_bytes(misc_bytes),
                    fmt_bytes(st.mgc_total_bytes),
                    fmt_bytes(st.mgc_gz_bytes),
                    fmt_bytes(st.geojson_bytes),
                );
                if spec.level == PackLevel::Municipality
                    && spec.id != "ru-fe"
                    && !spec.id.starts_with("oceania-")
                {
                    if (tol - 50.0).abs() < 0.1 && (cell - 0.10).abs() < 0.01 {
                        sum_50_mgc += st.mgc_total_bytes;
                        sum_50_gz += st.mgc_gz_bytes;
                    } else if spec.id == "jp" && (tol - 50.0).abs() < 0.1 {
                        sum_50_mgc += st.mgc_total_bytes;
                        sum_50_gz += st.mgc_gz_bytes;
                        sum_opt_mgc += st.mgc_total_bytes;
                        sum_opt_gz += st.mgc_gz_bytes;
                    }
                    if (tol - 100.0).abs() < 0.1
                        && ((spec.id == "jp" && (cell - 0.05).abs() < 0.01)
                            || (spec.id != "jp" && (cell - 0.10).abs() < 0.01))
                    {
                        sum_100_mgc += st.mgc_total_bytes;
                        sum_100_gz += st.mgc_gz_bytes;
                        if spec.id != "jp" {
                            sum_opt_mgc += st.mgc_total_bytes;
                            sum_opt_gz += st.mgc_gz_bytes;
                        }
                    }
                }
            }
        }

        if opts.packs_filter.eq_ignore_ascii_case("all")
            || opts.packs_filter.eq_ignore_ascii_case("asia")
        {
            let asia45_spec = PackSpec {
                id: "asia-45-mono".into(),
                label: "Asia 45 Monolithic (Admin2)".into(),
                profiles: regional_pack_presets()
                    .into_iter()
                    .find(|p| p.id == "asia-admin1")
                    .unwrap()
                    .profiles,
                level: PackLevel::Municipality,
                tol_m: 100.0,
                cell_deg: 0.10,
            };
            let prep = prepare_pack(
                &opts.raw_dir,
                &asia45_spec,
                opts.schema,
                opts.lang,
                opts.mgc_compat,
                opts.allow_partial,
            )?;
            let topo = prep.build_topology(&asia45_spec.id);
            println!("{}", "-".repeat(115));
            for (tol, cell) in [(50.0, 0.05), (50.0, 0.10), (100.0, 0.10)] {
                let st = evaluate_and_optionally_export(&prep, &topo, tol, cell, None, None)?;
                let poly_bytes = st.s_pidx_bytes + st.s_pdata_bytes;
                let misc_bytes =
                    st.s_blist_bytes + st.s_munis_bytes + st.strings_bytes + HEADER_LEN;
                println!(
                    "{:<14} {:>5.0}m {:>5.2}° {:>7} {:>7} {:>10} {:>10} {:>10} {:>10} {:>10} {:>10}",
                    asia45_spec.id,
                    tol,
                    cell,
                    fmt_num(st.features),
                    fmt_num(st.polys),
                    fmt_bytes(poly_bytes),
                    fmt_bytes(st.s_grid_bytes),
                    fmt_bytes(misc_bytes),
                    fmt_bytes(st.mgc_total_bytes),
                    fmt_bytes(st.mgc_gz_bytes),
                    fmt_bytes(st.geojson_bytes),
                );
            }
            println!("{}", "-".repeat(115));
            println!(
                "Sum of 6 Asia regional packs (all 50m, jp=0.05°/other=0.10°) : mgc.bin = {} (gz: {})",
                fmt_bytes(sum_50_mgc),
                fmt_bytes(sum_50_gz)
            );
            println!(
                "Sum of 6 Asia regional packs (jp=50m/0.05° + other=100m/0.10°): mgc.bin = {} (gz: {})",
                fmt_bytes(sum_opt_mgc),
                fmt_bytes(sum_opt_gz)
            );
            println!(
                "Sum of 6 Asia regional packs (all 100m, jp=0.05°/other=0.10°): mgc.bin = {} (gz: {})",
                fmt_bytes(sum_100_mgc),
                fmt_bytes(sum_100_gz)
            );
        }
        eprintln!(
            "\nBenchmark finished in {:.2}s.",
            t_all.elapsed().as_secs_f64()
        );
        return Ok(());
    }

    // Export mode
    let out_dir = opts
        .out_dir
        .context("--out-dir is required unless --compare is specified")?;
    fs::create_dir_all(&out_dir)?;

    let all_inputs = load_geofabrik_inputs(opts.geofabrik_dir.as_deref());
    let global_snapshot = opts
        .snapshot_override
        .clone()
        .or_else(|| {
            all_inputs
                .iter()
                .filter_map(|i| i.snapshot.as_deref())
                .max()
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| utc_now_rfc3339()[..10].to_string());

    let schema_str = match opts.schema {
        PackSchema::MgcV1 => "mgc-v1",
        PackSchema::Legacy => "legacy",
    };
    let lang_str = match opts.lang {
        DisplayLang::Ja => "ja",
        DisplayLang::En => "en",
        DisplayLang::Native => "native",
    };

    println!(
        "=== Exporting Regional Packs (schema={schema_str}, snapshot={global_snapshot}, n03_compat={}) ===",
        opts.mgc_compat
    );
    if opts.schema == PackSchema::MgcV1 && opts.tol_override.unwrap_or(0.0) <= 0.0 {
        println!(
            "{:<14} {:<8} {:>6} {:>7} {:>7} {:>11} {:>10} {:>10}",
            "PACK", "LEVEL", "TOL", "FEATS", "POLYS", "VERTICES", "GEOJSON", "GJ.GZ"
        );
        println!("{}", "-".repeat(82));
    } else {
        println!(
            "{:<14} {:>6} {:>6} {:>7} {:>7} {:>10} {:>10} {:>10} {:>10}",
            "PACK", "TOL", "CELL", "FEATS", "POLYS", "GEOJSON", "GJ.GZ", "EST.MGC", "EST.GZ"
        );
        println!("{}", "-".repeat(92));
    }

    let mut manifest_entries = Vec::new();
    for spec in &selected {
        let cell = opts.cell_override.unwrap_or(spec.cell_deg);
        let prep = prepare_pack(
            &opts.raw_dir,
            spec,
            opts.schema,
            opts.lang,
            opts.mgc_compat,
            opts.allow_partial,
        )?;
        if prep.enriched_props.is_empty() {
            continue;
        }
        let p_inputs = pack_input_pbfs(&prep.loaded_profiles, &all_inputs);
        let p_snapshot = opts
            .snapshot_override
            .clone()
            .or_else(|| {
                p_inputs
                    .iter()
                    .filter_map(|i| i.snapshot.as_deref())
                    .max()
                    .map(ToString::to_string)
            })
            .unwrap_or_else(|| global_snapshot.clone());

        match opts.schema {
            PackSchema::MgcV1 => {
                // Full resolution (tol=0.0) by default so mgc-build owns simplification & border_m!
                let tol = opts.tol_override.unwrap_or(0.0);
                let lvl_str = spec.level.schema_level_str();
                let base_name = if spec.id.ends_with(lvl_str) {
                    spec.id.clone()
                } else {
                    format!("{}-{lvl_str}", spec.id)
                };
                let fname = if tol <= 0.0 {
                    format!("{base_name}.geojson")
                } else {
                    format!("{base_name}-{tol:.0}m.geojson")
                };
                let out_path = out_dir.join(&fname);
                let mgc_hdr = build_mgc_header(spec, &p_inputs, &p_snapshot, tol);

                if tol <= 0.0 {
                    let st = export_full_res_v1(&prep, &mgc_hdr, &out_path)?;
                    println!(
                        "{:<14} {:<8} {:>5.0}m {:>7} {:>7} {:>11} {:>10} {:>10}",
                        spec.id,
                        lvl_str,
                        0.0,
                        fmt_num(st.features),
                        fmt_num(st.polys),
                        fmt_num(st.vertices),
                        fmt_bytes(st.geojson_bytes),
                        fmt_bytes(st.geojson_gz_bytes),
                    );
                    manifest_entries.push(PackManifestEntry {
                        id: spec.id.clone(),
                        label: spec.label.clone(),
                        file: fname,
                        schema: schema_str.into(),
                        level: lvl_str.into(),
                        source_tolerance_m: 0.0,
                        recommended_cell_deg: cell,
                        profiles: prep.loaded_profiles.clone(),
                        inputs: p_inputs,
                        export_stats: Some(st),
                        estimated_mgc_stats: None,
                    });
                } else {
                    let topo = prep.build_topology(&spec.id);
                    let st = evaluate_and_optionally_export(
                        &prep,
                        &topo,
                        tol,
                        cell,
                        Some(&mgc_hdr),
                        Some(&out_path),
                    )?;
                    println!(
                        "{:<14} {:>5.0}m {:>5.2}° {:>7} {:>7} {:>10} {:>10} {:>10} {:>10}",
                        spec.id,
                        tol,
                        cell,
                        fmt_num(st.features),
                        fmt_num(st.polys),
                        fmt_bytes(st.geojson_bytes),
                        fmt_bytes(st.geojson_gz_bytes),
                        fmt_bytes(st.mgc_total_bytes),
                        fmt_bytes(st.mgc_gz_bytes),
                    );
                    manifest_entries.push(PackManifestEntry {
                        id: spec.id.clone(),
                        label: spec.label.clone(),
                        file: fname,
                        schema: schema_str.into(),
                        level: lvl_str.into(),
                        source_tolerance_m: tol,
                        recommended_cell_deg: cell,
                        profiles: prep.loaded_profiles.clone(),
                        inputs: p_inputs,
                        export_stats: None,
                        estimated_mgc_stats: Some(st),
                    });
                }
            }
            PackSchema::Legacy => {
                let tol = opts.tol_override.unwrap_or(spec.tol_m);
                let topo = prep.build_topology(&spec.id);
                let fname = format!("{}-{:.0}m-{lang_str}.geojson", spec.id, tol);
                let out_path = out_dir.join(&fname);
                let st =
                    evaluate_and_optionally_export(&prep, &topo, tol, cell, None, Some(&out_path))?;
                println!(
                    "{:<14} {:>5.0}m {:>5.2}° {:>7} {:>7} {:>10} {:>10} {:>10} {:>10}",
                    spec.id,
                    tol,
                    cell,
                    fmt_num(st.features),
                    fmt_num(st.polys),
                    fmt_bytes(st.geojson_bytes),
                    fmt_bytes(st.geojson_gz_bytes),
                    fmt_bytes(st.mgc_total_bytes),
                    fmt_bytes(st.mgc_gz_bytes),
                );
                manifest_entries.push(PackManifestEntry {
                    id: spec.id.clone(),
                    label: spec.label.clone(),
                    file: fname,
                    schema: schema_str.into(),
                    level: spec.level.schema_level_str().into(),
                    source_tolerance_m: tol,
                    recommended_cell_deg: cell,
                    profiles: spec.profiles.clone(),
                    inputs: p_inputs,
                    export_stats: None,
                    estimated_mgc_stats: Some(st),
                });
            }
        }
    }

    let manifest = PackManifest {
        schema: 1,
        generated_at: utc_now_rfc3339(),
        generator: format!("osm-data-handler {TOOL_VERSION}"),
        license: "ODbL-1.0".into(),
        attribution: "© OpenStreetMap contributors".into(),
        snapshot: global_snapshot,
        packs: manifest_entries,
    };
    let manifest_path = out_dir.join("manifest.json");
    let mut mf = BufWriter::new(File::create(&manifest_path)?);
    serde_json::to_writer_pretty(&mut mf, &manifest)?;
    mf.flush()?;

    eprintln!(
        "\nWrote {} pack(s) + manifest -> {} ({:.2}s)",
        manifest.packs.len(),
        manifest_path.display(),
        t_all.elapsed().as_secs_f64()
    );
    Ok(())
}

/// Format current UTC time as RFC3339 (`YYYY-MM-DDTHH:MM:SSZ`) without external crates.
fn utc_now_rfc3339() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;
    // Howard Hinnant's civil_from_days
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_geofabrik_snapshot_date() {
        assert_eq!(
            parse_snapshot_from_pbf_name("asia/japan/japan-261209.osm.pbf").as_deref(),
            Some("2026-12-09")
        );
        assert_eq!(
            parse_snapshot_from_pbf_name("asia/japan/japan-latest.osm.pbf"),
            None
        );
    }

    #[test]
    fn builds_neutral_mgc_v1_properties_with_parents_and_flags() {
        let country = json!({
            "level": "country",
            "admin_level": 2,
            "osm_id": 2067731,
            "name": "ประเทศไทย",
            "name_en": "Thailand",
            "name_ja": "タイ王国",
            "country": "ประเทศไทย",
            "iso3166_1": "TH"
        });
        let pref = json!({
            "level": "prefecture",
            "admin_level": 4,
            "osm_id": 92277,
            "name": "กรุงเทพมหานคร",
            "name_en": "Bangkok",
            "name_ja": "バンコク",
            "country": "ประเทศไทย",
            "prefecture": "กรุงเทพมหานคร",
            "pref_code": "TH-10",
            "iso3166_1": "TH",
            "iso3166_2": "TH-10"
        });
        let muni = json!({
            "level": "municipality",
            "admin_level": 6,
            "osm_id": 3147280,
            "name": "เขตคลองสาน",
            "name_en": "Khlong San District",
            "name_ja": null,
            "country": "ประเทศไทย",
            "prefecture": "กรุงเทพมหานคร",
            "pref_code": "TH-10",
            "iso3166_1": "TH",
            "iso3166_2": "TH-10",
            "wikidata": "Q1019456",
            "flags": ["maritime"]
        });

        let catalog = NameCatalog::from_props(&[country, pref, muni.clone()]);
        let (props, code, _, _) = build_mgc_v1_properties(
            &muni,
            &catalog,
            DisplayLang::Ja,
            false,
            PackLevel::Municipality,
            true,
        );
        assert_eq!(code, "TH:3147280");
        assert_eq!(props["code"], "TH:3147280");
        assert_eq!(props["country"], "TH");
        assert_eq!(props["level"], "admin2");
        assert_eq!(props["admin1_code"], "TH-10");
        assert_eq!(props["names"]["local"], "เขตคลองสาน");
        assert_eq!(props["names"]["en"], "Khlong San District");
        assert!(props["names"].get("ja").is_none());
        assert_eq!(props["parents"]["country"]["names"]["ja"], "タイ王国");
        assert_eq!(props["parents"]["admin1"]["names"]["ja"], "バンコク");
        assert_eq!(props["source_id"]["osm_relation"], 3147280);
        assert_eq!(props["source_id"]["wikidata"], "Q1019456");
        assert_eq!(props["native_level"], 6);
        assert_eq!(props["flags"][0], "maritime");
        assert_eq!(props["N03_007"], "TH:3147280");
    }
}
