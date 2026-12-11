use anyhow::Result;
use osmpbf::{BlobDecode, BlobReader, RelMemberType};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::HashMap;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct WayMember {
    pub way_id: i64,
    pub role: String,
}

#[derive(Debug, Clone)]
pub struct AdminRelation {
    pub id: i64,
    pub admin_level: String,
    pub tags: HashMap<String, String>,
    pub way_members: Vec<WayMember>,
    pub subarea_ids: Vec<i64>,
}

pub struct Pass1Result {
    pub relations: Vec<AdminRelation>,
    pub way_blob_indices: FxHashSet<usize>,
    pub node_blob_indices: FxHashSet<usize>,
}

/// Pass 1: Scan all PBF blobs in parallel, extracting all `boundary=administrative` relations
/// and recording which blob indices contain ways or nodes so Passes 2 and 3 skip irrelevant blobs.
pub fn scan_admin_relations(pbf_path: &Path) -> Result<Pass1Result> {
    let reader = BlobReader::from_path(pbf_path)?;

    let chunks: Vec<(usize, bool, bool, Vec<AdminRelation>)> = reader
        .enumerate()
        .par_bridge()
        .filter_map(|(idx, blob_res)| {
            let blob = blob_res.ok()?;
            let BlobDecode::OsmData(block) = blob.decode().ok()? else {
                return None;
            };
            let mut has_nodes = false;
            let mut has_ways = false;
            let mut rels = Vec::new();

            for group in block.groups() {
                if !has_nodes
                    && (group.dense_nodes().next().is_some() || group.nodes().next().is_some())
                {
                    has_nodes = true;
                }
                if !has_ways && group.ways().next().is_some() {
                    has_ways = true;
                }
                for rel in group.relations() {
                    let mut is_admin = false;
                    let mut admin_level = None;
                    for (k, v) in rel.tags() {
                        if k == "boundary" && v == "administrative" {
                            is_admin = true;
                        } else if k == "admin_level" {
                            admin_level = Some(v.to_string());
                        }
                    }
                    if is_admin {
                        let tags: HashMap<String, String> = rel
                            .tags()
                            .map(|(k, v)| (k.to_string(), v.to_string()))
                            .collect();
                        let mut way_members = Vec::new();
                        let mut subarea_ids = Vec::new();
                        for m in rel.members() {
                            match m.member_type {
                                RelMemberType::Way => {
                                    let role = m.role().unwrap_or("").to_string();
                                    way_members.push(WayMember {
                                        way_id: m.member_id,
                                        role,
                                    });
                                }
                                RelMemberType::Relation if m.role().ok() == Some("subarea") => {
                                    subarea_ids.push(m.member_id);
                                }
                                _ => {}
                            }
                        }
                        rels.push(AdminRelation {
                            id: rel.id(),
                            admin_level: admin_level.unwrap_or_default(),
                            tags,
                            way_members,
                            subarea_ids,
                        });
                    }
                }
            }

            Some((idx, has_nodes, has_ways, rels))
        })
        .collect();

    let mut relations = Vec::new();
    let mut way_blob_indices = FxHashSet::default();
    let mut node_blob_indices = FxHashSet::default();

    for (idx, has_nodes, has_ways, mut rels) in chunks {
        if has_nodes {
            node_blob_indices.insert(idx);
        }
        if has_ways {
            way_blob_indices.insert(idx);
        }
        relations.append(&mut rels);
    }

    Ok(Pass1Result {
        relations,
        way_blob_indices,
        node_blob_indices,
    })
}

pub struct CollectedWays {
    pub ways: FxHashMap<i64, Vec<i64>>,
    pub maritime_ways: FxHashSet<i64>,
    pub disputed_ways: FxHashSet<i64>,
}

struct WayRecord {
    id: i64,
    refs: Vec<i64>,
    is_maritime: bool,
    is_disputed: bool,
}

