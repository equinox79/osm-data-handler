use anyhow::{bail, Context, Result};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DEFAULT_GEOFABRIK_DIR: &str = "geofabrik";
#[cfg(windows)]
const CURL_BIN: &str = "curl.exe";
#[cfg(not(windows))]
const CURL_BIN: &str = "curl";
const GEOFABRIK_BASE_URL: &str = "https://download.geofabrik.de/";
const INDEX_URL: &str = "https://download.geofabrik.de/index-v1-nogeom.json";
const INDEX_CACHE_FILE: &str = "_index-v1-nogeom.json";
const MANIFEST_FILE: &str = "_downloads.json";
const INDEX_MAX_AGE_SECS: u64 = 24 * 60 * 60;
const USER_AGENT: &str = "osm-data-handler/0.1 (polite sequential Geofabrik downloader)";

#[derive(Subcommand)]
pub enum GeofabrikCommand {
    /// List Geofabrik countries/regions with local download status ([DL済] / [未DL])
    #[command(alias = "ls")]
    List {
        /// Optional parent region to filter (e.g. `asia`, `europe`, `japan`, `us`). Omit to list countries
        parent: Option<String>,
        /// Show top-level continents with downloaded child counts
        #[arg(long, default_value_t = false)]
        continents: bool,
        /// Include all sub-regions (full catalog, or recursive subtree under `parent`)
        #[arg(long, default_value_t = false)]
        all: bool,
        /// Show only downloaded regions
        #[arg(short = 'd', long, default_value_t = false)]
        downloaded: bool,
        /// Show only not-yet-downloaded regions
        #[arg(short = 'm', long, default_value_t = false)]
        missing: bool,
        /// Output as JSON
        #[arg(long, default_value_t = false)]
        json: bool,
        /// Force refresh of cached Geofabrik index JSON
        #[arg(long, default_value_t = false)]
        refresh_index: bool,
    },
    /// Search Geofabrik regions by ID, name, ISO code (e.g. JP, KR, US-CA), or path
    Search {
        /// Search query (omit to list top-level continents/regions)
        query: Option<String>,
        /// List direct child sub-regions of the matched region (e.g. `search asia --children`)
        #[arg(long, default_value_t = false)]
        children: bool,
        /// Maximum rows to display
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// Force refresh of cached Geofabrik index JSON
        #[arg(long, default_value_t = false)]
        refresh_index: bool,
    },
    /// Download one or more PBF files into the Geofabrik mirror directory
    Download {
        /// Region IDs, paths, names, or ISO codes (e.g. `japan`, `asia/taiwan`, `KR`, `US-CA`)
        #[arg(required = true)]
        targets: Vec<String>,
        /// Save as `*-latest.osm.pbf` instead of the resolved dated filename (e.g. `japan-261209.osm.pbf`)
        #[arg(long, default_value_t = false)]
        as_latest: bool,
        /// Show resolved URL, size, and target path without downloading
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Re-download even if the file already exists with matching size
        #[arg(long, default_value_t = false)]
        force: bool,
        /// Skip MD5 checksum verification after download
        #[arg(long, default_value_t = false)]
        no_verify: bool,
        /// Polite pause in seconds between consecutive file downloads
        #[arg(long, default_value_t = 5)]
        delay_secs: u64,
        /// Optional curl bandwidth rate limit (e.g. `2M`, `500K`)
        #[arg(long)]
        limit_rate: Option<String>,
        /// Force refresh of cached Geofabrik index JSON
        #[arg(long, default_value_t = false)]
        refresh_index: bool,
    },
    /// List locally downloaded PBF files and optionally check Geofabrik for newer releases
    Status {
        /// Query Geofabrik server to check whether newer dated PBF files are available
        #[arg(long, default_value_t = false)]
        check_updates: bool,
        /// Force refresh of cached Geofabrik index JSON
        #[arg(long, default_value_t = false)]
        refresh_index: bool,
    },
}

#[derive(Debug, Deserialize)]
struct IndexCollection {
    features: Vec<IndexFeature>,
}

#[derive(Debug, Deserialize)]
struct IndexFeature {
    properties: RegionEntry,
}

#[derive(Debug, Clone, Deserialize)]
struct RegionEntry {
    id: String,
    name: String,
    #[serde(default)]
    parent: Option<String>,
    #[serde(default, rename = "iso3166-1:alpha2")]
    iso1: Vec<String>,
    #[serde(default, rename = "iso3166-2")]
    iso2: Vec<String>,
    urls: RegionUrls,
}

#[derive(Debug, Clone, Deserialize)]
struct RegionUrls {
    #[serde(default)]
    pbf: Option<String>,
}

