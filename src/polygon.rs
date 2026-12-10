use crate::pbf::WayMember;
use rustc_hash::FxHashMap;
use std::collections::HashMap;

/// A GeoJSON MultiPolygon: `Vec<Polygon>`, where each `Polygon` is `Vec<Ring>`,
/// `rings[0]` is the exterior (CCW) ring and `rings[1..]` are interior (CW) hole rings.
pub type Ring = Vec<(f64, f64)>;
pub type PolygonRings = Vec<Ring>;
pub type MultiPolygon = Vec<PolygonRings>;

#[derive(Debug, Default, Clone)]
pub struct AssemblyDiagnostics {
    pub missing_ways: usize,
    pub missing_nodes: usize,
    pub open_outer_chains: usize,
    pub open_inner_chains: usize,
    pub repaired_outer_rings: usize,
    pub repaired_inner_rings: usize,
    pub orphan_inner_rings: usize,
    pub outer_rings: usize,
    pub inner_rings: usize,
    pub total_vertices: usize,
}

#[derive(Debug, Clone)]
pub struct AssembledGeometry {
    pub polygons: MultiPolygon,
    pub diag: AssemblyDiagnostics,
}

#[derive(Debug, Clone, Copy)]
pub struct BBox {
    pub min_lon: f64,
    pub min_lat: f64,
    pub max_lon: f64,
    pub max_lat: f64,
}