/// Pass 2: Decode only way-bearing blobs in parallel and collect node-ID sequences + maritime/disputed flags for needed ways.
pub fn collect_ways(
    pbf_path: &Path,
    way_blob_indices: &FxHashSet<usize>,
    needed_way_ids: &FxHashSet<i64>,
) -> Result<CollectedWays> {
    let reader = BlobReader::from_path(pbf_path)?;

    let chunks: Vec<Vec<WayRecord>> = reader
        .enumerate()
        .filter(|(idx, _)| way_blob_indices.contains(idx))
        .par_bridge()
        .filter_map(|(_, blob_res)| {
            let blob = blob_res.ok()?;
            let BlobDecode::OsmData(block) = blob.decode().ok()? else {
                return None;
            };
            let mut found = Vec::new();
            for group in block.groups() {
                for way in group.ways() {
                    let wid = way.id();
                    if needed_way_ids.contains(&wid) {
                        let refs: Vec<i64> = way.refs().collect();
                        let mut is_maritime = false;
                        let mut is_disputed = false;
                        for (k, v) in way.tags() {
                            if (k == "maritime" && v == "yes")
                                || (k == "border_type"
                                    && matches!(v, "territorial" | "baseline" | "maritime"))
                            {
                                is_maritime = true;
                            } else if (k == "disputed" && v == "yes")
                                || (k == "border_type" && v == "disputed")
                                || k == "disputed_by"
                            {
                                is_disputed = true;
                            }
                        }
                        found.push(WayRecord {
                            id: wid,
                            refs,
                            is_maritime,
                            is_disputed,
                        });
                    }
                }
            }
            if found.is_empty() {
                None
            } else {
                Some(found)
            }
        })
        .collect();

    let mut ways = FxHashMap::with_capacity_and_hasher(needed_way_ids.len(), Default::default());
    let mut maritime_ways = FxHashSet::default();
    let mut disputed_ways = FxHashSet::default();
    for chunk in chunks {
        for rec in chunk {
            ways.insert(rec.id, rec.refs);
            if rec.is_maritime {
                maritime_ways.insert(rec.id);
            }
            if rec.is_disputed {
                disputed_ways.insert(rec.id);
            }
        }
    }
    Ok(CollectedWays {
        ways,
        maritime_ways,
        disputed_ways,
    })
}

/// Pass 3: Decode only node-bearing blobs in parallel and collect (lon, lat) for needed nodes.
pub fn collect_nodes(
    pbf_path: &Path,
    node_blob_indices: &FxHashSet<usize>,
    needed_node_ids: &FxHashSet<i64>,
) -> Result<FxHashMap<i64, (f64, f64)>> {
    let reader = BlobReader::from_path(pbf_path)?;

    let chunks: Vec<Vec<(i64, (f64, f64))>> = reader
        .enumerate()
        .filter(|(idx, _)| node_blob_indices.contains(idx))
        .par_bridge()
        .filter_map(|(_, blob_res)| {
            let blob = blob_res.ok()?;
            let BlobDecode::OsmData(block) = blob.decode().ok()? else {
                return None;
            };
            let mut found = Vec::new();
            for group in block.groups() {
                for node in group.dense_nodes() {
                    let nid = node.id();
                    if needed_node_ids.contains(&nid) {
                        found.push((nid, (node.lon(), node.lat())));
                    }
                }
                for node in group.nodes() {
                    let nid = node.id();
                    if needed_node_ids.contains(&nid) {
                        found.push((nid, (node.lon(), node.lat())));
                    }
                }
            }
            if found.is_empty() {
                None
            } else {
                Some(found)
            }
        })
        .collect();

    let mut map = FxHashMap::with_capacity_and_hasher(needed_node_ids.len(), Default::default());
    for chunk in chunks {
        for (nid, coord) in chunk {
            map.insert(nid, coord);
        }
    }
    Ok(map)
}
