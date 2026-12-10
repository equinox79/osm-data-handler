use crate::polygon::{point_in_multipolygon, BBox, MultiPolygon, Ring};
use crate::simplify::{
    build_level_topologies, combine_total_stats, measure_level_stats, LevelTolerances,
    LevelTopology, SimReport,
};
use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

const INDEX_HTML: &str = include_str!("../viewer/index.html");

struct CachedSim {
    tols: LevelTolerances,
    quant_scale: f64,
    min_extent_m: f64,
    report: SimReport,
    geoms: Vec<MultiPolygon>,
}

struct IndexedFeature {
    level: String,
    admin_level: u8,
    name: String,
    prefecture: String,
    search_blob: String,
    props: Value,
    bbox: BBox,
    polygons: MultiPolygon,
    poly_count: usize,
    hole_count: usize,
    vertex_count: usize,
}

struct ViewerDataset {
    file_name: String,
    features: Vec<IndexedFeature>,
    by_osm_id: HashMap<i64, usize>,
    bounds: BBox,
    counts: [usize; 3], // country, prefecture, municipality
    total_polygons: usize,
    total_rings: usize,
    total_vertices: usize,
    topos: OnceLock<Vec<LevelTopology>>,
    sim_cache: Mutex<Option<CachedSim>>,
}

impl ViewerDataset {
    fn ensure_sim(&self, tols: LevelTolerances, quant_scale: f64, min_extent_m: f64) -> SimReport {
        {
            let guard = self.sim_cache.lock().unwrap();
            if let Some(ref c) = *guard {
                if c.tols == tols
                    && (c.quant_scale - quant_scale).abs() < 1e-9
                    && (c.min_extent_m - min_extent_m).abs() < 1e-9
                {
                    return c.report.clone();
                }
            }
        }
        let t0 = Instant::now();
        let topos = self.topos.get_or_init(|| {
            let props: Vec<Value> = self.features.iter().map(|f| f.props.clone()).collect();
            let geoms: Vec<MultiPolygon> =
                self.features.iter().map(|f| f.polygons.clone()).collect();
            build_level_topologies(&props, &geoms, None)
        });
        let props: Vec<Value> = self.features.iter().map(|f| f.props.clone()).collect();
        let mut by_level = Vec::new();
        let mut out_geoms: Vec<MultiPolygon> = vec![Vec::new(); self.features.len()];

        for topo in topos {
            let tol_m = tols.for_level(&topo.level);
            let simp = topo.simplify(tol_m, quant_scale, min_extent_m);
            let st = measure_level_stats(topo, tol_m, &simp, &props, quant_scale);
            by_level.push(st);
            for (fi, mp, _) in simp {
                out_geoms[fi] = mp;
            }
        }
        let total = combine_total_stats(&by_level);
        let report = SimReport {
            label: tols.label(),
            tol_m: tols.default_tol,
            quant_scale,
            min_extent_m,
            elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
            by_level,
            total,
        };
        let mut guard = self.sim_cache.lock().unwrap();
        *guard = Some(CachedSim {
            tols,
            quant_scale,
            min_extent_m,
            report: report.clone(),
            geoms: out_geoms,
        });
        report
    }
}

#[derive(Serialize)]
struct FeatureSummary<'a> {
    properties: &'a Value,
    bbox: [f64; 4], // [min_lat, min_lon, max_lat, max_lon]
    poly_count: usize,
    hole_count: usize,
    vertex_count: usize,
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

fn calc_bbox(mp: &MultiPolygon) -> BBox {
    let mut min_lon = f64::INFINITY;
    let mut min_lat = f64::INFINITY;
    let mut max_lon = f64::NEG_INFINITY;
    let mut max_lat = f64::NEG_INFINITY;
    for poly in mp {
        if let Some(outer) = poly.first() {
            for &(lon, lat) in outer {
                if lon < min_lon {
                    min_lon = lon;
                }
                if lat < min_lat {
                    min_lat = lat;
                }
                if lon > max_lon {
                    max_lon = lon;
                }
                if lat > max_lat {
                    max_lat = lat;
                }
            }
        }
    }
    BBox {
        min_lon,
        min_lat,
        max_lon,
        max_lat,
    }
}

