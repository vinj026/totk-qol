use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const SAVE_MAGIC: u32 = 0x0102_0304;
const HEADER_TABLE_START: usize = 0x20;
const STRING64_SIZE: usize = 64;

/// Reusable parser/writer for TotK `progress.sav` (unencrypted flat hash-table + array data).
#[derive(Debug, Clone)]
pub struct SaveFile {
    path: PathBuf,
    data: Vec<u8>,
    table: HashMap<u32, u32>,
}

impl SaveFile {
    pub fn open(path: &Path) -> Result<Self, String> {
        let data = fs::read(path)
            .map_err(|e| format!("Gagal membaca save {}: {}", path.display(), e))?;
        Self::from_bytes(path.to_path_buf(), data)
    }

    pub fn from_bytes(path: PathBuf, data: Vec<u8>) -> Result<Self, String> {
        if data.len() < HEADER_TABLE_START + 8 {
            return Err("File progress.sav terlalu kecil / rusak.".to_string());
        }
        let magic = u32::from_le_bytes(data[0..4].try_into().unwrap());
        if magic != SAVE_MAGIC {
            return Err(format!(
                "Magic progress.sav tidak valid: {:#010x} (ekspektasi {:#010x}).",
                magic, SAVE_MAGIC
            ));
        }
        let table_end = u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize;
        if table_end <= HEADER_TABLE_START || table_end > data.len() {
            return Err(format!(
                "Batas tabel hash progress.sav tidak valid ({:#x} / len {:#x}).",
                table_end,
                data.len()
            ));
        }

        let mut table = HashMap::with_capacity((table_end - HEADER_TABLE_START) / 8);
        let mut pos = HEADER_TABLE_START;
        while pos + 8 <= table_end {
            let h = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap());
            let v = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().unwrap());
            if h != 0 {
                table.insert(h, v);
            }
            pos += 8;
        }

        Ok(Self { path, data, table })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn slot_label(&self) -> String {
        self.path
            .parent()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "progress.sav".to_string())
    }

    pub fn array_offset_and_len(&self, hash: u32) -> Result<(usize, usize), String> {
        let Some(&off) = self.table.get(&hash) else {
            return Err(format!("Hash {:#010x} tidak ditemukan di progress.sav.", hash));
        };
        let off = off as usize;
        if off + 4 > self.data.len() {
            return Err(format!("Offset {:#x} di luar batas file save.", off));
        }
        let len = u32::from_le_bytes(self.data[off..off + 4].try_into().unwrap()) as usize;
        Ok((off + 4, len))
    }

    pub fn read_i32_at(&self, hash: u32, index: usize) -> Result<i32, String> {
        let (base, len) = self.array_offset_and_len(hash)?;
        if index >= len {
            return Err(format!("Indeks {} >= len {} untuk hash {:#010x}.", index, len, hash));
        }
        let pos = base + index * 4;
        if pos + 4 > self.data.len() {
            return Err("Read i32 melewati batas file save.".to_string());
        }
        Ok(i32::from_le_bytes(self.data[pos..pos + 4].try_into().unwrap()))
    }

    pub fn write_i32_at(&mut self, hash: u32, index: usize, value: i32) -> Result<(), String> {
        let (base, len) = self.array_offset_and_len(hash)?;
        if index >= len {
            return Err(format!("Indeks {} >= len {} untuk hash {:#010x}.", index, len, hash));
        }
        let pos = base + index * 4;
        if pos + 4 > self.data.len() {
            return Err("Write i32 melewati batas file save.".to_string());
        }
        self.data[pos..pos + 4].copy_from_slice(&value.to_le_bytes());
        Ok(())
    }

    pub fn read_string64_at(&self, hash: u32, index: usize) -> Result<String, String> {
        let (base, len) = self.array_offset_and_len(hash)?;
        if index >= len {
            return Err(format!("Indeks {} >= len {} untuk hash {:#010x}.", index, len, hash));
        }
        let pos = base + index * STRING64_SIZE;
        if pos + STRING64_SIZE > self.data.len() {
            return Err("Read String64 melewati batas file save.".to_string());
        }
        let slice = &self.data[pos..pos + STRING64_SIZE];
        let nul = slice.iter().position(|&b| b == 0).unwrap_or(STRING64_SIZE);
        Ok(String::from_utf8_lossy(&slice[..nul]).to_string())
    }

    pub fn write_string64_at(&mut self, hash: u32, index: usize, text: &str) -> Result<(), String> {
        let (base, len) = self.array_offset_and_len(hash)?;
        if index >= len {
            return Err(format!("Indeks {} >= len {} untuk hash {:#010x}.", index, len, hash));
        }
        let pos = base + index * STRING64_SIZE;
        if pos + STRING64_SIZE > self.data.len() {
            return Err("Write String64 melewati batas file save.".to_string());
        }
        let bytes = text.as_bytes();
        if bytes.len() >= STRING64_SIZE {
            return Err(format!("String '{}' terlalu panjang (maks 63 byte).", text));
        }
        self.data[pos..pos + STRING64_SIZE].fill(0);
        self.data[pos..pos + bytes.len()].copy_from_slice(bytes);
        Ok(())
    }

    /// Always create `<save>.bak` first, then atomically write via `.tmp` + rename.
    pub fn save_atomic_with_backup(&self) -> Result<PathBuf, String> {
        let bak_path = self.path.with_extension("sav.bak");
        fs::copy(&self.path, &bak_path)
            .map_err(|e| format!("Gagal membuat backup {}: {}", bak_path.display(), e))?;

        let tmp_path = self.path.with_extension("sav.tmp");
        fs::write(&tmp_path, &self.data)
            .map_err(|e| format!("Gagal menulis file sementara {}: {}", tmp_path.display(), e))?;
        fs::rename(&tmp_path, &self.path)
            .map_err(|e| format!("Gagal mengganti save {}: {}", self.path.display(), e))?;

        Ok(bak_path)
    }
}

