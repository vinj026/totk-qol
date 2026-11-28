use std::collections::{BTreeSet, HashMap};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Clear, Paragraph, Row, Table, TableState, Wrap};
use ratatui::{Frame, Terminal};

use crate::core::config::AppConfig;
use crate::core::duplicator::{DupMode, Duplicator, PendingTx};
use crate::core::inventory::{Category, PouchItem};
use crate::core::memory::ProcessMemory;
use crate::core::process::{self_vm_rss_kib, ProcessInfo};
use crate::core::save_file::find_latest_save;
use crate::core::scanner::{scan_pouches, ScanReport};
use crate::features::food_cloner::{
    clone_cooked_meal_in_save, inject_sundelion_template_in_save,
};
use crate::features::totk_ini::toggle_gameplay_tweaks;
use crate::ui::text_input::TextInput;

const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;
const LIVE_POLL_INTERVAL: Duration = Duration::from_millis(350);

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

unsafe extern "C" {
    fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
}

extern "C" fn handle_termination_signal(_sig: i32) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UiTab {
    Materials = 0,
    ZonaiDevices = 1,
    EquipmentRepair = 2,
    Food = 3,
}

impl UiTab {
    const ALL: [UiTab; 4] = [
        UiTab::Materials,
        UiTab::ZonaiDevices,
        UiTab::EquipmentRepair,
        UiTab::Food,
    ];

    fn from_index(idx: usize) -> Self {
        Self::ALL[idx % Self::ALL.len()]
    }

    fn index(self) -> usize {
        self as usize
    }

    fn label(self) -> &'static str {
        match self {
            UiTab::Materials => "Materials",
            UiTab::ZonaiDevices => "Zonai",
            UiTab::EquipmentRepair => "Equip",
            UiTab::Food => "Food",
        }
    }

    fn categories(self) -> &'static [Category] {
        match self {
            UiTab::Materials => &[Category::Materials],
            UiTab::ZonaiDevices => &[Category::ZonaiDevices],
            UiTab::EquipmentRepair => &[Category::Weapons, Category::Bows, Category::Shields],
            UiTab::Food => &[Category::Food],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    Table,
    Search,
    Quantity,
}

#[derive(Debug, Clone)]
enum SaveFoodOp {
    CloneSlot { slot: usize, name: String, count: usize },
    InjectSundelion { count: usize },
}

#[derive(Debug, Clone)]
struct ConfirmModal {
    title: String,
    batch_id: u64,
    planned: Vec<PendingTx>,
    skipped: Vec<String>,
    save_op: Option<(String, SaveFoodOp)>,
}

#[derive(Debug, Clone, Default)]
struct ClickAreas {
    tabs: [Rect; 4],
    search: Rect,
    btn_low_stock: Rect,
    table: Rect,
    presets: [Rect; 4],
    btn_mode: Rect,
    qty_input: Rect,
    btn_execute: Rect,
    btn_quick_action: Rect,
    btn_arrow: Rect,
    btn_undo: Rect,
    btn_refresh: Rect,
    btn_rescan: Rect,
    btn_auto_repair: Rect,
    modal_confirm: Rect,
    modal_cancel: Rect,
}

struct App {
    proc_info: ProcessInfo,
    mem: ProcessMemory,
    config: AppConfig,
    read_only: bool,
    report: ScanReport,
    active_tab: UiTab,
    items: Vec<PouchItem>,
    arrow_item: Option<PouchItem>,
    critical_eq_count: usize,
    notified_critical: BTreeSet<(u8, usize, String)>,
    auto_repair: bool,
    auto_repair_cooldown: HashMap<(u8, usize), Instant>,
    pending_auto_verify: HashMap<(u8, usize), (String, i32, i32)>,
    table_state: TableState,
    cart: BTreeSet<(u8, usize)>,
    focus: Focus,
    mode: DupMode,
    preset_idx: usize,
    low_stock_only: bool,
    search: TextInput,
    qty_input: TextInput,
    duplicator: Duplicator,
    modal: Option<ConfirmModal>,
    logs: Vec<(Color, String)>,
    status_bar: (Color, String),
    areas: ClickAreas,
    last_click: Option<(Instant, usize)>,
    last_live_poll: Instant,
    live_sync_error: bool,
    should_quit: bool,
}

fn cat_key(c: Category) -> u8 {
    match c {
        Category::Materials => 0,
        Category::Arrows => 1,
        Category::ZonaiDevices => 2,
        Category::Weapons => 3,
        Category::Bows => 4,
        Category::Shields => 5,
        Category::Food => 6,
    }
}

impl App {
    fn new(
        proc_info: ProcessInfo,
        mem: ProcessMemory,
        config: AppConfig,
        read_only: bool,
    ) -> Result<Self, String> {
        let report = scan_pouches(&mem, &Category::ALL_SCAN_TARGETS)?;
        let default_qty = config.presets[1].to_string(); // Default 10
        let init_msg = format!(
            "Scan OK ({:.2}s) | {} pouch aktif.",
            report.elapsed.as_secs_f64(),
            report.pouches.len()
        );
        let mut app = Self {
            proc_info,
            mem,
            config,
            read_only,
            report,
            active_tab: UiTab::Materials,
            items: Vec::new(),
            arrow_item: None,
            critical_eq_count: 0,
            notified_critical: BTreeSet::new(),
            auto_repair: false,
            auto_repair_cooldown: HashMap::new(),
            pending_auto_verify: HashMap::new(),
            table_state: TableState::default(),
            cart: BTreeSet::new(),
            focus: Focus::Table,
            mode: DupMode::Add,
            preset_idx: 1,
            low_stock_only: false,
            search: TextInput::new("", false, 48),
            qty_input: TextInput::new(&default_qty, true, 4),
            duplicator: Duplicator::new(),
            modal: None,
            logs: Vec::new(),
            status_bar: (Color::Green, init_msg.clone()),
            areas: ClickAreas::default(),
            last_click: None,
            last_live_poll: Instant::now(),
            live_sync_error: false,
            should_quit: false,
        };
        app.push_log(Color::White, init_msg);
        app.refresh_live(true);
        Ok(app)
    }

    fn set_status(&mut self, color: Color, msg: impl Into<String>) {
        let s = msg.into();
        self.status_bar = (color, s.clone());
        self.push_log(color, s);
    }

    fn push_log(&mut self, color: Color, msg: impl Into<String>) {
        self.logs.push((color, msg.into()));
        if self.logs.len() > 40 {
            self.logs.remove(0);
        }
    }

    fn effective_mode(&self) -> DupMode {
        if self.active_tab == UiTab::EquipmentRepair {
            DupMode::Repair
        } else {
            self.mode
        }
    }

    fn preview_target(&self, it: &PouchItem) -> (i32, i32, i32) {
        let cap = if it.is_equipment() {
            it.max_stack
        } else {
            it.max_stack.min(self.config.max_stack)
        };
        let qty = self.parsed_qty().unwrap_or(0);
        let target = match self.effective_mode() {
            DupMode::Repair => cap,
            DupMode::TopUp => qty.min(cap).max(it.quantity),
            DupMode::Add => ((it.quantity as i64) + (qty as i64)).min(cap as i64) as i32,
        };
        (target, target - it.quantity, cap)
    }