fn bbox_intersects(a: &BBox, b: &BBox) -> bool {
    a.min_lon <= b.max_lon
        && a.max_lon >= b.min_lon
        && a.min_lat <= b.max_lat
        && a.max_lat >= b.min_lat
}

fn load_dataset(path: &Path) -> Result<ViewerDataset> {
    let t0 = Instant::now();
    let file = File::open(path).with_context(|| format!("Failed to open {}", path.display()))?;
    let reader = BufReader::with_capacity(4 * 1024 * 1024, file);

    let mut features = Vec::new();
    let mut by_osm_id = HashMap::new();
    let mut counts = [0usize; 3];
    let mut total_polygons = 0usize;
    let mut total_rings = 0usize;
    let mut total_vertices = 0usize;

    let mut min_lon = f64::INFINITY;
    let mut min_lat = f64::INFINITY;
    let mut max_lon = f64::NEG_INFINITY;
    let mut max_lat = f64::NEG_INFINITY;

    let parse_one = |feat: Value,
                     features: &mut Vec<IndexedFeature>,
                     by_osm_id: &mut HashMap<i64, usize>,
                     counts: &mut [usize; 3],
                     total_polygons: &mut usize,
                     total_rings: &mut usize,
                     total_vertices: &mut usize,
                     bounds: &mut (f64, f64, f64, f64)| {
        let props = feat.get("properties").cloned().unwrap_or(Value::Null);
        let polygons = parse_geom(feat.get("geometry").unwrap_or(&Value::Null));
        if polygons.is_empty() {
            return;
        }
        let bbox = calc_bbox(&polygons);
        if bbox.min_lon < bounds.0 {
            bounds.0 = bbox.min_lon;
        }
        if bbox.min_lat < bounds.1 {
            bounds.1 = bbox.min_lat;
        }
        if bbox.max_lon > bounds.2 {
            bounds.2 = bbox.max_lon;
        }
        if bbox.max_lat > bounds.3 {
            bounds.3 = bbox.max_lat;
        }

        let poly_count = polygons.len();
        let ring_count: usize = polygons.iter().map(|p| p.len()).sum();
        let hole_count = ring_count.saturating_sub(poly_count);
        let vertex_count: usize = polygons
            .iter()
            .flat_map(|p| p.iter())
            .map(|r| r.len())
            .sum();

        *total_polygons += poly_count;
        *total_rings += ring_count;
        *total_vertices += vertex_count;

        let level = props["level"].as_str().unwrap_or("").to_string();
        match level.as_str() {
            "country" => counts[0] += 1,
            "prefecture" => counts[1] += 1,
            "municipality" => counts[2] += 1,
            _ => {}
        }
        let admin_level = props["admin_level"].as_u64().unwrap_or(0) as u8;
        let osm_id = props["osm_id"]
            .as_i64()
            .unwrap_or_else(|| -(features.len() as i64 + 1));
        let name = props["name"].as_str().unwrap_or("").to_string();
        let prefecture = props["prefecture"].as_str().unwrap_or("").to_string();

        let mut blob = String::new();
        for key in [
            "name",
            "name_en",
            "name_ja",
            "country",
            "prefecture",
            "city",
            "ward",
            "jis_code",
            "osm_ref",
            "iso3166_1",
            "iso3166_2",
            "wikidata",
        ] {
            if let Some(s) = props[key].as_str() {
                blob.push_str(s);
                blob.push(' ');
            }
        }
        blob.push_str(&osm_id.to_string());
        let search_blob = blob.to_lowercase();

        let idx = features.len();
        by_osm_id.insert(osm_id, idx);
        features.push(IndexedFeature {
            level,
            admin_level,
            name,
            prefecture,
            search_blob,
            props,
            bbox,
            polygons,
            poly_count,
            hole_count,
            vertex_count,
        });
    };

    // Fast line-by-line parse for our 1-feature-per-line GeoJSON, with fallback to full JSON parse
    let mut bounds = (min_lon, min_lat, max_lon, max_lat);
    let mut parsed_lines = 0usize;
    for line_res in reader.lines() {
        let line = line_res?;
        let trimmed = line.trim();
        if !trimmed.starts_with("{\"type\":\"Feature\"") {
            continue;
        }
        let json_str = trimmed.strip_suffix(',').unwrap_or(trimmed);
        if let Ok(feat) = serde_json::from_str::<Value>(json_str) {
            parse_one(
                feat,
                &mut features,
                &mut by_osm_id,
                &mut counts,
                &mut total_polygons,
                &mut total_rings,
                &mut total_vertices,
                &mut bounds,
            );
            parsed_lines += 1;
        }
    }

    if parsed_lines == 0 {
        let f2 = File::open(path)?;
        let v: Value =
            serde_json::from_reader(BufReader::new(f2)).context("Failed to parse GeoJSON file")?;
        if let Some(arr) = v.get("features").and_then(Value::as_array) {
            for feat in arr {
                parse_one(
                    feat.clone(),
                    &mut features,
                    &mut by_osm_id,
                    &mut counts,
                    &mut total_polygons,
                    &mut total_rings,
                    &mut total_vertices,
                    &mut bounds,
                );
            }
        }
    }

    (min_lon, min_lat, max_lon, max_lat) = bounds;
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("data.geojson")
        .to_string();

    eprintln!(
        "Loaded {} features ({} polygons, {} vertices) from {} in {:.2}s",
        features.len(),
        total_polygons,
        total_vertices,
        path.display(),
        t0.elapsed().as_secs_f64()
    );

    Ok(ViewerDataset {
        file_name,
        features,
        by_osm_id,
        bounds: BBox {
            min_lon,
            min_lat,
            max_lon,
            max_lat,
        },
        counts,
        total_polygons,
        total_rings,
        total_vertices,
        topos: OnceLock::new(),
        sim_cache: Mutex::new(None),
    })
}

