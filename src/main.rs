mod admin;
mod geofabrik;
mod pack;
mod pbf;
mod polygon;
mod simplify;
mod viewer;

use admin::{extract_admin, merge_geojson_files, CountryProfile, ExtractOptions, WardMode};
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use geofabrik::{run_geofabrik, GeofabrikCommand, DEFAULT_GEOFABRIK_DIR};
use pack::{run_pack_cli, DisplayLang, PackCliOptions, PackSchema};
use pbf::scan_admin_relations;
use polygon::{point_in_multipolygon, MultiPolygon};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::Value;
use simplify::{run_sim_cli, LevelTolerances, SimCliOptions};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(
    name = "osm-data-handler",
    about = "Extract, simplify, verify, and browse 3-level administrative boundary polygons from OSM PBF"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Inspect administrative boundary relations and admin_level structure in an OSM PBF file
    Inspect {
        /// Path to the .osm.pbf file
        pbf: PathBuf,
    },
    /// Extract 3-level administrative polygons (country / admin1 / admin2) into a single GeoJSON
    Extract {
        /// Path to the input .osm.pbf file
        pbf: PathBuf,
        /// Path to the output .geojson file
        #[arg(short, long)]
        output: PathBuf,
        /// Target country/region profile (e.g. JP, KR, KP, TW, PH, CN, AF, RU-FE, or any ISO3166-1 code). Auto-inferred from path if omitted
        #[arg(short, long)]
        country: Option<String>,
        /// Override OSM admin_level(s) for Level 1 (comma-separated, e.g. `4` or `4,3`)
        #[arg(long)]
        admin1_levels: Option<String>,
        /// Override OSM admin_level(s) for Level 2 (comma-separated, e.g. `6` or `7,8`)
        #[arg(long)]
        admin2_levels: Option<String>,
        /// How to handle Japanese designated cities (政令指定都市) at the municipality level
        #[arg(long, value_enum, default_value_t = WardMode::Wards)]
        ward_mode: WardMode,
        /// Include unaffiliated areas (所属未定地, Japan only)
        #[arg(long, default_value_t = false)]
        include_unaffiliated: bool,
    },
    /// Batch-extract all downloaded PBF files under the Geofabrik directory (and optionally merge & simplify)
    Batch {
        /// Root directory containing Geofabrik .osm.pbf files (or set GEOFABRIK_DIR env var)
        #[arg(long, default_value = DEFAULT_GEOFABRIK_DIR)]
        dir: PathBuf,
        /// Directory to write per-region extracted GeoJSON files
        #[arg(short, long, default_value = "output/raw")]
        out_dir: PathBuf,
        /// Re-extract even if output GeoJSON already exists and is newer than PBF
        #[arg(long, default_value_t = false)]
        force: bool,
        /// Optional path to write a merged full-resolution GeoJSON combining all extracted regions
        #[arg(long)]
        merge_raw: Option<PathBuf>,
        /// Optional path to write a merged + simplified GeoJSON (uses --country-tol / --prefecture-tol / --municipality-tol)
        #[arg(long)]
        merge_simplified: Option<PathBuf>,
        /// Country-level simplification tolerance in meters when --merge-simplified is set
        #[arg(long, default_value_t = 200.0)]
        country_tol: f64,
        /// Admin1 (prefecture/province) simplification tolerance in meters when --merge-simplified is set
        #[arg(long, default_value_t = 100.0)]
        prefecture_tol: f64,
        /// Admin2 (municipality/district) simplification tolerance in meters when --merge-simplified is set
        #[arg(long, default_value_t = 50.0)]
        municipality_tol: f64,
        /// Quantization scale per degree when --merge-simplified is set (10000 = 1e-4 deg ≈ 11m)
        #[arg(long, default_value_t = 10_000.0)]
        quant: f64,
        /// How to handle Japanese designated cities (政令指定都市)
        #[arg(long, value_enum, default_value_t = WardMode::Wards)]
        ward_mode: WardMode,
    },
    /// Merge multiple extracted GeoJSON FeatureCollections into a single file (deduplicating by osm_id)
    Merge {
        /// Input GeoJSON files
        #[arg(required = true)]
        inputs: Vec<PathBuf>,
        /// Output merged GeoJSON file
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Verify extracted GeoJSON by testing reverse-geocoding lookup on known coordinates
    Verify {
        /// Path to the generated .geojson file
        geojson: PathBuf,
    },
    /// Launch a local browser-based polygon verification viewer
    Serve {
        /// Path to the GeoJSON file to inspect
        geojson: PathBuf,
        /// Bind host address
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Bind TCP port
        #[arg(short, long, default_value_t = 8765)]
        port: u16,
    },
    /// Simulate topology-preserving polygon simplification and compare output sizes (GeoJSON / gzip / mgc.bin)
    Sim {
        /// Path to the input GeoJSON file
        geojson: PathBuf,
        /// Comma-separated simplification tolerances in meters (default: 0,25,50,100,200,500,1000,2000)
        #[arg(short, long, default_value = "0,25,50,100,200,500,1000,2000")]
        tolerances: String,
        /// Per-level override tolerance in meters for `country`
        #[arg(long)]
        country_tol: Option<f64>,
        /// Per-level override tolerance in meters for `prefecture`
        #[arg(long)]
        prefecture_tol: Option<f64>,
        /// Per-level override tolerance in meters for `municipality`
        #[arg(long)]
        municipality_tol: Option<f64>,
        /// Quantization scale per degree (10000 = 1e-4 deg ≈ 11m matching mgc.bin; 0 = raw 1e-7 deg)
        #[arg(long, default_value_t = 10_000.0)]
        quant: f64,
        /// Prune secondary small islands/holes whose bbox extent is below this threshold in meters
        #[arg(long, default_value_t = 0.0)]
        min_extent_m: f64,
        /// Filter to a single level (`all`, `country`, `prefecture`, `municipality`)
        #[arg(long, default_value = "all")]
        level: String,
        /// Print per-level breakdown under each tolerance row
        #[arg(long, default_value_t = false)]
        by_level: bool,
        /// Output full simulation report as JSON
        #[arg(long, default_value_t = false)]
        json: bool,
        /// Optional path to export a simplified GeoJSON (requires --export-tol unless per-level tolerances are given)
        #[arg(long)]
        export: Option<PathBuf>,
        /// Tolerance in meters used when --export is specified
        #[arg(long)]
        export_tol: Option<f64>,
    },
    /// Export regional packs in neutral `mgc` schema v1 (full-res by default) or run pre-build size benchmark (`--compare`)
    Pack {
        /// Directory containing raw per-profile GeoJSON files (`<iso>-admin-3levels.geojson`)
        #[arg(long, default_value = "output/raw")]
        raw_dir: PathBuf,
        /// Geofabrik directory (reads `_downloads.json` for snapshot/MD5 provenance; honors GEOFABRIK_DIR)
        #[arg(long, default_value = DEFAULT_GEOFABRIK_DIR)]
        geofabrik_dir: PathBuf,
        /// Directory to export pack GeoJSONs + manifest.json (omitted when using --compare)
        #[arg(short, long)]
        out_dir: Option<PathBuf>,
        /// Comma-separated pack IDs (`all`, `asia`, `oceania`, `europe`, or individual pack IDs)
        #[arg(long, default_value = "all")]
        packs: String,
        /// Output schema (`mgc-v1`: neutral schema v1 full-res by default, `legacy`: flat simplified format)
        #[arg(long, value_enum, default_value_t = PackSchema::MgcV1)]
        schema: PackSchema,
        /// Display language fallback order for legacy / N03_* compatibility labels (`ja`, `en`, `native`)
        #[arg(long, value_enum, default_value_t = DisplayLang::Ja)]
        lang: DisplayLang,
        /// Include N03_007 / N03_001 / N03_004 compatibility fields alongside neutral schema v1
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        mgc_compat: bool,
        /// Benchmark mode: estimate mgc.bin sizes across 50m/100m, cell_deg, Admin1, and monolithic vs regional
        #[arg(long, default_value_t = false)]
        compare: bool,
        /// Optional simplification tolerance in meters (mgc-v1 defaults to 0 = full resolution; >0 simplifies and sets source_tolerance_m)
        #[arg(long)]
        tol: Option<f64>,
        /// Optional grid cell_deg override (recorded as recommended_cell_deg)
        #[arg(long)]
        cell_deg: Option<f64>,
        /// Override snapshot date (YYYY-MM-DD) recorded in `mgc.snapshot` and `manifest.json`
        #[arg(long)]
        snapshot: Option<String>,
        /// Skip profiles whose raw GeoJSON is not yet extracted (useful for incremental regional builds)
        #[arg(long, default_value_t = false)]
        allow_partial: bool,
    },
    /// Search, download, and manage OSM PBF files from Geofabrik (mirroring Geofabrik folder hierarchy)
    #[command(alias = "gf")]
    Geofabrik {
        /// Root directory for Geofabrik PBF mirror (or set GEOFABRIK_DIR env var)
        #[arg(long, global = true, default_value = DEFAULT_GEOFABRIK_DIR)]
        dir: PathBuf,
        #[command(subcommand)]
        action: GeofabrikCommand,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Inspect { pbf } => inspect_pbf(&pbf)?,
        Commands::Extract {
            pbf,
            output,
            country,
            admin1_levels,
            admin2_levels,
            ward_mode,
            include_unaffiliated,
        } => {
            let mut profile = match country {
                Some(c) => CountryProfile::from_code(&c),
                None => CountryProfile::infer_from_path(&pbf).with_context(|| {
                    format!(
                        "Could not infer country profile from {}. Pass --country <ISO> (e.g. JP, KR, TW, CN, PH, AF, RU-FE).",
                        pbf.display()
                    )
                })?,
            };
            if let Some(a1) = admin1_levels {
                profile.admin1_levels = a1
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            if let Some(a2) = admin2_levels {
                profile.admin2_levels = a2
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                profile.japan_mode = false;
            }
            let opts = ExtractOptions {
                profile,
                ward_mode,
                include_unaffiliated,
            };
            extract_admin(&pbf, &output, &opts)?;
        }
        Commands::Batch {
            dir,
            out_dir,
            force,
            merge_raw,
            merge_simplified,
            country_tol,
            prefecture_tol,
            municipality_tol,
            quant,
            ward_mode,
        } => {
            let effective_dir = resolve_geofabrik_dir(dir);
            run_batch(
                &effective_dir,
                &out_dir,
                force,
                merge_raw.as_deref(),
                merge_simplified.as_deref(),
                LevelTolerances {
                    default_tol: municipality_tol,
                    country: Some(country_tol),
                    prefecture: Some(prefecture_tol),
                    municipality: Some(municipality_tol),
                },
                quant,
                ward_mode,
            )?;
        }
        Commands::Merge { inputs, output } => {
            merge_geojson_files(&inputs, &output)?;
        }
        Commands::Verify { geojson } => verify_geojson(&geojson)?,
        Commands::Serve {
            geojson,
            host,
            port,
        } => viewer::serve_viewer(&geojson, &host, port)?,
        Commands::Sim {
            geojson,
            tolerances,
            country_tol,
            prefecture_tol,
            municipality_tol,
            quant,
            min_extent_m,
            level,
            by_level,
            json,
            export,
            export_tol,
        } => {
            let tols: Vec<f64> = tolerances
                .split(',')
                .filter(|s| !s.trim().is_empty())
                .map(|s| {
                    s.trim()
                        .parse::<f64>()
                        .with_context(|| format!("Invalid tolerance value: {s}"))
                })
                .collect::<Result<Vec<_>>>()?;
            let per_level = if country_tol.is_some()
                || prefecture_tol.is_some()
                || municipality_tol.is_some()
            {
                Some(LevelTolerances {
                    default_tol: municipality_tol.unwrap_or(50.0),
                    country: country_tol,
                    prefecture: prefecture_tol,
                    municipality: municipality_tol,
                })
            } else {
                None
            };
            let opts = SimCliOptions {
                tolerances: tols,
                per_level,
                quant_scale: quant,
                min_extent_m,
                level_filter: level,
                by_level,
                as_json: json,
                export_path: export,
                export_tol,
            };
            run_sim_cli(&geojson, &opts)?;
        }
        Commands::Pack {
            raw_dir,
            geofabrik_dir,
            out_dir,
            packs,
            schema,
            lang,
            mgc_compat,
            compare,
            tol,
            cell_deg,
            snapshot,
            allow_partial,
        } => {
            let gf_dir = resolve_geofabrik_dir(geofabrik_dir);
            run_pack_cli(PackCliOptions {
                raw_dir,
                geofabrik_dir: gf_dir.exists().then_some(gf_dir),
                out_dir,
                packs_filter: packs,
                schema,
                lang,
                mgc_compat,
                compare,
                tol_override: tol,
                cell_override: cell_deg,
                snapshot_override: snapshot,
                allow_partial,
            })?;
        }
        Commands::Geofabrik { dir, action } => {
            let effective_dir = resolve_geofabrik_dir(dir);
            run_geofabrik(action, &effective_dir)?;
        }
    }
    Ok(())
}

fn resolve_geofabrik_dir(dir: PathBuf) -> PathBuf {
    if dir == Path::new(DEFAULT_GEOFABRIK_DIR) {
        std::env::var_os("GEOFABRIK_DIR")
            .map(PathBuf::from)
            .unwrap_or(dir)
    } else {
        dir
    }
}

fn collect_pbfs_recursive(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        if p.is_dir() {
            collect_pbfs_recursive(&p, out)?;
        } else if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
            if name.ends_with(".osm.pbf") {
                out.push(p);
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_batch(
    dir: &Path,
    out_dir: &Path,
    force: bool,
    merge_raw: Option<&Path>,
    merge_simplified: Option<&Path>,
    per_level_tols: LevelTolerances,
    quant: f64,
    ward_mode: WardMode,
) -> Result<()> {
    let mut pbfs = Vec::new();
    collect_pbfs_recursive(dir, &mut pbfs)?;
    pbfs.sort();
    if pbfs.is_empty() {
        bail!("No .osm.pbf files found under {}", dir.display());
    }

    // Group by parent directory (keep newest filename if multiple dated snapshots exist)
    let mut latest_by_dir: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    for p in pbfs {
        if let Some(parent) = p.parent() {
            latest_by_dir.insert(parent.to_path_buf(), p);
        }
    }

    fs::create_dir_all(out_dir)?;
    let mut extracted_files = Vec::new();
    let mut summaries = Vec::new();

    // Expand each PBF into one or more country profiles (handles multi-country packs like GCC/MY-SG-BN)
    let mut jobs: Vec<(PathBuf, CountryProfile)> = Vec::new();
    for pbf_path in latest_by_dir.values() {
        let profiles = CountryProfile::infer_profiles_from_path(pbf_path);
        if profiles.is_empty() {
            eprintln!(
                "Skipping {} (could not auto-infer country profile)",
                pbf_path.display()
            );
            continue;
        }
        for prof in profiles {
            jobs.push((pbf_path.clone(), prof));
        }
    }

    let total_jobs = jobs.len();
    for (idx, (pbf_path, profile)) in jobs.into_iter().enumerate() {
        let out_file = out_dir.join(format!(
            "{}-admin-3levels.geojson",
            profile.code.to_lowercase()
        ));
        let up_to_date = if !force && out_file.exists() {
            let src_m = fs::metadata(&pbf_path).and_then(|m| m.modified()).ok();
            let dst_m = fs::metadata(&out_file).and_then(|m| m.modified()).ok();
            matches!((src_m, dst_m), (Some(s), Some(d)) if d >= s)
        } else {
            false
        };

        eprintln!(
            "\n==================== [{}/{}] {} ({}) ====================",
            idx + 1,
            total_jobs,
            profile.code,
            pbf_path.display()
        );
        if up_to_date {
            eprintln!("  [SKIP] Up-to-date: {}", out_file.display());
        } else {
            let opts = ExtractOptions {
                profile,
                ward_mode,
                include_unaffiliated: false,
            };
            let st = extract_admin(&pbf_path, &out_file, &opts)?;
            summaries.push(st);
        }
        extracted_files.push(out_file);
    }

    if !summaries.is_empty() {
        println!("\n=== Batch Extraction Summary ===");
        println!(
            "{:<8} {:>4} {:>6} {:>6} {:>7} {:>7} {:>10} {:>10} {:>5}",
            "PROFILE", "L0", "L1", "L2", "FEATS", "POLYS", "VERTICES", "SIZE", "WARN"
        );
        println!("{}", "-".repeat(75));
        for s in &summaries {
            println!(
                "{:<8} {:>4} {:>6} {:>6} {:>7} {:>7} {:>10} {:>7.2} MiB {:>5} (rings:{})",
                s.profile_code,
                s.country_count,
                s.admin1_count,
                s.admin2_count,
                s.total_features,
                s.total_polygons,
                s.total_vertices,
                s.out_bytes as f64 / (1024.0 * 1024.0),
                s.warnings,
                s.total_rings
            );
        }
    }

    if extracted_files.is_empty() {
        bail!("No regions were extracted.");
    }

    let merged_raw_path = if let Some(p) = merge_raw {
        merge_geojson_files(&extracted_files, p)?;
        Some(p.to_path_buf())
    } else if merge_simplified.is_some() {
        let tmp = out_dir.join("_merged-raw-tmp.geojson");
        merge_geojson_files(&extracted_files, &tmp)?;
        Some(tmp)
    } else {
        None
    };

    if let (Some(raw_p), Some(simp_p)) = (&merged_raw_path, merge_simplified) {
        eprintln!(
            "\n=== Simplifying merged GeoJSON ({}) ===",
            per_level_tols.label()
        );
        let opts = SimCliOptions {
            tolerances: vec![],
            per_level: Some(per_level_tols),
            quant_scale: quant,
            min_extent_m: 0.0,
            level_filter: "all".into(),
            by_level: true,
            as_json: false,
            export_path: Some(simp_p.to_path_buf()),
            export_tol: None,
        };
        run_sim_cli(raw_p, &opts)?;
        if merge_raw.is_none() {
            let _ = fs::remove_file(raw_p);
        }
    }

    Ok(())
}

fn inspect_pbf(pbf: &Path) -> Result<()> {
    let t0 = std::time::Instant::now();
    let pass1 = scan_admin_relations(pbf)?;
    println!(
        "=== {} ===\nScanned in {:.2}s. Found {} boundary=administrative relations.",
        pbf.display(),
        t0.elapsed().as_secs_f64(),
        pass1.relations.len()
    );

    let mut by_level: BTreeMap<String, Vec<&pbf::AdminRelation>> = BTreeMap::new();
    for r in &pass1.relations {
        let k = if r.admin_level.is_empty() {
            "(none)".to_string()
        } else {
            r.admin_level.clone()
        };
        by_level.entry(k).or_default().push(r);
    }
    println!("\nCounts by admin_level:");
    for (lvl, list) in &by_level {
        let with_ways = list.iter().filter(|r| !r.way_members.is_empty()).count();
        let with_iso1 = list
            .iter()
            .filter(|r| r.tags.contains_key("ISO3166-1"))
            .count();
        let with_iso2 = list
            .iter()
            .filter(|r| r.tags.contains_key("ISO3166-2"))
            .count();
        let with_ja = list
            .iter()
            .filter(|r| r.tags.contains_key("name:ja"))
            .count();
        println!(
            "  L{:<6} total={:<5} ways>0={:<5} iso1={:<3} iso2={:<4} name:ja={}",
            lvl,
            list.len(),
            with_ways,
            with_iso1,
            with_iso2,
            with_ja
        );
    }

    for lvl in ["2", "3", "4", "5", "6", "7", "8"] {
        if let Some(list) = by_level.get(lvl) {
            let mut sorted = list.clone();
            sorted.sort_by_key(|r| r.id);
            let show = if lvl == "2" { sorted.len().min(12) } else { 6 };
            println!(
                "\n  [L{lvl}] samples ({} of {}):",
                show.min(sorted.len()),
                sorted.len()
            );
            for r in sorted.iter().take(show) {
                let g = |k: &str| r.tags.get(k).map(String::as_str).unwrap_or("-");
                println!(
                    "    id={} name={} en={} ja={} iso1={} iso2={} ways={} subs={}",
                    r.id,
                    g("name"),
                    g("name:en"),
                    g("name:ja"),
                    g("ISO3166-1"),
                    g("ISO3166-2"),
                    r.way_members.len(),
                    r.subarea_ids.len()
                );
            }
        }
    }
    Ok(())
}

fn parse_geom(g: &Value) -> MultiPolygon {
    let parse_poly = |v: &Value| -> Option<Vec<Vec<(f64, f64)>>> {
        let mut rings = Vec::new();
        for r in v.as_array()? {
            let mut ring = Vec::new();
            for p in r.as_array()? {
                let p = p.as_array()?;
                ring.push((p.first()?.as_f64()?, p.get(1)?.as_f64()?));
            }
            rings.push(ring);
        }
        Some(rings)
    };
    let coords = g.get("coordinates");
    match g.get("type").and_then(Value::as_str) {
        Some("Polygon") => coords.and_then(parse_poly).into_iter().collect(),
        Some("MultiPolygon") => coords
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(parse_poly).collect())
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn verify_geojson(path: &Path) -> Result<()> {
    let test_points: &[(&str, f64, f64)] = &[
        ("東京駅 (日本)", 35.681236, 139.767125),
        ("横浜市中区 (日本)", 35.443708, 139.638026),
        ("浜松市中央区 (日本)", 34.710834, 137.726126),
        ("札幌市中央区 (日本)", 43.062096, 141.354376),
        ("ソウル明洞 (韓国)", 37.5636, 126.9826),
        ("釜山駅 (韓国)", 35.1152, 129.0422),
        ("平壌 (北朝鮮)", 39.0392, 125.7625),
        ("台北101 (台湾)", 25.0339, 121.5645),
        ("墾丁/屏東 (台湾)", 21.9447, 120.7995),
        ("マニラ (フィリピン)", 14.5995, 120.9842),
        ("セブ市 (フィリピン)", 10.3157, 123.8854),
        ("北京・天安門 (中国)", 39.9087, 116.3975),
        ("上海・外灘 (中国)", 31.2397, 121.4905),
        ("ウラジオストク (露極東)", 43.1155, 131.8855),
        ("ユジノサハリンスク (露極東)", 46.9591, 142.7380),
        ("カブール (アフガニスタン)", 34.5553, 69.2075),
        ("バンコク (タイ)", 13.7563, 100.5018),
        ("ハノイ (ベトナム)", 21.0285, 105.8542),
        ("ジャカルタ (インドネシア)", -6.2088, 106.8456),
        ("シンガポール", 1.2897, 103.8501),
        ("クアラルンプール (マレーシア)", 3.1390, 101.6869),
        ("ニューデリー (インド)", 28.6139, 77.2090),
        ("ムンバイ (インド)", 19.0760, 72.8777),
        ("ダッカ (バングラデシュ)", 23.8103, 90.4125),
        ("カトマンズ (ネパール)", 27.7172, 85.3240),
        ("コロンボ (スリランカ)", 6.9271, 79.8612),
        ("イスラマバード (パキスタン)", 33.6844, 73.0479),
        ("ウランバートル (モンゴル)", 47.9184, 106.9177),
        ("アスタナ (カザフスタン)", 51.1694, 71.4491),
        ("タシケント (ウズベキスタン)", 41.2995, 69.2401),
        ("テヘラン (イラン)", 35.6892, 51.3890),
        ("リヤド (サウジアラビア)", 24.7136, 46.6753),
        ("ドバイ (UAE)", 25.2048, 55.2708),
        ("ドーハ (カタール)", 25.2854, 51.5310),
        ("バグダッド (イラク)", 33.3152, 44.3661),
        ("テルアビブ (イスラエル)", 32.0853, 34.7818),
        ("バクー (アゼルバイジャン)", 40.4093, 49.8671),
        ("エレバン (アルメニア)", 40.1792, 44.4991),
        // Australia & Oceania
        ("シドニー (豪州)", -33.8688, 151.2093),
        ("メルボルン (豪州)", -37.8136, 144.9631),
        ("キャンベラ (豪州・ACT)", -35.2809, 149.1300),
        ("オークランド (NZ)", -36.8485, 174.7633),
        ("ウェリントン (NZ)", -41.2865, 174.7762),
        ("ポートモレスビー (パプアニューギニア)", -9.4438, 147.1803),
        ("スバ (フィジー)", -18.1416, 178.4419),
        ("ハガニア (グアム)", 13.4757, 144.7489),
        ("サイパン (北マリアナ諸島)", 15.1850, 145.7467),
        ("パゴパゴ (米領サモア)", -14.2756, -170.7020),
        ("ヌメア (ニューカレドニア)", -22.2758, 166.4580),
        ("パペーテ (仏領ポリネシア)", -17.5516, -149.5585),
        ("コロール (パラオ)", 7.3419, 134.4791),
    ];

    let mut hits: Vec<Vec<(String, u8, String)>> = vec![Vec::new(); test_points.len()];
    let mut level_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut country_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut flag_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut mgc_header: Option<Value> = None;
    let mut seen_codes: FxHashSet<String> = FxHashSet::default();
    let mut dup_codes = 0usize;
    let mut empty_names = 0usize;
    let mut empty_geoms = 0usize;
    let mut unclosed_rings = 0usize;
    let mut degenerate_rings = 0usize;
    let mut antimeridian_feats = 0usize;
    let mut total = 0usize;

    // Shared-border 1e-7 deg exact edge sharing check (undirected edge -> use count)
    type EdgeKey = ((i64, i64), (i64, i64));
    let mut edge_counts: FxHashMap<EdgeKey, u32> = FxHashMap::default();
    let key_of =
        |p: (f64, f64)| -> (i64, i64) { ((p.0 * 1e7).round() as i64, (p.1 * 1e7).round() as i64) };

    let file = File::open(path).with_context(|| format!("Failed to open {}", path.display()))?;
    let reader = BufReader::with_capacity(4 * 1024 * 1024, file);

    for (line_idx, line_res) in reader.lines().enumerate() {
        let line = line_res?;
        let trimmed = line.trim();
        if line_idx == 0 && trimmed.contains("\"mgc\":") {
            let candidate = format!("{trimmed}]}}");
            if let Ok(v) = serde_json::from_str::<Value>(&candidate) {
                if let Some(m) = v.get("mgc") {
                    mgc_header = Some(m.clone());
                }
            }
        }
        if !trimmed.starts_with("{\"type\":\"Feature\"") {
            continue;
        }
        let json_str = trimmed.strip_suffix(',').unwrap_or(trimmed);
        let feat: Value = serde_json::from_str(json_str)?;
        total += 1;

        let props = &feat["properties"];
        let is_v1 = props.get("names").and_then(Value::as_object).is_some();
        let level = props["level"].as_str().unwrap_or("").to_string();
        let admin_level = if is_v1 {
            props["native_level"].as_u64().unwrap_or(0) as u8
        } else {
            props["admin_level"].as_u64().unwrap_or(0) as u8
        };
        let (name, name_ja, iso1, pref) = if is_v1 {
            let local = props["names"]["local"].as_str().unwrap_or("").to_string();
            let ja = props["names"]["ja"].as_str().unwrap_or("").to_string();
            let iso = props["country"].as_str().unwrap_or("?").to_string();
            let p_ja = props["parents"]["admin1"]["names"]["ja"]
                .as_str()
                .or_else(|| props["parents"]["admin1"]["names"]["en"].as_str())
                .or_else(|| props["parents"]["admin1"]["names"]["local"].as_str())
                .unwrap_or("")
                .to_string();
            (local, ja, iso, p_ja)
        } else {
            let local = props["name"].as_str().unwrap_or("").to_string();
            let ja = props["name_ja"].as_str().unwrap_or("").to_string();
            let iso = props["iso3166_1"].as_str().unwrap_or("?").to_string();
            let p = props["prefecture"].as_str().unwrap_or("").to_string();
            (local, ja, iso, p)
        };

        if let Some(code) = props.get("code").and_then(Value::as_str) {
            if !seen_codes.insert(code.to_string()) {
                dup_codes += 1;
            }
        }
        if name.trim().is_empty() {
            empty_names += 1;
        }
        if let Some(arr) = props.get("flags").and_then(Value::as_array) {
            for f in arr.iter().filter_map(Value::as_str) {
                *flag_counts.entry(f.to_string()).or_default() += 1;
            }
        }
        *level_counts.entry(level.clone()).or_default() += 1;
        *country_counts.entry(iso1).or_default() += 1;

        let mp = parse_geom(&feat["geometry"]);
        if mp.is_empty() {
            empty_geoms += 1;
        }
        let mut f_min_lon = f64::INFINITY;
        let mut f_max_lon = f64::NEG_INFINITY;
        for poly in &mp {
            for ring in poly {
                if ring.len() < 4 {
                    degenerate_rings += 1;
                }
                if ring.first() != ring.last() {
                    unclosed_rings += 1;
                }
                for &(lon, _) in ring {
                    f_min_lon = f_min_lon.min(lon);
                    f_max_lon = f_max_lon.max(lon);
                }
                for w in ring.windows(2) {
                    let a = key_of(w[0]);
                    let b = key_of(w[1]);
                    if a != b {
                        let ek = if a <= b { (a, b) } else { (b, a) };
                        *edge_counts.entry(ek).or_default() += 1;
                    }
                }
            }
        }
        if f_min_lon.is_finite() && (f_max_lon - f_min_lon) > 180.0 {
            antimeridian_feats += 1;
        }

        for (i, &(_, lat, lon)) in test_points.iter().enumerate() {
            if point_in_multipolygon((lon, lat), &mp) {
                let disp = if !name_ja.is_empty() && name_ja != name {
                    format!("{name}({name_ja})")
                } else {
                    name.clone()
                };
                let label =
                    if matches!(level.as_str(), "municipality" | "admin2") && !pref.is_empty() {
                        format!("{pref} / {disp}")
                    } else {
                        disp
                    };
                hits[i].push((level.clone(), admin_level, label));
            }
        }
    }

    let total_edges = edge_counts.len();
    let shared_edges = edge_counts.values().filter(|&&c| c >= 2).count();
    let shared_pct = if total_edges > 0 {
        shared_edges as f64 * 100.0 / total_edges as f64
    } else {
        0.0
    };

    if let Some(hdr) = mgc_header {
        println!(
            "Schema mgc v{} header: level={}, source_tolerance_m={}, snapshot={}, license={}, generator={}",
            hdr["schema"],
            hdr["level"].as_str().unwrap_or("-"),
            hdr["source_tolerance_m"],
            hdr["snapshot"].as_str().unwrap_or("-"),
            hdr["license"].as_str().unwrap_or("-"),
            hdr["generator"].as_str().unwrap_or("-"),
        );
    }
    println!(
        "Verified {} valid GeoJSON features: {:?}",
        total, level_counts
    );
    println!("By ISO3166-1: {:?}", country_counts);
    if !flag_counts.is_empty() {
        println!("Flags: {:?}", flag_counts);
    }
    println!(
        "Data Quality: dup_codes={dup_codes}, empty_names={empty_names}, empty_geoms={empty_geoms}, unclosed_rings={unclosed_rings}, degenerate_rings={degenerate_rings}, antimeridian_feats={antimeridian_feats}"
    );
    println!(
        "Topology (1e-7 deg): total_unique_edges={total_edges}, shared_edges={shared_edges} ({shared_pct:.1}%)"
    );
    println!("\n=== Point Lookup Check ===");
    for (i, &(desc, lat, lon)) in test_points.iter().enumerate() {
        if hits[i].is_empty() {
            continue;
        }
        let matched: Vec<String> = hits[i]
            .iter()
            .map(|(lvl, al, lbl)| format!("{lvl}(L{al}):{lbl}"))
            .collect();
        println!("  {desc} ({lat:.4}, {lon:.4}) => {}", matched.join(" | "));
    }

    Ok(())
}