impl RegionEntry {
    /// Relative folder path under `https://download.geofabrik.de/`, e.g. `asia/japan`
    fn rel_dir(&self) -> Option<String> {
        let pbf = self.urls.pbf.as_deref()?;
        let rel = pbf.strip_prefix(GEOFABRIK_BASE_URL)?;
        let dir = rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        Some(dir.to_string())
    }
}

pub fn run_geofabrik(cmd: GeofabrikCommand, base_dir: &Path) -> Result<()> {
    match cmd {
        GeofabrikCommand::List {
            parent,
            continents,
            all,
            downloaded,
            missing,
            json,
            refresh_index,
        } => cmd_list(
            base_dir,
            parent.as_deref(),
            continents,
            all,
            downloaded,
            missing,
            json,
            refresh_index,
        ),
        GeofabrikCommand::Search {
            query,
            children,
            limit,
            refresh_index,
        } => cmd_search(base_dir, query.as_deref(), children, limit, refresh_index),
        GeofabrikCommand::Download {
            targets,
            as_latest,
            dry_run,
            force,
            no_verify,
            delay_secs,
            limit_rate,
            refresh_index,
        } => cmd_download(
            base_dir,
            &targets,
            as_latest,
            dry_run,
            force,
            no_verify,
            delay_secs,
            limit_rate.as_deref(),
            refresh_index,
        ),
        GeofabrikCommand::Status {
            check_updates,
            refresh_index,
        } => cmd_status(base_dir, check_updates, refresh_index),
    }
}

