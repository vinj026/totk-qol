use std::path::Path;

use crate::core::inventory::friendly_name;
use crate::core::save_file::{find_latest_save, SaveFile};

// Official TotK GameData MurmurHash3 hashes for Pouch.Food.Content.*
pub const HASH_FOOD_NAME: u32 = 0x7c0f_89ad;
pub const HASH_FOOD_STOCK: u32 = 0x2a95_2a60;
pub const HASH_FOOD_EFFECT_TYPE: u32 = 0x6f74_3e98;
pub const HASH_FOOD_EFFECT_LEVEL: u32 = 0x904a_7213;
pub const HASH_FOOD_EFFECT_TIME: u32 = 0xf097_cefa;
pub const HASH_FOOD_LIFE_RECOVER: u32 = 0x9d3b_5847;
pub const HASH_FOOD_PRICE: u32 = 0x2e47_0848;
pub const HASH_FOOD_MATERIAL: u32 = 0x919a_d411;

/// MurmurHash3 of `"LifeRepair"` (Gloom Recovery, verified from live TotK v1.4.3 progress.sav).
pub const EFFECT_LIFE_REPAIR: i32 = 0x0345_9853;
/// TotK in-game Food pouch UI limit (60 active meal slots out of 120 array capacity).
pub const MAX_FOOD_UI_SLOTS: usize = 60;

#[derive(Debug, Clone)]
pub struct CloneReport {
    pub slot_label: String,
    pub item_name: String,
    pub cloned_count: usize,
    pub total_used: usize,
}

#[derive(Debug, Clone)]
pub struct SaveFoodEntry {
    pub slot: usize,
    pub actor_name: String,
    pub display_name: String,
    pub stock: i32,
    pub is_cooked: bool,
}

pub fn list_save_food(recomp_dir: &Path) -> Result<(String, Vec<SaveFoodEntry>), String> {
    let sav_path = find_latest_save(recomp_dir)?;
    let save = SaveFile::open(&sav_path)?;
    let (_, len) = save.array_offset_and_len(HASH_FOOD_NAME)?;
    let cap = len.min(MAX_FOOD_UI_SLOTS);
    let mut out = Vec::new();
    for i in 0..cap {
        let actor = save.read_string64_at(HASH_FOOD_NAME, i)?;
        if actor.is_empty() {
            continue;
        }
        let stock = save.read_i32_at(HASH_FOOD_STOCK, i).unwrap_or(1);
        out.push(SaveFoodEntry {
            slot: i,
            display_name: friendly_name(&actor),
            is_cooked: actor.starts_with("Item_Cook_"),
            actor_name: actor,
            stock,
        });
    }
    Ok((save.slot_label(), out))
}

/// Clone an existing cooked meal slot (all 8 parallel fields + 5 MaterialName ingredients)
/// into up to `count` empty slots in the newest `progress.sav`.
pub fn clone_cooked_meal_in_save(
    recomp_dir: &Path,
    source_slot: usize,
    count: usize,
) -> Result<CloneReport, String> {
    if count == 0 {
        return Err("Jumlah clone harus >= 1.".to_string());
    }
    let sav_path = find_latest_save(recomp_dir)?;
    let mut save = SaveFile::open(&sav_path)?;
    let report = clone_cooked_meal_inner(&mut save, source_slot, count)?;
    save.save_atomic_with_backup()?;
    Ok(report)
}

/// Inject `count` slots of Cooked Sundelion (`Sunny Fried Wild Greens`, +15 Gloom Hearts)
/// into empty slots in the newest `progress.sav`.
pub fn inject_sundelion_template_in_save(
    recomp_dir: &Path,
    count: usize,
) -> Result<CloneReport, String> {
    if count == 0 {
        return Err("Jumlah template harus >= 1.".to_string());
    }
    let sav_path = find_latest_save(recomp_dir)?;
    let mut save = SaveFile::open(&sav_path)?;
    let report = inject_sundelion_inner(&mut save, count)?;
    save.save_atomic_with_backup()?;
    Ok(report)
}

fn find_empty_slots(save: &SaveFile, limit: usize) -> Result<(Vec<usize>, usize), String> {
    let (_, len) = save.array_offset_and_len(HASH_FOOD_NAME)?;
    let cap = len.min(MAX_FOOD_UI_SLOTS);
    let mut empties = Vec::new();
    let mut used = 0usize;
    for i in 0..cap {
        let nm = save.read_string64_at(HASH_FOOD_NAME, i)?;
        if nm.is_empty() {
            if empties.len() < limit {
                empties.push(i);
            }
        } else {
            used += 1;
        }
    }
    Ok((empties, used))
}

