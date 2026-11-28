use std::collections::HashSet;
use std::time::{Duration, Instant};

use crate::core::inventory::{
    base_max_durability, read_string64_array, ArrayDescriptor, Category, LiveLifeMirror,
    MirrorValueKind, PouchHandle, StockCandidateDiag, NAME_STRING_CAP, NAME_STRING_OFFSET,
};
use crate::core::memory::ProcessMemory;
use crate::core::process::{
    find_region_for_addr, parse_proc_maps, MemoryRegion, GUEST_ADDRESS_LIMIT,
};

/// 4 MiB reusable streaming scan buffer to keep total RAM footprint < 15–20 MB on 8GB systems.
const CHUNK_SIZE: usize = 4 * 1024 * 1024;
const CHUNK_OVERLAP: usize = 0x20;
const MIN_ARRAY_LEN: u64 = 1;
const MAX_ARRAY_LEN: u64 = 2048;

#[derive(Debug)]
pub struct ScanReport {
    pub elapsed: Duration,
    pub regions_scanned: usize,
    pub bytes_scanned: u64,
    pub descriptors_found: usize,
    pub pouches: Vec<PouchHandle>,
}

/// Scan guest heap regions for `GameData` array descriptors `[len, ptr_a, len, ptr_b]`
/// and identify all requested Pouch categories (Materials, Arrows, Zonai Devices, Weapons, Bows, Shields, Food).
pub fn scan_pouches(mem: &ProcessMemory, targets: &[Category]) -> Result<ScanReport, String> {
    let t0 = Instant::now();
    let all_regions = parse_proc_maps(mem.pid())
        .map_err(|e| format!("Gagal membaca /proc/{}/maps: {}", mem.pid(), e))?;

    let heap_regions: Vec<&MemoryRegion> = all_regions
        .iter()
        .filter(|r| r.is_guest_heap_candidate())
        .collect();

    if heap_regions.is_empty() {
        return Err("Tidak ada region heap guest yang dapat dibaca di bawah 2^39.".to_string());
    }

    let mut buf = vec![0u8; CHUNK_SIZE + CHUNK_OVERLAP];
    let mut descriptors: Vec<ArrayDescriptor> = Vec::new();
    let mut seen_keys: HashSet<(usize, u64, u64)> = HashSet::new();
    let mut bytes_scanned: u64 = 0;

    for region in &heap_regions {
        let mut off: u64 = 0;
        let reg_size = region.size();
        while off < reg_size {
            let want = ((reg_size - off) as usize).min(CHUNK_SIZE + CHUNK_OVERLAP);
            let read_len = match mem.read_partial(region.start + off, &mut buf[..want]) {
                Ok(n) if n >= 0x20 => n,
                _ => {
                    off += CHUNK_SIZE as u64;
                    continue;
                }
            };
            bytes_scanned += read_len as u64;

            let limit = read_len - 0x20;
            let mut i = 0usize;
            while i <= limit {
                let len1 = u64::from_le_bytes(buf[i..i + 8].try_into().unwrap());
                if (MIN_ARRAY_LEN..=MAX_ARRAY_LEN).contains(&len1) {
                    let len2 = u64::from_le_bytes(buf[i + 16..i + 24].try_into().unwrap());
                    if len1 == len2 {
                        let ptr_a = u64::from_le_bytes(buf[i + 8..i + 16].try_into().unwrap());
                        let ptr_b = u64::from_le_bytes(buf[i + 24..i + 32].try_into().unwrap());
                        if is_valid_guest_ptr(ptr_a)
                            && is_valid_guest_ptr(ptr_b)
                            && ptr_a != ptr_b
                            && (ptr_a & 3) == 0
                            && (ptr_b & 3) == 0
                        {
                            let key = (len1 as usize, ptr_a, ptr_b);
                            if seen_keys.insert(key) {
                                descriptors.push(ArrayDescriptor {
                                    desc_addr: region.start + off + i as u64,
                                    len: len1 as usize,
                                    ptr_a,
                                    ptr_b,
                                });
                            }
                        }
                    }
                }
                i += 8;
            }

            off += CHUNK_SIZE as u64;
        }
    }

    let string_descs: Vec<&ArrayDescriptor> = descriptors
        .iter()
        .filter(|d| quick_probe_string64(mem, d.ptr_a) && quick_probe_string64(mem, d.ptr_b))
        .collect();

    let mut pouches = Vec::new();
    for &cat in targets {
        let name_cands = find_name_arrays(mem, &string_descs, cat);
        let mut fallback: Option<PouchHandle> = None;
        let mut locked: Option<PouchHandle> = None;
        for (name_desc, names) in name_cands {
            let handle =
                resolve_stock_array(mem, &all_regions, &descriptors, cat, name_desc, &names);
            if handle.stock_desc.is_some() {
                locked = Some(handle);
                break;
            }
            if fallback.is_none() {
                fallback = Some(handle);
            }
        }
        if let Some(handle) = locked.or(fallback) {
            pouches.push(handle);
        }
    }

    // Locate live RAM mirrors (e.g. PouchMgr / PouchContent) for equipment so repairs persist.
    find_equipment_live_mirrors(mem, &heap_regions, &mut buf, &mut pouches);

    Ok(ScanReport {
        elapsed: t0.elapsed(),
        regions_scanned: heap_regions.len(),
        bytes_scanned,
        descriptors_found: descriptors.len(),
        pouches,
    })
}