    fn filtered_indices(&self) -> Vec<usize> {
        let q = self.search.value().trim().to_lowercase();
        self.items
            .iter()
            .enumerate()
            .filter(|(_, it)| {
                if self.low_stock_only {
                    if it.is_equipment() {
                        if !it.needs_repair() {
                            return false;
                        }
                    } else if it.quantity >= 10 {
                        return false;
                    }
                }
                q.is_empty()
                    || it.display_name.to_lowercase().contains(&q)
                    || it.actor_name.to_lowercase().contains(&q)
                    || it.subcategory.to_lowercase().contains(&q)
                    || it.slot_index.to_string() == q
            })
            .map(|(idx, _)| idx)
            .collect()
    }

    fn clamp_table_selection(&mut self) {
        let count = self.filtered_indices().len();
        if count == 0 {
            self.table_state.select(None);
        } else {
            let cur = self.table_state.selected().unwrap_or(0);
            self.table_state.select(Some(cur.min(count - 1)));
        }
    }

    fn refresh_live(&mut self, manual: bool) {
        let prev_selected_key = self
            .highlighted_item()
            .map(|it| (cat_key(it.category), it.slot_index));

        let cats = self.active_tab.categories();
        let mut collected = Vec::new();
        let mut all_eq = Vec::new();
        let mut had_err = None;
        let mut latest_arrow = None;

        for handle in &mut self.report.pouches {
            if handle.category == Category::Arrows {
                if let Ok(list) = handle.read_live_opts(&self.mem, false) {
                    latest_arrow = list.into_iter().next();
                }
                continue;
            }
            let in_tab = cats.contains(&handle.category);
            if !in_tab && !handle.category.is_equipment() {
                continue;
            }
            match handle.read_live_opts(&self.mem, manual && in_tab) {
                Ok(mut list) => {
                    if handle.category.is_equipment() {
                        all_eq.extend(list.iter().cloned());
                    }
                    if in_tab {
                        collected.append(&mut list);
                    }
                }
                Err(e) if in_tab => had_err = Some(e),
                Err(_) => {}
            }
        }

        self.arrow_item = latest_arrow;
        self.check_equipment_notifications(&all_eq);
        self.run_auto_repair(&all_eq);
        self.last_live_poll = Instant::now();

        if let Some(e) = had_err {
            if manual || !self.live_sync_error {
                self.set_status(Color::Red, format!("[ERROR] Live-Sync: {}", e));
            }
            self.live_sync_error = true;
            if collected.is_empty() {
                return;
            }
        } else {
            self.live_sync_error = false;
        }

        let changed = self.items.len() != collected.len()
            || self.items.iter().zip(collected.iter()).any(|(a, b)| {
                a.category != b.category
                    || a.slot_index != b.slot_index
                    || a.quantity != b.quantity
                    || a.actor_name != b.actor_name
            });

        if !changed && !manual {
            return;
        }

        self.items = collected;
        let valid_keys: BTreeSet<(u8, usize)> = self
            .items
            .iter()
            .map(|it| (cat_key(it.category), it.slot_index))
            .collect();
        self.cart.retain(|k| valid_keys.contains(k));

        if let Some(prev_key) = prev_selected_key {
            let filtered = self.filtered_indices();
            if let Some(pos) = filtered.iter().position(|&idx| {
                let it = &self.items[idx];
                (cat_key(it.category), it.slot_index) == prev_key
            }) {
                self.table_state.select(Some(pos));
                return;
            }
        }
        self.clamp_table_selection();
    }

    fn check_equipment_notifications(&mut self, all_eq: &[PouchItem]) {
        let mut active_keys = BTreeSet::new();
        let mut newly_critical = Vec::new();

        for it in all_eq {
            if is_critical_durability(it.quantity, it.max_stack) {
                let key = (cat_key(it.category), it.slot_index, it.actor_name.clone());
                if !self.notified_critical.contains(&key) {
                    newly_critical.push(it);
                }
                active_keys.insert(key);
            }
        }

        self.critical_eq_count = active_keys.len();
        self.notified_critical.retain(|k| active_keys.contains(k));

        if !newly_critical.is_empty() {
            let summary: Vec<String> = newly_critical
                .iter()
                .map(|it| format!("{} ({}/{})", it.display_name, it.quantity, it.max_stack))
                .collect();
            let body = format!("{} — lepas equip & repair!", summary.join(", "));
            send_desktop_notify("TotK: Equipment Hampir Pecah!", &body);
            self.set_status(Color::Red, format!("[REPAIR] {}", summary.join(", ")));
            for it in newly_critical {
                self.notified_critical
                    .insert((cat_key(it.category), it.slot_index, it.actor_name.clone()));
            }
        }
    }

    fn toggle_auto_repair(&mut self) {
        if self.read_only {
            self.set_status(Color::Yellow, "[INFO] Auto-Repair tidak aktif di mode --read-only.");
            return;
        }
        self.auto_repair = !self.auto_repair;
        self.auto_repair_cooldown.clear();
        self.pending_auto_verify.clear();
        if self.auto_repair {
            self.set_status(
                Color::Green,
                "[AUTO-REPAIR ON] Ganti senjata/bow/shield sebentar di game -> otomatis full!",
            );
        } else {
            self.set_status(Color::DarkGray, "[AUTO-REPAIR OFF]");
        }
    }

    fn run_auto_repair(&mut self, all_eq: &[PouchItem]) {
        if !self.auto_repair || self.read_only || self.modal.is_some() {
            return;
        }

        // First verify previously auto-repaired slots (only announce if value stuck, i.e., item was unequipped).
        let pending_keys: Vec<(u8, usize)> = self.pending_auto_verify.keys().copied().collect();
        for key in pending_keys {
            if let Some((name, before, target)) = self.pending_auto_verify.remove(&key) {
                let stuck = all_eq.iter().any(|it| {
                    (cat_key(it.category), it.slot_index) == key && it.quantity >= target
                });
                if stuck {
                    let msg = format!("{} ({} -> {})", name, before, target);
                    self.set_status(Color::Green, format!("[AUTO-REPAIR] {}", msg));
                    send_desktop_notify_urgency("normal", "TotK: Auto-Repair OK", &msg);
                }
            }
        }

        let now = Instant::now();
        let cooldown = Duration::from_millis(2500);

        for it in all_eq {
            if !it.needs_repair() || it.quantity <= 0 {
                continue;
            }
            let key = (cat_key(it.category), it.slot_index);
            if self
                .auto_repair_cooldown
                .get(&key)
                .is_some_and(|&t| now.duration_since(t) < cooldown)
            {
                continue;
            }
            if let Ok(r) = self
                .duplicator
                .repair_single_auto(&self.mem, &self.report.pouches, it)
            {
                self.auto_repair_cooldown.insert(key, now);
                self.pending_auto_verify
                    .insert(key, (r.display_name, r.before_qty, r.after_qty));
            }
        }
    }

    fn poll_live_tick(&mut self) {
        if self.modal.is_some() {
            return;
        }
        if self.last_live_poll.elapsed() >= LIVE_POLL_INTERVAL {
            self.refresh_live(false);
        }
    }

