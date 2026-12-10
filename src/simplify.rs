use crate::polygon::{MultiPolygon, PolygonRings, Ring};
use anyhow::{Context, Result};
use flate2::write::GzEncoder;
use flate2::Compression;
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::Path;
use std::time::Instant;

/// Integer key at OSM native 1e-7 degree precision for exact shared-vertex matching.
type K = (i64, i64);
pub(crate) type Pt = (i32, i32); // quantized (lat, lon) like mgc.bin
pub(crate) type QuantMultiPolygon = Vec<Vec<Vec<Pt>>>;
pub(crate) type SimplifiedFeature = (usize, MultiPolygon, QuantMultiPolygon);

fn key_of(p: (f64, f64)) -> K {
    ((p.0 * 1e7).round() as i64, (p.1 * 1e7).round() as i64)
}

fn proj(p: (f64, f64), cos: f64) -> (f64, f64) {
    (p.0 * cos * 111_320.0, p.1 * 110_574.0)
}

fn dist_to_seg(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let l2 = dx * dx + dy * dy;
    let t = if l2 == 0.0 {
        0.0
    } else {
        (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / l2).clamp(0.0, 1.0)
    };
    ((p.0 - a.0 - t * dx).powi(2) + (p.1 - a.1 - t * dy).powi(2)).sqrt()
}

fn dp(pts: &[(f64, f64)], keep: &mut [bool], a: usize, b: usize, tol: f64) {
    let mut stack = vec![(a, b)];
    while let Some((a, b)) = stack.pop() {
        if b <= a + 1 {
            continue;
        }
        let (mut far, mut fd) = (a, -1.0);
        for i in (a + 1)..b {
            let d = dist_to_seg(pts[i], pts[a], pts[b]);
            if d > fd {
                fd = d;
                far = i;
            }
        }
        if fd > tol {
            keep[far] = true;
            stack.push((a, far));
            stack.push((far, b));
        }
    }
}

fn mean_cos_pts(pts: &[(f64, f64)]) -> f64 {
    let mean_lat = pts.iter().map(|p| p.1).sum::<f64>() / pts.len().max(1) as f64;
    mean_lat.to_radians().cos()
}

fn simplify_open(seq: &[(f64, f64)], tol_m: f64) -> Vec<(f64, f64)> {
    if tol_m <= 0.0 || seq.len() <= 2 {
        return seq.to_vec();
    }
    let cos = mean_cos_pts(seq);
    let pts: Vec<(f64, f64)> = seq.iter().map(|&p| proj(p, cos)).collect();
    let n = pts.len();
    let mut keep = vec![false; n];
    keep[0] = true;
    keep[n - 1] = true;
    dp(&pts, &mut keep, 0, n - 1, tol_m);
    (0..n).filter(|&i| keep[i]).map(|i| seq[i]).collect()
}

fn simplify_closed(seq: &[(f64, f64)], tol_m: f64) -> Vec<(f64, f64)> {
    if tol_m <= 0.0 || seq.len() <= 3 {
        return seq.to_vec();
    }
    let n = seq.len();
    let cos = mean_cos_pts(seq);
    let mut pts: Vec<(f64, f64)> = seq.iter().map(|&p| proj(p, cos)).collect();
    pts.push(pts[0]);
    let far = (1..n)
        .max_by(|&i, &j| {
            let di = (pts[i].0 - pts[0].0).hypot(pts[i].1 - pts[0].1);
            let dj = (pts[j].0 - pts[0].0).hypot(pts[j].1 - pts[0].1);
            di.total_cmp(&dj)
        })
        .unwrap_or(1);
    let mut keep = vec![false; n + 1];
    keep[0] = true;
    keep[far] = true;
    keep[n] = true;
    dp(&pts, &mut keep, 0, far, tol_m);
    dp(&pts, &mut keep, far, n, tol_m);
    (0..n).filter(|&i| keep[i]).map(|i| seq[i]).collect()
}

fn area2_q(r: &[Pt]) -> i64 {
    let n = r.len();
    if n < 3 {
        return 0;
    }
    let mut s = 0i64;
    for i in 0..n {
        let (a, b) = (r[i], r[(i + 1) % n]);
        s += a.1 as i64 * b.0 as i64 - b.1 as i64 * a.0 as i64;
    }
    s
}

fn area2_f64(r: &[(f64, f64)]) -> f64 {
    let n = r.len();
    if n < 3 {
        return 0.0;
    }
    let mut s = 0.0;
    for i in 0..n {
        let (a, b) = (r[i], r[(i + 1) % n]);
        s += a.0 * b.1 - b.0 * a.1;
    }
    s
}