fn load_index(base_dir: &Path, force_refresh: bool) -> Result<Vec<RegionEntry>> {
    fs::create_dir_all(base_dir)
        .with_context(|| format!("Failed to create directory {}", base_dir.display()))?;
    let cache_path = base_dir.join(INDEX_CACHE_FILE);

    let need_fetch = if force_refresh || !cache_path.exists() {
        true
    } else {
        fs::metadata(&cache_path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .map(|age| age > Duration::from_secs(INDEX_MAX_AGE_SECS))
            .unwrap_or(true)
    };

    if need_fetch {
        eprintln!("Fetching Geofabrik index ({INDEX_URL}) ...");
        let tmp_path = base_dir.join(format!("{INDEX_CACHE_FILE}.part"));
        let status = Command::new(CURL_BIN)
            .args([
                "-fsSL",
                "-A",
                USER_AGENT,
                "--retry",
                "3",
                "-o",
                tmp_path.to_str().context("Non-UTF8 cache path")?,
                INDEX_URL,
            ])
            .status()
            .with_context(|| format!("Failed to execute {CURL_BIN} to fetch Geofabrik index"))?;
        if !status.success() {
            let _ = fs::remove_file(&tmp_path);
            bail!("{CURL_BIN} failed to download Geofabrik index (exit {status})");
        }
        fs::rename(&tmp_path, &cache_path)
            .with_context(|| format!("Failed to save {}", cache_path.display()))?;
    }

    let file = File::open(&cache_path)
        .with_context(|| format!("Failed to open {}", cache_path.display()))?;
    let col: IndexCollection = serde_json::from_reader(BufReader::new(file))
        .context("Failed to parse Geofabrik index-v1-nogeom.json")?;
    Ok(col
        .features
        .into_iter()
        .map(|f| f.properties)
        .filter(|r| r.urls.pbf.is_some())
        .collect())
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct DownloadManifest {
    /// Keyed by Geofabrik relative directory (e.g. `asia/japan`)
    records: BTreeMap<String, DownloadRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DownloadRecord {
    id: String,
    name: String,
    iso: String,
    rel_dir: String,
    filename: String,
    rel_path: String,
    remote_url: String,
    size_bytes: u64,
    #[serde(default)]
    md5: Option<String>,
    downloaded_at_utc: String,
}

fn load_manifest(base_dir: &Path) -> DownloadManifest {
    let path = base_dir.join(MANIFEST_FILE);
    File::open(&path)
        .ok()
        .and_then(|f| serde_json::from_reader(BufReader::new(f)).ok())
        .unwrap_or_default()
}

fn save_manifest(base_dir: &Path, manifest: &DownloadManifest) -> Result<()> {
    fs::create_dir_all(base_dir)?;
    let path = base_dir.join(MANIFEST_FILE);
    let tmp = base_dir.join(format!("{MANIFEST_FILE}.part"));
    let json = serde_json::to_string_pretty(manifest)?;
    fs::write(&tmp, json)?;
    if path.exists() {
        fs::remove_file(&path)?;
    }
    fs::rename(&tmp, &path)?;
    Ok(())
}

fn now_utc_iso8601() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Civil date from Unix days (Howard Hinnant algorithm)
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

/// Scan `base_dir` for `.osm.pbf` files and group by relative directory (e.g. `asia/japan`).
fn scan_local_pbf_by_dir(base_dir: &Path) -> Result<BTreeMap<String, Vec<(String, u64)>>> {
    let mut map: BTreeMap<String, Vec<(String, u64)>> = BTreeMap::new();
    if !base_dir.exists() {
        return Ok(map);
    }
    let mut files = Vec::new();
    collect_pbf_files(base_dir, &mut files)?;
    files.sort();
    for f in files {
        let rel = f
            .strip_prefix(base_dir)
            .unwrap_or(&f)
            .to_string_lossy()
            .replace('\\', "/");
        let (rel_dir, filename) = match rel.rsplit_once('/') {
            Some((d, n)) => (d.to_string(), n.to_string()),
            None => (String::new(), rel),
        };
        let len = fs::metadata(&f).map(|m| m.len()).unwrap_or(0);
        map.entry(rel_dir).or_default().push((filename, len));
    }
    Ok(map)
}

fn entry_iso(e: &RegionEntry) -> String {
    if !e.iso1.is_empty() {
        e.iso1.join(",")
    } else if !e.iso2.is_empty() {
        e.iso2.join(",")
    } else {
        "-".to_string()
    }
}

#[derive(Serialize)]
struct ListJsonItem {
    status: &'static str,
    downloaded: bool,
    region: String,
    id: String,
    name: String,
    iso: String,
    path: String,
    local_file: Option<String>,
    size_bytes: Option<u64>,
    downloaded_at_utc: Option<String>,
}

#[allow(clippy::too_many_arguments)]
fn cmd_list(
    base_dir: &Path,
    parent: Option<&str>,
    continents: bool,
    all: bool,
    only_downloaded: bool,
    only_missing: bool,
    as_json: bool,
    refresh_index: bool,
) -> Result<()> {
    let entries = load_index(base_dir, refresh_index)?;
    let local_by_dir = scan_local_pbf_by_dir(base_dir)?;
    let manifest = load_manifest(base_dir);

    let top_ids: HashSet<&str> = entries
        .iter()
        .filter(|e| e.parent.is_none())
        .map(|e| e.id.as_str())
        .collect();

    let header_title;
    let mut selected: Vec<&RegionEntry> = if continents {
        header_title = "Top-level Continents / Regions".to_string();
        entries.iter().filter(|e| e.parent.is_none()).collect()
    } else if let Some(pq) = parent {
        let p = resolve_single(&entries, pq)?;
        let pdir = p.rel_dir().unwrap_or_default();
        if all {
            header_title = format!("All sub-regions under {} ({pdir})", p.name);
            let prefix = format!("{pdir}/");
            entries
                .iter()
                .filter(|e| {
                    e.rel_dir()
                        .map(|d| d == pdir || d.starts_with(&prefix))
                        .unwrap_or(false)
                })
                .collect()
        } else {
            header_title = format!("Regions under {} (id={}, path={pdir})", p.name, p.id);
            entries
                .iter()
                .filter(|e| e.parent.as_deref() == Some(p.id.as_str()))
                .collect()
        }
    } else if all {
        header_title = "All Geofabrik Regions".to_string();
        entries.iter().collect()
    } else {
        header_title =
            "Countries & Primary Regions (use `gf list <continent>` or `--all` for sub-regions)"
                .to_string();
        entries
            .iter()
            .filter(|e| {
                // Direct children of top-level continents, plus top-level regions that have an ISO country code (e.g. russia, antarctica)
                let is_continent_child = e
                    .parent
                    .as_deref()
                    .map(|pid| top_ids.contains(pid))
                    .unwrap_or(false);
                let is_top_country = e.parent.is_none() && !e.iso1.is_empty();
                is_continent_child || is_top_country
            })
            .collect()
    };

    selected.sort_by(|a, b| {
        a.rel_dir()
            .unwrap_or_default()
            .cmp(&b.rel_dir().unwrap_or_default())
    });

    // Helper for continent child summary
    let count_children_dl = |parent_id: &str| -> (usize, usize) {
        let mut dl = 0usize;
        let mut tot = 0usize;
        for e in &entries {
            if e.parent.as_deref() == Some(parent_id) {
                tot += 1;
                if let Some(d) = e.rel_dir() {
                    if local_by_dir.contains_key(&d) {
                        dl += 1;
                    }
                }
            }
        }
        (dl, tot)
    };

    let mut rows = Vec::new();
    let mut dl_count = 0usize;
    let mut hist_count = 0usize;
    let mut total_count = 0usize;
    let mut total_bytes = 0u64;

    for e in selected {
        let rel_dir = e.rel_dir().unwrap_or_default();
        let disk_files = local_by_dir.get(&rel_dir);
        let rec = manifest.records.get(&rel_dir);

        let is_on_disk = disk_files.map(|v| !v.is_empty()).unwrap_or(false);
        let is_history = !is_on_disk && rec.is_some();

        total_count += 1;
        if is_on_disk {
            dl_count += 1;
            if let Some(files) = disk_files {
                for (_, sz) in files {
                    total_bytes += *sz;
                }
            }
        } else if is_history {
            hist_count += 1;
        }

        if only_downloaded && !is_on_disk {
            continue;
        }
        if only_missing && is_on_disk {
            continue;
        }

        let (status_code, status_label) = if is_on_disk {
            ("downloaded", "[DL済]")
        } else if is_history {
            ("history", "[履歴]")
        } else {
            ("missing", "[未DL]")
        };

        let (local_file, size_bytes) = if let Some(files) = disk_files {
            // Pick latest filename (alphabetically last, e.g. latest YYMMDD)
            let last = files.last().unwrap();
            (Some(last.0.clone()), Some(last.1))
        } else {
            (None, None)
        };

        rows.push((
            e,
            rel_dir,
            status_code,
            status_label,
            is_on_disk,
            local_file,
            size_bytes,
            rec.map(|r| r.downloaded_at_utc.clone()),
        ));
    }

    if as_json {
        let json_items: Vec<ListJsonItem> = rows
            .into_iter()
            .map(
                |(e, rel_dir, status_code, _, is_on_disk, local_file, size_bytes, dl_at)| {
                    let region = rel_dir
                        .rsplit_once('/')
                        .map(|(p, _)| p.to_string())
                        .unwrap_or_default();
                    ListJsonItem {
                        status: status_code,
                        downloaded: is_on_disk,
                        region,
                        id: e.id.clone(),
                        name: e.name.clone(),
                        iso: entry_iso(e),
                        path: rel_dir,
                        local_file,
                        size_bytes,
                        downloaded_at_utc: dl_at,
                    }
                },
            )
            .collect();
        println!("{}", serde_json::to_string_pretty(&json_items)?);
        return Ok(());
    }

    println!("=== {header_title} ===");
    println!("Base directory: {}\n", base_dir.display());
    println!(
        "{:<8} {:<18} {:<24} {:<28} {:<8} LOCAL FILE / INFO",
        "STATUS", "REGION", "ID", "NAME", "ISO"
    );
    println!("{}", "-".repeat(124));

    for (e, rel_dir, _, status_label, is_on_disk, local_file, size_bytes, dl_at) in &rows {
        let region_col = rel_dir.rsplit_once('/').map(|(p, _)| p).unwrap_or("-");

        let mut info = if *is_on_disk {
            let fname = local_file.as_deref().unwrap_or("-");
            let sz = size_bytes.map(format_bytes).unwrap_or_default();
            if let Some(ts) = dl_at {
                let date_only = ts.get(0..10).unwrap_or(ts);
                format!("{fname} ({sz}, {date_only})")
            } else {
                format!("{fname} ({sz})")
            }
        } else if let Some(ts) = dl_at {
            format!(
                "(DL履歴あり: {}, ファイルなし)",
                ts.get(0..10).unwrap_or(ts)
            )
        } else {
            "-".to_string()
        };

        if continents {
            let (cdl, ctot) = count_children_dl(&e.id);
            if ctot > 0 {
                if info == "-" {
                    info = format!("配下: {cdl}/{ctot} DL済");
                } else {
                    info = format!("{info} | 配下: {cdl}/{ctot} DL済");
                }
            }
        }

        let name_disp: String = if e.name.chars().count() > 26 {
            let mut s: String = e.name.chars().take(25).collect();
            s.push('…');
            s
        } else {
            e.name.clone()
        };

        // `[DL済]` / `[未DL]` / `[履歴]` are 6 display columns (2 ASCII + 2 full-width or 4 ASCII + 1 full-width)
        let status_padded = format!("{status_label}  ");
        println!(
            "{} {:<18} {:<24} {:<28} {:<8} {}",
            status_padded,
            region_col,
            e.id,
            name_disp,
            entry_iso(e),
            info
        );
    }

    println!();
    if hist_count > 0 {
        println!(
            "Summary: {dl_count} / {total_count} downloaded ({}, history-only: {hist_count}), showing {} row(s)",
            format_bytes(total_bytes),
            rows.len()
        );
    } else {
        println!(
            "Summary: {dl_count} / {total_count} downloaded ({}), showing {} row(s)",
            format_bytes(total_bytes),
            rows.len()
        );
    }
    Ok(())
}

fn cmd_search(
    base_dir: &Path,
    query: Option<&str>,
    children: bool,
    limit: usize,
    refresh_index: bool,
) -> Result<()> {
    let entries = load_index(base_dir, refresh_index)?;

    let mut matched: Vec<&RegionEntry> = match query {
        None => entries.iter().filter(|e| e.parent.is_none()).collect(),
        Some(q) if children => {
            let parent = resolve_single(&entries, q)?;
            println!(
                "=== Children of {} (id={}, path={}) ===",
                parent.name,
                parent.id,
                parent.rel_dir().unwrap_or_default()
            );
            entries
                .iter()
                .filter(|e| e.parent.as_deref() == Some(parent.id.as_str()))
                .collect()
        }
        Some(q) => {
            let ql = q.trim().to_lowercase();
            let qu = q.trim().to_uppercase();
            entries
                .iter()
                .filter(|e| {
                    e.id.to_lowercase().contains(&ql)
                        || e.name.to_lowercase().contains(&ql)
                        || e.rel_dir()
                            .map(|d| d.to_lowercase().contains(&ql))
                            .unwrap_or(false)
                        || e.iso1.iter().any(|c| c == &qu)
                        || e.iso2.iter().any(|c| c == &qu)
                })
                .collect()
        }
    };

    matched.sort_by(|a, b| {
        a.rel_dir()
            .unwrap_or_default()
            .cmp(&b.rel_dir().unwrap_or_default())
    });

    println!("{:<24} {:<30} {:<10} GEOFABRIK PATH", "ID", "NAME", "ISO");
    println!("{}", "-".repeat(96));
    for e in matched.iter().take(limit) {
        let iso = if !e.iso1.is_empty() {
            e.iso1.join(",")
        } else if !e.iso2.is_empty() {
            e.iso2.join(",")
        } else {
            "-".to_string()
        };
        println!(
            "{:<24} {:<30} {:<10} {}",
            e.id,
            e.name,
            iso,
            e.rel_dir().unwrap_or_default()
        );
    }
    if matched.len() > limit {
        println!(
            "... ({} more matches; pass --limit to show more)",
            matched.len() - limit
        );
    } else {
        println!("\nTotal: {} region(s)", matched.len());
    }
    Ok(())
}

fn resolve_single<'a>(entries: &'a [RegionEntry], query: &str) -> Result<&'a RegionEntry> {
    let q = query.trim().trim_matches('/');
    let ql = q.to_lowercase();
    let qu = q.to_uppercase();

    // 1. Exact relative path match (e.g. `asia/japan` or `asia/japan/kanto`)
    let path_hits: Vec<&RegionEntry> = entries
        .iter()
        .filter(|e| {
            e.rel_dir()
                .map(|d| d.eq_ignore_ascii_case(&ql))
                .unwrap_or(false)
        })
        .collect();
    if path_hits.len() == 1 {
        return Ok(path_hits[0]);
    }

    // 2. Exact ID match (e.g. `japan`, `south-korea`, `kanto`)
    let id_hits: Vec<&RegionEntry> = entries
        .iter()
        .filter(|e| e.id.eq_ignore_ascii_case(&ql))
        .collect();
    if id_hits.len() == 1 {
        return Ok(id_hits[0]);
    }

    // 3. Exact ISO3166-1 or ISO3166-2 match (e.g. `JP`, `KR`, `US-CA`)
    let iso_hits: Vec<&RegionEntry> = entries
        .iter()
        .filter(|e| e.iso1.iter().any(|c| c == &qu) || e.iso2.iter().any(|c| c == &qu))
        .collect();
    if iso_hits.len() == 1 {
        return Ok(iso_hits[0]);
    }

    // 4. Exact name match (case-insensitive)
    let name_hits: Vec<&RegionEntry> = entries
        .iter()
        .filter(|e| e.name.to_lowercase() == ql)
        .collect();
    if name_hits.len() == 1 {
        return Ok(name_hits[0]);
    }

    // Report ambiguity or helpful suggestions
    let ambiguous = if !id_hits.is_empty() {
        id_hits
    } else if !iso_hits.is_empty() {
        iso_hits
    } else if !name_hits.is_empty() {
        name_hits
    } else {
        entries
            .iter()
            .filter(|e| {
                e.id.to_lowercase().contains(&ql)
                    || e.name.to_lowercase().contains(&ql)
                    || e.rel_dir()
                        .map(|d| d.to_lowercase().contains(&ql))
                        .unwrap_or(false)
            })
            .take(10)
            .collect()
    };

    if ambiguous.is_empty() {
        bail!("Region '{query}' not found in Geofabrik index. Run `geofabrik search <keyword>` to browse.");
    }
    let list: Vec<String> = ambiguous
        .iter()
        .map(|e| {
            format!(
                "  - {} ({}) -> {}",
                e.id,
                e.name,
                e.rel_dir().unwrap_or_default()
            )
        })
        .collect();
    bail!(
        "Region '{query}' did not match uniquely. Candidates:\n{}\nSpecify exact ID or path (e.g. `asia/japan`).",
        list.join("\n")
    );
}

#[derive(Debug)]
struct RemoteHeadInfo {
    final_url: String,
    content_length: Option<u64>,
}

/// Run `curl -fsSLI` on a Geofabrik PBF URL to resolve 307 redirect to the dated URL and get file size.
fn probe_remote_head(url: &str) -> Result<RemoteHeadInfo> {
    let out = Command::new(CURL_BIN)
        .args([
            "-fsSLI",
            "-A",
            USER_AGENT,
            "-w",
            "\n__FINAL_URL__=%{url_effective}\n",
            url,
        ])
        .output()
        .with_context(|| format!("Failed to execute {CURL_BIN} for HEAD probe"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("HEAD request failed for {url}: {stderr}");
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut final_url = url.to_string();
    let mut content_length = None;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(u) = trimmed.strip_prefix("__FINAL_URL__=") {
            if !u.is_empty() {
                final_url = u.to_string();
            }
        } else if let Some((k, v)) = trimmed.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                if let Ok(len) = v.trim().parse::<u64>() {
                    content_length = Some(len);
                }
            }
        }
    }
    Ok(RemoteHeadInfo {
        final_url,
        content_length,
    })
}