    fn rescan(&mut self) {
        self.cart.clear();
        self.duplicator.cancel_pending();
        self.modal = None;
        self.live_sync_error = false;
        match scan_pouches(&self.mem, &Category::ALL_SCAN_TARGETS) {
            Ok(rep) => {
                let secs = rep.elapsed.as_secs_f64();
                let n = rep.pouches.len();
                self.report = rep;
                self.set_status(
                    Color::Green,
                    format!("[OK] Rescan selesai ({:.2}s) | {} pouch.", secs, n),
                );
                self.refresh_live(true);
            }
            Err(e) => self.set_status(Color::Red, format!("[ERROR] Rescan gagal: {}", e)),
        }
    }

    fn switch_tab(&mut self, tab: UiTab) {
        if tab != self.active_tab {
            self.active_tab = tab;
            self.cart.clear();
            self.search.clear();
            self.focus = Focus::Table;
            self.table_state.select(Some(0));
            self.refresh_live(true);
        }
    }

    fn highlighted_item(&self) -> Option<&PouchItem> {
        let filtered = self.filtered_indices();
        let row = self.table_state.selected()?;
        let idx = *filtered.get(row)?;
        self.items.get(idx)
    }

    fn toggle_current_cart(&mut self) {
        if let Some(it) = self.highlighted_item() {
            let key = (cat_key(it.category), it.slot_index);
            if !self.cart.remove(&key) {
                self.cart.insert(key);
            }
        }
    }

    fn selected_items_owned(&self) -> Vec<PouchItem> {
        if !self.cart.is_empty() {
            self.items
                .iter()
                .filter(|it| self.cart.contains(&(cat_key(it.category), it.slot_index)))
                .cloned()
                .collect()
        } else if let Some(it) = self.highlighted_item() {
            vec![it.clone()]
        } else {
            Vec::new()
        }
    }

    fn parsed_qty(&self) -> Option<i32> {
        self.qty_input
            .value()
            .trim()
            .parse::<i32>()
            .ok()
            .filter(|&v| v > 0)
    }

    fn select_preset(&mut self, idx: usize) {
        self.preset_idx = idx % 4;
        let val = self.config.presets[self.preset_idx];
        self.qty_input.set_value(&val.to_string());
    }

    fn toggle_mode(&mut self) {
        if self.active_tab == UiTab::EquipmentRepair {
            return;
        }
        self.mode = match self.mode {
            DupMode::Add => DupMode::TopUp,
            DupMode::TopUp | DupMode::Repair => DupMode::Add,
        };
        self.set_status(Color::Cyan, format!("Mode: [{}]", self.mode.label()));
    }

