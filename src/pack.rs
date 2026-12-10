use crate::polygon::MultiPolygon;
use crate::simplify::{
    decimals_for_quant, fmt_bytes, fmt_num, gzip_size, load_geojson_features, put_varint,
    write_geojson_geom, zigzag, LevelTopology, Pt,
};
use anyhow::{bail, Context, Result};
use clap::ValueEnum;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

const Q: f64 = 10_000.0;
const HEADER_LEN: usize = 80;
const NONE_CELL: u32 = u32::MAX;
const BOUNDARY_BIT: u32 = 0x8000_0000;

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
pub enum PackLevel {
    /// Admin2 (`municipality`) features only — each carries resolved country & prefecture (matches mgc.bin design)
    Municipality,
    /// Admin1 (`prefecture`) features + `country` fallback for single-tier city-states without Admin1 (e.g. SG)
    Admin1,
    /// All 3 levels (`country` + `prefecture` + `municipality`)
    All,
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

pub fn asia_pack_presets() -> Vec<PackSpec> {
    let s = |arr: &[&str]| arr.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
    let asia_45 = s(&[
        "JP", "CN", "KR", "KP", "TW", "MN", "TH", "VN", "ID", "MY", "SG", "BN", "PH", "KH", "LA",
        "MM", "TL", "IN", "BD", "PK", "NP", "LK", "BT", "MV", "AF", "KZ", "UZ", "KG", "TJ", "TM",
        "IR", "IQ", "SA", "AE", "OM", "KW", "QA", "BH", "YE", "SY", "JO", "LB", "IL", "AM", "AZ",
    ]);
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
            profiles: asia_45,
            level: PackLevel::Admin1,
            tol_m: 200.0,
            cell_deg: 0.10,
        },
    ]
}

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

    fn display_country(&self, p: &Value, lang: DisplayLang) -> String {
        let iso1 = opt_str(p, "iso3166_1").unwrap_or_default();
        let raw_c = opt_str(p, "country").unwrap_or_default();
        if let Some((n, en, ja)) = self
            .countries
            .get(&(iso1.clone(), raw_c.clone()))
            .or_else(|| self.countries_by_iso.get(&iso1))
        {
            return pick_lang(lang, n, en.as_deref(), ja.as_deref());
        }
        raw_c
    }

    fn display_prefecture(&self, p: &Value, lang: DisplayLang) -> Option<String> {
        let iso1 = opt_str(p, "iso3166_1").unwrap_or_default();
        let raw_pref = opt_str(p, "prefecture")?;
        if let Some(code) = opt_str(p, "pref_code") {
            if let Some((n, en, ja)) = self.prefs_by_code.get(&(iso1.clone(), code)) {
                return Some(pick_lang(lang, n, en.as_deref(), ja.as_deref()));
            }
        }
        if let Some((n, en, ja)) = self.prefs_by_name.get(&(iso1, raw_pref.clone())) {
            return Some(pick_lang(lang, n, en.as_deref(), ja.as_deref()));
        }
        Some(raw_pref)
    }

    fn display_name(&self, p: &Value, lang: DisplayLang) -> String {
        let native = opt_str(p, "name").unwrap_or_default();
        let en = opt_str(p, "name_en");
        let ja = opt_str(p, "name_ja");
        // For Japanese wards (`横浜市中区`), OSM `name:ja` is often just `中区` while `name` already has `横浜市中区`.
        if lang == DisplayLang::Ja
            && opt_str(p, "iso3166_1").as_deref() == Some("JP")
            && opt_str(p, "ward").is_some()
        {
            return native;
        }
        pick_lang(lang, &native, en.as_deref(), ja.as_deref())
    }
}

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

