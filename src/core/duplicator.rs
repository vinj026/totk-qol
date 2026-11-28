use std::time::{Duration, Instant};

use crate::core::inventory::{
    Category, PouchHandle, PouchItem, NAME_STRIDE, NAME_STRING_CAP, NAME_STRING_OFFSET,
};
use crate::core::memory::{ProcessMemory, WriteMethod};

const COOLDOWN_MS: u64 = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DupMode {
    Add,
    TopUp,
    Repair,
}

impl DupMode {
    pub fn label(self) -> &'static str {
        match self {
            DupMode::Add => "ADD",
            DupMode::TopUp => "TOP-UP",
            DupMode::Repair => "REPAIR",
        }
    }
}

#[derive(Debug, Clone)]
pub struct PendingTx {
    pub tx_id: u64,
    pub category: Category,
    pub slot_index: usize,
    pub actor_name: String,
    pub display_name: String,
    pub expected_qty: i32,
    pub requested_value: i32,
    pub effective_delta: i32,
    pub target_qty: i32,
    pub max_stack: i32,
    pub clamped: bool,
}

#[derive(Debug, Clone)]
pub struct TxReceipt {
    pub tx_id: u64,
    pub category: Category,
    pub slot_index: usize,
    pub display_name: String,
    pub actor_name: String,
    pub before_qty: i32,
    pub after_qty: i32,
    pub added_qty: i32,
    pub method_a: WriteMethod,
    pub method_b: WriteMethod,
}

#[derive(Debug, Clone)]
pub struct UndoEntry {
    pub category: Category,
    pub slot_index: usize,
    pub actor_name: String,
    pub display_name: String,
    pub before_qty: i32,
    pub after_qty: i32,
}

enum TxState {
    Idle,
    PendingConfirm(PendingTx),
    PendingBatch(u64, Vec<PendingTx>),
}

/// Safe duplication / top-up / repair transaction manager with optimistic pre-checks,
/// dual-buffer writes, rollback on partial failure, anti-double-trigger, and single-level undo.
pub struct Duplicator {
    next_tx_id: u64,
    state: TxState,
    cooldown_until: Option<Instant>,
    history: Vec<TxReceipt>,
    last_undo: Option<Vec<UndoEntry>>,
}

impl Duplicator {
    pub fn new() -> Self {
        Self {
            next_tx_id: 1,
            state: TxState::Idle,
            cooldown_until: None,
            history: Vec::new(),
            last_undo: None,
        }
    }

    pub fn history(&self) -> &[TxReceipt] {
        &self.history
    }

    pub fn can_undo(&self) -> bool {
        self.last_undo.as_ref().is_some_and(|v| !v.is_empty())
    }

    pub fn cancel_pending(&mut self) {
        self.state = TxState::Idle;
    }

    fn check_cooldown(&self) -> Result<(), String> {
        if let Some(until) = self.cooldown_until {
            let now = Instant::now();
            if now < until {
                let rem = (until - now).as_millis();
                return Err(format!(
                    "Proteksi anti-double-trigger aktif. Tunggu {} ms lagi.",
                    rem
                ));
            }
        }
        Ok(())
    }

    /// Single-item prepare (used by classic `--cli` mode).
    pub fn prepare(
        &mut self,
        handle: &PouchHandle,
        item: &PouchItem,
        add_qty: i32,
    ) -> Result<PendingTx, String> {
        self.check_cooldown()?;

        if handle.stock_desc.is_none() || handle.stock_ambiguous {
            return Err(
                "Mode tulis dikunci (fail-closed): alamat buffer belum terkunci secara unik."
                    .to_string(),
            );
        }
        if !item.stackable_safe {
            return Err(format!(
                "Item '{}' ({}) termasuk Non-Stack. Diblokir demi keamanan save file.",
                item.display_name, item.actor_name
            ));
        }
        if add_qty <= 0 {
            return Err("Jumlah tambahan harus lebih dari 0.".to_string());
        }
        if item.quantity <= 0 {
            return Err("Hanya item yang dimiliki (stok >= 1) yang boleh dimodifikasi.".to_string());
        }
        if item.quantity >= item.max_stack {
            return Err(format!(
                "'{}' sudah berada di batas maksimum ({}).",
                item.display_name, item.max_stack
            ));
        }

        let sum = (item.quantity as i64) + (add_qty as i64);
        let (target_qty, clamped) = if sum > item.max_stack as i64 {
            (item.max_stack, true)
        } else {
            (sum as i32, false)
        };

        let tx_id = self.next_tx_id;
        self.next_tx_id += 1;

        let pending = PendingTx {
            tx_id,
            category: item.category,
            slot_index: item.slot_index,
            actor_name: item.actor_name.clone(),
            display_name: item.display_name.clone(),
            expected_qty: item.quantity,
            requested_value: add_qty,
            effective_delta: target_qty - item.quantity,
            target_qty,
            max_stack: item.max_stack,
            clamped,
        };

        self.state = TxState::PendingConfirm(pending.clone());
        Ok(pending)
    }