// ---------- Fast Douglas-Peucker for display simplification ----------

fn sq_dist_seg(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let l2 = dx * dx + dy * dy;
    let t = if l2 == 0.0 {
        0.0
    } else {
        (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / l2).clamp(0.0, 1.0)
    };
    let px = a.0 + t * dx - p.0;
    let py = a.1 + t * dy - p.1;
    px * px + py * py
}

fn dp_open(pts: &[(f64, f64)], tol_sq: f64, keep: &mut [bool], start: usize, end: usize) {
    if end <= start + 1 {
        return;
    }
    let a = pts[start];
    let b = pts[end];
    let mut max_d = 0.0;
    let mut max_i = start;
    for (i, &pt) in pts.iter().enumerate().take(end).skip(start + 1) {
        let d = sq_dist_seg(pt, a, b);
        if d > max_d {
            max_d = d;
            max_i = i;
        }
    }
    if max_d > tol_sq {
        keep[max_i] = true;
        dp_open(pts, tol_sq, keep, start, max_i);
        dp_open(pts, tol_sq, keep, max_i, end);
    }
}

fn simplify_ring(ring: &Ring, tol: f64) -> Ring {
    if tol <= 0.0 || ring.len() <= 5 {
        return ring.clone();
    }
    let n = ring.len();
    let p0 = ring[0];
    let mut far_i = 1;
    let mut far_d = -1.0;
    for (i, &pt) in ring.iter().enumerate().take(n - 1).skip(1) {
        let dx = pt.0 - p0.0;
        let dy = pt.1 - p0.1;
        let d = dx * dx + dy * dy;
        if d > far_d {
            far_d = d;
            far_i = i;
        }
    }
    let mut keep = vec![false; n];
    keep[0] = true;
    keep[far_i] = true;
    keep[n - 1] = true;
    let tol_sq = tol * tol;
    dp_open(ring, tol_sq, &mut keep, 0, far_i);
    dp_open(ring, tol_sq, &mut keep, far_i, n - 1);

    let out: Ring = ring
        .iter()
        .enumerate()
        .filter_map(|(i, &pt)| if keep[i] { Some(pt) } else { None })
        .collect();
    if out.len() >= 4 {
        out
    } else {
        Vec::new()
    }
}