/// Compute exact `mgc.bin` section sizes (matching `crates/mgc-build/src/lib.rs`) + full gzip size.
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

    // Flat polygon list for grid boundary-cell pass: (poly_idx, &rings)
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

    // Exact boundary-cell pass matching mgc-build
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
fn load_profiles_raw(
    raw_dir: &Path,
    profiles: &[String],
) -> Result<(Vec<Value>, Vec<MultiPolygon>)> {
    let mut all_props = Vec::new();
    let mut all_geoms = Vec::new();
    let mut seen: FxHashSet<(String, i64)> = FxHashSet::default();

    for code in profiles {
        let fname = format!("{}-admin-3levels.geojson", code.to_lowercase());
        let path = raw_dir.join(&fname);
        if !path.exists() {
            bail!(
                "Missing raw GeoJSON for profile {}: expected {}",
                code,
                path.display()
            );
        }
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
    Ok((all_props, all_geoms))
}

/// Build enriched properties + `(code, pref, name)` tuple for `mgc.bin`.
fn enrich_properties(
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

    // Build stable unique code (`N03_007`)
    let code = if iso1 == "JP" {
        opt_str(raw, "jis_code").unwrap_or_else(|| format!("JP:{osm_id}"))
    } else if lvl == "prefecture" {
        opt_str(raw, "iso3166_2").unwrap_or_else(|| format!("{iso1}:{osm_id}"))
    } else {
        format!("{iso1}:{osm_id}")
    };

    // Build `pref` (`N03_001`) and `name` (`N03_004`) for mgc.bin
    let (mgc_pref, mgc_name) = match pack_level {
        PackLevel::Admin1 => (d_country.clone(), d_name.clone()),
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
    topo: LevelTopology,
    enriched_props: Vec<Value>,
    mgc_meta: Vec<(String, String, String)>, // (code, pref, name) indexed by local feat_idx
}

fn prepare_pack(
    raw_dir: &Path,
    spec: &PackSpec,
    lang: DisplayLang,
    mgc_compat: bool,
) -> Result<PreparedPack> {
    let (all_props, all_geoms) = load_profiles_raw(raw_dir, &spec.profiles)?;
    let catalog = NameCatalog::from_props(&all_props);
    let selected = select_feature_indices(&all_props, spec.level);
    let is_single_country = spec.profiles.len() == 1;

    let mut sel_props = Vec::with_capacity(selected.len());
    let mut sel_geoms = Vec::with_capacity(selected.len());
    let mut mgc_meta = Vec::with_capacity(selected.len());

    for idx in selected {
        let (ep, code, pref, name) = enrich_properties(
            &all_props[idx],
            &catalog,
            lang,
            is_single_country,
            spec.level,
            mgc_compat,
        );
        sel_props.push(ep);
        sel_geoms.push(all_geoms[idx].clone());
        mgc_meta.push((code, pref, name));
    }

    let local_indices: Vec<usize> = (0..sel_props.len()).collect();
    let topo = LevelTopology::build(spec.id.clone(), local_indices, &sel_geoms);
    Ok(PreparedPack {
        topo,
        enriched_props: sel_props,
        mgc_meta,
    })
}

fn evaluate_and_optionally_export(
    prep: &PreparedPack,
    tol_m: f64,
    cell_deg: f64,
    export_path: Option<&Path>,
) -> Result<MgcFullStats> {
    let simplified = prep.topo.simplify(tol_m, Q, 0.0);
    let decimals = decimals_for_quant(Q);

    let mut gj_buf: Vec<u8> = Vec::with_capacity(256 * 1024);
    gj_buf.extend_from_slice(b"{\"type\":\"FeatureCollection\",\"features\":[\n");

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
    level: String,
    lang: String,
    profiles: Vec<String>,
    tol_m: f64,
    cell_deg: f64,
    stats: MgcFullStats,
}

#[derive(Debug, Serialize)]
struct PackManifest {
    generated_at: String,
    packs: Vec<PackManifestEntry>,
}

pub struct PackCliOptions {
    pub raw_dir: PathBuf,
    pub out_dir: Option<PathBuf>,
    pub packs_filter: String,
    pub lang: DisplayLang,
    pub mgc_compat: bool,
    pub compare: bool,
    pub tol_override: Option<f64>,
    pub cell_override: Option<f64>,
}

pub fn run_pack_cli(opts: PackCliOptions) -> Result<()> {
    let t_all = Instant::now();
    let presets = asia_pack_presets();

    let selected: Vec<PackSpec> = if opts.packs_filter.eq_ignore_ascii_case("all") {
        presets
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
                "No packs matched `{}`. Available: jp, asia-east, asia-se, asia-south, asia-central, asia-west, ru-fe, asia-admin1",
                opts.packs_filter
            );
        }
        v
    };

    if opts.compare {
        println!("=== Asia Regional Pack & Admin1 Full mgc.bin Size Benchmark ===");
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
            let prep = prepare_pack(&opts.raw_dir, spec, opts.lang, opts.mgc_compat)?;
            let configs: Vec<(f64, f64)> = match spec.level {
                PackLevel::Admin1 => {
                    vec![(100.0, 0.10), (200.0, 0.10), (200.0, 0.25), (500.0, 0.25)]
                }
                _ if spec.id == "jp" => vec![(50.0, 0.05), (100.0, 0.05)],
                _ if spec.id == "ru-fe" => vec![(100.0, 0.25), (200.0, 0.25)],
                _ => vec![(50.0, 0.05), (50.0, 0.10), (100.0, 0.10)],
            };

            for (tol, cell) in configs {
                let st = evaluate_and_optionally_export(&prep, tol, cell, None)?;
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
                if spec.level == PackLevel::Municipality && spec.id != "ru-fe" {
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

        // Also benchmark monolithic Asia-45 (all 45 countries in 1 file) at 50m & 100m
        if opts.packs_filter.eq_ignore_ascii_case("all") {
            let asia45_spec = PackSpec {
                id: "asia-45-mono".into(),
                label: "Asia 45 Monolithic (Admin2)".into(),
                profiles: asia_pack_presets()
                    .into_iter()
                    .find(|p| p.id == "asia-admin1")
                    .unwrap()
                    .profiles,
                level: PackLevel::Municipality,
                tol_m: 100.0,
                cell_deg: 0.10,
            };
            let prep = prepare_pack(&opts.raw_dir, &asia45_spec, opts.lang, opts.mgc_compat)?;
            println!("{}", "-".repeat(115));
            for (tol, cell) in [(50.0, 0.05), (50.0, 0.10), (100.0, 0.10)] {
                let st = evaluate_and_optionally_export(&prep, tol, cell, None)?;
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

    let lang_str = match opts.lang {
        DisplayLang::Ja => "ja",
        DisplayLang::En => "en",
        DisplayLang::Native => "native",
    };

    println!(
        "=== Exporting Regional Packs (lang={lang_str}, mgc_compat={}) ===",
        opts.mgc_compat
    );
    println!(
        "{:<14} {:>6} {:>6} {:>7} {:>7} {:>10} {:>10} {:>10} {:>10}",
        "PACK", "TOL", "CELL", "FEATS", "POLYS", "GEOJSON", "GJ.GZ", "MGC.BIN", "MGC.GZ"
    );
    println!("{}", "-".repeat(92));

    let mut manifest_entries = Vec::new();
    for spec in &selected {
        let tol = opts.tol_override.unwrap_or(spec.tol_m);
        let cell = opts.cell_override.unwrap_or(spec.cell_deg);
        let prep = prepare_pack(&opts.raw_dir, spec, opts.lang, opts.mgc_compat)?;
        let fname = format!("{}-{:.0}m-{lang_str}.geojson", spec.id, tol);
        let out_path = out_dir.join(&fname);
        let st = evaluate_and_optionally_export(&prep, tol, cell, Some(&out_path))?;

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
            level: format!("{:?}", spec.level).to_lowercase(),
            lang: lang_str.into(),
            profiles: spec.profiles.clone(),
            tol_m: tol,
            cell_deg: cell,
            stats: st,
        });
    }

    let manifest = PackManifest {
        generated_at: utc_now_rfc3339(),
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