fn is_valid_guest_ptr(p: u64) -> bool {
    p > 0x10000 && p < GUEST_ADDRESS_LIMIT
}

fn quick_probe_string64(mem: &ProcessMemory, ptr: u64) -> bool {
    let mut head = [0u8; 12];
    if mem.read_exact(ptr, &mut head).is_err() {
        return false;
    }
    let self_ptr = u64::from_le_bytes(head[0..8].try_into().unwrap());
    let cap = u32::from_le_bytes(head[8..12].try_into().unwrap());
    self_ptr == ptr.wrapping_add(NAME_STRING_OFFSET as u64) && cap == NAME_STRING_CAP
}

fn matches_category(name: &str, cat: Category) -> bool {
    match cat {
        Category::Materials => {
            if name.starts_with("Item_Cook_")
                || name.starts_with("Item_Roast")
                || name.starts_with("Item_Chilled")
                || name.starts_with("Item_Boiled")
                || name.starts_with("Weapon_")
                || name.starts_with("Armor_")
                || name.starts_with("SpObj_")
                || name == "NormalArrow"
            {
                return false;
            }
            name.starts_with("Item_Fruit_")
                || name.starts_with("Item_Mushroom")
                || name.starts_with("Item_Ore_")
                || name.starts_with("Item_Enemy_")
                || name.starts_with("Item_PlantGet_")
                || name.starts_with("Item_Meat_")
                || name.starts_with("Item_FishGet_")
                || name.starts_with("Item_InsectGet_")
                || name.starts_with("Item_Material_")
                || name.starts_with("Item_Dragon_")
                || name.starts_with("Item_ChuchuJelly_")
                || name.starts_with("Item_KingScale")
                || name.starts_with("Animal_Insect_")
                || name.starts_with("LightBall_")
                || matches!(
                    name,
                    "BombFruit"
                        | "FireFruit"
                        | "IceFruit"
                        | "WaterFruit"
                        | "ElectricalFruit"
                        | "LightFruit"
                        | "ConfusionFlower"
                        | "SmokeMushroom"
                        | "BeeHome"
                        | "Obj_FireWoodBundle"
                        | "FldObj_Pinecone_A_01"
                )
                || name.ends_with("Fruit")
                || name.ends_with("Mushroom")
                || name.ends_with("Flower")
        }
        Category::Arrows => name == "NormalArrow",
        Category::ZonaiDevices => name.starts_with("SpObj_"),
        Category::Weapons => {
            name.starts_with("Weapon_Sword_")
                || name.starts_with("Weapon_Lsword_")
                || name.starts_with("Weapon_Spear_")
        }
        Category::Bows => name.starts_with("Weapon_Bow_"),
        Category::Shields => name.starts_with("Weapon_Shield_"),
        Category::Food => {
            name.starts_with("Item_Cook_")
                || name.starts_with("Item_Roast")
                || name.starts_with("Item_Chilled")
                || name.starts_with("Item_Boiled")
        }
    }
}