    /// Single-item commit (used by classic `--cli` mode).
    pub fn commit(
        &mut self,
        mem: &ProcessMemory,
        handle: &PouchHandle,
        tx_id: u64,
    ) -> Result<TxReceipt, String> {
        let pending = match std::mem::replace(&mut self.state, TxState::Idle) {
            TxState::PendingConfirm(p) if p.tx_id == tx_id => p,
            TxState::PendingConfirm(_) | TxState::PendingBatch(_, _) => {
                return Err(
                    "Token transaksi tidak cocok (dibatalkan untuk mencegah double-trigger)."
                        .to_string(),
                );
            }
            TxState::Idle => {
                return Err(
                    "Tidak ada transaksi aktif (sudah dieksekusi atau dibatalkan).".to_string(),
                );
            }
        };

        let receipt = self.execute_single(mem, handle, &pending)?;
        self.cooldown_until = Some(Instant::now() + Duration::from_millis(COOLDOWN_MS));
        self.last_undo = Some(vec![UndoEntry {
            category: receipt.category,
            slot_index: receipt.slot_index,
            actor_name: receipt.actor_name.clone(),
            display_name: receipt.display_name.clone(),
            before_qty: receipt.before_qty,
            after_qty: receipt.after_qty,
        }]);
        self.history.push(receipt.clone());
        Ok(receipt)
    }

    /// Prepare a multi-item / multi-category batch transaction (Add, TopUp, or Repair).
    pub fn prepare_batch(
        &mut self,
        pouches: &[PouchHandle],
        items: &[&PouchItem],
        mode: DupMode,
        value: i32,
        max_stack_override: i32,
    ) -> Result<(u64, Vec<PendingTx>, Vec<String>), String> {
        self.check_cooldown()?;
        if items.is_empty() {
            return Err("Tidak ada item yang dipilih.".to_string());
        }
        if mode != DupMode::Repair && value <= 0 {
            return Err("Jumlah harus lebih dari 0.".to_string());
        }

        let batch_id = self.next_tx_id;
        self.next_tx_id += 1;

        let mut planned = Vec::new();
        let mut skipped = Vec::new();

        for item in items {
            let Some(handle) = pouches.iter().find(|h| h.category == item.category) else {
                skipped.push(format!("{} (Handle tidak ada)", item.display_name));
                continue;
            };
            if handle.stock_desc.is_none() || handle.stock_ambiguous {
                skipped.push(format!("{} (Buffer terkunci)", item.display_name));
                continue;
            }
            if !item.stackable_safe {
                skipped.push(format!("{} (Non-Stack)", item.display_name));
                continue;
            }
            if !item.is_equipment() && item.quantity <= 0 {
                skipped.push(format!("{} (Stok 0)", item.display_name));
                continue;
            }
            if item.is_equipment() && item.quantity < 0 {
                skipped.push(format!("{} (Invalid Life)", item.display_name));
                continue;
            }

            let cap = if item.is_equipment() {
                item.max_stack
            } else {
                item.max_stack.min(max_stack_override)
            };

            let (target_qty, clamped) = match mode {
                DupMode::Repair => {
                    if item.quantity >= cap {
                        skipped.push(format!("{} (Sudah Full)", item.display_name));
                        continue;
                    }
                    (cap, false)
                }
                DupMode::TopUp => {
                    let desired = value.min(cap);
                    if item.quantity >= desired {
                        skipped.push(format!("{} (Sudah >= {})", item.display_name, desired));
                        continue;
                    }
                    (desired, value > cap)
                }
                DupMode::Add => {
                    if item.quantity >= cap {
                        skipped.push(format!("{} (Sudah MAX {})", item.display_name, cap));
                        continue;
                    }
                    let sum = (item.quantity as i64) + (value as i64);
                    if sum > cap as i64 {
                        (cap, true)
                    } else {
                        (sum as i32, false)
                    }
                }
            };

            let tx_id = self.next_tx_id;
            self.next_tx_id += 1;

            planned.push(PendingTx {
                tx_id,
                category: item.category,
                slot_index: item.slot_index,
                actor_name: item.actor_name.clone(),
                display_name: item.display_name.clone(),
                expected_qty: item.quantity,
                requested_value: value,
                effective_delta: target_qty - item.quantity,
                target_qty,
                max_stack: cap,
                clamped,
            });
        }

        if planned.is_empty() {
            return Err(format!(
                "Tidak ada item yang perlu diproses ({}).",
                skipped.join(", ")
            ));
        }

        self.state = TxState::PendingBatch(batch_id, planned.clone());
        Ok((batch_id, planned, skipped))
    }