fn clone_cooked_meal_inner(
    save: &mut SaveFile,
    source_slot: usize,
    count: usize,
) -> Result<CloneReport, String> {
    let actor = save.read_string64_at(HASH_FOOD_NAME, source_slot)?;
    if actor.is_empty() {
        return Err(format!(
            "Slot #{} kosong di {} (pastikan sudah Save di game dulu!).",
            source_slot,
            save.slot_label()
        ));
    }

    let stock = save.read_i32_at(HASH_FOOD_STOCK, source_slot)?;
    let eff_type = save.read_i32_at(HASH_FOOD_EFFECT_TYPE, source_slot)?;
    let eff_level = save.read_i32_at(HASH_FOOD_EFFECT_LEVEL, source_slot)?;
    let eff_time = save.read_i32_at(HASH_FOOD_EFFECT_TIME, source_slot)?;
    let life_rec = save.read_i32_at(HASH_FOOD_LIFE_RECOVER, source_slot)?;
    let price = save.read_i32_at(HASH_FOOD_PRICE, source_slot)?;

    let mut mats = Vec::with_capacity(5);
    for m in 0..5 {
        mats.push(save.read_string64_at(HASH_FOOD_MATERIAL, source_slot * 5 + m)?);
    }

    let (empties, used) = find_empty_slots(save, count)?;
    if empties.is_empty() {
        return Err("Tas Food sudah penuh (60/60 slot).".to_string());
    }

    for &dst in &empties {
        save.write_string64_at(HASH_FOOD_NAME, dst, &actor)?;
        save.write_i32_at(HASH_FOOD_STOCK, dst, stock.max(1))?;
        save.write_i32_at(HASH_FOOD_EFFECT_TYPE, dst, eff_type)?;
        save.write_i32_at(HASH_FOOD_EFFECT_LEVEL, dst, eff_level)?;
        save.write_i32_at(HASH_FOOD_EFFECT_TIME, dst, eff_time)?;
        save.write_i32_at(HASH_FOOD_LIFE_RECOVER, dst, life_rec)?;
        save.write_i32_at(HASH_FOOD_PRICE, dst, price)?;
        for (m, mat) in mats.iter().enumerate() {
            save.write_string64_at(HASH_FOOD_MATERIAL, dst * 5 + m, mat)?;
        }
    }

    Ok(CloneReport {
        slot_label: save.slot_label(),
        item_name: friendly_name(&actor),
        cloned_count: empties.len(),
        total_used: used + empties.len(),
    })
}

fn inject_sundelion_inner(save: &mut SaveFile, count: usize) -> Result<CloneReport, String> {
    let (empties, used) = find_empty_slots(save, count)?;
    if empties.is_empty() {
        return Err("Tas Food sudah penuh (60/60 slot).".to_string());
    }

    for &dst in &empties {
        save.write_string64_at(HASH_FOOD_NAME, dst, "Item_Cook_B_01")?;
        save.write_i32_at(HASH_FOOD_STOCK, dst, 1)?;
        save.write_i32_at(HASH_FOOD_EFFECT_TYPE, dst, EFFECT_LIFE_REPAIR)?;
        // 60 quarter-hearts = 15 Gloom Hearts recovered (5x Sundelion).
        save.write_i32_at(HASH_FOOD_EFFECT_LEVEL, dst, 60)?;
        save.write_i32_at(HASH_FOOD_EFFECT_TIME, dst, 0)?;
        save.write_i32_at(HASH_FOOD_LIFE_RECOVER, dst, 0)?;
        save.write_i32_at(HASH_FOOD_PRICE, dst, 55)?;
        for m in 0..5 {
            save.write_string64_at(HASH_FOOD_MATERIAL, dst * 5 + m, "Item_PlantGet_R")?;
        }
    }

    Ok(CloneReport {
        slot_label: save.slot_label(),
        item_name: "Sunny Fried Wild Greens (+15 Gloom)".to_string(),
        cloned_count: empties.len(),
        total_used: used + empties.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::save_file::test_util::build_mock_save;

    fn mock_food_save() -> SaveFile {
        let mut names = vec![String::new(); 10];
        names[0] = "Item_Cook_B_01".to_string();
        let mut mats = vec![String::new(); 50];
        for m in 0..5 {
            mats[m] = "Item_PlantGet_R".to_string();
        }
        let mut stock = vec![0; 10];
        stock[0] = 1;
        let mut eff_type = vec![0; 10];
        eff_type[0] = EFFECT_LIFE_REPAIR;
        let mut eff_lvl = vec![0; 10];
        eff_lvl[0] = 36;
        let eff_time = vec![0; 10];
        let life = vec![0; 10];
        let mut price = vec![0; 10];
        price[0] = 33;

        build_mock_save(
            &[
                (HASH_FOOD_STOCK, stock),
                (HASH_FOOD_EFFECT_TYPE, eff_type),
                (HASH_FOOD_EFFECT_LEVEL, eff_lvl),
                (HASH_FOOD_EFFECT_TIME, eff_time),
                (HASH_FOOD_LIFE_RECOVER, life),
                (HASH_FOOD_PRICE, price),
            ],
            &[(HASH_FOOD_NAME, names), (HASH_FOOD_MATERIAL, mats)],
        )
    }

    #[test]
    fn clone_and_inject_food_work_accurately() {
        let mut save = mock_food_save();
        let rep = clone_cooked_meal_inner(&mut save, 0, 3).unwrap();
        assert_eq!(rep.cloned_count, 3);
        assert_eq!(save.read_string64_at(HASH_FOOD_NAME, 3).unwrap(), "Item_Cook_B_01");
        assert_eq!(save.read_i32_at(HASH_FOOD_EFFECT_LEVEL, 3).unwrap(), 36);
        assert_eq!(save.read_string64_at(HASH_FOOD_MATERIAL, 3 * 5 + 4).unwrap(), "Item_PlantGet_R");

        let rep2 = inject_sundelion_inner(&mut save, 2).unwrap();
        assert_eq!(rep2.cloned_count, 2);
        assert_eq!(save.read_i32_at(HASH_FOOD_EFFECT_LEVEL, 4).unwrap(), 60);
        assert_eq!(save.read_i32_at(HASH_FOOD_EFFECT_TYPE, 5).unwrap(), EFFECT_LIFE_REPAIR);
    }
}