impl BBox {
    pub fn from_ring(ring: &[(f64, f64)]) -> Self {
        let mut min_lon = f64::INFINITY;
        let mut min_lat = f64::INFINITY;
        let mut max_lon = f64::NEG_INFINITY;
        let mut max_lat = f64::NEG_INFINITY;
        for &(lon, lat) in ring {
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
        Self {
            min_lon,
            min_lat,
            max_lon,
            max_lat,
        }
    }

    pub fn contains_point(&self, pt: (f64, f64)) -> bool {
        pt.0 >= self.min_lon && pt.0 <= self.max_lon && pt.1 >= self.min_lat && pt.1 <= self.max_lat
    }

    pub fn contains_bbox(&self, other: &BBox, eps: f64) -> bool {
        other.min_lon >= self.min_lon - eps
            && other.max_lon <= self.max_lon + eps
            && other.min_lat >= self.min_lat - eps
            && other.max_lat <= self.max_lat + eps
    }
}

/// Assemble an OSM boundary/multipolygon relation into a GeoJSON MultiPolygon.
pub fn assemble_relation(
    way_members: &[WayMember],
    ways: &FxHashMap<i64, Vec<i64>>,
    nodes: &FxHashMap<i64, (f64, f64)>,
) -> AssembledGeometry {
    let mut diag = AssemblyDiagnostics::default();
    let mut outer_segs: Vec<Vec<i64>> = Vec::new();
    let mut inner_segs: Vec<Vec<i64>> = Vec::new();

    for m in way_members {
        let target = match m.role.as_str() {
            "outer" | "" => &mut outer_segs,
            "inner" => &mut inner_segs,
            _ => continue,
        };
        let Some(refs) = ways.get(&m.way_id) else {
            diag.missing_ways += 1;
            continue;
        };
        let mut cleaned = Vec::with_capacity(refs.len());
        for &nid in refs {
            if cleaned.last().copied() != Some(nid) {
                cleaned.push(nid);
            }
        }
        if cleaned.len() >= 2 {
            target.push(cleaned);
        }
    }

    let (outer_id_rings, open_outer_chains) = stitch_rings_detail(&outer_segs);
    let (inner_id_rings, open_inner_chains) = stitch_rings_detail(&inner_segs);
    diag.open_outer_chains = open_outer_chains.len();
    diag.open_inner_chains = open_inner_chains.len();

    let mut outer_rings: Vec<(Ring, BBox, f64)> = Vec::new();
    for id_ring in outer_id_rings {
        if let Some(mut ring) = resolve_ring(&id_ring, nodes, &mut diag.missing_nodes) {
            let area = signed_area(&ring);
            if area.abs() == 0.0 {
                continue;
            }
            // RFC 7946: exterior rings are CCW (signed_area > 0)
            if area < 0.0 {
                ring.reverse();
            }
            let bbox = BBox::from_ring(&ring);
            outer_rings.push((ring, bbox, area.abs()));
        }
    }

    // Repair clipped/open outer chains by bridging nearest endpoints (handles Geofabrik extract border clips)
    if !open_outer_chains.is_empty() {
        for mut ring in bridge_open_chains(&open_outer_chains, nodes, &mut diag.missing_nodes) {
            let area = signed_area(&ring);
            if area.abs() == 0.0 {
                continue;
            }
            if area < 0.0 {
                ring.reverse();
            }
            let bbox = BBox::from_ring(&ring);
            outer_rings.push((ring, bbox, area.abs()));
            diag.repaired_outer_rings += 1;
        }
    }

    let mut inner_rings: Vec<(Ring, BBox, f64)> = Vec::new();
    for id_ring in inner_id_rings {
        if let Some(mut ring) = resolve_ring(&id_ring, nodes, &mut diag.missing_nodes) {
            let area = signed_area(&ring);
            if area.abs() == 0.0 {
                continue;
            }
            // RFC 7946: interior hole rings are CW (signed_area < 0)
            if area > 0.0 {
                ring.reverse();
            }
            let bbox = BBox::from_ring(&ring);
            inner_rings.push((ring, bbox, area.abs()));
        }
    }

    if !open_inner_chains.is_empty() {
        for mut ring in bridge_open_chains(&open_inner_chains, nodes, &mut diag.missing_nodes) {
            let area = signed_area(&ring);
            if area.abs() == 0.0 {
                continue;
            }
            if area > 0.0 {
                ring.reverse();
            }
            let bbox = BBox::from_ring(&ring);
            inner_rings.push((ring, bbox, area.abs()));
            diag.repaired_inner_rings += 1;
        }
    }

    // Sort outer rings by area ascending so each inner ring matches the smallest enclosing outer ring
    outer_rings.sort_by(|a, b| a.2.total_cmp(&b.2));

    let mut polygons: MultiPolygon = outer_rings
        .iter()
        .map(|(r, _, _)| vec![r.clone()])
        .collect();

    for (inner_ring, inner_bbox, inner_area) in inner_rings {
        let test_pt = representative_point_ring(&inner_ring).unwrap_or(inner_ring[0]);
        let mut matched = false;
        for (idx, (outer_ring, outer_bbox, outer_area)) in outer_rings.iter().enumerate() {
            if *outer_area <= inner_area {
                continue;
            }
            if !outer_bbox.contains_bbox(&inner_bbox, 1e-9) {
                continue;
            }
            if point_in_ring(test_pt, outer_ring) {
                polygons[idx].push(inner_ring);
                matched = true;
                break;
            }
        }
        if !matched {
            diag.orphan_inner_rings += 1;
        }
    }

    // Sort polygons largest-first for deterministic, clean output (mainland first, islands after)
    polygons.sort_by(|a, b| {
        signed_area(&b[0])
            .abs()
            .total_cmp(&signed_area(&a[0]).abs())
    });

    diag.outer_rings = polygons.len();
    diag.inner_rings = polygons.iter().map(|p| p.len().saturating_sub(1)).sum();
    diag.total_vertices = polygons
        .iter()
        .flat_map(|p| p.iter())
        .map(|r| r.len())
        .sum();

    AssembledGeometry { polygons, diag }
}

/// Stitch unordered way node-ID segments into closed rings.
/// Returns `(closed_rings, open_chain_count)`.
#[allow(dead_code)]
pub fn stitch_rings(segments: &[Vec<i64>]) -> (Vec<Vec<i64>>, usize) {
    let (closed, open) = stitch_rings_detail(segments);
    (closed, open.len())
}

/// Stitch unordered way node-ID segments into closed rings and remaining open chains.
pub fn stitch_rings_detail(segments: &[Vec<i64>]) -> (Vec<Vec<i64>>, Vec<Vec<i64>>) {
    let mut closed_rings = Vec::new();
    let mut open_segs: Vec<&[i64]> = Vec::new();

    for seg in segments {
        if seg.len() < 2 {
            continue;
        }
        if seg.first() == seg.last() {
            if seg.len() >= 4 {
                closed_rings.push(seg.clone());
            }
        } else {
            open_segs.push(seg.as_slice());
        }
    }

    if open_segs.is_empty() {
        return (closed_rings, Vec::new());
    }

    // Map endpoint node_id -> list of segment indices touching that endpoint
    let mut adj: HashMap<i64, Vec<usize>> = HashMap::new();
    for (i, seg) in open_segs.iter().enumerate() {
        adj.entry(*seg.first().unwrap()).or_default().push(i);
        adj.entry(*seg.last().unwrap()).or_default().push(i);
    }

    let mut used = vec![false; open_segs.len()];
    let mut open_chains = Vec::new();

    for start_idx in 0..open_segs.len() {
        if used[start_idx] {
            continue;
        }
        used[start_idx] = true;
        let mut chain: Vec<i64> = open_segs[start_idx].to_vec();

        // Extend forward from tail
        loop {
            let head = *chain.first().unwrap();
            let tail = *chain.last().unwrap();
            if head == tail {
                break;
            }
            let Some(candidates) = adj.get(&tail) else {
                break;
            };
            let mut chosen: Option<(usize, bool)> = None;
            for &cand in candidates {
                if used[cand] {
                    continue;
                }
                let s = open_segs[cand];
                let (other_end, reversed) = if s[0] == tail {
                    (*s.last().unwrap(), false)
                } else {
                    (s[0], true)
                };
                if other_end == head {
                    chosen = Some((cand, reversed));
                    break;
                }
                if chosen.is_none() {
                    chosen = Some((cand, reversed));
                }
            }
            let Some((next_idx, reversed)) = chosen else {
                break;
            };
            used[next_idx] = true;
            let s = open_segs[next_idx];
            if !reversed {
                chain.extend_from_slice(&s[1..]);
            } else {
                chain.extend(s[..s.len() - 1].iter().rev().copied());
            }
        }

        // If still open, try extending backward from head as well
        if chain.first() != chain.last() {
            chain.reverse();
            loop {
                let head = *chain.first().unwrap();
                let tail = *chain.last().unwrap();
                if head == tail {
                    break;
                }
                let Some(candidates) = adj.get(&tail) else {
                    break;
                };
                let mut chosen: Option<(usize, bool)> = None;
                for &cand in candidates {
                    if used[cand] {
                        continue;
                    }
                    let s = open_segs[cand];
                    let (other_end, reversed) = if s[0] == tail {
                        (*s.last().unwrap(), false)
                    } else {
                        (s[0], true)
                    };
                    if other_end == head {
                        chosen = Some((cand, reversed));
                        break;
                    }
                    if chosen.is_none() {
                        chosen = Some((cand, reversed));
                    }
                }
                let Some((next_idx, reversed)) = chosen else {
                    break;
                };
                used[next_idx] = true;
                let s = open_segs[next_idx];
                if !reversed {
                    chain.extend_from_slice(&s[1..]);
                } else {
                    chain.extend(s[..s.len() - 1].iter().rev().copied());
                }
            }
        }

        if chain.first() == chain.last() && chain.len() >= 4 {
            closed_rings.push(chain);
        } else if chain.len() >= 2 {
            open_chains.push(chain);
        }
    }

    (closed_rings, open_chains)
}

fn sq_dist(a: (f64, f64), b: (f64, f64)) -> f64 {
    let dx = a.0 - b.0;
    let dy = a.1 - b.1;
    dx * dx + dy * dy
}

/// Greedily connect open coordinate chains by closest endpoint distance and close them into rings.
fn bridge_open_chains(
    open_id_chains: &[Vec<i64>],
    nodes: &FxHashMap<i64, (f64, f64)>,
    missing_nodes: &mut usize,
) -> Vec<Ring> {
    let mut pool: Vec<Vec<(f64, f64)>> = Vec::new();
    for ids in open_id_chains {
        let mut pts = Vec::with_capacity(ids.len());
        for &nid in ids {
            match nodes.get(&nid) {
                Some(&c) => {
                    if pts.last().copied() != Some(c) {
                        pts.push(c);
                    }
                }
                None => *missing_nodes += 1,
            }
        }
        if pts.len() >= 2 {
            pool.push(pts);
        }
    }
    // Sort longest chains last so pop() starts from the largest fragment
    pool.sort_by_key(|c| c.len());

    let mut repaired = Vec::new();
    while let Some(mut cur) = pool.pop() {
        loop {
            let head = cur[0];
            let tail = *cur.last().unwrap();
            let d_close = sq_dist(tail, head);

            let mut best: Option<(usize, bool, f64)> = None;
            for (i, cand) in pool.iter().enumerate() {
                let c_head = cand[0];
                let c_tail = *cand.last().unwrap();
                let d_fwd = sq_dist(tail, c_head);
                if best.map(|b| d_fwd < b.2).unwrap_or(true) {
                    best = Some((i, false, d_fwd));
                }
                let d_rev = sq_dist(tail, c_tail);
                if best.map(|b| d_rev < b.2).unwrap_or(true) {
                    best = Some((i, true, d_rev));
                }
            }

            if let Some((idx, rev, d_best)) = best {
                if cur.len() < 3 || d_best < d_close {
                    let mut next = pool.remove(idx);
                    if rev {
                        next.reverse();
                    }
                    if cur.last().copied() == next.first().copied() {
                        cur.extend_from_slice(&next[1..]);
                    } else {
                        cur.extend(next);
                    }
                    continue;
                }
            }

            // Close ring back to head
            if cur.first() != cur.last() {
                cur.push(head);
            }
            if cur.len() >= 4 {
                repaired.push(cur);
            }
            break;
        }
    }
    repaired
}

fn resolve_ring(
    node_ids: &[i64],
    nodes: &FxHashMap<i64, (f64, f64)>,
    missing_nodes: &mut usize,
) -> Option<Ring> {
    let mut ring = Vec::with_capacity(node_ids.len());
    for &nid in node_ids {
        match nodes.get(&nid) {
            Some(&coord) => {
                if ring.last().copied() != Some(coord) {
                    ring.push(coord);
                }
            }
            None => {
                *missing_nodes += 1;
                return None;
            }
        }
    }
    if ring.len() < 4 || ring.first() != ring.last() {
        return None;
    }
    Some(ring)
}

/// Signed area in planar degree^2 (positive = CCW, negative = CW).
pub fn signed_area(ring: &[(f64, f64)]) -> f64 {
    if ring.len() < 4 {
        return 0.0;
    }
    let mut sum = 0.0;
    for w in ring.windows(2) {
        sum += w[0].0 * w[1].1 - w[1].0 * w[0].1;
    }
    0.5 * sum
}

/// Ray-casting point-in-ring test.
pub fn point_in_ring(pt: (f64, f64), ring: &[(f64, f64)]) -> bool {
    let (px, py) = pt;
    let mut inside = false;
    for w in ring.windows(2) {
        let (x1, y1) = w[0];
        let (x2, y2) = w[1];
        if (y1 > py) != (y2 > py) {
            let x_intersect = x1 + (py - y1) * (x2 - x1) / (y2 - y1);
            if px < x_intersect {
                inside = !inside;
            }
        }
    }
    inside
}

/// Point-in-polygon (outer ring minus holes).
pub fn point_in_polygon(pt: (f64, f64), poly: &[Ring]) -> bool {
    let Some(outer) = poly.first() else {
        return false;
    };
    if !point_in_ring(pt, outer) {
        return false;
    }
    for hole in &poly[1..] {
        if point_in_ring(pt, hole) {
            return false;
        }
    }
    true
}

/// Point-in-MultiPolygon test.
pub fn point_in_multipolygon(pt: (f64, f64), mp: &[PolygonRings]) -> bool {
    mp.iter().any(|poly| point_in_polygon(pt, poly))
}

/// Find a point guaranteed to be strictly inside a simple closed ring using horizontal scanlines.
pub fn representative_point_ring(ring: &[(f64, f64)]) -> Option<(f64, f64)> {
    let bbox = BBox::from_ring(ring);
    if !(bbox.max_lat > bbox.min_lat && bbox.max_lon > bbox.min_lon) {
        return None;
    }
    // Try midpoint Y first, then several fractions in case a horizontal edge aligns with midpoint
    for frac in [0.5, 0.37, 0.63, 0.25, 0.75, 0.13, 0.87] {
        let y = bbox.min_lat + (bbox.max_lat - bbox.min_lat) * frac;
        let mut xs = Vec::new();
        for w in ring.windows(2) {
            let (x1, y1) = w[0];
            let (x2, y2) = w[1];
            if (y1 > y) != (y2 > y) {
                let x = x1 + (y - y1) * (x2 - x1) / (y2 - y1);
                xs.push(x);
            }
        }
        xs.sort_by(|a, b| a.total_cmp(b));
        // Pick midpoint of the widest inside interval (pairs 0..1, 2..3, ...)
        let mut best: Option<(f64, f64)> = None;
        let mut best_w = 0.0;
        let mut i = 0;
        while i + 1 < xs.len() {
            let w = xs[i + 1] - xs[i];
            if w > best_w {
                best_w = w;
                best = Some((0.5 * (xs[i] + xs[i + 1]), y));
            }
            i += 2;
        }
        if let Some(pt) = best {
            if point_in_ring(pt, ring) {
                return Some(pt);
            }
        }
    }
    None
}

/// Representative point strictly inside the largest polygon of a MultiPolygon (accounting for holes).
pub fn representative_point_multipolygon(mp: &[PolygonRings]) -> Option<(f64, f64)> {
    let poly = mp.first()?;
    let outer = poly.first()?;
    if poly.len() == 1 {
        return representative_point_ring(outer);
    }
    // Account for holes via scanline across outer + all hole edges
    let bbox = BBox::from_ring(outer);
    for frac in [0.5, 0.37, 0.63, 0.25, 0.75, 0.13, 0.87] {
        let y = bbox.min_lat + (bbox.max_lat - bbox.min_lat) * frac;
        let mut xs = Vec::new();
        for ring in poly {
            for w in ring.windows(2) {
                let (x1, y1) = w[0];
                let (x2, y2) = w[1];
                if (y1 > y) != (y2 > y) {
                    let x = x1 + (y - y1) * (x2 - x1) / (y2 - y1);
                    xs.push(x);
                }
            }
        }
        xs.sort_by(|a, b| a.total_cmp(b));
        let mut best: Option<(f64, f64)> = None;
        let mut best_w = 0.0;
        let mut i = 0;
        while i + 1 < xs.len() {
            let mid = (0.5 * (xs[i] + xs[i + 1]), y);
            let w = xs[i + 1] - xs[i];
            if w > best_w && point_in_polygon(mid, poly) {
                best_w = w;
                best = Some(mid);
            }
            i += 2;
        }
        if best.is_some() {
            return best;
        }
    }
    representative_point_ring(outer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stitches_reversed_and_unordered_ways() {
        let segs = vec![
            vec![1, 2, 3],
            vec![5, 4, 3], // reversed
            vec![5, 6, 1],
        ];
        let (rings, open) = stitch_rings(&segs);
        assert_eq!(open, 0);
        assert_eq!(rings.len(), 1);
        assert_eq!(rings[0], vec![1, 2, 3, 4, 5, 6, 1]);
    }

    #[test]
    fn assigns_hole_to_smallest_enclosing_outer() {
        let mut nodes = FxHashMap::default();
        // Big outer square (0..10)
        nodes.insert(1, (0.0, 0.0));
        nodes.insert(2, (10.0, 0.0));
        nodes.insert(3, (10.0, 10.0));
        nodes.insert(4, (0.0, 10.0));
        // Hole inside big square (2..8)
        nodes.insert(5, (2.0, 2.0));
        nodes.insert(6, (8.0, 2.0));
        nodes.insert(7, (8.0, 8.0));
        nodes.insert(8, (2.0, 8.0));
        // Island outer inside hole (4..6)
        nodes.insert(9, (4.0, 4.0));
        nodes.insert(10, (6.0, 4.0));
        nodes.insert(11, (6.0, 6.0));
        nodes.insert(12, (4.0, 6.0));

        let mut ways = FxHashMap::default();
        ways.insert(100, vec![1, 2, 3, 4, 1]);
        ways.insert(101, vec![5, 6, 7, 8, 5]);
        ways.insert(102, vec![9, 10, 11, 12, 9]);

        let members = vec![
            WayMember {
                way_id: 100,
                role: "outer".into(),
            },
            WayMember {
                way_id: 101,
                role: "inner".into(),
            },
            WayMember {
                way_id: 102,
                role: "outer".into(),
            },
        ];

        let res = assemble_relation(&members, &ways, &nodes);
        assert_eq!(res.diag.orphan_inner_rings, 0);
        assert_eq!(res.polygons.len(), 2);
        // Largest outer has 1 hole; island outer has 0 holes
        assert_eq!(res.polygons[0].len(), 2);
        assert_eq!(res.polygons[1].len(), 1);
        assert!(signed_area(&res.polygons[0][0]) > 0.0); // CCW
        assert!(signed_area(&res.polygons[0][1]) < 0.0); // CW
    }
}