/// Quantize ring to `quant_scale` (e.g. 10_000.0 for 1e-4 deg like mgc.bin).
/// Returns `(closed_f64_ring, open_quantized_ring)` or empty if collapsed.
fn finish_ring(pts: &[(f64, f64)], quant_scale: f64) -> (Ring, Vec<Pt>) {
    let q_scale = if quant_scale > 0.0 { quant_scale } else { 1e7 };
    let mut q_out: Vec<Pt> = Vec::with_capacity(pts.len());
    let mut f_out: Vec<(f64, f64)> = Vec::with_capacity(pts.len() + 1);

    for &(lon, lat) in pts {
        let q = (
            (lat * q_scale).round() as i32,
            (lon * q_scale).round() as i32,
        );
        if q_out.last() != Some(&q) {
            q_out.push(q);
            if quant_scale > 0.0 {
                f_out.push((q.1 as f64 / quant_scale, q.0 as f64 / quant_scale));
            } else {
                f_out.push((lon, lat));
            }
        }
    }
    while q_out.len() > 1 && q_out.first() == q_out.last() {
        q_out.pop();
        f_out.pop();
    }
    if q_out.len() < 3 || area2_q(&q_out) == 0 || area2_f64(&f_out).abs() == 0.0 {
        return (Vec::new(), Vec::new());
    }
    f_out.push(f_out[0]); // close GeoJSON ring
    (f_out, q_out)
}

fn ring_extent_m(pts: &[(f64, f64)]) -> f64 {
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    for &(lon, lat) in pts {
        min_x = min_x.min(lon);
        min_y = min_y.min(lat);
        max_x = max_x.max(lon);
        max_y = max_y.max(lat);
    }
    let cos = ((min_y + max_y) * 0.5).to_radians().cos();
    ((max_x - min_x) * cos * 111_320.0).max((max_y - min_y) * 110_574.0)
}

enum RingTopo {
    Empty,
    Closed {
        chain_id: usize,
        reversed: bool,
        extent_m: f64,
    },
    Open {
        pieces: Vec<(usize, bool)>,
        extent_m: f64,
    },
}

/// Precomputed shared-border topological decomposition for one administrative level.
/// Building this once allows evaluating many tolerances in milliseconds!
pub struct LevelTopology {
    pub level: String,
    pub feature_indices: Vec<usize>,
    /// Per feature -> per polygon -> list of ring indices into `ring_topos`
    feature_polys: Vec<Vec<Vec<usize>>>,
    ring_topos: Vec<RingTopo>,
    open_chains: Vec<Vec<(f64, f64)>>,
    closed_chains: Vec<Vec<(f64, f64)>>,
    pub raw_polys: usize,
    pub raw_vertices: usize,
}