    fn open_confirm_modal(
        &mut self,
        override_items: Option<Vec<PouchItem>>,
        override_mode: Option<DupMode>,
        override_val: Option<i32>,
        custom_title: Option<&str>,
    ) {
        if self.read_only {
            self.set_status(Color::Yellow, "[INFO] Mode --read-only aktif.");
            return;
        }
        self.refresh_live(false);

        let mode = override_mode.unwrap_or_else(|| self.effective_mode());
        let val = match override_val {
            Some(v) => v,
            None if mode == DupMode::Repair => 0,
            None => match self.parsed_qty() {
                Some(v) => v,
                None => {
                    self.set_status(Color::Red, "[ERROR] Jumlah harus angka > 0.");
                    return;
                }
            },
        };
        let targets = override_items.unwrap_or_else(|| self.selected_items_owned());
        if targets.is_empty() {
            self.set_status(Color::Yellow, "[INFO] Tidak ada item yang dipilih.");
            return;
        }

        // On Food tab, pressing Enter on a Cooked Meal (non-stackable) opens the progress.sav Clone modal.
        if self.active_tab == UiTab::Food
            && override_mode.is_none()
            && targets.len() == 1
            && !targets[0].stackable_safe
        {
            self.open_save_food_modal(SaveFoodOp::CloneSlot {
                slot: targets[0].slot_index,
                name: targets[0].display_name.clone(),
                count: (val as usize).clamp(1, 30),
            });
            return;
        }

        let refs: Vec<&PouchItem> = targets.iter().collect();

        match self
            .duplicator
            .prepare_batch(&self.report.pouches, &refs, mode, val, self.config.max_stack)
        {
            Ok((batch_id, planned, skipped)) => {
                let title = custom_title
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| format!("Konfirmasi {} (#{})", mode.label(), batch_id));
                self.modal = Some(ConfirmModal {
                    title,
                    batch_id,
                    planned,
                    skipped,
                    save_op: None,
                });
            }
            Err(e) => self.set_status(Color::Yellow, format!("[INFO] {}", e)),
        }
    }

    fn open_save_food_modal(&mut self, op: SaveFoodOp) {
        if self.read_only {
            self.set_status(Color::Yellow, "[INFO] Mode --read-only aktif.");
            return;
        }
        let slot_label = match find_latest_save(&self.config.recomp_dir) {
            Ok(p) => p
                .parent()
                .and_then(|d| d.file_name())
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "progress.sav".to_string()),
            Err(e) => {
                self.set_status(Color::Red, format!("[ERROR] {}", e));
                return;
            }
        };
        let title = match &op {
            SaveFoodOp::CloneSlot { .. } => "Clone Cooked Meal (progress.sav)".to_string(),
            SaveFoodOp::InjectSundelion { .. } => "Template Cooked Sundelion (progress.sav)".to_string(),
        };
        self.modal = Some(ConfirmModal {
            title,
            batch_id: 0,
            planned: Vec::new(),
            skipped: Vec::new(),
            save_op: Some((slot_label, op)),
        });
    }

    fn trigger_arrow_topup(&mut self) {
        self.refresh_live(false);
        let Some(arrow) = self.arrow_item.clone() else {
            self.set_status(
                Color::Yellow,
                "[INFO] Normal Arrow tidak ditemukan (pastikan punya >=1 panah lalu [s] Rescan).",
            );
            return;
        };
        self.open_confirm_modal(
            Some(vec![arrow]),
            Some(DupMode::TopUp),
            Some(999),
            Some("Top-Up Normal Arrow -> 999"),
        );
    }

    fn trigger_context_quick_action(&mut self) {
        self.refresh_live(false);
        match self.active_tab {
            UiTab::ZonaiDevices => {
                let all_owned = self.items.clone();
                self.open_confirm_modal(
                    Some(all_owned),
                    Some(DupMode::TopUp),
                    Some(20),
                    Some("Top-Up All Zonai -> 20"),
                );
            }
            UiTab::EquipmentRepair => {
                let all_eq = self.items.clone();
                self.open_confirm_modal(
                    Some(all_eq),
                    Some(DupMode::Repair),
                    Some(0),
                    Some("Repair All Damaged Equipment"),
                );
            }
            UiTab::Materials => {
                let low: Vec<PouchItem> = self
                    .items
                    .iter()
                    .filter(|it| it.quantity < 20)
                    .cloned()
                    .collect();
                self.open_confirm_modal(
                    Some(low),
                    Some(DupMode::TopUp),
                    Some(20),
                    Some("Top-Up Materials (<20) -> 20"),
                );
            }
            UiTab::Food => {
                let count = self.parsed_qty().unwrap_or(5).clamp(1, 20) as usize;
                self.open_save_food_modal(SaveFoodOp::InjectSundelion { count });
            }
        }
    }

    fn confirm_modal_execute(&mut self) {
        let Some(modal) = self.modal.take() else {
            return;
        };
        if let Some((_, op)) = modal.save_op {
            let res = match op {
                SaveFoodOp::CloneSlot { slot, count, .. } => {
                    clone_cooked_meal_in_save(&self.config.recomp_dir, slot, count)
                }
                SaveFoodOp::InjectSundelion { count } => {
                    inject_sundelion_template_in_save(&self.config.recomp_dir, count)
                }
            };
            match res {
                Ok(rep) => self.set_status(
                    Color::Green,
                    format!(
                        "[SAVE OK] +{} {} -> {} ({}/60). Load Save di game!",
                        rep.cloned_count, rep.item_name, rep.slot_label, rep.total_used
                    ),
                ),
                Err(e) => self.set_status(Color::Red, format!("[ERROR] Save Food: {}", e)),
            }
            return;
        }
        match self
            .duplicator
            .commit_batch(&self.mem, &self.report.pouches, modal.batch_id)
        {
            Ok((receipts, errors)) => {
                let mut last_ok = None;
                for r in &receipts {
                    let sign = if r.added_qty >= 0 { "+" } else { "" };
                    let msg = format!(
                        "[OK] {} ({} -> {}, {}{})",
                        r.display_name, r.before_qty, r.after_qty, sign, r.added_qty
                    );
                    self.push_log(Color::Green, msg.clone());
                    last_ok = Some(msg);
                }
                let mut last_err = None;
                for err in errors {
                    let msg = format!("[ERROR] {}", err);
                    self.push_log(Color::Red, msg.clone());
                    last_err = Some(msg);
                }
                if let Some(err) = last_err {
                    self.status_bar = (Color::Red, err);
                } else if let Some(ok) = last_ok {
                    let summary = if receipts.len() > 1 {
                        format!("[OK] {} item diperbarui.", receipts.len())
                    } else {
                        ok
                    };
                    self.status_bar = (Color::Green, summary);
                }
                if !receipts.is_empty() {
                    self.cart.clear();
                    self.refresh_live(true);
                }
            }
            Err(e) => self.set_status(Color::Red, format!("[ERROR] Eksekusi gagal: {}", e)),
        }
    }

    fn cancel_modal(&mut self) {
        if self.modal.take().is_some() {
            self.duplicator.cancel_pending();
            self.set_status(Color::DarkGray, "Transaksi dibatalkan.");
        }
    }

    fn perform_undo(&mut self) {
        if self.read_only {
            self.set_status(Color::Yellow, "[INFO] Mode --read-only aktif.");
            return;
        }
        match self.duplicator.undo_last(&self.mem, &self.report.pouches) {
            Ok((receipts, errors)) => {
                for r in &receipts {
                    self.push_log(
                        Color::Cyan,
                        format!("[UNDO] {} ({} -> {})", r.display_name, r.before_qty, r.after_qty),
                    );
                }
                if !errors.is_empty() {
                    self.set_status(Color::Red, format!("[ERROR] Undo: {}", errors.join("; ")));
                } else if !receipts.is_empty() {
                    self.status_bar = (
                        Color::Cyan,
                        format!("[UNDO OK] {} item dikembalikan.", receipts.len()),
                    );
                    self.refresh_live(true);
                }
            }
            Err(e) => self.set_status(Color::Yellow, format!("[INFO] {}", e)),
        }
    }

    fn move_selection(&mut self, delta: isize) {
        let count = self.filtered_indices().len();
        if count == 0 {
            self.table_state.select(None);
            return;
        }
        let cur = self.table_state.selected().unwrap_or(0) as isize;
        let next = (cur + delta).clamp(0, (count - 1) as isize) as usize;
        self.table_state.select(Some(next));
    }

    fn handle_key(&mut self, key: KeyEvent) {
        if key.kind != KeyEventKind::Press {
            return;
        }

        if (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
            || key.code == KeyCode::F(10)
        {
            self.should_quit = true;
            return;
        }

        if self.modal.is_some() {
            match key.code {
                KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.confirm_modal_execute();
                }
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                    self.cancel_modal();
                }
                _ => {}
            }
            return;
        }

        match self.focus {
            Focus::Search => {
                match key.code {
                    KeyCode::Esc => {
                        if !self.search.value().is_empty() {
                            self.search.clear();
                            self.clamp_table_selection();
                        } else {
                            self.focus = Focus::Table;
                        }
                    }
                    KeyCode::Enter | KeyCode::Down | KeyCode::Tab => {
                        self.search.clear_selection();
                        self.focus = Focus::Table;
                    }
                    _ => {
                        if self.search.handle_key(key) {
                            self.clamp_table_selection();
                        }
                    }
                }
                return;
            }
            Focus::Quantity => {
                match key.code {
                    KeyCode::Esc | KeyCode::Tab => {
                        self.qty_input.clear_selection();
                        self.focus = Focus::Table;
                    }
                    KeyCode::Enter => {
                        self.qty_input.clear_selection();
                        self.focus = Focus::Table;
                        self.open_confirm_modal(None, None, None, None);
                    }
                    _ => {
                        self.qty_input.handle_key(key);
                    }
                }
                return;
            }
            Focus::Table => {}
        }

        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Esc => {
                if !self.search.value().is_empty() {
                    self.search.clear();
                    self.clamp_table_selection();
                } else if !self.cart.is_empty() {
                    self.cart.clear();
                } else {
                    self.should_quit = true;
                }
            }
            KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
            KeyCode::PageUp => self.move_selection(-10),
            KeyCode::PageDown => self.move_selection(10),
            KeyCode::Home => {
                if !self.filtered_indices().is_empty() {
                    self.table_state.select(Some(0));
                }
            }
            KeyCode::End => {
                let n = self.filtered_indices().len();
                if n > 0 {
                    self.table_state.select(Some(n - 1));
                }
            }
            KeyCode::Tab => {
                let next = (self.active_tab.index() + 1) % UiTab::ALL.len();
                self.switch_tab(UiTab::from_index(next));
            }
            KeyCode::BackTab => {
                let prev = (self.active_tab.index() + UiTab::ALL.len() - 1) % UiTab::ALL.len();
                self.switch_tab(UiTab::from_index(prev));
            }
            KeyCode::Char(' ') => self.toggle_current_cart(),
            KeyCode::Char('a') if ctrl => {
                for idx in self.filtered_indices() {
                    if let Some(it) = self.items.get(idx) {
                        if it.stackable_safe {
                            self.cart.insert((cat_key(it.category), it.slot_index));
                        }
                    }
                }
                self.set_status(Color::White, format!("{} item masuk Cart.", self.cart.len()));
            }
            KeyCode::Char('d') if ctrl => {
                self.cart.clear();
            }
            KeyCode::Char('/') => {
                self.focus = Focus::Search;
            }
            KeyCode::Char('n') => {
                if self.active_tab != UiTab::EquipmentRepair {
                    self.focus = Focus::Quantity;
                    self.qty_input.select_all();
                }
            }
            KeyCode::Char('1') => self.select_preset(0),
            KeyCode::Char('2') => self.select_preset(1),
            KeyCode::Char('3') => self.select_preset(2),
            KeyCode::Char('4') => self.select_preset(3),
            KeyCode::Char('m') => self.toggle_mode(),
            KeyCode::Char('p') | KeyCode::Char('P') => self.toggle_auto_repair(),
            KeyCode::Char('g') | KeyCode::Char('G') => {
                match toggle_gameplay_tweaks(&self.config.recomp_dir) {
                    Ok(on) => self.set_status(
                        Color::Cyan,
                        format!(
                            "[totk.ini] Gameplay Tweaks {} (restart game untuk efek).",
                            if on { "ON" } else { "OFF" }
                        ),
                    ),
                    Err(e) => self.set_status(Color::Red, format!("[ERROR] {}", e)),
                }
            }
            KeyCode::Char('a') | KeyCode::Char('A') => self.trigger_arrow_topup(),
            KeyCode::Char('t') | KeyCode::Char('T') => self.trigger_context_quick_action(),
            KeyCode::Char('f') => {
                self.low_stock_only = !self.low_stock_only;
                self.clamp_table_selection();
            }
            KeyCode::Char('u') => self.perform_undo(),
            KeyCode::Char('r') => {
                self.refresh_live(true);
                self.status_bar = (Color::DarkGray, "Live inventory di-refresh.".to_string());
            }
            KeyCode::Char('s') => self.rescan(),
            KeyCode::Enter => self.open_confirm_modal(None, None, None, None),
            _ => {}
        }
    }

    fn handle_mouse(&mut self, mouse: MouseEvent) {
        let x = mouse.column;
        let y = mouse.row;

        if self.modal.is_some() {
            if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
                if hit(self.areas.modal_confirm, x, y) {
                    self.confirm_modal_execute();
                } else if hit(self.areas.modal_cancel, x, y) {
                    self.cancel_modal();
                }
            }
            return;
        }

        match mouse.kind {
            MouseEventKind::ScrollUp => {
                if hit(self.areas.table, x, y) {
                    self.move_selection(-3);
                }
            }
            MouseEventKind::ScrollDown => {
                if hit(self.areas.table, x, y) {
                    self.move_selection(3);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if hit(self.areas.btn_auto_repair, x, y) {
                    self.toggle_auto_repair();
                    return;
                }
                for i in 0..UiTab::ALL.len() {
                    if hit(self.areas.tabs[i], x, y) {
                        self.focus = Focus::Table;
                        self.switch_tab(UiTab::from_index(i));
                        return;
                    }
                }
                if hit(self.areas.search, x, y) {
                    self.focus = Focus::Search;
                    return;
                }
                if hit(self.areas.btn_low_stock, x, y) {
                    self.low_stock_only = !self.low_stock_only;
                    self.clamp_table_selection();
                    return;
                }
                if self.active_tab != UiTab::EquipmentRepair && hit(self.areas.qty_input, x, y) {
                    self.focus = Focus::Quantity;
                    self.qty_input.select_all();
                    return;
                }
                for i in 0..4 {
                    if hit(self.areas.presets[i], x, y) {
                        self.focus = Focus::Table;
                        self.select_preset(i);
                        return;
                    }
                }
                if hit(self.areas.btn_mode, x, y) {
                    self.toggle_mode();
                    return;
                }
                if hit(self.areas.btn_execute, x, y) {
                    self.focus = Focus::Table;
                    self.open_confirm_modal(None, None, None, None);
                    return;
                }
                if hit(self.areas.btn_quick_action, x, y) {
                    self.focus = Focus::Table;
                    self.trigger_context_quick_action();
                    return;
                }
                if hit(self.areas.btn_arrow, x, y) {
                    self.focus = Focus::Table;
                    self.trigger_arrow_topup();
                    return;
                }
                if hit(self.areas.btn_undo, x, y) {
                    self.perform_undo();
                    return;
                }
                if hit(self.areas.btn_refresh, x, y) {
                    self.refresh_live(true);
                    self.status_bar = (Color::DarkGray, "Live inventory di-refresh.".to_string());
                    return;
                }
                if hit(self.areas.btn_rescan, x, y) {
                    self.rescan();
                    return;
                }
                if hit(self.areas.table, x, y) {
                    self.focus = Focus::Table;
                    let data_y = self.areas.table.y + 2;
                    if y >= data_y
                        && y < self.areas.table.y + self.areas.table.height.saturating_sub(1)
                    {
                        let target_row = self.table_state.offset() + (y - data_y) as usize;
                        if target_row < self.filtered_indices().len() {
                            self.table_state.select(Some(target_row));
                            let clicked_cb = x <= self.areas.table.x + 5;
                            let dbl = self
                                .last_click
                                .map(|(t, r)| {
                                    r == target_row && t.elapsed() < Duration::from_millis(350)
                                })
                                .unwrap_or(false);
                            if clicked_cb || dbl {
                                self.toggle_current_cart();
                                self.last_click = None;
                            } else {
                                self.last_click = Some((Instant::now(), target_row));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn draw(&mut self, f: &mut Frame) {
        let size = f.area();
        let root = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1), // Compact 1-line Header Bar
                Constraint::Min(14),   // 2-Panel Body
                Constraint::Length(1), // Status Bar
                Constraint::Length(1), // Compact 1-line Footer
            ])
            .split(size);

        self.draw_header(f, root[0]);

        let right_w = ((size.width as u32 * 42) / 100).clamp(34, 44) as u16;
        let body = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(34), Constraint::Length(right_w)])
            .split(root[1]);

        self.draw_left_panel(f, body[0]);
        self.draw_right_panel(f, body[1]);
        self.draw_status_bar(f, root[2]);
        self.draw_footer(f, root[3]);

        if self.modal.is_some() {
            self.draw_modal(f, size);
        }
    }

    fn draw_header(&mut self, f: &mut Frame, area: Rect) {
        let rss = self_vm_rss_kib()
            .map(|k| format!("{:.1}M", k as f64 / 1024.0))
            .unwrap_or_else(|| "N/A".to_string());

        let mode = self.effective_mode();
        let live_span = if self.live_sync_error {
            Span::styled(" Live:ERR ", Style::default().fg(Color::Red).add_modifier(Modifier::BOLD))
        } else {
            Span::styled(" Live:OK ", Style::default().fg(Color::Green).add_modifier(Modifier::BOLD))
        };

        let mut spans = vec![
            Span::styled(
                " TOTK QOL ",
                Style::default()
                    .bg(Color::White)
                    .fg(Color::Black)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" PID:{} ", self.proc_info.pid),
                Style::default().fg(Color::Gray),
            ),
            Span::styled(
                format!("[{}]", mode.label()),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
            live_span,
            Span::styled(format!("RAM:{}", rss), Style::default().fg(Color::DarkGray)),
        ];
        if self.read_only {
            spans.push(Span::styled(
                " [RO]",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
        }

        let hdr_cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(30), Constraint::Length(17)])
            .split(area);

        f.render_widget(Paragraph::new(Line::from(spans)), hdr_cols[0]);

        self.areas.btn_auto_repair = hdr_cols[1];
        let (ar_label, ar_style) = if self.auto_repair {
            (
                " [p] AutoFix:ON ",
                Style::default()
                    .bg(Color::Green)
                    .fg(Color::Black)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            (" [p] AutoFix:OFF", Style::default().fg(Color::DarkGray))
        };
        f.render_widget(
            Paragraph::new(ar_label)
                .alignment(Alignment::Right)
                .style(ar_style),
            hdr_cols[1],
        );
    }

    fn draw_left_panel(&mut self, f: &mut Frame, area: Rect) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1), // Compact 1-line Tabs
                Constraint::Length(3), // Search + Filter
                Constraint::Min(8),    // Inventory Table
            ])
            .split(area);

        self.draw_tabs_bar(f, chunks[0]);

        let search_row = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(14), Constraint::Length(14)])
            .split(chunks[1]);

        self.areas.search = search_row[0];
        let search_focused = self.focus == Focus::Search;
        f.render_widget(
            Paragraph::new(self.search.render_line(search_focused, "Cari (/)...")).block(
                Block::default()
                    .title(if search_focused { " Cari [Esc] " } else { " Cari [/] " })
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(if search_focused {
                        Color::White
                    } else {
                        Color::DarkGray
                    })),
            ),
            search_row[0],
        );

        self.areas.btn_low_stock = search_row[1];
        let ls_style = if self.low_stock_only {
            Style::default()
                .bg(Color::White)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let ls_label = if self.active_tab == UiTab::EquipmentRepair {
            "[f] Rusak"
        } else {
            "[f] <10"
        };
        f.render_widget(
            Paragraph::new(ls_label)
                .alignment(Alignment::Center)
                .style(ls_style)
                .block(Block::default().borders(Borders::ALL).border_style(
                    Style::default().fg(if self.low_stock_only {
                        Color::White
                    } else {
                        Color::DarkGray
                    }),
                )),
            search_row[1],
        );

        self.areas.table = chunks[2];
        let filtered = self.filtered_indices();
        let is_eq = self.active_tab == UiTab::EquipmentRepair;

        let header = Row::new(vec![
            Cell::from("Sel"),
            Cell::from("#"),
            Cell::from("Item"),
            Cell::from(if is_eq { "Dur" } else { "Stok" }),
            Cell::from("Hasil"),
        ])
        .style(
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        );

        let rows: Vec<Row> = filtered
            .iter()
            .map(|&idx| {
                let it = &self.items[idx];
                let checked = self.cart.contains(&(cat_key(it.category), it.slot_index));
                let (target, delta, cap) = self.preview_target(it);

                let cur_cell = if is_eq {
                    let pct = if cap > 0 {
                        ((it.quantity.max(0) as i64 * 100) / (cap as i64)).clamp(0, 100) as usize
                    } else {
                        0
                    };
                    let filled = (pct + 10) / 20;
                    let bar: String = (0..5).map(|i| if i < filled { '█' } else { '░' }).collect();
                    let s = format!("{} {:>3}%", bar, pct);
                    let style = if is_critical_durability(it.quantity, cap) {
                        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
                    } else if it.needs_repair() {
                        Style::default().fg(Color::Yellow)
                    } else {
                        Style::default().fg(Color::Green)
                    };
                    Cell::from(s).style(style)
                } else {
                    let col = if it.quantity < 10 {
                        Color::Yellow
                    } else {
                        Color::White
                    };
                    Cell::from(format!("{:>3}", it.quantity))
                        .style(Style::default().fg(col).add_modifier(Modifier::BOLD))
                };

                let target_cell = if delta > 0 {
                    Cell::from(format!("{} (+{})", target, delta)).style(
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    )
                } else if is_eq {
                    Cell::from("FULL").style(Style::default().fg(Color::DarkGray))
                } else {
                    Cell::from("-").style(Style::default().fg(Color::DarkGray))
                };

                Row::new(vec![
                    Cell::from(if checked { "[x]" } else { "[ ]" }).style(if checked {
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(Color::DarkGray)
                    }),
                    Cell::from(format!("{:>2}", it.slot_index))
                        .style(Style::default().fg(Color::DarkGray)),
                    Cell::from(it.display_name.clone()).style(Style::default().fg(Color::White)),
                    cur_cell,
                    target_cell,
                ])
            })
            .collect();

        let table = Table::new(
            rows,
            [
                Constraint::Length(3),
                Constraint::Length(3),
                Constraint::Min(12),
                Constraint::Length(if is_eq { 10 } else { 7 }),
                Constraint::Length(11),
            ],
        )
        .header(header)
        .block(
            Block::default()
                .title(format!(
                    " {} ({}/{}) | Cart:{} ",
                    self.active_tab.label(),
                    filtered.len(),
                    self.items.len(),
                    self.cart.len()
                ))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(if self.focus == Focus::Table {
                    Color::White
                } else {
                    Color::DarkGray
                })),
        )
        .row_highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        );

        f.render_stateful_widget(table, chunks[2], &mut self.table_state);
    }

    fn draw_tabs_bar(&mut self, f: &mut Frame, area: Rect) {
        let tab_cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage(27),
                Constraint::Percentage(23),
                Constraint::Percentage(27),
                Constraint::Percentage(23),
            ])
            .split(area);

        for (i, &tab) in UiTab::ALL.iter().enumerate() {
            self.areas.tabs[i] = tab_cols[i];
            let active = self.active_tab == tab;
            let eq_alert = tab == UiTab::EquipmentRepair && self.critical_eq_count > 0;
            let style = if active {
                Style::default()
                    .bg(Color::White)
                    .fg(Color::Black)
                    .add_modifier(Modifier::BOLD)
            } else if eq_alert {
                Style::default()
                    .bg(Color::Red)
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray)
            };
            let label = if eq_alert {
                format!(" {} (!{}) ", tab.label(), self.critical_eq_count)
            } else {
                format!(" {} ", tab.label())
            };
            f.render_widget(
                Paragraph::new(label)
                    .alignment(Alignment::Center)
                    .style(style),
                tab_cols[i],
            );
        }
    }

    fn draw_right_panel(&mut self, f: &mut Frame, area: Rect) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(4), // Compact Inspector
                Constraint::Length(3), // 4 Presets
                Constraint::Length(3), // Mode toggle | Custom Qty
                Constraint::Length(3), // Primary Execute
                Constraint::Length(3), // Quick Action | Single Arrow Button
                Constraint::Length(3), // Undo | Refresh | Rescan (3 separate buttons)
                Constraint::Min(3),    // Compact Log
            ])
            .split(area);

        let mode = self.effective_mode();
        let qty = self.parsed_qty().unwrap_or(0);
        let selected = self.selected_items_owned();

        // 1. Compact Inspector
        let mut insp = Vec::new();
        if let Some(it) = self.highlighted_item().cloned() {
            let (target, delta, cap) = self.preview_target(&it);
            insp.push(Line::from(vec![
                Span::styled(
                    it.display_name.clone(),
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(" [#{}]", it.slot_index),
                    Style::default().fg(Color::DarkGray),
                ),
            ]));
            if it.is_equipment() {
                let pct = if cap > 0 {
                    ((it.quantity.max(0) as i64 * 100) / (cap as i64)).clamp(0, 100)
                } else {
                    0
                };
                insp.push(Line::from(vec![
                    Span::raw(format!("Dur: {}/{} ({}%) -> ", it.quantity, cap, pct)),
                    Span::styled(
                        format!("{} (+{})", target, delta),
                        Style::default()
                            .fg(if delta > 0 { Color::Green } else { Color::DarkGray })
                            .add_modifier(Modifier::BOLD),
                    ),
                ]));
            } else {
                insp.push(Line::from(vec![
                    Span::raw(format!("Stok: {} -> ", it.quantity)),
                    Span::styled(
                        format!("{} (+{})", target, delta),
                        Style::default()
                            .fg(if delta > 0 { Color::Green } else { Color::DarkGray })
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!(" /{}", cap), Style::default().fg(Color::DarkGray)),
                ]));
            }
        } else {
            insp.push(Line::from(Span::styled(
                "Tidak ada item.",
                Style::default().fg(Color::DarkGray),
            )));
        }
        f.render_widget(
            Paragraph::new(insp).block(
                Block::default()
                    .title(" Preview ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::DarkGray)),
            ),
            chunks[0],
        );

        // 2. Presets (+5, +10, +20, +50)
        let p_cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage(25),
                Constraint::Percentage(25),
                Constraint::Percentage(25),
                Constraint::Percentage(25),
            ])
            .split(chunks[1]);

        for i in 0..4 {
            self.areas.presets[i] = p_cols[i];
            let val = self.config.presets[i];
            let prefix = if mode == DupMode::TopUp { "=" } else { "+" };
            let active = self.active_tab != UiTab::EquipmentRepair && qty == val;
            let style = if active {
                Style::default()
                    .bg(Color::White)
                    .fg(Color::Black)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray)
            };
            f.render_widget(
                Paragraph::new(format!("{}{}", prefix, val))
                    .alignment(Alignment::Center)
                    .style(style)
                    .block(Block::default().borders(Borders::ALL).border_style(
                        Style::default().fg(if active { Color::White } else { Color::DarkGray }),
                    )),
                p_cols[i],
            );
        }

        // 3. Separated Mode toggle + Custom Qty
        let mq_cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
            .split(chunks[2]);

        self.areas.btn_mode = mq_cols[0];
        f.render_widget(
            Paragraph::new(format!("[m] {}", mode.label()))
                .alignment(Alignment::Center)
                .style(
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(Color::Gray)),
                ),
            mq_cols[0],
        );

        self.areas.qty_input = mq_cols[1];
        let qf = self.focus == Focus::Quantity;
        let qty_title = if mode == DupMode::Repair {
            " Auto Max "
        } else {
            " Qty [n] "
        };
        f.render_widget(
            Paragraph::new(self.qty_input.render_line(qf, "Angka...")).block(
                Block::default()
                    .title(qty_title)
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(if qf {
                        Color::White
                    } else {
                        Color::DarkGray
                    })),
            ),
            mq_cols[1],
        );

        // 4. Primary Execute button (full width)
        self.areas.btn_execute = chunks[3];
        let exec_label = if self.read_only {
            "READ-ONLY".to_string()
        } else if mode == DupMode::Repair {
            format!("[Enter] Repair ({})", selected.len())
        } else if self.active_tab == UiTab::Food
            && selected.len() == 1
            && !selected[0].stackable_safe
        {
            format!("[Enter] Clone +{} (Sav)", qty.clamp(1, 30))
        } else {
            format!("[Enter] {} ({})", mode.label(), selected.len())
        };
        f.render_widget(
            Paragraph::new(exec_label)
                .alignment(Alignment::Center)
                .style(if !self.read_only && !selected.is_empty() {
                    Style::default()
                        .bg(Color::White)
                        .fg(Color::Black)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::DarkGray)
                })
                .block(Block::default().borders(Borders::ALL)),
            chunks[3],
        );

        // 5. Separated Quick Action + Single Arrow Button
        let qa_cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(chunks[4]);
        self.areas.btn_quick_action = qa_cols[0];
        self.areas.btn_arrow = qa_cols[1];

        let quick_label = match self.active_tab {
            UiTab::Materials => "[t] TopUp <20",
            UiTab::ZonaiDevices => "[t] TopUp 20",
            UiTab::EquipmentRepair => "[t] Repair All",
            UiTab::Food => "[t] +Sunny(Sav)",
        };
        f.render_widget(
            Paragraph::new(quick_label)
                .alignment(Alignment::Center)
                .style(Style::default().fg(Color::White))
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(Color::Gray)),
                ),
            qa_cols[0],
        );

        let (arrow_label, arrow_col) = match &self.arrow_item {
            Some(a) if a.quantity >= 999 => ("[a] Arrow MAX".to_string(), Color::DarkGray),
            Some(a) => (format!("[a] Arrow {}", a.quantity), Color::Yellow),
            None => ("[a] Arrow N/A".to_string(), Color::DarkGray),
        };
        f.render_widget(
            Paragraph::new(arrow_label)
                .alignment(Alignment::Center)
                .style(Style::default().fg(arrow_col).add_modifier(Modifier::BOLD))
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(arrow_col)),
                ),
            qa_cols[1],
        );

        // 6. Three SEPARATE utility buttons: Undo | Refresh | Rescan
        let util_cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage(33),
                Constraint::Percentage(34),
                Constraint::Percentage(33),
            ])
            .split(chunks[5]);
        self.areas.btn_undo = util_cols[0];
        self.areas.btn_refresh = util_cols[1];
        self.areas.btn_rescan = util_cols[2];

        let can_undo = self.duplicator.can_undo() && !self.read_only;
        f.render_widget(
            Paragraph::new("[u] Undo")
                .alignment(Alignment::Center)
                .style(Style::default().fg(if can_undo {
                    Color::White
                } else {
                    Color::DarkGray
                }))
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(Color::DarkGray)),
                ),
            util_cols[0],
        );
        f.render_widget(
            Paragraph::new("[r] Sync")
                .alignment(Alignment::Center)
                .style(Style::default().fg(Color::Gray))
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(Color::DarkGray)),
                ),
            util_cols[1],
        );
        f.render_widget(
            Paragraph::new("[s] Scan")
                .alignment(Alignment::Center)
                .style(Style::default().fg(if self.live_sync_error {
                    Color::Red
                } else {
                    Color::Gray
                }))
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(if self.live_sync_error {
                            Color::Red
                        } else {
                            Color::DarkGray
                        })),
                ),
            util_cols[2],
        );

        // 7. Compact Log
        let max_logs = chunks[6].height.saturating_sub(2) as usize;
        let log_lines: Vec<Line> = self
            .logs
            .iter()
            .rev()
            .take(max_logs.max(1))
            .rev()
            .map(|(c, m)| Line::from(Span::styled(m.clone(), Style::default().fg(*c))))
            .collect();
        f.render_widget(
            Paragraph::new(log_lines)
                .block(
                    Block::default()
                        .title(" Log ")
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(Color::DarkGray)),
                )
                .wrap(Wrap { trim: true }),
            chunks[6],
        );
    }

    fn draw_status_bar(&self, f: &mut Frame, area: Rect) {
        let (color, ref msg) = self.status_bar;
        let line = Line::from(vec![
            Span::styled(
                " STATUS ",
                Style::default()
                    .fg(Color::Black)
                    .bg(color)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
            Span::styled(
                msg.clone(),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
        ]);
        f.render_widget(Paragraph::new(line), area);
    }

    fn draw_footer(&self, f: &mut Frame, area: Rect) {
        let text = " [↑↓] Nav  [Space] Cart  [/] Cari  [1-4] Preset  [a] Arrow→999  [p] AutoFix  [Tab] Tab  [q] Keluar";
        f.render_widget(
            Paragraph::new(text).style(Style::default().fg(Color::DarkGray)),
            area,
        );
    }

    fn draw_modal(&mut self, f: &mut Frame, area: Rect) {
        let Some(ref modal) = self.modal else {
            return;
        };

        let popup_w = area.width.min(60).max(36);
        let popup_h = (modal.planned.len().min(8) as u16 + 8).min(area.height.saturating_sub(2));
        let popup = Rect {
            x: area.x + area.width.saturating_sub(popup_w) / 2,
            y: area.y + area.height.saturating_sub(popup_h) / 2,
            width: popup_w,
            height: popup_h,
        };

        f.render_widget(Clear, popup);
        let block = Block::default()
            .title(format!(" {} ", modal.title))
            .borders(Borders::ALL)
            .border_style(
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            );
        let inner = block.inner(popup);
        f.render_widget(block, popup);

        let parts = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(3), Constraint::Length(3)])
            .split(inner);

        let mut lines = Vec::new();
        if let Some((ref slot_label, ref op)) = modal.save_op {
            match op {
                SaveFoodOp::CloneSlot { slot, name, count } => {
                    lines.push(Line::from(Span::styled(
                        format!("• Clone {} (#{}) sebanyak +{} slot", name, slot, count),
                        Style::default().fg(Color::Green).add_modifier(Modifier::BOLD),
                    )));
                }
                SaveFoodOp::InjectSundelion { count } => {
                    lines.push(Line::from(Span::styled(
                        format!("• Tambah +{} Sunny Fried Wild Greens (+15 Gloom)", count),
                        Style::default().fg(Color::Green).add_modifier(Modifier::BOLD),
                    )));
                }
            }
            lines.push(Line::from(Span::styled(
                format!("Target: {}/progress.sav (auto-backup .bak)", slot_label),
                Style::default().fg(Color::White),
            )));
            lines.push(Line::from(Span::styled(
                "Tip: Save di game dulu -> OK -> Load Save di game.",
                Style::default().fg(Color::Yellow),
            )));
        }
        for tx in modal.planned.iter().take(6) {
            let clamp_note = if tx.clamped { " [MAX]" } else { "" };
            lines.push(Line::from(vec![
                Span::styled(
                    format!("• {} (#{}): ", tx.display_name, tx.slot_index),
                    Style::default().fg(Color::White),
                ),
                Span::styled(
                    format!("{} -> {} (+{})", tx.expected_qty, tx.target_qty, tx.effective_delta),
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(clamp_note, Style::default().fg(Color::Yellow)),
            ]));
        }
        if modal.planned.len() > 6 {
            lines.push(Line::from(Span::styled(
                format!("  ... +{} lainnya", modal.planned.len() - 6),
                Style::default().fg(Color::DarkGray),
            )));
        }
        if !modal.skipped.is_empty() {
            lines.push(Line::from(Span::styled(
                format!("Skip: {}", modal.skipped.join(", ")),
                Style::default().fg(Color::DarkGray),
            )));
        }
        if modal.planned.iter().any(|tx| tx.category.is_equipment()) {
            lines.push(Line::from(Span::styled(
                "Tip: Lepas equip senjata di game dulu sebelum repair.",
                Style::default().fg(Color::Yellow),
            )));
        }
        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), parts[0]);

        let btns = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(parts[1]);

        self.areas.modal_confirm = btns[0];
        self.areas.modal_cancel = btns[1];

        f.render_widget(
            Paragraph::new("[Enter/Y] OK")
                .alignment(Alignment::Center)
                .style(
                    Style::default()
                        .bg(Color::White)
                        .fg(Color::Black)
                        .add_modifier(Modifier::BOLD),
                )
                .block(Block::default().borders(Borders::ALL)),
            btns[0],
        );
        f.render_widget(
            Paragraph::new("[Esc/N] Batal")
                .alignment(Alignment::Center)
                .style(Style::default().fg(Color::Gray))
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(Color::DarkGray)),
                ),
            btns[1],
        );
    }
}