/// Locate the most recently modified `progress.sav` under `<recomp_dir>/profile/save/`.
pub fn find_latest_save(recomp_dir: &Path) -> Result<PathBuf, String> {
    let save_root = recomp_dir.join("profile").join("save");
    if !save_root.is_dir() {
        return Err(format!(
            "Folder save tidak ditemukan: {}. Atur `recomp_dir` di config.toml.",
            save_root.display()
        ));
    }

    let mut best: Option<(SystemTime, PathBuf)> = None;
    let Ok(accounts) = fs::read_dir(&save_root) else {
        return Err(format!("Gagal membaca {}", save_root.display()));
    };

    for acc in accounts.flatten() {
        let acc_path = acc.path();
        if !acc_path.is_dir() {
            continue;
        }
        let Ok(slots) = fs::read_dir(&acc_path) else {
            continue;
        };
        for slot in slots.flatten() {
            let sav = slot.path().join("progress.sav");
            if sav.is_file() {
                if let Ok(meta) = fs::metadata(&sav) {
                    let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                    if best.as_ref().is_none_or(|(t, _)| mtime > *t) {
                        best = Some((mtime, sav));
                    }
                }
            }
        }
    }

    best.map(|(_, p)| p)
        .ok_or_else(|| format!("Tidak ada progress.sav di {}.", save_root.display()))
}

#[cfg(test)]
pub(crate) mod test_util {
    use super::*;

    /// Build a minimal valid synthetic `progress.sav` containing i32 and string64 arrays.
    pub fn build_mock_save(i32_arrays: &[(u32, Vec<i32>)], str_arrays: &[(u32, Vec<String>)]) -> SaveFile {
        let entry_count = i32_arrays.len() + str_arrays.len();
        let table_end = HEADER_TABLE_START + entry_count * 8;
        let mut data = vec![0u8; table_end];
        data[0..4].copy_from_slice(&SAVE_MAGIC.to_le_bytes());
        data[8..12].copy_from_slice(&(table_end as u32).to_le_bytes());

        let mut hpos = HEADER_TABLE_START;
        for (h, vals) in i32_arrays {
            let off = data.len() as u32;
            data[hpos..hpos + 4].copy_from_slice(&h.to_le_bytes());
            data[hpos + 4..hpos + 8].copy_from_slice(&off.to_le_bytes());
            hpos += 8;
            data.extend_from_slice(&(vals.len() as u32).to_le_bytes());
            for v in vals {
                data.extend_from_slice(&v.to_le_bytes());
            }
        }
        for (h, strs) in str_arrays {
            let off = data.len() as u32;
            data[hpos..hpos + 4].copy_from_slice(&h.to_le_bytes());
            data[hpos + 4..hpos + 8].copy_from_slice(&off.to_le_bytes());
            hpos += 8;
            data.extend_from_slice(&(strs.len() as u32).to_le_bytes());
            for s in strs {
                let mut slot = [0u8; STRING64_SIZE];
                let b = s.as_bytes();
                slot[..b.len()].copy_from_slice(b);
                data.extend_from_slice(&slot);
            }
        }

        SaveFile::from_bytes(PathBuf::from("mock_slot/progress.sav"), data).unwrap()
    }
}