fn simplify_multipolygon(mp: &MultiPolygon, viewport: &BBox, tol: f64, raw: bool) -> MultiPolygon {
    let mut out = Vec::new();
    for (pi, poly) in mp.iter().enumerate() {
        let Some(outer) = poly.first() else { continue };
        let pb = BBox::from_ring(outer);
        if !bbox_intersects(&pb, viewport) {
            continue;
        }
        if !raw && tol > 0.0 {
            let w = pb.max_lon - pb.min_lon;
            let h = pb.max_lat - pb.min_lat;
            // Skip sub-pixel tiny islets when zoomed out (always keep the largest/first polygon)
            if pi > 0 && w < tol * 0.6 && h < tol * 0.6 {
                continue;
            }
            let s_outer = simplify_ring(outer, tol);
            if s_outer.len() < 4 {
                if pi == 0 {
                    out.push(vec![outer.clone()]);
                }
                continue;
            }
            let mut rings = vec![s_outer];
            for hole in &poly[1..] {
                let hb = BBox::from_ring(hole);
                if (hb.max_lon - hb.min_lon) < tol * 0.6 && (hb.max_lat - hb.min_lat) < tol * 0.6 {
                    continue;
                }
                let sh = simplify_ring(hole, tol);
                if sh.len() >= 4 {
                    rings.push(sh);
                }
            }
            out.push(rings);
        } else {
            out.push(poly.clone());
        }
    }
    out
}

// ---------- Lightweight HTTP server ----------

pub fn serve_viewer(geojson_path: &Path, host: &str, port: u16) -> Result<()> {
    let dataset = Arc::new(load_dataset(geojson_path)?);
    let addr = format!("{host}:{port}");
    let listener = TcpListener::bind(&addr)
        .with_context(|| format!("Failed to bind HTTP server on {addr}"))?;

    eprintln!("Viewer running at http://{addr}/  (Press Ctrl+C to stop)");

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let ds = Arc::clone(&dataset);
                std::thread::spawn(move || {
                    let _ = handle_connection(stream, &ds);
                });
            }
            Err(e) => eprintln!("Accept error: {e}"),
        }
    }
    Ok(())
}