fn is_critical_durability(qty: i32, max_stack: i32) -> bool {
    let threshold = if max_stack >= 100 { 300 } else { 3 };
    qty > 0 && qty <= threshold
}

fn send_desktop_notify(title: &str, body: &str) {
    send_desktop_notify_urgency("critical", title, body);
}

fn send_desktop_notify_urgency(urgency: &str, title: &str, body: &str) {
    let urgency = urgency.to_string();
    let title = title.to_string();
    let body = body.to_string();
    std::thread::spawn(move || {
        let _ = std::process::Command::new("notify-send")
            .args(["-u", &urgency, "-a", "TotK Bulk Drop", &title, &body])
            .status();
    });
}

fn hit(rect: Rect, x: u16, y: u16) -> bool {
    x >= rect.x
        && x < rect.x.saturating_add(rect.width)
        && y >= rect.y
        && y < rect.y.saturating_add(rect.height)
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    let mut stdout = io::stdout();
    let _ = execute!(stdout, LeaveAlternateScreen, DisableMouseCapture);
}

pub fn run_tui(
    proc_info: ProcessInfo,
    mem: ProcessMemory,
    config: AppConfig,
    read_only: bool,
) -> Result<(), String> {
    println!("[*] Memindai memori heap guest (Materials, Arrows, Zonai, Equipment)...");
    let mut app = App::new(proc_info, mem, config, read_only)?;

    STOP_REQUESTED.store(false, Ordering::SeqCst);
    unsafe {
        signal(SIGINT, handle_termination_signal);
        signal(SIGTERM, handle_termination_signal);
    }
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        prev_hook(info);
    }));

    enable_raw_mode().map_err(|e| format!("Gagal enable raw mode terminal: {}", e))?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture).map_err(|e| {
        restore_terminal();
        format!("Gagal masuk alternate screen: {}", e)
    })?;

    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend).map_err(|e| {
        restore_terminal();
        format!("Gagal membuat terminal ratatui: {}", e)
    })?;

    let run_res = (|| -> io::Result<()> {
        while !app.should_quit && !STOP_REQUESTED.load(Ordering::SeqCst) {
            terminal.draw(|f| app.draw(f))?;

            if event::poll(Duration::from_millis(80))? {
                match event::read()? {
                    Event::Key(k) => app.handle_key(k),
                    Event::Mouse(m) => app.handle_mouse(m),
                    _ => {}
                }
            }

            app.poll_live_tick();
        }
        Ok(())
    })();

    restore_terminal();
    let _ = terminal.show_cursor();

    run_res.map_err(|e| format!("TUI error: {}", e))
}
