//! Teleport Link straight to the altar of the shrine he is currently in.
//!
//! Verified live on TotK 1.4.3 / Recomp 0.5.0:
//! - `player = [[main+0x3AD99B8]+0x70]`
//! - `Actor::mMtx` translation (3x4 col 3): `player + 0x204 (X), +0x214 (Y), +0x224 (Z)`
//! - `step2 = [[player+0x40]+0xD0]`: 3x4 col 3 at `+0x274/+0x284/+0x294`, capsule center at `+0x358` (`y + 0.9`)
//! - `body = [[[step2+0xC0]+0x198]+0x38]` (Havok `hkpRigidBody`):
//!   motion transform 1 at `+0x9c/+0xac/+0xbc`, motion transform 2 at `+0xcc/+0xdc/+0xec`, velocity at `+0xf0`.
//! - Altar coordinates (`DestinationAnchor` right in front of `DgnObj_GoalExit` + 0.3m Y) extracted from romfs.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use crate::core::memory::ProcessMemory;
use crate::core::process::MOD_MAIN_BASE;

const ALTARS_TSV: &str = include_str!("../../data/shrine_altars.tsv");
const POINTS_TSV: &str = include_str!("../../data/shrine_points.tsv");

const PLAYER_ROOT: u64 = 0x03AD_99B8;
const PLAYER_OFF: u64 = 0x70;
const PLAYER_MTX_OFFS: [u64; 3] = [0x204, 0x214, 0x224];
const PLAYER_CACHED_POS_OFF: u64 = 0x300;
const STEP2_CHAIN: [u64; 2] = [0x40, 0xD0];
const STEP2_MTX_OFFS: [u64; 3] = [0x274, 0x284, 0x294];
const STEP2_CENTER_OFF: u64 = 0x358;
const BODY_FROM_STEP2: [u64; 3] = [0xC0, 0x198, 0x38];
const BODY_MTX1_OFFS: [u64; 3] = [0x9C, 0xAC, 0xBC];
const BODY_MTX2_OFFS: [u64; 3] = [0xCC, 0xDC, 0xEC];
const BODY_VEL_OFF: u64 = 0xF0;

/// Max distance (m) from any shrine actor to count as "inside that shrine".
const IN_SHRINE_RADIUS: f32 = 25.0;

#[derive(Debug, Clone)]
pub struct Shrine {
    pub id: String,
    pub name: String,
    pub altar: [f32; 3],
    points: Vec<[f32; 3]>,
}

pub fn shrines() -> &'static [Shrine] {
    static DATA: OnceLock<Vec<Shrine>> = OnceLock::new();
    DATA.get_or_init(|| {
        let mut pts: HashMap<&str, Vec<[f32; 3]>> = HashMap::new();
        for line in POINTS_TSV.lines() {
            let f: Vec<&str> = line.split('\t').collect();
            if f.len() == 4 {
                if let (Ok(x), Ok(y), Ok(z)) = (f[1].parse(), f[2].parse(), f[3].parse()) {
                    pts.entry(f[0]).or_default().push([x, y, z]);
                }
            }
        }
        ALTARS_TSV
            .lines()
            .filter_map(|line| {
                let f: Vec<&str> = line.split('\t').collect();
                if f.len() != 5 {
                    return None;
                }
                let altar = [f[2].parse().ok()?, f[3].parse().ok()?, f[4].parse().ok()?];
                let num = f[0].trim_start_matches("Dungeon");
                Some(Shrine {
                    id: f[0].to_string(),
                    name: f[1].to_string(),
                    altar,
                    points: pts.remove(num).unwrap_or_default(),
                })
            })
            .collect()
    })
}

fn r64(mem: &ProcessMemory, addr: u64) -> Result<u64, String> {
    let mut b = [0u8; 8];
    mem.read_exact(addr, &mut b)
        .map_err(|e| format!("Gagal baca pointer {:#x}: {}", addr, e))?;
    let v = u64::from_le_bytes(b);
    if v < 0x10000 || v >= (1u64 << 39) {
        return Err(format!(
            "Pointer Link tidak valid ({:#x}). Pastikan sudah masuk game (bukan di menu utama).",
            v
        ));
    }
    Ok(v)
}

fn follow_chain(mem: &ProcessMemory, mut addr: u64, offs: &[u64]) -> Result<u64, String> {
    for &off in offs {
        addr = r64(mem, addr + off)?;
    }
    Ok(addr)
}

fn player_ptr(mem: &ProcessMemory) -> Result<u64, String> {
    let root = r64(mem, MOD_MAIN_BASE + PLAYER_ROOT)?;
    r64(mem, root + PLAYER_OFF)
}

fn read_mtx_pos(mem: &ProcessMemory, base: u64, offs: [u64; 3]) -> Result<[f32; 3], String> {
    let mut v = [0.0f32; 3];
    for i in 0..3 {
        let mut b = [0u8; 4];
        mem.read_exact(base + offs[i], &mut b)
            .map_err(|e| format!("Gagal baca posisi: {}", e))?;
        v[i] = f32::from_le_bytes(b);
    }
    if v.iter().any(|f| !f.is_finite() || f.abs() > 20000.0) {
        return Err("Posisi Link tidak masuk akal (struktur memori berubah?).".to_string());
    }
    Ok(v)
}

