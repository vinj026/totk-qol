use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Copy)]
pub struct TweakDef {
    pub key: &'static str,
    pub label: &'static str,
    pub group: &'static str,
    pub desc: &'static str,
    pub default_on: bool,
}

#[derive(Debug, Clone)]
pub struct TweakEntry {
    pub def: TweakDef,
    pub enabled: bool,
}

pub const GAMEPLAY_TWEAKS: &[TweakDef] = &[
    TweakDef {
        key: "gameplay_tweaks_enabled",
        label: "Master Gameplay Tweaks",
        group: "Master",
        desc: "Saklar utama untuk mengaktifkan semua gameplay tweaks di bawah",
        default_on: false,
    },
    TweakDef {
        key: "gameplay_ultrahand_rotate",
        label: "Ultrahand Rotate",
        group: "Ultrahand",
        desc: "Kontrol rotasi objek Ultrahand lebih responsif",
        default_on: true,
    },
    TweakDef {
        key: "gameplay_ultrahand_c_axis",
        label: "Ultrahand C-Axis",
        group: "Ultrahand",
        desc: "Dukungan sumbu rotasi C-Axis saat memegang objek",
        default_on: true,
    },
    TweakDef {
        key: "gameplay_ultrahand_distance",
        label: "Ultrahand Distance",
        group: "Ultrahand",
        desc: "Atur jarak dorong/tarik objek Ultrahand lebih bebas",
        default_on: true,
    },
    TweakDef {
        key: "gameplay_rotation_sensitivity",
        label: "Rotation Sensitivity",
        group: "Ultrahand",
        desc: "Penyesuaian sensitivitas rotasi Ultrahand",
        default_on: true,
    },
    TweakDef {
        key: "gameplay_distance_sensitivity",
        label: "Distance Sensitivity",
        group: "Ultrahand",
        desc: "Penyesuaian sensitivitas jarak Ultrahand",
        default_on: true,
    },
    TweakDef {
        key: "gameplay_weapon_wheel",
        label: "Weapon Wheel",
        group: "Wheels & Items",
        desc: "Roda quick-select senjata, busur, dan perisai",
        default_on: true,
    },
    TweakDef {
        key: "gameplay_weapon_sensitivity",
        label: "Weapon Sensitivity",
        group: "Wheels & Items",
        desc: "Sensitivitas pemilihan pada Weapon Wheel",
        default_on: true,
    },
    TweakDef {
        key: "gameplay_item_wheel",
        label: "Item Wheel",
        group: "Wheels & Items",
        desc: "Roda quick-select material dan item lempar",
        default_on: true,
    },
    TweakDef {
        key: "gameplay_item_ad",
        label: "Item A/D Navigation",
        group: "Wheels & Items",
        desc: "Geser daftar item cepat menggunakan tombol A / D",
        default_on: true,
    },
    TweakDef {
        key: "gameplay_item_sensitivity",
        label: "Item Sensitivity",
        group: "Wheels & Items",
        desc: "Sensitivitas pemilihan pada Item Wheel",
        default_on: true,
    },
    TweakDef {
        key: "gameplay_map_zoom",
        label: "Map Zoom",
        group: "Map",
        desc: "Zoom peta lebih mulus dan cepat",
        default_on: true,
    },
    TweakDef {
        key: "gameplay_map_zoom_sensitivity",
        label: "Map Zoom Sensitivity",
        group: "Map",
        desc: "Penyesuaian sensitivitas zoom peta",
        default_on: true,
    },
];

/// Read all gameplay tweak states from `<recomp_dir>/totk.ini`.
pub fn read_gameplay_tweaks(recomp_dir: &Path) -> Vec<TweakEntry> {
    let text = fs::read_to_string(recomp_dir.join("totk.ini")).unwrap_or_default();
    let mut entries: Vec<TweakEntry> = GAMEPLAY_TWEAKS
        .iter()
        .copied()
        .map(|def| TweakEntry {
            def,
            enabled: def.default_on,
        })
        .collect();

    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('#') || t.starts_with(';') || t.is_empty() {
            continue;
        }
        if let Some((k, v)) = t.split_once('=') {
            let key = k.trim();
            let val = v.trim();
            if let Some(entry) = entries
                .iter_mut()
                .find(|e| e.def.key.eq_ignore_ascii_case(key))
            {
                entry.enabled = val == "1" || val.eq_ignore_ascii_case("true");
            }
        }
    }

    entries
}