fn handle_connection(mut stream: TcpStream, ds: &ViewerDataset) -> Result<()> {
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
    let mut buf = [0u8; 8192];
    let n = stream.read(&mut buf)?;
    if n == 0 {
        return Ok(());
    }
    let req = String::from_utf8_lossy(&buf[..n]);
    let first_line = req.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");

    if method != "GET" && method != "HEAD" {
        send_response(
            &mut stream,
            405,
            "text/plain; charset=utf-8",
            b"Method Not Allowed",
            &[],
        )?;
        return Ok(());
    }

    let (path, query_str) = match target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (target, ""),
    };
    let params = parse_query(query_str);

    match path {
        "/" | "/index.html" => {
            send_response(
                &mut stream,
                200,
                "text/html; charset=utf-8",
                INDEX_HTML.as_bytes(),
                &[],
            )?;
        }
        "/api/meta" => {
            let body = serde_json::json!({
                "file": ds.file_name,
                "counts": {
                    "country": ds.counts[0],
                    "prefecture": ds.counts[1],
                    "municipality": ds.counts[2],
                    "total": ds.features.len(),
                },
                "total_polygons": ds.total_polygons,
                "total_rings": ds.total_rings,
                "total_vertices": ds.total_vertices,
                "bounds": [ds.bounds.min_lat, ds.bounds.min_lon, ds.bounds.max_lat, ds.bounds.max_lon],
            });
            let bytes = serde_json::to_vec(&body)?;
            send_response(
                &mut stream,
                200,
                "application/json; charset=utf-8",
                &bytes,
                &[],
            )?;
        }
        "/api/features" => {
            let t0 = Instant::now();
            let bbox = params
                .get("bbox")
                .and_then(|s| parse_bbox(s))
                .unwrap_or(ds.bounds);
            let levels: Vec<&str> = params
                .get("levels")
                .map(|s| s.split(',').filter(|x| !x.is_empty()).collect())
                .unwrap_or_else(|| vec!["country", "prefecture", "municipality"]);
            let tol: f64 = params
                .get("tol")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0.0);
            let raw = params
                .get("raw")
                .map(|s| s == "1" || s == "true")
                .unwrap_or(false);

            let mut out_bytes = Vec::with_capacity(256 * 1024);
            out_bytes.extend_from_slice(b"{\"type\":\"FeatureCollection\",\"features\":[");
            let mut feat_count = 0usize;
            let mut out_verts = 0usize;
            let mut raw_verts = 0usize;

            for f in &ds.features {
                if !levels.contains(&f.level.as_str()) {
                    continue;
                }
                if !bbox_intersects(&f.bbox, &bbox) {
                    continue;
                }
                let mp = simplify_multipolygon(&f.polygons, &bbox, tol, raw);
                if mp.is_empty() {
                    continue;
                }
                raw_verts += f.vertex_count;
                for p in &mp {
                    for r in p {
                        out_verts += r.len();
                    }
                }
                if feat_count > 0 {
                    out_bytes.push(b',');
                }
                out_bytes.extend_from_slice(b"{\"type\":\"Feature\",\"properties\":");
                serde_json::to_writer(&mut out_bytes, &f.props)?;
                out_bytes.extend_from_slice(b",\"geometry\":");
                write_geojson_geom(&mut out_bytes, &mp)?;
                out_bytes.push(b'}');
                feat_count += 1;
            }
            out_bytes.extend_from_slice(b"]}");

            let ms = format!("{:.1}", t0.elapsed().as_secs_f64() * 1000.0);
            let hdrs = [
                ("X-Feature-Count", feat_count.to_string()),
                ("X-Vertex-Count", out_verts.to_string()),
                ("X-Raw-Vertex-Count", raw_verts.to_string()),
                ("X-Server-Ms", ms),
            ];
            let hdr_refs: Vec<(&str, &str)> = hdrs.iter().map(|(k, v)| (*k, v.as_str())).collect();
            send_response(
                &mut stream,
                200,
                "application/json; charset=utf-8",
                &out_bytes,
                &hdr_refs,
            )?;
        }
        "/api/lookup" => {
            let lat: Option<f64> = params.get("lat").and_then(|s| s.parse().ok());
            let lon: Option<f64> = params.get("lon").and_then(|s| s.parse().ok());
            let (Some(lat), Some(lon)) = (lat, lon) else {
                send_response(
                    &mut stream,
                    400,
                    "application/json; charset=utf-8",
                    b"{\"error\":\"lat and lon required\"}",
                    &[],
                )?;
                return Ok(());
            };
            let t0 = Instant::now();
            let pt = (lon, lat);
            let mut matches = Vec::new();
            for f in &ds.features {
                if !f.bbox.contains_point(pt) {
                    continue;
                }
                if point_in_multipolygon(pt, &f.polygons) {
                    matches.push(FeatureSummary {
                        properties: &f.props,
                        bbox: [
                            f.bbox.min_lat,
                            f.bbox.min_lon,
                            f.bbox.max_lat,
                            f.bbox.max_lon,
                        ],
                        poly_count: f.poly_count,
                        hole_count: f.hole_count,
                        vertex_count: f.vertex_count,
                    });
                }
            }
            let body = serde_json::json!({
                "lat": lat,
                "lon": lon,
                "elapsed_ms": t0.elapsed().as_secs_f64() * 1000.0,
                "matches": matches,
            });
            let bytes = serde_json::to_vec(&body)?;
            send_response(
                &mut stream,
                200,
                "application/json; charset=utf-8",
                &bytes,
                &[],
            )?;
        }
        "/api/search" => {
            let q = params
                .get("q")
                .map(|s| s.trim().to_lowercase())
                .unwrap_or_default();
            let level_filter = params.get("level").map(String::as_str).unwrap_or("all");
            let limit: usize = params
                .get("limit")
                .and_then(|s| s.parse().ok())
                .unwrap_or(50)
                .min(200);

            let mut results: Vec<(u8, &IndexedFeature)> = Vec::new();
            for f in &ds.features {
                if level_filter != "all" && f.level != level_filter {
                    continue;
                }
                if q.is_empty() {
                    results.push((2, f));
                } else if f.name.to_lowercase() == q {
                    results.push((0, f));
                } else if f.name.to_lowercase().starts_with(&q) {
                    results.push((1, f));
                } else if f.search_blob.contains(&q) {
                    results.push((2, f));
                }
            }
            results.sort_by(|a, b| {
                a.0.cmp(&b.0)
                    .then(a.1.admin_level.cmp(&b.1.admin_level))
                    .then(a.1.prefecture.cmp(&b.1.prefecture))
                    .then(a.1.name.cmp(&b.1.name))
            });
            let total_matches = results.len();
            let items: Vec<FeatureSummary> = results
                .into_iter()
                .take(limit)
                .map(|(_, f)| FeatureSummary {
                    properties: &f.props,
                    bbox: [
                        f.bbox.min_lat,
                        f.bbox.min_lon,
                        f.bbox.max_lat,
                        f.bbox.max_lon,
                    ],
                    poly_count: f.poly_count,
                    hole_count: f.hole_count,
                    vertex_count: f.vertex_count,
                })
                .collect();
            let body = serde_json::json!({
                "total": total_matches,
                "items": items,
            });
            let bytes = serde_json::to_vec(&body)?;
            send_response(
                &mut stream,
                200,
                "application/json; charset=utf-8",
                &bytes,
                &[],
            )?;
        }
        "/api/feature" => {
            let id: Option<i64> = params.get("id").and_then(|s| s.parse().ok());
            let Some(f) = id
                .and_then(|i| ds.by_osm_id.get(&i))
                .map(|&idx| &ds.features[idx])
            else {
                send_response(
                    &mut stream,
                    404,
                    "application/json; charset=utf-8",
                    b"{\"error\":\"feature not found\"}",
                    &[],
                )?;
                return Ok(());
            };
            let mut out = Vec::with_capacity(64 * 1024);
            out.extend_from_slice(b"{\"type\":\"Feature\",\"properties\":");
            serde_json::to_writer(&mut out, &f.props)?;
            out.extend_from_slice(b",\"bbox\":");
            serde_json::to_writer(
                &mut out,
                &[
                    f.bbox.min_lat,
                    f.bbox.min_lon,
                    f.bbox.max_lat,
                    f.bbox.max_lon,
                ],
            )?;
            write!(
                &mut out,
                ",\"stats\":{{\"poly_count\":{},\"hole_count\":{},\"vertex_count\":{}}},\"geometry\":",
                f.poly_count, f.hole_count, f.vertex_count
            )?;
            write_geojson_geom(&mut out, &f.polygons)?;
            out.push(b'}');
            send_response(
                &mut stream,
                200,
                "application/json; charset=utf-8",
                &out,
                &[],
            )?;
        }
        "/api/sim" => {
            let tols = parse_level_tols(&params);
            let quant: f64 = params
                .get("quant")
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(10_000.0)
                .max(0.0);
            let min_extent_m: f64 = params
                .get("min_extent_m")
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.0)
                .max(0.0);
            let report = ds.ensure_sim(tols, quant, min_extent_m);
            let bytes = serde_json::to_vec(&report)?;
            send_response(
                &mut stream,
                200,
                "application/json; charset=utf-8",
                &bytes,
                &[],
            )?;
        }
        "/api/sim-features" => {
            let tols = parse_level_tols(&params);
            let quant: f64 = params
                .get("quant")
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(10_000.0)
                .max(0.0);
            let min_extent_m: f64 = params
                .get("min_extent_m")
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.0)
                .max(0.0);
            let bbox = params
                .get("bbox")
                .and_then(|s| parse_bbox(s))
                .unwrap_or(ds.bounds);
            let levels: Vec<&str> = params
                .get("levels")
                .map(|s| s.split(',').filter(|x| !x.is_empty()).collect())
                .unwrap_or_else(|| vec!["country", "prefecture", "municipality"]);

            let _ = ds.ensure_sim(tols, quant, min_extent_m);
            let guard = ds.sim_cache.lock().unwrap();
            let mut out_bytes = Vec::with_capacity(256 * 1024);
            out_bytes.extend_from_slice(b"{\"type\":\"FeatureCollection\",\"features\":[");
            let mut feat_count = 0usize;
            if let Some(ref cache) = *guard {
                for (fi, f) in ds.features.iter().enumerate() {
                    if !levels.contains(&f.level.as_str()) {
                        continue;
                    }
                    if !bbox_intersects(&f.bbox, &bbox) {
                        continue;
                    }
                    let mp = &cache.geoms[fi];
                    if mp.is_empty() {
                        continue;
                    }
                    // Keep only polygons intersecting the viewport
                    let clipped: MultiPolygon = mp
                        .iter()
                        .filter(|p| {
                            p.first()
                                .map(|r| bbox_intersects(&BBox::from_ring(r), &bbox))
                                .unwrap_or(false)
                        })
                        .cloned()
                        .collect();
                    if clipped.is_empty() {
                        continue;
                    }
                    if feat_count > 0 {
                        out_bytes.push(b',');
                    }
                    out_bytes.extend_from_slice(b"{\"type\":\"Feature\",\"properties\":");
                    serde_json::to_writer(&mut out_bytes, &f.props)?;
                    out_bytes.extend_from_slice(b",\"geometry\":");
                    write_geojson_geom(&mut out_bytes, &clipped)?;
                    out_bytes.push(b'}');
                    feat_count += 1;
                }
            }
            out_bytes.extend_from_slice(b"]}");
            send_response(
                &mut stream,
                200,
                "application/json; charset=utf-8",
                &out_bytes,
                &[],
            )?;
        }
        _ => {
            send_response(
                &mut stream,
                404,
                "text/plain; charset=utf-8",
                b"Not Found",
                &[],
            )?;
        }
    }

    Ok(())
}