    /// Execute a previously prepared batch across one or more PouchHandle categories.
    pub fn commit_batch(
        &mut self,
        mem: &ProcessMemory,
        pouches: &[PouchHandle],
        batch_id: u64,
    ) -> Result<(Vec<TxReceipt>, Vec<String>), String> {
        let planned = match std::mem::replace(&mut self.state, TxState::Idle) {
            TxState::PendingBatch(id, list) if id == batch_id => list,
            TxState::PendingConfirm(_) | TxState::PendingBatch(_, _) => {
                return Err(
                    "Token batch tidak cocok (dibatalkan untuk mencegah double-trigger)."
                        .to_string(),
                );
            }
            TxState::Idle => {
                return Err("Tidak ada batch aktif (sudah dieksekusi atau dibatalkan).".to_string());
            }
        };

        let mut receipts = Vec::new();
        let mut errors = Vec::new();
        let mut undo_snap = Vec::new();

        for tx in &planned {
            let Some(handle) = pouches.iter().find(|h| h.category == tx.category) else {
                errors.push(format!("{}: handle kategori hilang", tx.display_name));
                continue;
            };
            match self.execute_single(mem, handle, tx) {
                Ok(r) => {
                    undo_snap.push(UndoEntry {
                        category: r.category,
                        slot_index: r.slot_index,
                        actor_name: r.actor_name.clone(),
                        display_name: r.display_name.clone(),
                        before_qty: r.before_qty,
                        after_qty: r.after_qty,
                    });
                    self.history.push(r.clone());
                    receipts.push(r);
                }
                Err(e) => errors.push(format!("{}: {}", tx.display_name, e)),
            }
        }

        if !undo_snap.is_empty() {
            self.last_undo = Some(undo_snap);
        }
        self.cooldown_until = Some(Instant::now() + Duration::from_millis(COOLDOWN_MS));
        Ok((receipts, errors))
    }

    /// Undo the last committed transaction or batch, restoring previous values safely.
    pub fn undo_last(
        &mut self,
        mem: &ProcessMemory,
        pouches: &[PouchHandle],
    ) -> Result<(Vec<TxReceipt>, Vec<String>), String> {
        self.check_cooldown()?;
        let Some(entries) = self.last_undo.take() else {
            return Err("Tidak ada transaksi terakhir yang bisa di-Undo.".to_string());
        };

        let mut receipts = Vec::new();
        let mut errors = Vec::new();

        for entry in entries {
            let Some(handle) = pouches.iter().find(|h| h.category == entry.category) else {
                errors.push(format!("{}: kategori tidak ditemukan", entry.display_name));
                continue;
            };
            let tx_id = self.next_tx_id;
            self.next_tx_id += 1;
            let revert_tx = PendingTx {
                tx_id,
                category: entry.category,
                slot_index: entry.slot_index,
                actor_name: entry.actor_name,
                display_name: entry.display_name.clone(),
                expected_qty: entry.after_qty,
                requested_value: entry.before_qty,
                effective_delta: entry.before_qty - entry.after_qty,
                target_qty: entry.before_qty,
                max_stack: entry.before_qty.max(entry.after_qty),
                clamped: false,
            };
            match self.execute_single(mem, handle, &revert_tx) {
                Ok(r) => {
                    self.history.push(r.clone());
                    receipts.push(r);
                }
                Err(e) => errors.push(format!("{}: {}", entry.display_name, e)),
            }
        }

        self.cooldown_until = Some(Instant::now() + Duration::from_millis(COOLDOWN_MS));
        Ok((receipts, errors))
    }

    /// Background auto-repair for a single damaged equipment item (Weapons/Bows/Shields).
    /// Reuses full invariant + pre-check + dual-buffer + live-mirror safety without touching manual Undo state.
    pub fn repair_single_auto(
        &self,
        mem: &ProcessMemory,
        pouches: &[PouchHandle],
        item: &PouchItem,
    ) -> Result<TxReceipt, String> {
        if !item.is_equipment() || !item.needs_repair() {
            return Err("Item tidak perlu repair.".to_string());
        }
        let Some(handle) = pouches.iter().find(|h| h.category == item.category) else {
            return Err("Handle kategori tidak ditemukan.".to_string());
        };
        let pending = PendingTx {
            tx_id: 0,
            category: item.category,
            slot_index: item.slot_index,
            actor_name: item.actor_name.clone(),
            display_name: item.display_name.clone(),
            expected_qty: item.quantity,
            requested_value: item.max_stack,
            effective_delta: item.max_stack - item.quantity,
            target_qty: item.max_stack,
            max_stack: item.max_stack,
            clamped: false,
        };
        self.execute_single(mem, handle, &pending)
    }

