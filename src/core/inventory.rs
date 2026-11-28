use std::collections::HashMap;
use std::fmt;
use std::sync::OnceLock;

use crate::core::memory::ProcessMemory;
use crate::core::process::{find_region_for_addr, is_pid_alive, parse_proc_maps};

pub const NAME_STRIDE: usize = 0x50;
pub const NAME_STRING_OFFSET: usize = 0x0C;
pub const NAME_STRING_CAP: u32 = 0x40;
pub const DEFAULT_MAX_STACK: i32 = 999;

const ITEMS_EN_TSV: &str = include_str!("../../data/items_en.tsv");
const DURABILITY_TSV: &str = include_str!("../../data/durability.tsv");

fn item_name_map() -> &'static HashMap<&'static str, &'static str> {
    static MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut map = HashMap::with_capacity(900);
        for line in ITEMS_EN_TSV.lines() {
            if let Some((actor, name)) = line.split_once('\t') {
                map.insert(actor, name);
            }
        }
        map
    })
}

fn durability_map() -> &'static HashMap<&'static str, i32> {
    static MAP: OnceLock<HashMap<&'static str, i32>> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut map = HashMap::with_capacity(256);
        for line in DURABILITY_TSV.lines() {
            if let Some((actor, val)) = line.split_once('\t') {
                if let Ok(n) = val.parse::<i32>() {
                    map.insert(actor, n);
                }
            }
        }
        map
    })
}

pub fn base_max_durability(actor: &str) -> i32 {
    durability_map().get(actor).copied().unwrap_or(40)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Category {
    Materials,
    Arrows,
    ZonaiDevices,
    Weapons,
    Bows,
    Shields,
    Food,
}

impl Category {
    pub const ALL_SCAN_TARGETS: [Category; 7] = [
        Category::Materials,
        Category::Arrows,
        Category::ZonaiDevices,
        Category::Weapons,
        Category::Bows,
        Category::Shields,
        Category::Food,
    ];

    pub fn is_equipment(self) -> bool {
        matches!(self, Category::Weapons | Category::Bows | Category::Shields)
    }

    /// Official 32-bit MurmurHash3 hash of the `IntArray` variable in TotK `GameData`
    /// (verified from `marcrobledo/savegame-editors/zelda-totk/zelda-totk.hashes.csv`).
    pub fn stock_hash(self) -> u32 {
        match self {
            Category::Materials => 0xde2d_8500,    // Pouch.Material.Content.StockNum
            Category::Arrows => 0x53b2_7d94,       // Pouch.Arrow.Content.StockNum
            Category::ZonaiDevices => 0x60d1_6ab0, // Pouch.SpecialParts.Content.StockNum
            Category::Weapons => 0x8b12_d062,      // Pouch.Weapon.Content.Life
            Category::Bows => 0x6058_9200,         // Pouch.Bow.Content.Life
            Category::Shields => 0xc341_6d19,      // Pouch.Shield.Content.Life
            Category::Food => 0x2a95_2a60,         // Pouch.Food.Content.StockNum
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Category::Materials => "Materials",
            Category::Arrows => "Arrows",
            Category::ZonaiDevices => "Zonai Devices",
            Category::Weapons => "Weapons",
            Category::Bows => "Bows",
            Category::Shields => "Shields",
            Category::Food => "Food",
        }
    }

    pub fn short_name(self) -> &'static str {
        match self {
            Category::Materials => "materials",
            Category::Arrows => "arrows",
            Category::ZonaiDevices => "zonai",
            Category::Weapons => "weapons",
            Category::Bows => "bows",
            Category::Shields => "shields",
            Category::Food => "food",
        }
    }
}

impl fmt::Display for Category {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone)]
pub struct PouchItem {
    pub category: Category,
    pub slot_index: usize,
    pub actor_name: String,
    pub display_name: String,
    pub subcategory: &'static str,
    /// For Materials/Arrows/Zonai/Food: stock count. For Weapons/Bows/Shields: current durability (`Content.Life`).
    pub quantity: i32,
    /// For stackables: 999. For equipment: max(base_max_durability, current_durability).
    pub max_stack: i32,
    pub stackable_safe: bool,
}

impl PouchItem {
    pub fn is_equipment(&self) -> bool {
        self.category.is_equipment()
    }

    pub fn needs_repair(&self) -> bool {
        self.is_equipment() && self.quantity < self.max_stack
    }
}

#[derive(Debug, Clone)]
pub struct ArrayDescriptor {
    pub desc_addr: u64,
    pub len: usize,
    pub ptr_a: u64,
    pub ptr_b: u64,
}