fn valid_len_for_category(len: usize, cat: Category) -> bool {
    match cat {
        Category::Materials => (50..=1024).contains(&len),
        Category::Arrows => (1..=32).contains(&len),
        Category::ZonaiDevices => (10..=128).contains(&len),
        Category::Weapons | Category::Bows | Category::Shields => (4..=64).contains(&len),
        Category::Food => (20..=256).contains(&len),
    }
}

fn find_name_arrays(
    mem: &ProcessMemory,
    string_descs: &[&ArrayDescriptor],
    cat: Category,
) -> Vec<(ArrayDescriptor, Vec<String>)> {
    let mut cands: Vec<(usize, ArrayDescriptor, Vec<String>)> = Vec::new();

    for &d in string_descs {
        if !valid_len_for_category(d.len, cat) {
            continue;
        }
        let Some(names) = read_string64_array(mem, d.ptr_a, d.len) else {
            continue;
        };
        let non_empty: Vec<&str> = names
            .iter()
            .map(|s| s.as_str())
            .filter(|s| !s.is_empty())
            .collect();
        if non_empty.is_empty() {
            continue;
        }

        // For Arrows, TotK has strictly 1 arrow type (`NormalArrow`) at index 0.
        if cat == Category::Arrows {
            if names[0] == "NormalArrow" {
                cands.push((1, d.clone(), names));
            }
            continue;
        }

        let matched = non_empty
            .iter()
            .filter(|&&nm| matches_category(nm, cat))
            .count();

        if matched * 100 >= non_empty.len() * 75 {
            cands.push((matched, d.clone(), names));
        }
    }

    if cat == Category::Arrows {
        cands.sort_by_key(|(_, d, _)| d.len);
    } else {
        cands.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.len.cmp(&a.1.len)));
    }

    cands.into_iter().map(|(_, d, names)| (d, names)).collect()
}

fn is_tight_permutation(filled_vals: &[i32]) -> bool {
    if filled_vals.len() < 4 {
        return false;
    }
    let mut sorted = filled_vals.to_vec();
    sorted.sort_unstable();
    let zero_based = sorted.iter().enumerate().all(|(idx, &v)| v == idx as i32);
    let one_based = sorted
        .iter()
        .enumerate()
        .all(|(idx, &v)| v == (idx as i32) + 1);
    zero_based || one_based
}

/// Score how well an equipment `IntArray` matches TotK's `Content.Life` values at scale `1` or `100`.
/// Returns `(score, detected_scale)`.
fn score_equipment_life(names: &[String], vals: &[i32]) -> (usize, i32) {
    let mut score_1x = 0usize;
    let mut score_100x = 0usize;

    for (nm, &v) in names.iter().zip(vals.iter()) {
        if nm.is_empty() || v <= 0 {
            continue;
        }
        let base = base_max_durability(nm);
        // Scale 1x: typical durability is in [1 .. base + 30] (accounting for DurabilityUp+ / Hylian Shield).
        if v >= 1 && v <= (base + 40).max(base * 2) {
            score_1x += 1;
        }
        // Scale 100x: e.g. 2000 for base 20, 4000 for base 40.
        let base100 = base.saturating_mul(100);
        if v >= 100 && v <= base100.saturating_add(4000).max(base100.saturating_mul(2)) {
            score_100x += 1;
        }
    }

    if score_100x > score_1x {
        (score_100x, 100)
    } else {
        (score_1x, 1)
    }
}

/// Check whether the 0x40-byte GameData array descriptor around `desc_addr` embeds
/// the expected 32-bit MurmurHash3 variable hash (checking `[desc_addr - 0x10 .. desc_addr + 0x38]`).
fn descriptor_contains_hash(mem: &ProcessMemory, desc_addr: u64, expected_hash: u32) -> bool {
    let start = desc_addr.saturating_sub(0x10);
    let mut raw = [0u8; 0x48];
    if mem.read_exact(start, &mut raw).is_err() {
        return false;
    }
    let needle = expected_hash.to_le_bytes();
    raw.chunks_exact(4).any(|w| w == needle)
}