fn send_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    extra_headers: &[(&str, &str)],
) -> Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Error",
    };
    let mut hdr = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        hdr.push_str(&format!("{k}: {v}\r\n"));
    }
    hdr.push_str("\r\n");
    stream.write_all(hdr.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;
    Ok(())
}

fn parse_level_tols(params: &HashMap<String, String>) -> LevelTolerances {
    let parse_opt = |k: &str| -> Option<f64> {
        params
            .get(k)
            .and_then(|s| s.parse::<f64>().ok())
            .map(|v| v.max(0.0))
    };
    let default_tol = parse_opt("tol_m").unwrap_or(100.0);
    LevelTolerances {
        default_tol,
        country: parse_opt("country_tol"),
        prefecture: parse_opt("prefecture_tol"),
        municipality: parse_opt("municipality_tol"),
    }
}

fn parse_bbox(s: &str) -> Option<BBox> {
    let nums: Vec<f64> = s.split(',').filter_map(|x| x.parse().ok()).collect();
    if nums.len() != 4 {
        return None;
    }
    Some(BBox {
        min_lon: nums[0],
        min_lat: nums[1],
        max_lon: nums[2],
        max_lat: nums[3],
    })
}

fn parse_query(q: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        map.insert(percent_decode(k), percent_decode(v));
    }
    map
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn write_geojson_geom(w: &mut Vec<u8>, mp: &MultiPolygon) -> Result<()> {
    if mp.len() == 1 {
        w.extend_from_slice(b"{\"type\":\"Polygon\",\"coordinates\":");
        write_rings(w, &mp[0])?;
        w.push(b'}');
    } else {
        w.extend_from_slice(b"{\"type\":\"MultiPolygon\",\"coordinates\":[");
        for (i, poly) in mp.iter().enumerate() {
            if i > 0 {
                w.push(b',');
            }
            write_rings(w, poly)?;
        }
        w.extend_from_slice(b"]}");
    }
    Ok(())
}

fn write_rings(w: &mut Vec<u8>, rings: &[Ring]) -> Result<()> {
    w.push(b'[');
    for (ri, ring) in rings.iter().enumerate() {
        if ri > 0 {
            w.push(b',');
        }
        w.push(b'[');
        for (pi, &(lon, lat)) in ring.iter().enumerate() {
            if pi > 0 {
                w.push(b',');
            }
            write!(w, "[{lon},{lat}]")?;
        }
        w.push(b']');
    }
    w.push(b']');
    Ok(())
}