fn url_to_local_path(base_dir: &Path, url: &str) -> Result<PathBuf> {
    let rel = url.strip_prefix(GEOFABRIK_BASE_URL).with_context(|| {
        format!("Unexpected Geofabrik URL (not under {GEOFABRIK_BASE_URL}): {url}")
    })?;
    let mut p = base_dir.to_path_buf();
    for seg in rel.split('/') {
        if !seg.is_empty() {
            p.push(seg);
        }
    }
    Ok(p)
}

/// Resolve local destination path, falling back to `rel_dir` + filename when Geofabrik redirects to a mirror host.
fn resolve_dest_path(
    base_dir: &Path,
    rel_dir: Option<&str>,
    dest_url: &str,
    latest_url: &str,
) -> Result<PathBuf> {
    if dest_url.starts_with(GEOFABRIK_BASE_URL) {
        return url_to_local_path(base_dir, dest_url);
    }
    let fname = dest_url
        .split('?')
        .next()
        .unwrap_or(dest_url)
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .with_context(|| format!("Cannot extract filename from mirror URL: {dest_url}"))?;
    let mut p = base_dir.to_path_buf();
    if let Some(rel_dir) = rel_dir {
        for seg in rel_dir.split('/') {
            if !seg.is_empty() {
                p.push(seg);
            }
        }
    } else if let Ok(lp) = url_to_local_path(base_dir, latest_url) {
        if let Some(parent) = lp.parent() {
            p = parent.to_path_buf();
        }
    }
    p.push(fname);
    Ok(p)
}