fn resolve_stock_array(
    mem: &ProcessMemory,
    all_regions: &[MemoryRegion],
    descriptors: &[ArrayDescriptor],
    cat: Category,
    name_desc: ArrayDescriptor,
    names: &[String],
) -> PouchHandle {
    let n = name_desc.len;
    let max_val = match cat {
        c if c.is_equipment() => 200_000, // Supports both 1x (e.g. 800) and 100x (e.g. 80000) scales
        _ => 1_000, // Stackables (Materials, Arrows, Zonai, Food) cap at 999
    };
    let mut raw_a = vec![0u8; n * 4];
    let mut raw_b = vec![0u8; n * 4];
    let mut candidates: Vec<StockCandidateDiag> = Vec::new();
    let mut cand_full_vals: Vec<Vec<i32>> = Vec::new();

    for d in descriptors {
        if d.len != n || d.ptr_a == name_desc.ptr_a {
            continue;
        }
        if mem.read_exact(d.ptr_a, &mut raw_a).is_err()
            || mem.read_exact(d.ptr_b, &mut raw_b).is_err()
        {
            continue;
        }

        let mut consistent = true;
        let mut has_zero_in_filled = false;
        let mut zero_count_in_filled = 0usize;
        let mut filled_vals = Vec::new();
        let mut all_vals = Vec::with_capacity(n);

        for i in 0..n {
            let v = i32::from_le_bytes(raw_a[i * 4..i * 4 + 4].try_into().unwrap());
            all_vals.push(v);
            if names[i].is_empty() {
                // Empty slots in GameData can be -1 (never used) or 0 (cleared after use).
                // Keep Arrows strict (-1) to avoid matching unrelated tiny zero-padded structs.
                if (cat == Category::Arrows && v != -1) || (v != -1 && v != 0) {
                    consistent = false;
                    break;
                }
            } else {
                if !(0..max_val).contains(&v) {
                    consistent = false;
                    break;
                }
                if v == 0 {
                    has_zero_in_filled = true;
                    zero_count_in_filled += 1;
                }
                filled_vals.push(v);
            }
        }

        if !consistent || filled_vals.is_empty() {
            continue;
        }

        // Reject arrays where half or more filled slots are 0 (e.g. flags / Effect.Value / ExtraLife).
        if filled_vals.len() >= 2 && zero_count_in_filled * 2 >= filled_vals.len() {
            continue;
        }

        let perm_a = find_region_for_addr(all_regions, d.ptr_a)
            .map(|r| r.perms_str())
            .unwrap_or_else(|| "????".to_string());
        let perm_b = find_region_for_addr(all_regions, d.ptr_b)
            .map(|r| r.perms_str())
            .unwrap_or_else(|| "????".to_string());

        let hash_match = descriptor_contains_hash(mem, d.desc_addr, cat.stock_hash());
        let sample_values = filled_vals.iter().copied().take(8).collect();

        candidates.push(StockCandidateDiag {
            desc: d.clone(),
            hash_match,
            has_zero_in_filled,
            is_tight_permutation: is_tight_permutation(&filled_vals),
            dual_buffers_match: raw_a == raw_b,
            perm_a,
            perm_b,
            sample_values,
        });
        cand_full_vals.push(all_vals);
    }

    // Disambiguation Step 0 (EXACT): If a candidate descriptor directly embeds the official 32-bit
    // MurmurHash3 hash of `Pouch.<Cat>.Content.<StockNum|Life>`, lock onto it immediately!
    let hash_matched: Vec<usize> = candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| c.hash_match)
        .map(|(idx, _)| idx)
        .collect();
    if hash_matched.len() == 1 {
        let idx = hash_matched[0];
        let chosen = &candidates[idx];
        let detected_scale = if cat.is_equipment() {
            score_equipment_life(names, &cand_full_vals[idx]).1
        } else {
            1
        };
        return PouchHandle {
            category: cat,
            names_desc: name_desc,
            stock_desc: Some(chosen.desc.clone()),
            stock_ambiguous: false,
            stock_perm_a: chosen.perm_a.clone(),
            stock_perm_b: chosen.perm_b.clone(),
            dual_buffers_match: chosen.dual_buffers_match,
            stock_candidates: candidates,
            durability_scale: detected_scale,
            live_mirrors: Vec::new(),
        };
    }

    // Disambiguation Step 1: Prefer candidates with no zeros in filled slots; fall back if all have some zeros.
    let non_zero: Vec<usize> = candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| !c.has_zero_in_filled)
        .map(|(idx, _)| idx)
        .collect();
    let mut filtered: Vec<usize> = if !non_zero.is_empty() {
        non_zero
    } else if cat == Category::Arrows {
        Vec::new()
    } else {
        (0..candidates.len()).collect()
    };

    // Disambiguation Step 2: Reject tight permutations {1..k} if a non-permutation candidate exists.
    if filtered.len() > 1 {
        let non_perm: Vec<usize> = filtered
            .iter()
            .copied()
            .filter(|&idx| !candidates[idx].is_tight_permutation)
            .collect();
        if !non_perm.is_empty() {
            filtered = non_perm;
        }
    }

    // Disambiguation Step 3: Prefer dual buffers that match in content and are writable [rw-p].
    if filtered.len() > 1 {
        let synced: Vec<usize> = filtered
            .iter()
            .copied()
            .filter(|&idx| candidates[idx].dual_buffers_match)
            .collect();
        if !synced.is_empty() {
            filtered = synced;
        }
    }

    // Disambiguation Step 4:
    // - For Equipment (Weapons/Bows/Shields), score candidates against `DEFAULT_DURABILITY` (1x or 100x)
    //   and tie-break by descriptor proximity to `Content.Name`.
    // - For Stackables (Materials/Arrows/Zonai/Food), prefer writable [rw-p], non-all-unique arrays
    //   (rejects GetOrder/SortKey with gaps), then pick the sibling descriptor closest to `Content.Name`.
    let mut detected_scale = 1i32;
    if cat.is_equipment() && !filtered.is_empty() {
        filtered.sort_by(|&a, &b| {
            let (sa, _) = score_equipment_life(names, &cand_full_vals[a]);
            let (sb, _) = score_equipment_life(names, &cand_full_vals[b]);
            let da = candidates[a].desc.desc_addr.abs_diff(name_desc.desc_addr);
            let db = candidates[b].desc.desc_addr.abs_diff(name_desc.desc_addr);
            sb.cmp(&sa).then_with(|| da.cmp(&db))
        });
        let best_idx = filtered[0];
        let (_, scale) = score_equipment_life(names, &cand_full_vals[best_idx]);
        detected_scale = scale;
        filtered.truncate(1);
    } else if filtered.len() > 1 {
        let rw_only: Vec<usize> = filtered
            .iter()
            .copied()
            .filter(|&idx| candidates[idx].perm_a.starts_with("rw"))
            .collect();
        if !rw_only.is_empty() {
            filtered = rw_only;
        }
        if filtered.len() > 1 && cat != Category::Arrows {
            let has_dupes: Vec<usize> = filtered
                .iter()
                .copied()
                .filter(|&idx| !is_all_unique_filled(names, &cand_full_vals[idx]))
                .collect();
            if !has_dupes.is_empty() {
                filtered = has_dupes;
            }
        }
        filtered.sort_by_key(|&idx| candidates[idx].desc.desc_addr.abs_diff(name_desc.desc_addr));
        filtered.truncate(1);
    }

    if filtered.len() == 1 {
        let chosen = &candidates[filtered[0]];
        PouchHandle {
            category: cat,
            names_desc: name_desc,
            stock_desc: Some(chosen.desc.clone()),
            stock_ambiguous: false,
            stock_perm_a: chosen.perm_a.clone(),
            stock_perm_b: chosen.perm_b.clone(),
            dual_buffers_match: chosen.dual_buffers_match,
            stock_candidates: candidates,
            durability_scale: detected_scale,
            live_mirrors: Vec::new(),
        }
    } else {
        PouchHandle {
            category: cat,
            names_desc: name_desc,
            stock_desc: None,
            stock_ambiguous: filtered.len() > 1,
            stock_perm_a: String::new(),
            stock_perm_b: String::new(),
            dual_buffers_match: false,
            stock_candidates: candidates,
            durability_scale: 1,
            live_mirrors: Vec::new(),
        }
    }
}