impl LevelTopology {
    pub fn build(level: String, feature_indices: Vec<usize>, all_geoms: &[MultiPolygon]) -> Self {
        let mut flat_rings: Vec<Vec<(K, (f64, f64))>> = Vec::new();
        let mut feature_polys = Vec::with_capacity(feature_indices.len());
        let mut raw_polys = 0usize;
        let mut raw_vertices = 0usize;

        for &fi in &feature_indices {
            let mp = &all_geoms[fi];
            raw_polys += mp.len();
            let mut f_polys = Vec::with_capacity(mp.len());
            for poly in mp {
                let mut p_rings = Vec::with_capacity(poly.len());
                for ring in poly {
                    raw_vertices += ring.len();
                    let mut pts = ring.clone();
                    if pts.len() > 1 && pts.first() == pts.last() {
                        pts.pop();
                    }
                    let rid = flat_rings.len();
                    flat_rings.push(pts.into_iter().map(|p| (key_of(p), p)).collect());
                    p_rings.push(rid);
                }
                f_polys.push(p_rings);
            }
            feature_polys.push(f_polys);
        }

        // Map each undirected edge (min_k, max_k) -> sorted list of ring IDs using it
        let mut edges: FxHashMap<(K, K), Vec<u32>> = FxHashMap::default();
        for (rid, r) in flat_rings.iter().enumerate() {
            let n = r.len();
            if n < 3 {
                continue;
            }
            for i in 0..n {
                let (a, b) = (r[i].0, r[(i + 1) % n].0);
                let ek = if a <= b { (a, b) } else { (b, a) };
                let e = edges.entry(ek).or_default();
                if e.last() != Some(&(rid as u32)) {
                    e.push(rid as u32);
                }
            }
        }

        let mut open_map: FxHashMap<Vec<K>, usize> = FxHashMap::default();
        let mut closed_map: FxHashMap<Vec<K>, usize> = FxHashMap::default();
        let mut open_chains: Vec<Vec<(f64, f64)>> = Vec::new();
        let mut closed_chains: Vec<Vec<(f64, f64)>> = Vec::new();
        let mut ring_topos: Vec<RingTopo> = Vec::with_capacity(flat_rings.len());

        for r in &flat_rings {
            let n = r.len();
            if n < 3 {
                ring_topos.push(RingTopo::Empty);
                continue;
            }
            let raw_coords: Vec<(f64, f64)> = r.iter().map(|x| x.1).collect();
            let extent_m = ring_extent_m(&raw_coords);

            let sig = |i: usize| -> &[u32] {
                let (a, b) = (r[i].0, r[(i + 1) % n].0);
                let ek = if a <= b { (a, b) } else { (b, a) };
                &edges[&ek]
            };
            let breaks: Vec<usize> = (0..n).filter(|&i| sig((i + n - 1) % n) != sig(i)).collect();

            if breaks.is_empty() {
                let m = (0..n).min_by_key(|&i| r[i].0).unwrap_or(0);
                let fwd_k: Vec<K> = (0..n).map(|k| r[(m + k) % n].0).collect();
                let bwd_k: Vec<K> = (0..n).map(|k| r[(m + n - k) % n].0).collect();
                let is_fwd = fwd_k <= bwd_k;
                let (canon_k, reversed) = if is_fwd {
                    (fwd_k, false)
                } else {
                    (bwd_k, true)
                };
                let chain_id = *closed_map.entry(canon_k).or_insert_with(|| {
                    let id = closed_chains.len();
                    let pts: Vec<(f64, f64)> = if is_fwd {
                        (0..n).map(|k| r[(m + k) % n].1).collect()
                    } else {
                        (0..n).map(|k| r[(m + n - k) % n].1).collect()
                    };
                    closed_chains.push(pts);
                    id
                });
                ring_topos.push(RingTopo::Closed {
                    chain_id,
                    reversed,
                    extent_m,
                });
            } else {
                let mut pieces = Vec::with_capacity(breaks.len());
                for j in 0..breaks.len() {
                    let (s, e) = (breaks[j], breaks[(j + 1) % breaks.len()]);
                    let len = (e + n - s) % n;
                    let len = if len == 0 { n } else { len };
                    let fwd_k: Vec<K> = (0..=len).map(|k| r[(s + k) % n].0).collect();
                    let bwd_k: Vec<K> = fwd_k.iter().rev().copied().collect();
                    let is_fwd = fwd_k <= bwd_k;
                    let (canon_k, reversed) = if is_fwd {
                        (fwd_k, false)
                    } else {
                        (bwd_k, true)
                    };
                    let chain_id = *open_map.entry(canon_k).or_insert_with(|| {
                        let id = open_chains.len();
                        let mut pts: Vec<(f64, f64)> =
                            (0..=len).map(|k| r[(s + k) % n].1).collect();
                        if !is_fwd {
                            pts.reverse();
                        }
                        open_chains.push(pts);
                        id
                    });
                    pieces.push((chain_id, reversed));
                }
                ring_topos.push(RingTopo::Open { pieces, extent_m });
            }
        }

        Self {
            level,
            feature_indices,
            feature_polys,
            ring_topos,
            open_chains,
            closed_chains,
            raw_polys,
            raw_vertices,
        }
    }

    /// Run shared-border topology-preserving simplification at `(tol_m, quant_scale, min_extent_m)`.
    /// Returns per-feature `(MultiPolygon_f64, Vec<Vec<Vec<Pt>>>_quantized)`.
    pub(crate) fn simplify(
        &self,
        tol_m: f64,
        quant_scale: f64,
        min_extent_m: f64,
    ) -> Vec<SimplifiedFeature> {
        let simp_open: Vec<Vec<(f64, f64)>> = self
            .open_chains
            .par_iter()
            .map(|c| simplify_open(c, tol_m))
            .collect();
        let simp_closed: Vec<Vec<(f64, f64)>> = self
            .closed_chains
            .par_iter()
            .map(|c| simplify_closed(c, tol_m))
            .collect();

        let build_ring_pts = |topo: &RingTopo, override_tol: Option<f64>| -> Vec<(f64, f64)> {
            match topo {
                RingTopo::Empty => Vec::new(),
                RingTopo::Closed {
                    chain_id, reversed, ..
                } => {
                    let mut pts = match override_tol {
                        None => simp_closed[*chain_id].clone(),
                        Some(t) => simplify_closed(&self.closed_chains[*chain_id], t),
                    };
                    if *reversed {
                        pts.reverse();
                    }
                    pts
                }
                RingTopo::Open { pieces, .. } => {
                    let mut acc = Vec::new();
                    for &(cid, reversed) in pieces {
                        let mut seg = match override_tol {
                            None => simp_open[cid].clone(),
                            Some(t) => simplify_open(&self.open_chains[cid], t),
                        };
                        if reversed {
                            seg.reverse();
                        }
                        seg.pop(); // endpoint is start of next piece
                        acc.extend(seg);
                    }
                    acc
                }
            }
        };

        let ring_results: Vec<(Ring, Vec<Pt>, f64)> = self
            .ring_topos
            .par_iter()
            .map(|topo| {
                let extent = match topo {
                    RingTopo::Empty => 0.0,
                    RingTopo::Closed { extent_m, .. } | RingTopo::Open { extent_m, .. } => {
                        *extent_m
                    }
                };
                if extent == 0.0 {
                    return (Vec::new(), Vec::new(), 0.0);
                }
                let (mut f_ring, mut q_ring) =
                    finish_ring(&build_ring_pts(topo, None), quant_scale);
                // Preserve elongated rings whose extent >= 3 * tol_m (matching mgc-build)
                if q_ring.is_empty() && tol_m > 0.0 && extent >= 3.0 * tol_m {
                    for retry_t in [tol_m * 0.25, 0.0] {
                        let (fr, qr) =
                            finish_ring(&build_ring_pts(topo, Some(retry_t)), quant_scale);
                        if !qr.is_empty() {
                            f_ring = fr;
                            q_ring = qr;
                            break;
                        }
                    }
                }
                (f_ring, q_ring, extent)
            })
            .collect();

        let mut out = Vec::with_capacity(self.feature_indices.len());
        for (fi_local, &feat_idx) in self.feature_indices.iter().enumerate() {
            let polys_def = &self.feature_polys[fi_local];
            let mut mp_f: MultiPolygon = Vec::new();
            let mut mp_q: Vec<Vec<Vec<Pt>>> = Vec::new();

            for (pi, ring_ids) in polys_def.iter().enumerate() {
                let Some(&outer_rid) = ring_ids.first() else {
                    continue;
                };
                let (ref outer_f, ref outer_q, outer_extent) = ring_results[outer_rid];
                // Always allow pruning secondary small islets below `min_extent_m`, but never prune the primary (largest) polygon if it survived
                if pi > 0 && min_extent_m > 0.0 && outer_extent < min_extent_m {
                    continue;
                }
                if outer_q.is_empty() {
                    continue;
                }
                let mut pf: PolygonRings = vec![outer_f.clone()];
                let mut pq: Vec<Vec<Pt>> = vec![outer_q.clone()];
                for &hole_rid in &ring_ids[1..] {
                    let (ref hf, ref hq, h_extent) = ring_results[hole_rid];
                    if min_extent_m > 0.0 && h_extent < min_extent_m {
                        continue;
                    }
                    if !hq.is_empty() {
                        pf.push(hf.clone());
                        pq.push(hq.clone());
                    }
                }
                mp_f.push(pf);
                mp_q.push(pq);
            }

            out.push((feat_idx, mp_f, mp_q));
        }

        out
    }
}