#[derive(Debug, Clone)]
pub struct StockCandidateDiag {
    pub desc: ArrayDescriptor,
    pub hash_match: bool,
    pub has_zero_in_filled: bool,
    pub is_tight_permutation: bool,
    pub dual_buffers_match: bool,
    pub perm_a: String,
    pub perm_b: String,
    pub sample_values: Vec<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorValueKind {
    I32,
    I32x100,
}

impl MirrorValueKind {
    pub fn encode_i32(self, val: i32) -> i32 {
        match self {
            MirrorValueKind::I32 => val,
            MirrorValueKind::I32x100 => val.saturating_mul(100),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            MirrorValueKind::I32 => "i32",
            MirrorValueKind::I32x100 => "i32*100",
        }
    }
}

#[derive(Debug, Clone)]
pub struct LiveLifeMirror {
    pub base_addr: u64,
    pub stride: usize,
    pub value_kind: MirrorValueKind,
}

#[derive(Debug, Clone)]
pub struct PouchHandle {
    pub category: Category,
    pub names_desc: ArrayDescriptor,
    pub stock_desc: Option<ArrayDescriptor>,
    pub stock_ambiguous: bool,
    pub stock_candidates: Vec<StockCandidateDiag>,
    pub stock_perm_a: String,
    pub stock_perm_b: String,
    pub dual_buffers_match: bool,
    /// Detected durability scale for equipment (`1` or `100`). Always `1` for stackable items.
    pub durability_scale: i32,
    /// Additional live RAM mirrors (e.g. `PouchMgr` / `PouchContent`) that must be written alongside `GameData`.
    pub live_mirrors: Vec<LiveLifeMirror>,
}

impl PouchHandle {
    pub fn slot_capacity(&self) -> usize {
        self.names_desc.len
    }

    /// Re-validate that the process is alive and the cached descriptor/String64 invariants still hold.
    pub fn validate_invariants(&self, mem: &ProcessMemory) -> Result<(), String> {
        if !is_pid_alive(mem.pid()) {
            return Err("Proses game sudah berhenti.".to_string());
        }

        let mut hdr = [0u8; 0x20];
        mem.read_exact(self.names_desc.desc_addr, &mut hdr)
            .map_err(|e| format!("Gagal membaca ulang descriptor Name: {}", e))?;
        let len1 = u64::from_le_bytes(hdr[0..8].try_into().unwrap()) as usize;
        let ptr_a = u64::from_le_bytes(hdr[8..16].try_into().unwrap());
        let len2 = u64::from_le_bytes(hdr[16..24].try_into().unwrap()) as usize;
        let ptr_b = u64::from_le_bytes(hdr[24..32].try_into().unwrap());

        if len1 != self.names_desc.len
            || len2 != self.names_desc.len
            || ptr_a != self.names_desc.ptr_a
            || ptr_b != self.names_desc.ptr_b
        {
            return Err(
                "Pointer array Name telah berubah (kemungkinan save baru dimuat). Silakan Rescan [s]."
                    .to_string(),
            );
        }

        let mut entry0 = [0u8; 0x10];
        mem.read_exact(self.names_desc.ptr_a, &mut entry0)
            .map_err(|e| format!("Gagal membaca entry 0 String64Array: {}", e))?;
        let self_ptr = u64::from_le_bytes(entry0[0..8].try_into().unwrap());
        let cap = u32::from_le_bytes(entry0[8..12].try_into().unwrap());
        if self_ptr != self.names_desc.ptr_a + NAME_STRING_OFFSET as u64 || cap != NAME_STRING_CAP {
            return Err(
                "Invarian String64Array tidak lagi valid (memori berpindah). Silakan Rescan [s]."
                    .to_string(),
            );
        }

        Ok(())
    }

    /// Read live inventory items from cached pointers (takes < 1 ms).
    /// Set `refresh_maps = false` during high-frequency real-time polling to skip `/proc/<pid>/maps` parsing.
    pub fn read_live_opts(
        &mut self,
        mem: &ProcessMemory,
        refresh_maps: bool,
    ) -> Result<Vec<PouchItem>, String> {
        self.validate_invariants(mem)?;

        let Some(ref stock_desc) = self.stock_desc else {
            return Err(format!(
                "Array nilai {} belum terkunci secara unik (ambigu atau tidak ditemukan).",
                self.category.label()
            ));
        };

        let n = self.names_desc.len;
        let names = read_string64_array(mem, self.names_desc.ptr_a, n)
            .ok_or_else(|| "Gagal membaca String64Array nama item (struktur berubah).".to_string())?;

        let mut raw_a = vec![0u8; n * 4];
        let mut raw_b = vec![0u8; n * 4];
        mem.read_exact(stock_desc.ptr_a, &mut raw_a)
            .map_err(|e| format!("Gagal membaca buffer ptr_a: {}", e))?;
        mem.read_exact(stock_desc.ptr_b, &mut raw_b)
            .map_err(|e| format!("Gagal membaca buffer ptr_b: {}", e))?;

        self.dual_buffers_match = raw_a == raw_b;

        if refresh_maps {
            if let Ok(regions) = parse_proc_maps(mem.pid()) {
                self.stock_perm_a = find_region_for_addr(&regions, stock_desc.ptr_a)
                    .map(|r| r.perms_str())
                    .unwrap_or_else(|| "????".to_string());
                self.stock_perm_b = find_region_for_addr(&regions, stock_desc.ptr_b)
                    .map(|r| r.perms_str())
                    .unwrap_or_else(|| "????".to_string());
            }
        }

        let mut items = Vec::new();
        let scale = self.durability_scale.max(1);
        for i in 0..n {
            if names[i].is_empty() {
                continue;
            }
            // For Arrows, TotK only has one active arrow type (`NormalArrow`); ignore any other locked/unused slots.
            if self.category == Category::Arrows && names[i] != "NormalArrow" {
                continue;
            }
            let qty = i32::from_le_bytes(raw_a[i * 4..i * 4 + 4].try_into().unwrap());
            // Allow 0 only for recharging/broken equipment (e.g. Master Sword); stackables must be > 0.
            if !self.category.is_equipment() && qty <= 0 {
                continue;
            }
            if self.category.is_equipment() && qty < 0 {
                continue;
            }
            let actor = names[i].clone();
            let display_name = friendly_name(&actor);
            let subcategory = classify_subcategory(&actor, self.category);
            let stackable_safe = is_stackable_safe(&actor, self.category);
            let max_stack = if self.category.is_equipment() {
                let scaled_base = base_max_durability(&actor).saturating_mul(scale);
                scaled_base.max(qty)
            } else if stackable_safe {
                DEFAULT_MAX_STACK
            } else {
                1
            };

            items.push(PouchItem {
                category: self.category,
                slot_index: i,
                actor_name: actor,
                display_name,
                subcategory,
                quantity: qty,
                max_stack,
                stackable_safe,
            });

            if self.category == Category::Arrows {
                break;
            }
        }

        Ok(items)
    }