struct EquipMirrorTarget {
    pouch_idx: usize,
    stock_ptr_a: u64,
    stock_ptr_b: u64,
    /// Full `GameData` `i32` array (including empty slot sentinels).
    full_vals: Vec<i32>,
    /// `(slot_index, life_val)` for occupied slots.
    filled: Vec<(usize, i32)>,
}

/// Find `PouchMgr`'s live contiguous `i32` durability mirrors for equipment (Weapons, Bows, Shields).
/// Pass 1 scans guest heap for pouches with >= 3 items; Pass 2 scans +-256 KiB around any found
/// `PouchMgr` mirror so pouches with only 1–2 items (e.g. Bows) also lock onto their mirror cleanly.
fn find_equipment_live_mirrors(
    mem: &ProcessMemory,
    heap_regions: &[&MemoryRegion],
    buf: &mut [u8],
    pouches: &mut [PouchHandle],
) {
    let mut targets = Vec::new();
    for (pouch_idx, h) in pouches.iter().enumerate() {
        if !h.category.is_equipment() {
            continue;
        }
        let Some(ref sd) = h.stock_desc else {
            continue;
        };
        let n = h.names_desc.len;
        let Some(names) = read_string64_array(mem, h.names_desc.ptr_a, n) else {
            continue;
        };
        let mut raw = vec![0u8; n * 4];
        if mem.read_exact(sd.ptr_a, &mut raw).is_err() {
            continue;
        }
        let mut full_vals = Vec::with_capacity(n);
        let mut filled = Vec::new();
        for i in 0..n {
            let v = i32::from_le_bytes(raw[i * 4..i * 4 + 4].try_into().unwrap());
            full_vals.push(v);
            if !names[i].is_empty() && v >= 0 {
                filled.push((i, v));
            }
        }
        if !filled.is_empty() {
            targets.push(EquipMirrorTarget {
                pouch_idx,
                stock_ptr_a: sd.ptr_a,
                stock_ptr_b: sd.ptr_b,
                full_vals,
                filled,
            });
        }
    }

    if targets.is_empty() {
        return;
    }

    let mut seen: HashSet<(usize, u64)> = HashSet::new();
    let chunk_cap = buf.len().saturating_sub(CHUNK_OVERLAP);

    // Pass 1: Fast 4-byte contiguous scan for equipment pouches with >= 3 items.
    let pass1_targets: Vec<&EquipMirrorTarget> =
        targets.iter().filter(|t| t.filled.len() >= 3).collect();
    if !pass1_targets.is_empty() {
        for region in heap_regions {
            let mut off: u64 = 0;
            let reg_size = region.size();
            while off < reg_size {
                let want = ((reg_size - off) as usize).min(buf.len());
                let read_len = match mem.read_partial(region.start + off, &mut buf[..want]) {
                    Ok(n) if n >= 0x20 => n,
                    _ => {
                        off += chunk_cap as u64;
                        continue;
                    }
                };
                let chunk = &buf[..read_len];
                let chunk_base = region.start + off;

                for t in &pass1_targets {
                    let (s0, v0) = t.filled[0];
                    let (s1, v1) = t.filled[1];
                    let d1_bytes = (s1 - s0) * 4;
                    let v0_1x = v0.to_le_bytes();
                    let v1_1x = v1.to_le_bytes();
                    let v0_100x = v0.saturating_mul(100).to_le_bytes();
                    let v1_100x = v1.saturating_mul(100).to_le_bytes();

                    let limit = read_len.saturating_sub(d1_bytes + 4);
                    let mut i = 0usize;
                    while i <= limit {
                        let w0 = &chunk[i..i + 4];
                        let kind = if w0 == v0_1x
                            && &chunk[i + d1_bytes..i + d1_bytes + 4] == v1_1x
                        {
                            Some(MirrorValueKind::I32)
                        } else if v0 != 0
                            && w0 == v0_100x
                            && &chunk[i + d1_bytes..i + d1_bytes + 4] == v1_100x
                        {
                            Some(MirrorValueKind::I32x100)
                        } else {
                            None
                        };
                        if let Some(vk) = kind {
                            let base = (chunk_base + i as u64).saturating_sub((s0 * 4) as u64);
                            if base != t.stock_ptr_a
                                && base != t.stock_ptr_b
                                && verify_full_mirror(mem, base, &t.full_vals, vk)
                                && seen.insert((t.pouch_idx, base))
                            {
                                pouches[t.pouch_idx].live_mirrors.push(LiveLifeMirror {
                                    base_addr: base,
                                    stride: 4,
                                    value_kind: vk,
                                });
                            }
                        }
                        i += 4;
                    }
                }
                off += chunk_cap as u64;
            }
        }
    }

    // Pass 2: For any equipment pouch still missing a mirror (e.g. Bows with only 1–2 items),
    // scan the +-256 KiB neighborhood around already-discovered `PouchMgr` mirrors matching ALL `n` slots.
    let anchor_bases: Vec<u64> = pouches
        .iter()
        .flat_map(|h| h.live_mirrors.iter().map(|m| m.base_addr))
        .collect();
    if anchor_bases.is_empty() {
        return;
    }

    const NEIGHBOR_RADIUS: u64 = 0x40000;
    let mut win = vec![0u8; (NEIGHBOR_RADIUS * 2) as usize];
    for t in &targets {
        if !pouches[t.pouch_idx].live_mirrors.is_empty() {
            continue;
        }
        let array_bytes = t.full_vals.len() * 4;
        let expected_1x: Vec<u8> = t
            .full_vals
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        for &anchor in &anchor_bases {
            let start = anchor.saturating_sub(NEIGHBOR_RADIUS) & !3;
            let Ok(n_read) = mem.read_partial(start, &mut win) else {
                continue;
            };
            if n_read < array_bytes {
                continue;
            }
            let limit = n_read - array_bytes;
            let mut i = 0usize;
            while i <= limit {
                if &win[i..i + array_bytes] == expected_1x.as_slice() {
                    let base = start + i as u64;
                    if base != t.stock_ptr_a
                        && base != t.stock_ptr_b
                        && seen.insert((t.pouch_idx, base))
                    {
                        pouches[t.pouch_idx].live_mirrors.push(LiveLifeMirror {
                            base_addr: base,
                            stride: 4,
                            value_kind: MirrorValueKind::I32,
                        });
                    }
                }
                i += 4;
            }
        }
    }
}