// ---------- Size measurement (GeoJSON, gzip, and mgc.bin polygon encoding) ----------

pub(crate) fn zigzag(v: i32) -> u32 {
    ((v << 1) ^ (v >> 31)) as u32
}

pub(crate) fn put_varint(buf: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        buf.push((v as u8) | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}

/// Encode quantized polygons using the exact `mgc.bin` polygon format (`s_pidx` + `s_pdata`).
pub fn encode_mgc_polygons(all_q_polys: &[&Vec<Vec<Vec<Pt>>>]) -> Vec<u8> {
    let mut s_pidx = Vec::new();
    let mut s_pdata = Vec::new();

    for (muni_idx, mp) in all_q_polys.iter().enumerate() {
        for poly in *mp {
            let off = s_pdata.len() as u32;
            put_varint(&mut s_pdata, poly.len() as u32);
            let (mut min_lat, mut min_lon, mut max_lat, mut max_lon) =
                (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
            for ring in poly {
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
            s_pidx.extend_from_slice(&(muni_idx as u32).to_le_bytes());
            for v in [min_lat, min_lon, max_lat, max_lon] {
                s_pidx.extend_from_slice(&v.to_le_bytes());
            }
            s_pidx.extend_from_slice(&off.to_le_bytes());
        }
    }

    let mut out = Vec::with_capacity(s_pidx.len() + s_pdata.len());
    out.extend_from_slice(&s_pidx);
    out.extend_from_slice(&s_pdata);
    out
}

pub(crate) fn gzip_size(data: &[u8]) -> usize {
    let mut enc = GzEncoder::new(CountingWriter(0), Compression::default());
    let _ = enc.write_all(data);
    enc.finish().map(|w| w.0).unwrap_or(0)
}

struct CountingWriter(usize);
impl Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn write_coord_compact<W: Write>(w: &mut W, val: f64, decimals: u32) -> std::io::Result<()> {
    let factor = 10_i64.pow(decimals);
    let scaled = (val * factor as f64).round() as i64;
    if scaled == 0 {
        return w.write_all(b"0");
    }
    let neg = scaled < 0;
    let abs = scaled.unsigned_abs();
    let f_u = factor as u64;
    let int_part = abs / f_u;
    let mut frac = abs % f_u;
    if neg {
        w.write_all(b"-")?;
    }
    write!(w, "{int_part}")?;
    if frac > 0 {
        let d = decimals as usize;
        let mut buf = [b'0'; 8];
        for i in (0..d).rev() {
            buf[i] = b'0' + (frac % 10) as u8;
            frac /= 10;
        }
        let mut end = d;
        while end > 0 && buf[end - 1] == b'0' {
            end -= 1;
        }
        w.write_all(b".")?;
        w.write_all(&buf[..end])?;
    }
    Ok(())
}

pub(crate) fn write_geojson_geom<W: Write>(
    w: &mut W,
    mp: &MultiPolygon,
    decimals: u32,
) -> std::io::Result<()> {
    if mp.len() == 1 {
        w.write_all(b"{\"type\":\"Polygon\",\"coordinates\":")?;
        write_poly_rings(w, &mp[0], decimals)?;
        w.write_all(b"}")
    } else {
        w.write_all(b"{\"type\":\"MultiPolygon\",\"coordinates\":[")?;
        for (i, poly) in mp.iter().enumerate() {
            if i > 0 {
                w.write_all(b",")?;
            }
            write_poly_rings(w, poly, decimals)?;
        }
        w.write_all(b"]}")
    }
}

fn write_poly_rings<W: Write>(w: &mut W, rings: &[Ring], decimals: u32) -> std::io::Result<()> {
    w.write_all(b"[")?;
    for (ri, ring) in rings.iter().enumerate() {
        if ri > 0 {
            w.write_all(b",")?;
        }
        w.write_all(b"[")?;
        for (pi, &(lon, lat)) in ring.iter().enumerate() {
            if pi > 0 {
                w.write_all(b",")?;
            }
            w.write_all(b"[")?;
            write_coord_compact(w, lon, decimals)?;
            w.write_all(b",")?;
            write_coord_compact(w, lat, decimals)?;
            w.write_all(b"]")?;
        }
        w.write_all(b"]")?;
    }
    w.write_all(b"]")
}

pub(crate) fn decimals_for_quant(quant_scale: f64) -> u32 {
    if quant_scale <= 0.0 {
        7
    } else {
        (quant_scale.log10().ceil().max(1.0) as u32).min(7)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LevelTolerances {
    pub default_tol: f64,
    pub country: Option<f64>,
    pub prefecture: Option<f64>,
    pub municipality: Option<f64>,
}

impl LevelTolerances {
    pub fn uniform(tol: f64) -> Self {
        Self {
            default_tol: tol,
            country: None,
            prefecture: None,
            municipality: None,
        }
    }

    pub fn has_overrides(&self) -> bool {
        self.country.is_some() || self.prefecture.is_some() || self.municipality.is_some()
    }

    pub fn for_level(&self, level: &str) -> f64 {
        match level {
            "country" => self.country.unwrap_or(self.default_tol),
            "prefecture" => self.prefecture.unwrap_or(self.default_tol),
            "municipality" => self.municipality.unwrap_or(self.default_tol),
            _ => self.default_tol,
        }
    }

    pub fn label(&self) -> String {
        if !self.has_overrides() {
            format!("{:.0}", self.default_tol)
        } else {
            format!(
                "{:.0}/{:.0}/{:.0}",
                self.for_level("country"),
                self.for_level("prefecture"),
                self.for_level("municipality")
            )
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LevelSimStats {
    pub level: String,
    pub tol_m: f64,
    pub features: usize,
    pub zero_features: usize,
    pub raw_polys: usize,
    pub polys: usize,
    pub dropped_polys: usize,
    pub rings: usize,
    pub raw_vertices: usize,
    pub vertices: usize,
    pub reduction_pct: f64,
    pub geojson_bytes: usize,
    pub geojson_gz_bytes: usize,
    pub mgc_poly_bytes: usize,
    pub mgc_poly_gz_bytes: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct SimReport {
    pub label: String,
    pub tol_m: f64,
    pub quant_scale: f64,
    pub min_extent_m: f64,
    pub elapsed_ms: f64,
    pub by_level: Vec<LevelSimStats>,
    pub total: LevelSimStats,
}

pub(crate) fn measure_level_stats(
    topo: &LevelTopology,
    tol_m: f64,
    simplified: &[SimplifiedFeature],
    all_props: &[Value],
    quant_scale: f64,
) -> LevelSimStats {
    let decimals = decimals_for_quant(quant_scale);
    let mut gj_buf: Vec<u8> = Vec::with_capacity(64 * 1024);
    gj_buf.extend_from_slice(b"{\"type\":\"FeatureCollection\",\"features\":[\n");

    let mut zero_features = 0usize;
    let mut polys = 0usize;
    let mut rings = 0usize;
    let mut vertices = 0usize;
    let mut q_refs = Vec::with_capacity(simplified.len());

    let mut written = 0usize;
    for (feat_idx, mp_f, mp_q) in simplified {
        if mp_f.is_empty() {
            zero_features += 1;
            continue;
        }
        q_refs.push(mp_q);
        polys += mp_f.len();
        for p in mp_f {
            rings += p.len();
            for r in p {
                vertices += r.len();
            }
        }
        if written > 0 {
            gj_buf.extend_from_slice(b",\n");
        }
        gj_buf.extend_from_slice(b"{\"type\":\"Feature\",\"properties\":");
        let _ = serde_json::to_writer(&mut gj_buf, &all_props[*feat_idx]);
        gj_buf.extend_from_slice(b",\"geometry\":");
        let _ = write_geojson_geom(&mut gj_buf, mp_f, decimals);
        gj_buf.push(b'}');
        written += 1;
    }
    gj_buf.extend_from_slice(b"\n]}\n");

    let geojson_bytes = gj_buf.len();
    let geojson_gz_bytes = gzip_size(&gj_buf);

    let mgc_buf = encode_mgc_polygons(&q_refs);
    let mgc_poly_bytes = mgc_buf.len();
    let mgc_poly_gz_bytes = gzip_size(&mgc_buf);

    let reduction_pct = if topo.raw_vertices > 0 {
        (1.0 - vertices as f64 / topo.raw_vertices as f64) * 100.0
    } else {
        0.0
    };

    LevelSimStats {
        level: topo.level.clone(),
        tol_m,
        features: topo.feature_indices.len(),
        zero_features,
        raw_polys: topo.raw_polys,
        polys,
        dropped_polys: topo.raw_polys.saturating_sub(polys),
        rings,
        raw_vertices: topo.raw_vertices,
        vertices,
        reduction_pct,
        geojson_bytes,
        geojson_gz_bytes,
        mgc_poly_bytes,
        mgc_poly_gz_bytes,
    }
}

pub fn combine_total_stats(by_level: &[LevelSimStats]) -> LevelSimStats {
    let features = by_level.iter().map(|s| s.features).sum();
    let zero_features = by_level.iter().map(|s| s.zero_features).sum();
    let raw_polys = by_level.iter().map(|s| s.raw_polys).sum();
    let polys = by_level.iter().map(|s| s.polys).sum();
    let dropped_polys = by_level.iter().map(|s| s.dropped_polys).sum();
    let rings = by_level.iter().map(|s| s.rings).sum();
    let raw_vertices = by_level.iter().map(|s| s.raw_vertices).sum();
    let vertices = by_level.iter().map(|s| s.vertices).sum();
    let geojson_bytes = by_level.iter().map(|s| s.geojson_bytes).sum();
    let geojson_gz_bytes = by_level.iter().map(|s| s.geojson_gz_bytes).sum();
    let mgc_poly_bytes = by_level.iter().map(|s| s.mgc_poly_bytes).sum();
    let mgc_poly_gz_bytes = by_level.iter().map(|s| s.mgc_poly_gz_bytes).sum();
    let reduction_pct = if raw_vertices > 0 {
        (1.0 - vertices as f64 / raw_vertices as f64) * 100.0
    } else {
        0.0
    };
    LevelSimStats {
        level: "total".to_string(),
        tol_m: by_level.last().map(|s| s.tol_m).unwrap_or(0.0),
        features,
        zero_features,
        raw_polys,
        polys,
        dropped_polys,
        rings,
        raw_vertices,
        vertices,
        reduction_pct,
        geojson_bytes,
        geojson_gz_bytes,
        mgc_poly_bytes,
        mgc_poly_gz_bytes,
    }
}

// ---------- CLI `sim` command ----------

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

pub fn load_geojson_features(path: &Path) -> Result<(Vec<Value>, Vec<MultiPolygon>)> {
    let file = File::open(path).with_context(|| format!("Failed to open {}", path.display()))?;
    let reader = BufReader::with_capacity(4 * 1024 * 1024, file);
    let mut props = Vec::new();
    let mut geoms = Vec::new();

    for line_res in reader.lines() {
        let line = line_res?;
        let trimmed = line.trim();
        if !trimmed.starts_with("{\"type\":\"Feature\"") {
            continue;
        }
        let json_str = trimmed.strip_suffix(',').unwrap_or(trimmed);
        if let Ok(feat) = serde_json::from_str::<Value>(json_str) {
            let mp = parse_geom(&feat["geometry"]);
            if !mp.is_empty() {
                props.push(feat["properties"].clone());
                geoms.push(mp);
            }
        }
    }
    if props.is_empty() {
        let f2 = File::open(path)?;
        let v: Value = serde_json::from_reader(BufReader::new(f2))?;
        if let Some(arr) = v.get("features").and_then(Value::as_array) {
            for feat in arr {
                let mp = parse_geom(&feat["geometry"]);
                if !mp.is_empty() {
                    props.push(feat["properties"].clone());
                    geoms.push(mp);
                }
            }
        }
    }
    Ok((props, geoms))
}

pub fn build_level_topologies(
    props: &[Value],
    geoms: &[MultiPolygon],
    level_filter: Option<&str>,
) -> Vec<LevelTopology> {
    let mut by_level: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, p) in props.iter().enumerate() {
        let lvl = p["level"].as_str().unwrap_or("other").to_string();
        if let Some(f) = level_filter {
            if f != "all" && lvl != f {
                continue;
            }
        }
        by_level.entry(lvl).or_default().push(i);
    }

    let order = ["country", "prefecture", "municipality"];
    let mut ordered_keys: Vec<String> = Vec::new();
    for &k in &order {
        if by_level.contains_key(k) {
            ordered_keys.push(k.to_string());
        }
    }
    for k in by_level.keys() {
        if !ordered_keys.contains(k) {
            ordered_keys.push(k.clone());
        }
    }

    ordered_keys
        .into_iter()
        .map(|lvl| {
            let idxs = by_level.remove(&lvl).unwrap();
            LevelTopology::build(lvl, idxs, geoms)
        })
        .collect()
}

pub struct SimCliOptions {
    pub tolerances: Vec<f64>,
    pub per_level: Option<LevelTolerances>,
    pub quant_scale: f64,
    pub min_extent_m: f64,
    pub level_filter: String,
    pub by_level: bool,
    pub as_json: bool,
    pub export_path: Option<std::path::PathBuf>,
    pub export_tol: Option<f64>,
}

pub fn run_sim_cli(geojson_path: &Path, opts: &SimCliOptions) -> Result<()> {
    let t0 = Instant::now();
    eprintln!("Loading {} ...", geojson_path.display());
    let (props, geoms) = load_geojson_features(geojson_path)?;
    eprintln!(
        "Loaded {} features in {:.2}s. Building shared-border topology graph ...",
        props.len(),
        t0.elapsed().as_secs_f64()
    );

    let t_topo = Instant::now();
    let topos = build_level_topologies(&props, &geoms, Some(&opts.level_filter));
    eprintln!(
        "Built topology for {} level(s) in {:.2}s.\n",
        topos.len(),
        t_topo.elapsed().as_secs_f64()
    );

    let runs: Vec<LevelTolerances> = if let Some(pl) = opts.per_level {
        vec![pl]
    } else {
        opts.tolerances
            .iter()
            .copied()
            .map(LevelTolerances::uniform)
            .collect()
    };

    let mut reports = Vec::new();
    let mut exported_done = false;

    for run_tols in &runs {
        let t_run = Instant::now();
        let mut level_stats = Vec::new();
        let mut level_geoms = Vec::new();

        let should_export = opts.export_path.is_some()
            && (opts.per_level.is_some()
                || opts
                    .export_tol
                    .map(|et| (et - run_tols.default_tol).abs() < 1e-9)
                    .unwrap_or(false));

        for topo in &topos {
            let tol_m = run_tols.for_level(&topo.level);
            let simp = topo.simplify(tol_m, opts.quant_scale, opts.min_extent_m);
            let st = measure_level_stats(topo, tol_m, &simp, &props, opts.quant_scale);
            level_stats.push(st);
            if should_export {
                level_geoms.push(simp);
            }
        }

        if let Some(ref out_path) = opts.export_path {
            if !exported_done && !level_geoms.is_empty() {
                export_simplified_geojson(out_path, &level_geoms, &props, opts.quant_scale)?;
                exported_done = true;
            }
        }

        let total = combine_total_stats(&level_stats);
        reports.push(SimReport {
            label: run_tols.label(),
            tol_m: run_tols.default_tol,
            quant_scale: opts.quant_scale,
            min_extent_m: opts.min_extent_m,
            elapsed_ms: t_run.elapsed().as_secs_f64() * 1000.0,
            by_level: level_stats,
            total,
        });
    }

    // If export_tol wasn't in tolerances list, run it once specifically for export
    if let (Some(ref out_path), Some(et)) = (&opts.export_path, opts.export_tol) {
        if !exported_done {
            let mut level_geoms = Vec::new();
            for topo in &topos {
                level_geoms.push(topo.simplify(et, opts.quant_scale, opts.min_extent_m));
            }
            export_simplified_geojson(out_path, &level_geoms, &props, opts.quant_scale)?;
        }
    }

    if opts.as_json {
        println!("{}", serde_json::to_string_pretty(&reports)?);
        return Ok(());
    }

    let q_desc = if opts.quant_scale > 0.0 {
        format!(
            "1/{:.0} deg (≈{:.1}m)",
            opts.quant_scale,
            111_000.0 / opts.quant_scale
        )
    } else {
        "none (1e-7 deg raw)".to_string()
    };
    println!(
        "=== Polygon Simplification Simulation (quant={}, min_extent={}m, level={}) ===\n",
        q_desc, opts.min_extent_m, opts.level_filter
    );
    println!(
        "{:>11} {:>12} {:>7} {:>18} {:>11} {:>11} {:>11} {:>11} {:>5}",
        "TOL(m)",
        "POLYS(drop)",
        "RINGS",
        "VERTICES (RED%)",
        "GEOJSON",
        "GJ.GZ",
        "MGC-POLY",
        "MGC.GZ",
        "0FEAT"
    );
    println!("{}", "-".repeat(108));

    let show_by_level = opts.by_level || opts.per_level.is_some();
    for rep in &reports {
        let s = &rep.total;
        println!(
            "{:>11} {:>6}({:>4}) {:>7} {:>9} ({:>5.1}%) {:>11} {:>11} {:>11} {:>11} {:>5}",
            rep.label,
            s.polys,
            s.dropped_polys,
            s.rings,
            fmt_num(s.vertices),
            s.reduction_pct,
            fmt_bytes(s.geojson_bytes),
            fmt_bytes(s.geojson_gz_bytes),
            fmt_bytes(s.mgc_poly_bytes),
            fmt_bytes(s.mgc_poly_gz_bytes),
            s.zero_features
        );
        if show_by_level && rep.by_level.len() > 1 {
            for ls in &rep.by_level {
                let lbl = format!("{}({:.0}m)", ls.level, ls.tol_m);
                println!(
                    "  └─{:<15} {:>4}({:>3}) {:>5} {:>9} ({:>5.1}%) {:>11} {:>11} {:>11} {:>11} {:>5}",
                    lbl,
                    ls.polys,
                    ls.dropped_polys,
                    ls.rings,
                    fmt_num(ls.vertices),
                    ls.reduction_pct,
                    fmt_bytes(ls.geojson_bytes),
                    fmt_bytes(ls.geojson_gz_bytes),
                    fmt_bytes(ls.mgc_poly_bytes),
                    fmt_bytes(ls.mgc_poly_gz_bytes),
                    ls.zero_features
                );
            }
        }
    }
    println!();
    println!("Note: MGC-POLY = mgc.bin 互換形式のポリゴン本体（s_pidx + s_pdata: 量子化＋zigzag/varint差分符号化）。");
    println!("      実際の mgc.bin にはグリッド索引・境界リスト・文字列テーブル（日本全体で約 0.3〜0.6 MiB）が加わります。");
    Ok(())
}

fn export_simplified_geojson(
    out_path: &Path,
    level_geoms: &[Vec<SimplifiedFeature>],
    all_props: &[Value],
    quant_scale: f64,
) -> Result<()> {
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let decimals = decimals_for_quant(quant_scale);
    let file = File::create(out_path)?;
    let mut w = BufWriter::with_capacity(4 * 1024 * 1024, file);
    writeln!(w, "{{\"type\":\"FeatureCollection\",\"features\":[")?;
    let mut flat: Vec<(usize, &MultiPolygon)> = Vec::new();
    for lg in level_geoms {
        for (idx, mp, _) in lg {
            if !mp.is_empty() {
                flat.push((*idx, mp));
            }
        }
    }
    flat.sort_by_key(|(idx, _)| *idx);
    let n = flat.len();
    for (i, (idx, mp)) in flat.into_iter().enumerate() {
        write!(w, "{{\"type\":\"Feature\",\"properties\":")?;
        serde_json::to_writer(&mut w, &all_props[idx])?;
        write!(w, ",\"geometry\":")?;
        write_geojson_geom(&mut w, mp, decimals)?;
        if i + 1 < n {
            writeln!(w, "}},")?;
        } else {
            writeln!(w, "}}")?;
        }
    }
    writeln!(w, "]}}")?;
    w.flush()?;
    let sz = std::fs::metadata(out_path)?.len();
    eprintln!(
        "Exported simplified GeoJSON ({n} features, {}) -> {}",
        fmt_bytes(sz as usize),
        out_path.display()
    );
    Ok(())
}

pub(crate) fn fmt_num(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out.chars().rev().collect()
}

pub(crate) fn fmt_bytes(bytes: usize) -> String {
    let b = bytes as f64;
    if b >= 1024.0 * 1024.0 {
        format!("{:.2} MiB", b / (1024.0 * 1024.0))
    } else if b >= 1024.0 {
        format!("{:.1} KiB", b / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_border_remains_identical_after_simplification() {
        let mut shared = Vec::new();
        for i in 0..=10 {
            let lat = 35.0 + i as f64 * 0.001;
            let dx = if i == 6 {
                0.0024
            } else if i % 2 == 1 {
                0.0003
            } else {
                0.0
            };
            shared.push((139.010 + dx, lat));
        }
        let mut a = vec![(139.000, 35.0)];
        a.extend(shared.iter().copied());
        a.push((139.000, 35.010));
        a.push(a[0]);

        let mut b = vec![(139.020, 35.010)];
        b.extend(shared.iter().rev().copied());
        b.push((139.020, 35.0));
        b.push(b[0]);

        let geoms = vec![vec![vec![a]], vec![vec![b]]];
        let topo = LevelTopology::build("municipality".into(), vec![0, 1], &geoms);
        let res = topo.simplify(100.0, 10_000.0, 0.0);
        let on_border = |r: &[Pt]| -> Vec<Pt> {
            let mut v: Vec<Pt> = r
                .iter()
                .copied()
                .filter(|p| (1_390_095..=1_390_150).contains(&p.1))
                .collect();
            v.sort();
            v
        };
        assert_eq!(on_border(&res[0].2[0][0]), on_border(&res[1].2[0][0]));
        assert!(on_border(&res[0].2[0][0]).len() >= 3);
    }
}