    pub fn read_live(&mut self, mem: &ProcessMemory) -> Result<Vec<PouchItem>, String> {
        self.read_live_opts(mem, true)
    }
}

/// Read an array of `n` `sead::FixedSafeString<64>` entries (`0x50` bytes each).
pub fn read_string64_array(mem: &ProcessMemory, base_ptr: u64, n: usize) -> Option<Vec<String>> {
    let total = n.checked_mul(NAME_STRIDE)?;
    let mut raw = vec![0u8; total];
    mem.read_exact(base_ptr, &mut raw).ok()?;

    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let off = i * NAME_STRIDE;
        let ptr = u64::from_le_bytes(raw[off..off + 8].try_into().ok()?);
        let cap = u32::from_le_bytes(raw[off + 8..off + 12].try_into().ok()?);
        let expected_ptr = base_ptr.checked_add((off + NAME_STRING_OFFSET) as u64)?;
        if ptr != expected_ptr || cap != NAME_STRING_CAP {
            return None;
        }
        let text_slice = &raw[off + NAME_STRING_OFFSET..off + NAME_STRING_OFFSET + 64];
        let nul = text_slice.iter().position(|&b| b == 0).unwrap_or(64);
        let s = std::str::from_utf8(&text_slice[..nul]).ok()?;
        out.push(s.to_string());
    }
    Some(out)
}

pub fn is_stackable_safe(actor: &str, cat: Category) -> bool {
    match cat {
        Category::Materials | Category::Arrows | Category::ZonaiDevices => true,
        Category::Weapons | Category::Bows | Category::Shields => true,
        Category::Food => !actor.starts_with("Item_Cook_"),
    }
}

pub fn classify_subcategory(actor: &str, cat: Category) -> &'static str {
    match cat {
        Category::Arrows => return "Arrow",
        Category::ZonaiDevices => return "Zonai Device",
        Category::Weapons => {
            if actor.starts_with("Weapon_Lsword_") {
                return "2H Weapon";
            } else if actor.starts_with("Weapon_Spear_") {
                return "Spear";
            }
            return "1H Weapon";
        }
        Category::Bows => return "Bow",
        Category::Shields => return "Shield",
        Category::Food => {
            if actor.starts_with("Item_Cook_") {
                return "Cooked Meal";
            }
            return "Roasted/Frozen";
        }
        Category::Materials => {}
    }

    if actor.starts_with("Item_Ore_") {
        return "Gemstone/Ore";
    }
    if actor.starts_with("Item_Enemy_")
        || actor.starts_with("Item_Dragon_")
        || actor.starts_with("Item_ChuchuJelly_")
        || actor.ends_with("Horn")
        || actor.ends_with("Fang")
        || actor.ends_with("Guts")
        || actor.ends_with("Wing")
        || actor.ends_with("Tail")
        || actor.ends_with("Claw")
        || actor.ends_with("Eyeball")
    {
        return "Monster Part";
    }
    if actor.starts_with("Item_Fruit_")
        || actor.starts_with("Item_Mushroom")
        || actor.starts_with("Item_PlantGet_")
        || actor.ends_with("Fruit")
        || actor.ends_with("Flower")
        || actor.ends_with("Mushroom")
    {
        return "Flora/Fruit";
    }
    if actor.starts_with("Item_Meat_") || actor.starts_with("Item_FishGet_") {
        return "Meat/Fish";
    }
    if actor.starts_with("Animal_Insect_") || actor.starts_with("Item_InsectGet_") {
        return "Critter";
    }
    "Material"
}

/// Human-readable display name loaded from verified `data/items_en.tsv` (845 entries).
pub fn friendly_name(actor: &str) -> String {
    item_name_map()
        .get(actor)
        .map(|s| (*s).to_string())
        .unwrap_or_else(|| actor.to_string())
}