/// Check if `gameplay_tweaks_enabled = 1` is active in `<recomp_dir>/totk.ini`.
pub fn is_gameplay_tweaks_enabled(recomp_dir: &Path) -> bool {
    read_gameplay_tweaks(recomp_dir)
        .into_iter()
        .find(|e| e.def.key == "gameplay_tweaks_enabled")
        .map(|e| e.enabled)
        .unwrap_or(false)
}

/// Set one or more gameplay tweak keys in `<recomp_dir>/totk.ini` (auto-backs up `totk.ini.qol.bak`).
pub fn set_gameplay_tweaks_batch(
    recomp_dir: &Path,
    updates: &[(&str, bool)],
) -> Result<(), String> {
    for &(key, _) in updates {
        if !GAMEPLAY_TWEAKS.iter().any(|d| d.key == key) {
            return Err(format!("Tweak '{}' tidak dikenal.", key));
        }
    }

    let ini_path = recomp_dir.join("totk.ini");
    let text = fs::read_to_string(&ini_path)
        .map_err(|e| format!("Gagal membaca {}: {}", ini_path.display(), e))?;

    let bak = recomp_dir.join("totk.ini.qol.bak");
    if !bak.exists() {
        let _ = fs::copy(&ini_path, &bak);
    }

    let mut lines: Vec<String> = text.lines().map(|l| l.to_string()).collect();

    for &(key, enabled) in updates {
        let next_line = format!("{} = {}", key, if enabled { 1 } else { 0 });
        let mut replaced = false;

        for line in &mut lines {
            let trimmed = line.trim();
            let uncommented = trimmed
                .trim_start_matches('#')
                .trim_start_matches(';')
                .trim();
            if let Some((k, _)) = uncommented.split_once('=') {
                if k.trim().eq_ignore_ascii_case(key) {
                    *line = next_line.clone();
                    replaced = true;
                    break;
                }
            }
        }

        if !replaced {
            if let Some(sec_idx) = lines
                .iter()
                .position(|l| l.trim().eq_ignore_ascii_case("[gameplay tweaks]"))
            {
                lines.insert(sec_idx + 1, next_line);
            } else {
                lines.push(String::new());
                lines.push("[gameplay tweaks]".to_string());
                lines.push(next_line);
            }
        }
    }

    let mut joined = lines.join("\n");
    joined.push('\n');
    fs::write(&ini_path, joined)
        .map_err(|e| format!("Gagal menulis {}: {}", ini_path.display(), e))?;
    Ok(())
}

/// Set a single gameplay tweak key in `<recomp_dir>/totk.ini`.
pub fn set_gameplay_tweak(recomp_dir: &Path, key: &str, enabled: bool) -> Result<bool, String> {
    set_gameplay_tweaks_batch(recomp_dir, &[(key, enabled)])?;
    Ok(enabled)
}

/// Set all gameplay tweak keys (including master switch) in `<recomp_dir>/totk.ini`.
pub fn set_all_gameplay_tweaks(recomp_dir: &Path, enabled: bool) -> Result<(), String> {
    let pairs: Vec<(&str, bool)> = GAMEPLAY_TWEAKS
        .iter()
        .map(|d| (d.key, enabled))
        .collect();
    set_gameplay_tweaks_batch(recomp_dir, &pairs)
}

/// Toggle `gameplay_tweaks_enabled` in `<recomp_dir>/totk.ini` (auto-backs up `totk.ini.qol.bak`).
pub fn toggle_gameplay_tweaks(recomp_dir: &Path) -> Result<bool, String> {
    let next = !is_gameplay_tweaks_enabled(recomp_dir);
    set_gameplay_tweak(recomp_dir, "gameplay_tweaks_enabled", next)
}