fn verify_full_mirror(
    mem: &ProcessMemory,
    base: u64,
    full_vals: &[i32],
    vk: MirrorValueKind,
) -> bool {
    let mut raw = vec![0u8; full_vals.len() * 4];
    if mem.read_exact(base, &mut raw).is_err() {
        return false;
    }
    for (idx, &v) in full_vals.iter().enumerate() {
        let live = i32::from_le_bytes(raw[idx * 4..idx * 4 + 4].try_into().unwrap());
        let expected = if v <= 0 { v } else { vk.encode_i32(v) };
        if live != expected {
            return false;
        }
    }
    true
}

fn is_all_unique_filled(names: &[String], vals: &[i32]) -> bool {
    let mut seen = HashSet::new();
    let mut count = 0usize;
    for (nm, &v) in names.iter().zip(vals.iter()) {
        if nm.is_empty() {
            continue;
        }
        count += 1;
        if !seen.insert(v) {
            return false;
        }
    }
    count >= 10
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_filled_distinguishes_order_from_stock() {
        let names: Vec<String> = (0..12).map(|i| format!("Item_{}", i)).collect();
        let order_vals: Vec<i32> = vec![1, 2, 4, 5, 6, 8, 9, 10, 11, 13, 14, 15];
        let stock_vals: Vec<i32> = vec![5, 1, 12, 1, 3, 20, 4, 1, 2, 8, 2, 1];
        assert!(is_all_unique_filled(&names, &order_vals));
        assert!(!is_all_unique_filled(&names, &stock_vals));
    }

    #[test]
    fn mirror_value_encoding() {
        assert_eq!(MirrorValueKind::I32.encode_i32(17), 17);
        assert_eq!(MirrorValueKind::I32x100.encode_i32(17), 1700);
    }
}