    fn execute_single(
        &self,
        mem: &ProcessMemory,
        handle: &PouchHandle,
        pending: &PendingTx,
    ) -> Result<TxReceipt, String> {
        handle.validate_invariants(mem)?;

        let stock_desc = handle
            .stock_desc
            .as_ref()
            .ok_or_else(|| "Buffer descriptor tidak tersedia.".to_string())?;

        if pending.slot_index >= handle.slot_capacity() {
            return Err("Indeks slot di luar kapasitas array Pouch.".to_string());
        }

        let live_actor = read_single_slot_name(mem, handle.names_desc.ptr_a, pending.slot_index)?;
        if live_actor != pending.actor_name {
            return Err(format!(
                "DIBATALKAN (Slot Berubah): Slot {} kini berisi '{}', bukan '{}'.",
                pending.slot_index, live_actor, pending.actor_name
            ));
        }

        let offset = (pending.slot_index as u64) * 4;
        let addr_a = stock_desc.ptr_a + offset;
        let addr_b = stock_desc.ptr_b + offset;

        let live_a = mem
            .read_i32(addr_a)
            .map_err(|e| format!("Gagal pre-check ptr_a: {}", e))?;
        let live_b = mem
            .read_i32(addr_b)
            .map_err(|e| format!("Gagal pre-check ptr_b: {}", e))?;

        if live_a != pending.expected_qty || live_b != pending.expected_qty {
            return Err(format!(
                "DIBATALKAN (Nilai Berubah): Ekspektasi {}, terbaca live ptr_a={}, ptr_b={}.",
                pending.expected_qty, live_a, live_b
            ));
        }

        let method_a = mem.write_i32_verified(addr_a, pending.target_qty)?;
        let method_b = match mem.write_i32_verified(addr_b, pending.target_qty) {
            Ok(m) => m,
            Err(err_b) => {
                let rb = mem.write_i32_verified(addr_a, pending.expected_qty);
                return Err(format!(
                    "Gagal menulis ptr_b ({}). Rollback ptr_a ke {}: {}",
                    err_b,
                    pending.expected_qty,
                    if rb.is_ok() { "BERHASIL" } else { "GAGAL" }
                ));
            }
        };

        // Also update any discovered live RAM mirrors (e.g. PouchMgr / PouchContent) if their live value still matches.
        for mirror in &handle.live_mirrors {
            let m_addr = mirror.base_addr + (pending.slot_index * mirror.stride) as u64;
            let expected_enc = mirror.value_kind.encode_i32(pending.expected_qty);
            let target_enc = mirror.value_kind.encode_i32(pending.target_qty);
            if mem.read_i32(m_addr).is_ok_and(|cur| cur == expected_enc) {
                let _ = mem.write_i32_verified(m_addr, target_enc);
            }
        }

        Ok(TxReceipt {
            tx_id: pending.tx_id,
            category: pending.category,
            slot_index: pending.slot_index,
            display_name: pending.display_name.clone(),
            actor_name: pending.actor_name.clone(),
            before_qty: pending.expected_qty,
            after_qty: pending.target_qty,
            added_qty: pending.effective_delta,
            method_a,
            method_b,
        })
    }
}

fn read_single_slot_name(
    mem: &ProcessMemory,
    base_ptr: u64,
    slot_index: usize,
) -> Result<String, String> {
    let entry_addr = base_ptr + (slot_index * NAME_STRIDE) as u64;
    let mut raw = [0u8; NAME_STRIDE];
    mem.read_exact(entry_addr, &mut raw)
        .map_err(|e| format!("Gagal membaca Name slot {}: {}", slot_index, e))?;

    let self_ptr = u64::from_le_bytes(raw[0..8].try_into().unwrap());
    let cap = u32::from_le_bytes(raw[8..12].try_into().unwrap());
    if self_ptr != entry_addr + NAME_STRING_OFFSET as u64 || cap != NAME_STRING_CAP {
        return Err(format!(
            "Invarian String64 rusak pada slot {} (alamat {:#x}).",
            slot_index, entry_addr
        ));
    }

    let slice = &raw[NAME_STRING_OFFSET..NAME_STRING_OFFSET + 64];
    let nul = slice.iter().position(|&b| b == 0).unwrap_or(64);
    std::str::from_utf8(&slice[..nul])
        .map(|s| s.to_string())
        .map_err(|_| format!("String nama item tidak valid pada slot {}.", slot_index))
}