fn fetch_remote_md5(final_url: &str, latest_url: &str) -> Option<String> {
    for candidate in [format!("{final_url}.md5"), format!("{latest_url}.md5")] {
        let out = Command::new(CURL_BIN)
            .args(["-fsSL", "-A", USER_AGENT, &candidate])
            .output()
            .ok()?;
        if out.status.success() {
            let txt = String::from_utf8_lossy(&out.stdout);
            if let Some(hex) = txt.split_whitespace().next() {
                if hex.len() == 32 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Some(hex.to_ascii_lowercase());
                }
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn cmd_download(
    base_dir: &Path,
    targets: &[String],
    as_latest: bool,
    dry_run: bool,
    force: bool,
    no_verify: bool,
    delay_secs: u64,
    limit_rate: Option<&str>,
    refresh_index: bool,
) -> Result<()> {
    let entries = load_index(base_dir, refresh_index)?;

    // Resolve all targets upfront before downloading anything
    let mut resolved = Vec::new();
    for t in targets {
        resolved.push(resolve_single(&entries, t)?);
    }

    let mut downloaded_any = false;

    for (idx, entry) in resolved.iter().enumerate() {
        if downloaded_any && !dry_run && delay_secs > 0 {
            eprintln!("  Waiting {delay_secs}s before next download (polite interval) ...");
            std::thread::sleep(Duration::from_secs(delay_secs));
        }
        let latest_url = entry
            .urls
            .pbf
            .as_deref()
            .with_context(|| format!("Region {} has no PBF URL", entry.id))?;
        eprintln!(
            "\n[{}/{}] {} (id={}, path={})",
            idx + 1,
            resolved.len(),
            entry.name,
            entry.id,
            entry.rel_dir().unwrap_or_default()
        );

        let head = probe_remote_head(latest_url)?;
        let dest_url = if as_latest {
            latest_url
        } else {
            head.final_url.as_str()
        };
        let dest_path = resolve_dest_path(base_dir, entry.rel_dir().as_deref(), dest_url, latest_url)?;

        let size_str = head
            .content_length
            .map(format_bytes)
            .unwrap_or_else(|| "unknown size".to_string());

        let already_ok = if !force && dest_path.exists() {
            let local_len = fs::metadata(&dest_path).map(|m| m.len()).ok();
            match (local_len, head.content_length) {
                (Some(l), Some(r)) => l == r,
                (Some(l), None) => l > 0,
                _ => false,
            }
        } else {
            false
        };

        eprintln!("  Remote URL : {}", head.final_url);
        eprintln!("  Size       : {size_str}");
        eprintln!("  Local path : {}", dest_path.display());

        if already_ok {
            eprintln!("  Status     : [SKIP] Already exists with matching size.");
            // Record in manifest if not yet registered
            if !dry_run {
                let rel_dir = entry.rel_dir().unwrap_or_default();
                let mut manifest = load_manifest(base_dir);
                if !manifest.records.contains_key(&rel_dir) {
                    let filename = dest_path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_string();
                    let rel_path = dest_path
                        .strip_prefix(base_dir)
                        .unwrap_or(&dest_path)
                        .to_string_lossy()
                        .replace('\\', "/");
                    let size_bytes = fs::metadata(&dest_path).map(|m| m.len()).unwrap_or(0);
                    manifest.records.insert(
                        rel_dir.clone(),
                        DownloadRecord {
                            id: entry.id.clone(),
                            name: entry.name.clone(),
                            iso: entry_iso(entry),
                            rel_dir,
                            filename,
                            rel_path,
                            remote_url: head.final_url.clone(),
                            size_bytes,
                            md5: None,
                            downloaded_at_utc: now_utc_iso8601(),
                        },
                    );
                    let _ = save_manifest(base_dir, &manifest);
                }
            }
            continue;
        }
        if dry_run {
            eprintln!("  Status     : [DRY-RUN] Would download.");
            continue;
        }

        if let Some(parent) = dest_path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create {}", parent.display()))?;
        }

        let part_path = PathBuf::from(format!("{}.part", dest_path.display()));
        eprintln!("  Downloading (resumable, single-stream) ...");
        let mut cmd = Command::new(CURL_BIN);
        cmd.args([
            "-fL",
            "-A",
            USER_AGENT,
            "-C",
            "-",
            "--retry",
            "3",
            "--retry-delay",
            "5",
        ]);
        if let Some(rate) = limit_rate {
            cmd.args(["--limit-rate", rate]);
        }
        let status = cmd
            .args([
                "-o",
                part_path.to_str().context("Non-UTF8 destination path")?,
                &head.final_url,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .with_context(|| format!("Failed to execute {CURL_BIN} for download"))?;

        downloaded_any = true;

        if !status.success() {
            bail!(
                "Download failed for {} (curl exit {status}). Partial file kept at {} for resume.",
                head.final_url,
                part_path.display()
            );
        }

        let mut verified_md5: Option<String> = None;
        if !no_verify {
            if let Some(expected_md5) = fetch_remote_md5(&head.final_url, latest_url) {
                eprint!("  Verifying MD5 ({expected_md5}) ... ");
                let actual_md5 = compute_file_md5(&part_path)?;
                if actual_md5 != expected_md5 {
                    eprintln!("MISMATCH!");
                    bail!(
                        "MD5 mismatch for {} (expected {expected_md5}, got {actual_md5}). Partial file kept at {}",
                        dest_path.display(),
                        part_path.display()
                    );
                }
                eprintln!("OK");
                verified_md5 = Some(actual_md5);
            } else {
                eprintln!("  Note: Remote .md5 not available; verifying byte length only.");
                if let Some(expected_len) = head.content_length {
                    let actual_len = fs::metadata(&part_path)?.len();
                    if actual_len != expected_len {
                        bail!(
                            "Size mismatch (expected {expected_len} bytes, got {actual_len} bytes)"
                        );
                    }
                }
            }
        }

        if dest_path.exists() {
            fs::remove_file(&dest_path)?;
        }
        fs::rename(&part_path, &dest_path).with_context(|| {
            format!(
                "Failed to move {} -> {}",
                part_path.display(),
                dest_path.display()
            )
        })?;

        let rel_dir = entry.rel_dir().unwrap_or_default();
        let filename = dest_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let rel_path = dest_path
            .strip_prefix(base_dir)
            .unwrap_or(&dest_path)
            .to_string_lossy()
            .replace('\\', "/");
        let size_bytes = fs::metadata(&dest_path).map(|m| m.len()).unwrap_or(0);
        let mut manifest = load_manifest(base_dir);
        manifest.records.insert(
            rel_dir.clone(),
            DownloadRecord {
                id: entry.id.clone(),
                name: entry.name.clone(),
                iso: entry_iso(entry),
                rel_dir,
                filename,
                rel_path,
                remote_url: head.final_url.clone(),
                size_bytes,
                md5: verified_md5,
                downloaded_at_utc: now_utc_iso8601(),
            },
        );
        save_manifest(base_dir, &manifest)?;
        eprintln!("  Saved      : {}", dest_path.display());
    }

    Ok(())
}

fn cmd_status(base_dir: &Path, check_updates: bool, refresh_index: bool) -> Result<()> {
    if !base_dir.exists() {
        println!("Directory does not exist yet: {}", base_dir.display());
        return Ok(());
    }

    let mut files = Vec::new();
    collect_pbf_files(base_dir, &mut files)?;
    files.sort();

    if files.is_empty() {
        println!("No .osm.pbf files found under {}", base_dir.display());
        return Ok(());
    }

    let index_by_dir: BTreeMap<String, RegionEntry> = if check_updates {
        load_index(base_dir, refresh_index)?
            .into_iter()
            .filter_map(|e| Some((e.rel_dir()?, e)))
            .collect()
    } else {
        BTreeMap::new()
    };

    println!("Base directory: {}\n", base_dir.display());
    let mut total_bytes = 0u64;

    for f in &files {
        let rel = f
            .strip_prefix(base_dir)
            .unwrap_or(f)
            .to_string_lossy()
            .replace('\\', "/");
        let len = fs::metadata(f).map(|m| m.len()).unwrap_or(0);
        total_bytes += len;

        let update_note = if check_updates {
            let rel_dir = rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
            let local_name = f.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if let Some(entry) = index_by_dir.get(rel_dir) {
                if let Some(latest_url) = entry.urls.pbf.as_deref() {
                    match probe_remote_head(latest_url) {
                        Ok(head) => {
                            let remote_name = head
                                .final_url
                                .rsplit_once('/')
                                .map(|(_, n)| n)
                                .unwrap_or("");
                            if remote_name == local_name
                                && head.content_length.map(|r| r == len).unwrap_or(true)
                            {
                                " [UP-TO-DATE]".to_string()
                            } else {
                                format!(
                                    " [UPDATE AVAILABLE: {} ({})]",
                                    remote_name,
                                    head.content_length
                                        .map(format_bytes)
                                        .unwrap_or_else(|| "?".into())
                                )
                            }
                        }
                        Err(e) => format!(" [CHECK FAILED: {e}]"),
                    }
                } else {
                    String::new()
                }
            } else {
                " [UNMATCHED PATH]".to_string()
            }
        } else {
            String::new()
        };

        println!("  {:<54} {:>10}{}", rel, format_bytes(len), update_note);
    }

    println!(
        "\nTotal: {} file(s), {}",
        files.len(),
        format_bytes(total_bytes)
    );
    Ok(())
}

fn collect_pbf_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_pbf_files(&path, out)?;
        } else if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
            if name.ends_with(".osm.pbf") {
                out.push(path);
            }
        }
    }
    Ok(())
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

// ---------- Pure-Rust RFC 1321 streaming MD5 (zero extra dependencies) ----------

struct Md5 {
    state: [u32; 4],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Md5 {
    fn new() -> Self {
        Self {
            state: [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476],
            buf: [0; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut input: &[u8]) {
        self.total_len += input.len() as u64;
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            let take = need.min(input.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&input[..take]);
            self.buf_len += take;
            input = &input[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while input.len() >= 64 {
            let block: [u8; 64] = input[..64].try_into().unwrap();
            self.compress(&block);
            input = &input[64..];
        }
        if !input.is_empty() {
            self.buf[..input.len()].copy_from_slice(input);
            self.buf_len = input.len();
        }
    }

    fn finalize(mut self) -> [u8; 16] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.update(&[0x80]);
        let pad_len = if self.buf_len <= 56 {
            56 - self.buf_len
        } else {
            120 - self.buf_len
        };
        let zeros = [0u8; 64];
        if pad_len <= 64 {
            self.update(&zeros[..pad_len]);
        } else {
            self.update(&zeros);
            self.update(&zeros[..pad_len - 64]);
        }
        self.update(&bit_len.to_le_bytes());

        let mut out = [0u8; 16];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_le_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        const S: [u32; 64] = [
            7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20,
            5, 9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
            6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
        ];
        const K: [u32; 64] = [
            0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
            0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
            0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
            0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
            0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
            0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
            0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
            0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
            0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
            0xeb86d391,
        ];

        let mut m = [0u32; 16];
        for i in 0..16 {
            m[i] = u32::from_le_bytes(block[i * 4..(i + 1) * 4].try_into().unwrap());
        }

        let [mut a, mut b, mut c, mut d] = self.state;
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | (!b & d), i),
                16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
    }
}

fn compute_file_md5(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Md5::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_matches_rfc1321_vectors() {
        let hash = |s: &[u8]| -> String {
            let mut h = Md5::new();
            h.update(s);
            h.finalize().iter().map(|b| format!("{b:02x}")).collect()
        };
        assert_eq!(hash(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(hash(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(hash(b"message digest"), "f96b697d7cb7938d525a2f31aaf161d0");
    }
}