fn write_mtx_pos(mem: &ProcessMemory, base: u64, offs: [u64; 3], v: [f32; 3]) -> Result<(), String> {
    for i in 0..3 {
        mem.write_bytes(base + offs[i], &v[i].to_le_bytes())?;
    }
    Ok(())
}

fn vec3_bytes(v: [f32; 3]) -> [u8; 12] {
    let mut out = [0u8; 12];
    for i in 0..3 {
        out[i * 4..i * 4 + 4].copy_from_slice(&v[i].to_le_bytes());
    }
    out
}

fn dist(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

pub fn read_link_pos(mem: &ProcessMemory) -> Result<[f32; 3], String> {
    let player = player_ptr(mem)?;
    read_mtx_pos(mem, player, PLAYER_MTX_OFFS)
}

/// Best-matching shrine for `pos` (index into `shrines()`, distance to its nearest actor).
/// Returns `None` if Link is not near any shrine layout (probably outside, in the overworld).
pub fn detect_shrine(pos: [f32; 3]) -> Option<(usize, f32)> {
    shrines()
        .iter()
        .enumerate()
        .filter_map(|(i, s)| {
            s.points
                .iter()
                .map(|p| dist(*p, pos))
                .fold(None, |m: Option<f32>, d| Some(m.map_or(d, |m| m.min(d))))
                .map(|d| (i, d))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .filter(|&(_, d)| d <= IN_SHRINE_RADIUS)
}

#[derive(Debug, Clone)]
pub struct TeleportReport {
    pub shrine_name: String,
    pub from: [f32; 3],
    pub to: [f32; 3],
    pub landed: [f32; 3],
    pub stuck: bool,
}

/// Write `target` into Link's Actor transform, CharacterController, and Havok RigidBody,
/// zero velocity, then verify via Actor::mMtx.
pub fn teleport_to(mem: &ProcessMemory, target: [f32; 3], label: &str) -> Result<TeleportReport, String> {
    let player = player_ptr(mem)?;
    let from = read_mtx_pos(mem, player, PLAYER_MTX_OFFS)?;
    let step2 = follow_chain(mem, player, &STEP2_CHAIN).ok();
    let body = step2.and_then(|s2| follow_chain(mem, s2, &BODY_FROM_STEP2).ok());

    let pos_bytes = vec3_bytes(target);
    let center_bytes = vec3_bytes([target[0], target[1] + 0.90, target[2]]);
    let zero = [0u8; 12];

    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(500) {
        write_mtx_pos(mem, player, PLAYER_MTX_OFFS, target)?;
        let _ = mem.write_bytes(player + PLAYER_CACHED_POS_OFF, &pos_bytes);
        if let Some(s2) = step2 {
            let _ = write_mtx_pos(mem, s2, STEP2_MTX_OFFS, target);
            let _ = mem.write_bytes(s2 + STEP2_CENTER_OFF, &center_bytes);
        }
        if let Some(b) = body {
            let _ = write_mtx_pos(mem, b, BODY_MTX1_OFFS, target);
            let _ = write_mtx_pos(mem, b, BODY_MTX2_OFFS, target);
            let _ = mem.write_bytes(b + BODY_VEL_OFF, &zero);
        }
        thread::sleep(Duration::from_millis(8));
    }
    thread::sleep(Duration::from_millis(300));
    let landed = read_mtx_pos(mem, player, PLAYER_MTX_OFFS)?;
    Ok(TeleportReport {
        shrine_name: label.to_string(),
        from,
        to: target,
        landed,
        stuck: dist(landed, target) < 6.0,
    })
}

/// Teleport to the altar of `shrine_idx`, or of the auto-detected shrine when `None`.
pub fn teleport_to_altar(mem: &ProcessMemory, shrine_idx: Option<usize>) -> Result<TeleportReport, String> {
    let list = shrines();
    let idx = match shrine_idx {
        Some(i) if i < list.len() => i,
        Some(_) => return Err("Shrine tidak dikenal.".to_string()),
        None => {
            let pos = read_link_pos(mem)?;
            detect_shrine(pos)
                .map(|(i, _)| i)
                .ok_or_else(|| "Link tidak terdeteksi di dalam shrine. Masuk shrine dulu (atau pilih manual).".to_string())?
        }
    };
    let s = &list[idx];
    teleport_to(mem, s.altar, &s.name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_loads_and_detects() {
        let list = shrines();
        assert_eq!(list.len(), 152);
        assert!(list.iter().all(|s| !s.points.is_empty()));
        // Standing at Jochi-iu Shrine's entrance (Dungeon001 local coords).
        let (i, d) = detect_shrine([0.0, 6.0, -49.0]).unwrap();
        assert!(d < 2.0);
        assert!(!list[i].name.is_empty());
        // Overworld position must not be inside any shrine.
        assert!(detect_shrine([-1361.5, 192.2, -741.1]).is_none());
    }
}
