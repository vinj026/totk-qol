use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::core::config::AppConfig;
use crate::core::duplicator::{DupMode, Duplicator};
use crate::core::inventory::{Category, PouchItem};
use crate::core::memory::ProcessMemory;
use crate::core::process::ProcessInfo;
use crate::core::save_file::find_latest_save;
use crate::core::scanner::{scan_pouches, ScanReport};
use crate::features::food_cloner::{
    clone_cooked_meal_in_save, inject_sundelion_template_in_save,
};
use crate::features::shrine_teleport::{
    detect_shrine, read_link_pos, shrines, teleport_to, teleport_to_altar,
};
use crate::features::totk_ini::{
    is_gameplay_tweaks_enabled, read_gameplay_tweaks, set_all_gameplay_tweaks, set_gameplay_tweak,
    toggle_gameplay_tweaks,
};

struct WebState {
    proc_info: ProcessInfo,
    mem: ProcessMemory,
    config: AppConfig,
    read_only: bool,
    report: ScanReport,
    duplicator: Duplicator,
    auto_repair: bool,
    auto_cooldown: HashMap<(u8, usize), Instant>,
    last_msg: String,
    pos_before_tp: Option<[f32; 3]>,
}

fn cat_id(c: Category) -> u8 {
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

fn parse_cat(s: &str) -> Option<Category> {
    match s {
        "materials" => Some(Category::Materials),
        "arrows" => Some(Category::Arrows),
        "zonai" => Some(Category::ZonaiDevices),
        "weapons" => Some(Category::Weapons),
        "bows" => Some(Category::Bows),
        "shields" => Some(Category::Shields),
        "food" => Some(Category::Food),
        _ => None,
    }
}

fn is_critical_durability(qty: i32, max_stack: i32) -> bool {
    let threshold = if max_stack >= 100 { 300 } else { 3 };
    qty > 0 && qty <= threshold
}

fn calc_pct(qty: i32, max: i32) -> i32 {
    if max <= 0 {
        return 0;
    }
    ((qty.max(0) as i64 * 100) / (max as i64)).clamp(0, 100) as i32
}

fn detect_lan_ip() -> Option<String> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    Some(sock.local_addr().ok()?.ip().to_string())
}

pub fn run_web(
    proc_info: ProcessInfo,
    mem: ProcessMemory,
    config: AppConfig,
    read_only: bool,
    port_override: Option<u16>,
) -> Result<(), String> {
    let port = port_override.unwrap_or(config.web_port);
    println!("[*] Memindai memori heap guest (Materials, Arrows, Zonai, Equipment, Food)...");
    let report = scan_pouches(&mem, &Category::ALL_SCAN_TARGETS)?;
    println!(
        "[OK] Scan selesai ({:.2}s) | {} pouch aktif.",
        report.elapsed.as_secs_f64(),
        report.pouches.len()
    );

    let listener = TcpListener::bind(("0.0.0.0", port))
        .map_err(|e| format!("Gagal bind port {}: {}", port, e))?;

    println!("\n=== TotK QoL Web Companion aktif ===");
    if let Some(ip) = detect_lan_ip() {
        println!("  Buka di HP (Wi-Fi sama) : http://{}:{}", ip, port);
    }
    println!("  Buka di PC              : http://127.0.0.1:{}", port);
    println!("  Tekan Ctrl+C untuk berhenti.\n");

    let shared = Arc::new(Mutex::new(WebState {
        proc_info,
        mem,
        config,
        read_only,
        report,
        duplicator: Duplicator::new(),
        auto_repair: false,
        auto_cooldown: HashMap::new(),
        last_msg: "Siap.".to_string(),
        pos_before_tp: None,
    }));

    // Background AutoFix thread (repairs unequipped damaged equipment every 400ms when enabled).
    let bg = Arc::clone(&shared);
    thread::spawn(move || loop {
        thread::sleep(Duration::from_millis(400));
        let Ok(mut st) = bg.lock() else {
            continue;
        };
        if !st.auto_repair || st.read_only {
            continue;
        }
        let mem = st.mem;
        let mut all_eq = Vec::new();
        for h in &mut st.report.pouches {
            if h.category.is_equipment() {
                if let Ok(mut list) = h.read_live_opts(&mem, false) {
                    all_eq.append(&mut list);
                }
            }
        }
        let now = Instant::now();
        let cd = Duration::from_millis(2500);
        for it in &all_eq {
            if !it.needs_repair() || it.quantity <= 0 {
                continue;
            }
            let key = (cat_id(it.category), it.slot_index);
            if st
                .auto_cooldown
                .get(&key)
                .is_some_and(|&t| now.duration_since(t) < cd)
            {
                continue;
            }
            if st
                .duplicator
                .repair_single_auto(&st.mem, &st.report.pouches, it)
                .is_ok()
            {
                st.auto_cooldown.insert(key, now);
            }
        }
    });

    for stream in listener.incoming().flatten() {
        let st = Arc::clone(&shared);
        thread::spawn(move || handle_client(stream, st));
    }

    Ok(())
}

fn handle_client(mut stream: TcpStream, state: Arc<Mutex<WebState>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let mut buf = [0u8; 8192];
    let Ok(n) = stream.read(&mut buf) else {
        return;
    };
    if n == 0 {
        return;
    }
    let req = String::from_utf8_lossy(&buf[..n]);
    let first_line = req.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));

    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => {
            write_http(&mut stream, "200 OK", "text/html; charset=utf-8", INDEX_HTML);
        }
        ("GET", "/api/state") => {
            let params = parse_query(query);
            let tab = params.get("tab").map(|s| s.as_str()).unwrap_or("materials");
            let json = match state.lock() {
                Ok(mut st) => build_state_json(&mut st, tab),
                Err(_) => r#"{"ok":false,"msg":"Lock error"}"#.to_string(),
            };
            write_http(&mut stream, "200 OK", "application/json; charset=utf-8", &json);
        }
        ("POST", "/api/action") | ("GET", "/api/action") => {
            let body = req.split("\r\n\r\n").nth(1).unwrap_or("");
            let q_src = if !query.is_empty() { query } else { body };
            let params = parse_query(q_src);
            let (ok, msg) = match state.lock() {
                Ok(mut st) => execute_action(&mut st, &params),
                Err(_) => (false, "Lock error".to_string()),
            };
            let json = format!(
                r#"{{"ok":{},"msg":"{}"}}"#,
                if ok { "true" } else { "false" },
                json_escape(&msg)
            );
            write_http(&mut stream, "200 OK", "application/json; charset=utf-8", &json);
        }
        _ => {
            write_http(&mut stream, "404 Not Found", "text/plain", "Not Found");
        }
    }
}

fn build_state_json(st: &mut WebState, tab: &str) -> String {
    let cats: &[Category] = match tab {
        "zonai" => &[Category::ZonaiDevices],
        "equipment" => &[Category::Weapons, Category::Bows, Category::Shields],
        "food" => &[Category::Food],
        "tweaks" | "shrine" => &[],
        _ => &[Category::Materials],
    };

    let mem = st.mem;
    let mut items: Vec<PouchItem> = Vec::new();
    let mut arrow_qty: i32 = -1;
    let mut cnt_mat: usize = 0;
    let mut cnt_zonai: usize = 0;
    let mut cnt_eq: usize = 0;
    let mut cnt_food: usize = 0;
    let mut eq_damaged: usize = 0;
    let mut eq_critical: usize = 0;
    let mut eq_pct_sum: i64 = 0;

    for h in &mut st.report.pouches {
        let Ok(list) = h.read_live_opts(&mem, false) else {
            continue;
        };
        match h.category {
            Category::Arrows => {
                if let Some(a) = list.first() {
                    arrow_qty = a.quantity;
                }
            }
            Category::Materials => cnt_mat += list.len(),
            Category::ZonaiDevices => cnt_zonai += list.len(),
            Category::Food => cnt_food += list.len(),
            Category::Weapons | Category::Bows | Category::Shields => {
                cnt_eq += list.len();
                for it in &list {
                    if it.needs_repair() {
                        eq_damaged += 1;
                    }
                    if is_critical_durability(it.quantity, it.max_stack) {
                        eq_critical += 1;
                    }
                    eq_pct_sum += calc_pct(it.quantity, it.max_stack) as i64;
                }
            }
        }
        if cats.contains(&h.category) {
            items.extend(list);
        }
    }

    let eq_avg_pct = if cnt_eq > 0 {
        (eq_pct_sum / cnt_eq as i64) as i32
    } else {
        100
    };

    let save_slot = find_latest_save(&st.config.recomp_dir)
        .ok()
        .and_then(|p| {
            p.parent()
                .and_then(|d| d.file_name())
                .map(|s| s.to_string_lossy().to_string())
        })
        .unwrap_or_else(|| "N/A".to_string());

    let tweak_entries = read_gameplay_tweaks(&st.config.recomp_dir);
    let tweaks_master = is_gameplay_tweaks_enabled(&st.config.recomp_dir);
    let tweaks_active_count = tweak_entries
        .iter()
        .filter(|t| t.def.key != "gameplay_tweaks_enabled" && t.enabled)
        .count();

    let mut tweaks_json = String::from("[");
    for (idx, tw) in tweak_entries.iter().enumerate() {
        if idx > 0 {
            tweaks_json.push(',');
        }
        tweaks_json.push_str(&format!(
            r#"{{"key":"{}","label":"{}","group":"{}","desc":"{}","on":{}}}"#,
            json_escape(tw.def.key),
            json_escape(tw.def.label),
            json_escape(tw.def.group),
            json_escape(tw.def.desc),
            if tw.enabled { "true" } else { "false" }
        ));
    }
    tweaks_json.push(']');

    let shrine_json = if tab == "shrine" {
        let list = shrines();
        let (pos_json, det_json) = match read_link_pos(&st.mem) {
            Ok(p) => {
                let det = match detect_shrine(p) {
                    Some((i, d)) => format!(
                        r#"{{"idx":{},"id":"{}","name":"{}","dist":{:.1}}}"#,
                        i, list[i].id, json_escape(&list[i].name), d
                    ),
                    None => "null".to_string(),
                };
                (format!("[{:.1},{:.1},{:.1}]", p[0], p[1], p[2]), det)
            }
            Err(_) => ("null".to_string(), "null".to_string()),
        };
        let names: Vec<String> = list
            .iter()
            .map(|s| format!(r#""{}""#, json_escape(&s.name)))
            .collect();
        format!(
            r#"{{"pos":{},"detected":{},"can_back":{},"list":[{}]}}"#,
            pos_json,
            det_json,
            st.pos_before_tp.is_some(),
            names.join(",")
        )
    } else {
        "null".to_string()
    };

    let mut items_json = String::from("[");
    for (idx, it) in items.iter().enumerate() {
        if idx > 0 {
            items_json.push(',');
        }
        let pct = calc_pct(it.quantity, it.max_stack);
        let damaged = it.needs_repair();
        let crit = it.is_equipment() && is_critical_durability(it.quantity, it.max_stack);
        items_json.push_str(&format!(
            r#"{{"cat":"{}","sub":"{}","slot":{},"name":"{}","actor":"{}","qty":{},"max":{},"pct":{},"stackable":{},"eq":{},"damaged":{},"crit":{}}}"#,
            it.category.short_name(),
            json_escape(it.subcategory),
            it.slot_index,
            json_escape(&it.display_name),
            json_escape(&it.actor_name),
            it.quantity,
            it.max_stack,
            pct,
            if it.stackable_safe { "true" } else { "false" },
            if it.is_equipment() { "true" } else { "false" },
            if damaged { "true" } else { "false" },
            if crit { "true" } else { "false" }
        ));
    }
    items_json.push(']');

    format!(
        r#"{{"pid":{},"read_only":{},"can_undo":{},"arrow_qty":{},"auto_repair":{},"tweaks_master":{},"tweaks_active":{},"save_slot":"{}","msg":"{}","counts":{{"materials":{},"zonai":{},"equipment":{},"food":{},"eq_damaged":{},"eq_critical":{},"eq_avg_pct":{}}},"tweaks":{},"shrine":{},"items":{}}}"#,
        st.proc_info.pid,
        if st.read_only { "true" } else { "false" },
        if st.duplicator.can_undo() { "true" } else { "false" },
        arrow_qty,
        if st.auto_repair { "true" } else { "false" },
        if tweaks_master { "true" } else { "false" },
        tweaks_active_count,
        json_escape(&save_slot),
        json_escape(&st.last_msg),
        cnt_mat,
        cnt_zonai,
        cnt_eq,
        cnt_food,
        eq_damaged,
        eq_critical,
        eq_avg_pct,
        tweaks_json,
        shrine_json,
        items_json
    )
}

fn execute_action(st: &mut WebState, params: &HashMap<String, String>) -> (bool, String) {
    let op = params.get("op").map(|s| s.as_str()).unwrap_or("");
    if st.read_only && !matches!(op, "rescan") {
        return (false, "Mode --read-only aktif.".to_string());
    }

    let res: Result<String, String> = match op {
        "autofix" => {
            st.auto_repair = !st.auto_repair;
            st.auto_cooldown.clear();
            Ok(format!(
                "AutoFix {} (otomatis repair equipment yg tidak sedang dipegang).",
                if st.auto_repair { "ON" } else { "OFF" }
            ))
        }
        "tweaks" => toggle_gameplay_tweaks(&st.config.recomp_dir).map(|on| {
            format!(
                "Master Tweaks {} di totk.ini (restart game, atau tekan F1 di game untuk live).",
                if on { "ON" } else { "OFF" }
            )
        }),
        "tweak_set" => {
            let key = params.get("key").map(|s| s.as_str()).unwrap_or("");
            let val = params.get("val").map(|s| s == "1" || s == "true").unwrap_or(false);
            set_gameplay_tweak(&st.config.recomp_dir, key, val).map(|on| {
                format!(
                    "{} = {} tersimpan ke totk.ini (berlaku saat restart; tekan F1 di game untuk live).",
                    key,
                    if on { "ON" } else { "OFF" }
                )
            })
        }
        "tweak_all" => {
            let val = params.get("val").map(|s| s == "1" || s == "true").unwrap_or(false);
            set_all_gameplay_tweaks(&st.config.recomp_dir, val).map(|()| {
                format!(
                    "Semua Gameplay Tweaks di-set {} di totk.ini (berlaku saat restart; tekan F1 di game untuk live).",
                    if val { "ON" } else { "OFF" }
                )
            })
        }
        "tp_altar" => {
            let idx = params.get("idx").and_then(|s| s.parse::<usize>().ok());
            match teleport_to_altar(&st.mem, idx) {
                Ok(r) => {
                    st.pos_before_tp = Some(r.from);
                    if r.stuck {
                        Ok(format!("Teleport ke altar {} OK!", r.shrine_name))
                    } else {
                        Err(format!(
                            "Teleport ke {} ditulis, tapi posisi balik ke ({:.0},{:.0},{:.0}). Coba lagi sambil Link diam / tidak sedang lompat.",
                            r.shrine_name, r.landed[0], r.landed[1], r.landed[2]
                        ))
                    }
                }
                Err(e) => Err(e),
            }
        }
        "tp_back" => match st.pos_before_tp {
            Some(p) => teleport_to(&st.mem, p, "posisi awal").map(|r| {
                st.pos_before_tp = None;
                if r.stuck { "Kembali ke posisi sebelum teleport.".to_string() } else { "Gagal kembali (posisi direset game).".to_string() }
            }),
            None => Err("Belum ada posisi sebelum teleport.".to_string()),
        },
        "undo" => match st.duplicator.undo_last(&st.mem, &st.report.pouches) {
            Ok((receipts, errors)) => {
                if !errors.is_empty() {
                    Err(errors.join("; "))
                } else {
                    Ok(format!("Undo berhasil ({} item dikembalikan).", receipts.len()))
                }
            }
            Err(e) => Err(e),
        },
        "rescan" => match scan_pouches(&st.mem, &Category::ALL_SCAN_TARGETS) {
            Ok(rep) => {
                let n = rep.pouches.len();
                let secs = rep.elapsed.as_secs_f64();
                st.report = rep;
                Ok(format!("Rescan OK ({:.2}s, {} pouch).", secs, n))
            }
            Err(e) => Err(e),
        },
        "arrow" => {
            let mem = st.mem;
            let arrow = st
                .report
                .pouches
                .iter_mut()
                .find(|h| h.category == Category::Arrows)
                .and_then(|h| h.read_live_opts(&mem, false).ok())
                .and_then(|l| l.into_iter().next());
            match arrow {
                Some(a) => commit_one(st, &[a], DupMode::TopUp, 999),
                None => Err("Normal Arrow tidak ditemukan.".to_string()),
            }
        }
        "repair_all" => {
            let mem = st.mem;
            let mut eq = Vec::new();
            for h in &mut st.report.pouches {
                if h.category.is_equipment() {
                    if let Ok(mut l) = h.read_live_opts(&mem, false) {
                        eq.append(&mut l);
                    }
                }
            }
            commit_one(st, &eq, DupMode::Repair, 0)
        }
        "topup_low_mat" => {
            let mem = st.mem;
            let mut low = Vec::new();
            for h in &mut st.report.pouches {
                if h.category == Category::Materials {
                    if let Ok(l) = h.read_live_opts(&mem, false) {
                        low.extend(l.into_iter().filter(|it| it.quantity < 20));
                    }
                }
            }
            if low.is_empty() {
                Ok("Semua Materials sudah >= 20.".to_string())
            } else {
                commit_one(st, &low, DupMode::TopUp, 20)
            }
        }
        "topup_all_zonai" => {
            let mem = st.mem;
            let mut zonai = Vec::new();
            for h in &mut st.report.pouches {
                if h.category == Category::ZonaiDevices {
                    if let Ok(mut l) = h.read_live_opts(&mem, false) {
                        zonai.append(&mut l);
                    }
                }
            }
            commit_one(st, &zonai, DupMode::TopUp, 20)
        }
        "dupe" | "topup" | "repair" => {
            let mem = st.mem;
            let cat = params.get("cat").and_then(|s| parse_cat(s));
            let slot = params.get("slot").and_then(|s| s.parse::<usize>().ok());
            let qty = params
                .get("qty")
                .and_then(|s| s.parse::<i32>().ok())
                .unwrap_or(10);
            match (cat, slot) {
                (Some(c), Some(sl)) => {
                    let found = st
                        .report
                        .pouches
                        .iter_mut()
                        .find(|h| h.category == c)
                        .and_then(|h| h.read_live_opts(&mem, false).ok())
                        .and_then(|l| l.into_iter().find(|it| it.slot_index == sl));
                    match found {
                        Some(item) => {
                            let mode = match op {
                                "topup" => DupMode::TopUp,
                                "repair" => DupMode::Repair,
                                _ => DupMode::Add,
                            };
                            commit_one(st, &[item], mode, qty)
                        }
                        None => Err("Item tidak ditemukan.".to_string()),
                    }
                }
                _ => Err("Parameter cat/slot tidak valid.".to_string()),
            }
        }
        "clone_food" => {
            let slot = params
                .get("slot")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(0);
            let qty = params
                .get("qty")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(5);
            clone_cooked_meal_in_save(&st.config.recomp_dir, slot, qty).map(|r| {
                format!(
                    "Cloned {} +{} ke {} (total {}/60). Load Save di game!",
                    r.item_name, r.cloned_count, r.slot_label, r.total_used
                )
            })
        }
        "sunny_food" => {
            let qty = params
                .get("qty")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(5);
            inject_sundelion_template_in_save(&st.config.recomp_dir, qty).map(|r| {
                format!(
                    "Added +{} {} ke {} (total {}/60). Load Save di game!",
                    r.cloned_count, r.item_name, r.slot_label, r.total_used
                )
            })
        }
        _ => Err(format!("Aksi '{}' tidak dikenal.", op)),
    };

    match res {
        Ok(m) => {
            st.last_msg = m.clone();
            (true, m)
        }
        Err(e) => {
            st.last_msg = e.clone();
            (false, e)
        }
    }
}

fn commit_one(
    st: &mut WebState,
    items: &[PouchItem],
    mode: DupMode,
    val: i32,
) -> Result<String, String> {
    let refs: Vec<&PouchItem> = items.iter().collect();
    let (batch_id, _, _) =
        st.duplicator
            .prepare_batch(&st.report.pouches, &refs, mode, val, st.config.max_stack)?;
    let (receipts, errors) = st
        .duplicator
        .commit_batch(&st.mem, &st.report.pouches, batch_id)?;
    if !errors.is_empty() {
        return Err(errors.join("; "));
    }
    if receipts.len() == 1 {
        let r = &receipts[0];
        Ok(format!(
            "{} ({} -> {})",
            r.display_name, r.before_qty, r.after_qty
        ))
    } else {
        Ok(format!("{} item diperbarui.", receipts.len()))
    }
}

fn parse_query(q: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(k.to_string(), v.to_string());
        }
    }
    map
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn write_http(stream: &mut TcpStream, status: &str, ctype: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        status,
        ctype,
        body.len(),
        body
    );
    let _ = stream.write_all(resp.as_bytes());
}

const INDEX_HTML: &str = r#"<!doctype html>
<html lang="id"><head>
<meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>TotK QoL Mod Menu</title>
<style>
:root{
  --bg:#0d1016;--panel:#141821;--card:#191e2a;--card-hover:#1f2636;--border:#272e3f;
  --text:#e8ecf4;--muted:#8a94a6;--accent:#38bdf8;--green:#22c55e;--amber:#f59e0b;--red:#ef4444;
}
*{box-sizing:border-box;margin:0;padding:0}
html,body{height:100dvh;overflow:hidden;background:var(--bg);color:var(--text);font-family:system-ui,-apple-system,Segoe UI,sans-serif;font-size:13px}
.app{display:flex;flex-direction:column;height:100dvh}

/* Top bar */
.topbar{height:46px;flex-shrink:0;display:flex;align-items:center;justify-content:space-between;gap:10px;padding:0 14px;background:var(--panel);border-bottom:1px solid var(--border)}
.brand-wrap{display:flex;align-items:center;gap:10px;min-width:0}
.brand{font-weight:800;letter-spacing:.6px;font-size:14px;color:#fff;white-space:nowrap}
.pill-meta{font-size:11px;color:var(--muted);background:#0f131b;border:1px solid var(--border);padding:3px 8px;border-radius:99px;white-space:nowrap}
.toast{font-size:12px;color:#bae6fd;background:rgba(56,189,248,.1);border:1px solid rgba(56,189,248,.25);padding:4px 10px;border-radius:8px;white-space:nowrap;overflow:hidden;text-overflow:ellipsis;max-width:420px}
.toast.err{color:#fecaca;background:rgba(239,68,68,.12);border-color:rgba(239,68,68,.3)}
.top-acts{display:flex;align-items:center;gap:6px;flex-shrink:0}

/* Buttons */
button{background:#1f2533;color:var(--text);border:1px solid #30384b;border-radius:7px;padding:5px 10px;font-size:12px;font-weight:600;cursor:pointer;transition:.12s ease;white-space:nowrap}
button:hover{background:#2a3245;border-color:#455069}
button:disabled{opacity:.42;cursor:not-allowed}
button.primary{background:#f1f5f9;color:#0f172a;border-color:#f1f5f9}
button.primary:hover{background:#fff}
button.ok{background:#166534;border-color:#22c55e;color:#fff}
button.ok:hover{background:#15803d}
button.warn{background:rgba(245,158,11,.14);border-color:#d97706;color:#fcd34d}
button.warn:hover{background:rgba(245,158,11,.24)}
button.danger{background:rgba(239,68,68,.14);border-color:#dc2626;color:#fca5a5}
button.sm{padding:4px 8px;font-size:11.5px;border-radius:6px}

/* Main workspace */
.workspace{flex:1;display:flex;min-height:0;overflow:hidden}

/* Sidebar */
.sidebar{width:236px;flex-shrink:0;background:var(--panel);border-right:1px solid var(--border);display:flex;flex-direction:column;gap:10px;padding:12px;overflow-y:auto}
.nav{display:flex;flex-direction:column;gap:4px}
.nav-btn{display:flex;align-items:center;justify-content:space-between;width:100%;padding:8px 10px;border-radius:8px;background:transparent;border:1px solid transparent;color:var(--muted);font-size:13px;font-weight:600;text-align:left}
.nav-btn:hover{background:#1b2130;color:var(--text)}
.nav-btn.active{background:#232b3e;border-color:#38445e;color:#fff}
.badge{font-size:11px;padding:1px 7px;border-radius:99px;background:#0f131b;color:var(--muted);font-weight:700}
.nav-btn.active .badge{background:#38bdf8;color:#082f49}
.badge.red{background:var(--red)!important;color:#fff!important}
.badge.green{background:#166534!important;color:#dcfce7!important}

.sec-title{font-size:10.5px;text-transform:uppercase;letter-spacing:.7px;color:var(--muted);font-weight:700;margin-top:2px}
.search{width:100%;padding:7px 10px;border-radius:8px;border:1px solid var(--border);background:#0f131b;color:#fff;font-size:12.5px;outline:none}
.search:focus{border-color:var(--accent)}

.chips{display:flex;flex-wrap:wrap;gap:5px}
.chip{padding:4px 8px;font-size:11.5px;border-radius:99px;background:#0f131b;border:1px solid var(--border);color:var(--muted)}
.chip.active{background:var(--accent);border-color:var(--accent);color:#082f49;font-weight:700}

.side-box{background:#0f131b;border:1px solid var(--border);border-radius:9px;padding:9px;display:flex;flex-direction:column;gap:7px}
.stat-row{display:flex;justify-content:space-between;font-size:12px;color:var(--muted)}
.stat-row b{color:var(--text)}

/* Content grid */
.main{flex:1;min-width:0;display:flex;flex-direction:column;overflow:hidden}
.content-head{flex-shrink:0;display:flex;align-items:center;justify-content:space-between;gap:8px;padding:8px 14px;border-bottom:1px solid var(--border);background:#10141d}
.content-title{font-weight:700;font-size:13px;color:#fff}
.content-sub{font-size:11.5px;color:var(--muted)}
.grid-wrap{flex:1;overflow-y:auto;padding:10px 14px 16px}
.grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(228px,1fr));gap:8px}

/* Item cards */
.card{background:var(--card);border:1px solid var(--border);border-radius:9px;padding:9px 10px;display:flex;flex-direction:column;gap:6px;transition:.12s ease}
.card:hover{background:var(--card-hover);border-color:#37425b}
.card.crit{border-color:rgba(239,68,68,.55);background:linear-gradient(180deg,rgba(239,68,68,.09),var(--card))}
.c-top{display:flex;align-items:flex-start;justify-content:space-between;gap:6px}
.c-name{font-weight:700;font-size:12.5px;color:#fff;line-height:1.25;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
.c-tag{font-size:10px;padding:2px 6px;border-radius:5px;background:#0f131b;border:1px solid var(--border);color:var(--muted);flex-shrink:0}
.c-slot{font-size:11px;color:var(--muted)}

/* Progress / Durability bar */
.bar-wrap{display:flex;flex-direction:column;gap:4px}
.bar-track{height:7px;width:100%;background:#0c1017;border-radius:99px;overflow:hidden;border:1px solid #222938}
.bar-fill{height:100%;border-radius:99px;transition:width .25s ease}
.bar-green{background:linear-gradient(90deg,#16a34a,#4ade80)}
.bar-amber{background:linear-gradient(90deg,#d97706,#fbbf24)}
.bar-red{background:linear-gradient(90deg,#dc2626,#f87171)}
.bar-blue{background:linear-gradient(90deg,#0284c7,#38bdf8)}
.bar-gray{background:#475569}

.c-stats{display:flex;align-items:center;justify-content:space-between;font-size:11.5px}
.pct{font-weight:800;font-size:12.5px}
.pct.green{color:#4ade80}.pct.amber{color:#fbbf24}.pct.red{color:#f87171}.pct.gray{color:#94a3b8}
.raw{color:var(--muted);font-variant-numeric:tabular-nums}
.c-acts{display:flex;gap:5px;margin-top:1px}
.c-acts button{flex:1}

/* Tweaks UI */
.info-banner{background:rgba(56,189,248,.09);border:1px solid rgba(56,189,248,.3);border-radius:9px;padding:10px 12px;margin-bottom:10px;font-size:12px;line-height:1.45;color:#dbeafe}
.info-banner b{color:#fff}
.master-card{background:var(--card);border:1px solid #38445e;border-radius:10px;padding:12px 14px;margin-bottom:10px;display:flex;align-items:center;justify-content:space-between;gap:12px}
.tw-group{font-size:11px;text-transform:uppercase;letter-spacing:.7px;color:var(--accent);font-weight:800;margin:10px 0 6px}
.tw-grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(265px,1fr));gap:8px}
.tw-card{background:var(--card);border:1px solid var(--border);border-radius:9px;padding:10px 12px;display:flex;align-items:center;justify-content:space-between;gap:10px}
.tw-card.dim{opacity:.65}
.tw-info{min-width:0}
.tw-title{font-weight:700;font-size:12.5px;color:#fff}
.tw-desc{font-size:11px;color:var(--muted);margin-top:2px;line-height:1.3}
.tw-key{font-family:ui-monospace,SFMono-Regular,monospace;font-size:10px;color:#64748b;margin-top:3px}

/* Toggle Switch */
.switch{position:relative;display:inline-block;width:42px;height:24px;flex-shrink:0}
.switch input{opacity:0;width:0;height:0}
.slider{position:absolute;cursor:pointer;inset:0;background:#2a3245;border:1px solid #3d4861;border-radius:99px;transition:.16s}
.slider:before{position:absolute;content:"";height:16px;width:16px;left:3px;bottom:3px;background:#cbd5e1;border-radius:50%;transition:.16s}
.switch input:checked + .slider{background:#16a34a;border-color:#22c55e}
.switch input:checked + .slider:before{transform:translateX(18px);background:#fff}

.empty{padding:24px;text-align:center;color:var(--muted);background:var(--card);border:1px dashed var(--border);border-radius:10px}

/* Mobile / narrow screens */
@media (max-width:760px){
  .topbar{height:auto;padding:8px 10px;flex-wrap:wrap}
  .pill-meta{display:none}
  .toast{max-width:100%;order:3;width:100%}
  .workspace{flex-direction:column}
  .sidebar{width:100%;border-right:none;border-bottom:1px solid var(--border);padding:8px 10px;gap:7px;overflow:visible}
  .nav{flex-direction:row;overflow-x:auto;gap:5px}
  .nav-btn{width:auto;padding:6px 9px;font-size:12px;gap:6px;flex-shrink:0}
  .sec-title,.side-box{display:none}
  .grid{grid-template-columns:repeat(auto-fill,minmax(160px,1fr))}
}
</style></head><body>
<div class="app">
  <header class="topbar">
    <div class="brand-wrap">
      <span class="brand">TOTK QOL</span>
      <span id="metaPill" class="pill-meta">PID - · Save -</span>
      <div id="toast" class="toast">Memuat...</div>
    </div>
    <div class="top-acts">
      <button id="btnArrow" class="warn" onclick="act('arrow')">Arrow</button>
      <button id="btnAuto" onclick="act('autofix')">AutoFix:OFF</button>
      <button id="btnUndo" onclick="act('undo')" disabled>Undo</button>
      <button onclick="act('rescan')">Rescan</button>
    </div>
  </header>

  <div class="workspace">
    <aside class="sidebar">
      <div class="nav">
        <button id="t-materials" class="nav-btn active" onclick="setTab('materials')"><span>Materials</span><span id="c-materials" class="badge">0</span></button>
        <button id="t-zonai" class="nav-btn" onclick="setTab('zonai')"><span>Zonai Devices</span><span id="c-zonai" class="badge">0</span></button>
        <button id="t-equipment" class="nav-btn" onclick="setTab('equipment')"><span>Equipment</span><span id="c-equipment" class="badge">0</span></button>
        <button id="t-food" class="nav-btn" onclick="setTab('food')"><span>Food</span><span id="c-food" class="badge">0</span></button>
        <button id="t-shrine" class="nav-btn" onclick="setTab('shrine')"><span>Shrine Skip</span><span id="c-shrine" class="badge">TP</span></button>
        <button id="t-tweaks" class="nav-btn" onclick="setTab('tweaks')"><span>Tweaks</span><span id="c-tweaks" class="badge">OFF</span></button>
      </div>

      <input id="q" class="search" placeholder="Cari item / slot..." oninput="render()">

      <div class="sec-title">Filter Cepat</div>
      <div id="filterChips" class="chips"></div>

      <div class="sec-title">Aksi & Ringkasan</div>
      <div id="sideBox" class="side-box"></div>
    </aside>

    <main class="main">
      <div class="content-head">
        <div>
          <span id="viewTitle" class="content-title">Materials</span>
          <span id="viewSub" class="content-sub"> · 0 item</span>
        </div>
        <div id="headActs" style="display:flex;gap:6px"></div>
      </div>
      <div class="grid-wrap" id="gridWrap"></div>
    </main>
  </div>
</div>

<script>
let tab='materials', subFilter='all', state={items:[],tweaks:[],counts:{}};

function esc(s){
  return String(s??'').replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;').replace(/"/g,'&quot;');
}

function setToast(text, isErr){
  const el=document.getElementById('toast');
  el.textContent=text;
  el.className='toast'+(isErr?' err':'');
}

async function load(){
  try{
    const r=await fetch('/api/state?tab='+tab);
    state=await r.json();
    updateChrome();
    render();
  }catch(e){
    setToast('Koneksi terputus...', true);
  }
}

function updateChrome(){
  document.getElementById('metaPill').textContent='PID '+state.pid+' · Save: '+state.save_slot;
  document.getElementById('btnArrow').textContent=state.arrow_qty>=0?('Arrow '+state.arrow_qty+' → 999'):'Arrow N/A';
  const ba=document.getElementById('btnAuto');
  ba.textContent='AutoFix:'+(state.auto_repair?'ON':'OFF');
  ba.className=state.auto_repair?'ok':'';
  document.getElementById('btnUndo').disabled=!state.can_undo||state.read_only;

  const c=state.counts||{};
  document.getElementById('c-materials').textContent=c.materials??0;
  document.getElementById('c-zonai').textContent=c.zonai??0;
  document.getElementById('c-food').textContent=c.food??0;

  const ce=document.getElementById('c-equipment');
  if((c.eq_critical||0)>0){
    ce.textContent=(c.equipment||0)+' (!'+c.eq_critical+')';
    ce.className='badge red';
  }else{
    ce.textContent=c.equipment??0;
    ce.className='badge';
  }

  const ct=document.getElementById('c-tweaks');
  ct.textContent=state.tweaks_master?('ON · '+(state.tweaks_active||0)):'OFF';
  ct.className='badge'+(state.tweaks_master?' green':'');

  if(state.msg) setToast(state.msg, false);

  renderFilters();
  renderSideBox();
}

function renderFilters(){
  const fc=document.getElementById('filterChips');
  let opts=[];
  if(tab==='equipment'){
    opts=[['all','Semua'],['weapons','Weapons'],['bows','Bows'],['shields','Shields'],['damaged','Rusak'],['crit','Kritis']];
  }else if(tab==='materials'||tab==='zonai'){
    opts=[['all','Semua'],['lt20','Stok <20'],['lt10','Stok <10']];
  }else if(tab==='food'){
    opts=[['all','Semua'],['cooked','Cooked'],['roasted','Roasted']];
  }else if(tab==='shrine'){
    opts=[];
  }else{
    opts=[['all','Semua'],['on','Aktif'],['off','Mati']];
  }
  if(!opts.some(o=>o[0]===subFilter)) subFilter='all';
  fc.innerHTML=opts.map(([id,lbl])=>`<button class="chip ${subFilter===id?'active':''}" onclick="setFilter('${id}')">${lbl}</button>`).join('');
}

function renderSideBox(){
  const sb=document.getElementById('sideBox');
  const ha=document.getElementById('headActs');
  const c=state.counts||{};
  if(tab==='equipment'){
    const avg=c.eq_avg_pct??100;
    const barCls=avg>60?'bar-green':(avg>25?'bar-amber':'bar-red');
    sb.innerHTML=`
      <div class="stat-row"><span>Total Equip</span><b>${c.equipment||0}</b></div>
      <div class="stat-row"><span>Rusak</span><b style="color:#fbbf24">${c.eq_damaged||0}</b></div>
      <div class="stat-row"><span>Kritis</span><b style="color:#f87171">${c.eq_critical||0}</b></div>
      <div class="stat-row"><span>Rata-rata Dur</span><b>${avg}%</b></div>
      <div class="bar-track"><div class="bar-fill ${barCls}" style="width:${avg}%"></div></div>
      <button class="primary" onclick="act('repair_all')">Repair All (Lepas Dulu)</button>`;
    ha.innerHTML=`<button class="primary sm" onclick="act('repair_all')">Repair All</button>`;
  }else if(tab==='materials'){
    sb.innerHTML=`
      <div class="stat-row"><span>Total Materials</span><b>${c.materials||0}</b></div>
      <button class="primary" onclick="act('topup_low_mat')">TopUp Stok &lt;20 → 20</button>`;
    ha.innerHTML=`<button class="sm" onclick="act('topup_low_mat')">TopUp &lt;20 → 20</button>`;
  }else if(tab==='zonai'){
    sb.innerHTML=`
      <div class="stat-row"><span>Total Zonai</span><b>${c.zonai||0}</b></div>
      <button class="primary" onclick="act('topup_all_zonai')">TopUp Semua → 20</button>`;
    ha.innerHTML=`<button class="sm" onclick="act('topup_all_zonai')">TopUp All → 20</button>`;
  }else if(tab==='food'){
    const used=c.food||0;
    const fpct=Math.min(100, Math.round((used/60)*100));
    const fcls=used>=56?'bar-red':(used>=45?'bar-amber':'bar-green');
    sb.innerHTML=`
      <div class="stat-row"><span>Slot Terpakai</span><b>${used} / 60</b></div>
      <div class="bar-track"><div class="bar-fill ${fcls}" style="width:${fpct}%"></div></div>
      <button class="warn" onclick="act('sunny_food&qty=5')">+5 Sunny Sundelion (Save)</button>
      <button onclick="act('sunny_food&qty=10')">+10 Sunny (Save)</button>`;
    ha.innerHTML=`<button class="warn sm" onclick="act('sunny_food&qty=5')">+5 Sunny (Save)</button>`;
  }else if(tab==='shrine'){
    const sh=state.shrine||{};
    sb.innerHTML=`
      <div class="stat-row"><span>Shrine</span><b>${sh.detected?esc(sh.detected.name):'-'}</b></div>
      <button class="ok" onclick="act('tp_altar')">Teleport ke Altar</button>
      <button ${sh.can_back?'':'disabled'} onclick="act('tp_back')">Balik ke Posisi Awal</button>`;
    ha.innerHTML='';
  }else{
    sb.innerHTML=`
      <div class="stat-row"><span>Master Switch</span><b>${state.tweaks_master?'ON':'OFF'}</b></div>
      <div class="stat-row"><span>Tweak Aktif</span><b>${state.tweaks_active||0} / 12</b></div>
      <button class="ok" onclick="act('tweak_all&val=1')">Aktifkan Semua</button>
      <button class="danger" onclick="act('tweak_all&val=0')">Matikan Semua</button>`;
    ha.innerHTML=`<button class="ok sm" onclick="act('tweak_all&val=1')">Enable All</button><button class="danger sm" onclick="act('tweak_all&val=0')">Disable All</button>`;
  }
}

function render(){
  const q=document.getElementById('q').value.trim().toLowerCase();
  const wrap=document.getElementById('gridWrap');
  const titles={shrine:'Shrine Skip (Teleport ke Altar)',materials:'Materials',zonai:'Zonai Devices',equipment:'Equipment Durability',food:'Food & Meals',tweaks:'Gameplay Tweaks (totk.ini)'};
  document.getElementById('viewTitle').textContent=titles[tab]||tab;

  if(tab==='tweaks'){
    renderTweaks(wrap, q);
    return;
  }
  if(tab==='shrine'){
    renderShrine(wrap, q);
    return;
  }

  let rows=(state.items||[]).filter(i=>{
    if(q && !i.name.toLowerCase().includes(q) && !i.actor.toLowerCase().includes(q) && !String(i.slot).includes(q) && !i.sub.toLowerCase().includes(q)) return false;
    if(tab==='equipment'){
      if(subFilter==='weapons') return i.cat==='weapons';
      if(subFilter==='bows') return i.cat==='bows';
      if(subFilter==='shields') return i.cat==='shields';
      if(subFilter==='damaged') return i.damaged;
      if(subFilter==='crit') return i.crit;
    }else if(tab==='materials'||tab==='zonai'){
      if(subFilter==='lt20') return i.qty<20;
      if(subFilter==='lt10') return i.qty<10;
    }else if(tab==='food'){
      if(subFilter==='cooked') return !i.stackable;
      if(subFilter==='roasted') return i.stackable;
    }
    return true;
  });

  if(tab==='food'){
    const grouped=[];
    const byActor=new Map();
    for(const i of rows){
      if(!i.stackable){
        let g=byActor.get(i.actor);
        if(!g){
          g={...i, count:1, slots:[i.slot]};
          byActor.set(i.actor, g);
          grouped.push(g);
        }else{
          g.count++;
          g.slots.push(i.slot);
        }
      }else{
        grouped.push(i);
      }
    }
    rows=grouped;
    document.getElementById('viewSub').textContent=' · '+rows.length+' jenis · '+(state.items||[]).length+'/60 slot';
  }else{
    document.getElementById('viewSub').textContent=' · '+rows.length+' / '+(state.items||[]).length+' item';
  }

  if(!rows.length){
    wrap.innerHTML='<div class="empty">Tidak ada item yang cocok dengan filter.</div>';
    return;
  }

  wrap.innerHTML='<div class="grid">'+rows.map(i=>{
    if(i.eq){
      const pct=i.pct;
      const barCls=i.qty<=0?'bar-gray':(i.crit||pct<=25?'bar-red':(pct<=60?'bar-amber':'bar-green'));
      const pctCls=i.qty<=0?'gray':(i.crit||pct<=25?'red':(pct<=60?'amber':'green'));
      const status=i.qty<=0?'RECHARGE':(i.crit?'CRITICAL!':(i.damaged?'DAMAGED':'FULL'));
      return `<div class="card ${i.crit?'crit':''}">
        <div class="c-top">
          <div class="c-name" title="${esc(i.name)}">${esc(i.name)}</div>
          <span class="c-tag">${esc(i.sub)}</span>
        </div>
        <div class="bar-wrap">
          <div class="bar-track"><div class="bar-fill ${barCls}" style="width:${pct}%"></div></div>
          <div class="c-stats">
            <span class="pct ${pctCls}">${pct}% · ${status}</span>
            <span class="raw">${i.qty}/${i.max} · #${i.slot}</span>
          </div>
        </div>
        <div class="c-acts">
          <button class="${i.damaged?'primary':'sm'}" ${!i.damaged?'disabled':''} onclick="act('repair&cat=${i.cat}&slot=${i.slot}')">${i.damaged?'Repair 100%':'Full'}</button>
        </div>
      </div>`;
    }

    if(i.cat==='food'&&!i.stackable){
      const cnt=i.count||1;
      const fpct=Math.min(100, Math.round((cnt/60)*100));
      const slotInfo=cnt>1?(`#${i.slot} (+${cnt-1} slot)`):(`Slot #${i.slot}`);
      return `<div class="card">
        <div class="c-top">
          <div class="c-name" title="${esc(i.name)}">${esc(i.name)}</div>
          <span class="c-tag">Cooked</span>
        </div>
        <div class="bar-wrap">
          <div class="bar-track"><div class="bar-fill bar-amber" style="width:${Math.max(4,fpct)}%"></div></div>
          <div class="c-stats">
            <span class="pct amber">x${cnt} slot</span>
            <span class="raw">${slotInfo} · via Save</span>
          </div>
        </div>
        <div class="c-acts">
          <button class="warn sm" onclick="act('clone_food&slot=${i.slot}&qty=5')">Clone +5</button>
          <button class="sm" onclick="act('clone_food&slot=${i.slot}&qty=10')">+10</button>
        </div>
      </div>`;
    }

    const spct=Math.min(100, Math.round((i.qty/999)*100));
    const scls=i.qty<10?'amber':'green';
    return `<div class="card">
      <div class="c-top">
        <div class="c-name" title="${esc(i.name)}">${esc(i.name)}</div>
        <span class="c-tag">${esc(i.sub)}</span>
      </div>
      <div class="bar-wrap">
        <div class="bar-track"><div class="bar-fill bar-blue" style="width:${Math.max(2,spct)}%"></div></div>
        <div class="c-stats">
          <span class="pct ${scls}">x${i.qty}</span>
          <span class="raw">#${i.slot} · Max ${i.max}</span>
        </div>
      </div>
      <div class="c-acts">
        <button class="sm" onclick="act('dupe&cat=${i.cat}&slot=${i.slot}&qty=10')">+10</button>
        <button class="sm primary" onclick="act('dupe&cat=${i.cat}&slot=${i.slot}&qty=50')">+50</button>
        <button class="sm" onclick="act('topup&cat=${i.cat}&slot=${i.slot}&qty=999')">Max</button>
      </div>
    </div>`;
  }).join('')+'</div>';
}

function renderTweaks(wrap, q){
  const list=state.tweaks||[];
  const master=list.find(t=>t.key==='gameplay_tweaks_enabled')||{key:'gameplay_tweaks_enabled',label:'Master Gameplay Tweaks',desc:'Saklar utama',on:false};
  let subs=list.filter(t=>t.key!=='gameplay_tweaks_enabled').filter(t=>{
    if(q && !t.label.toLowerCase().includes(q) && !t.desc.toLowerCase().includes(q) && !t.key.toLowerCase().includes(q)) return false;
    if(subFilter==='on') return t.on;
    if(subFilter==='off') return !t.on;
    return true;
  });

  document.getElementById('viewSub').textContent=' · '+(state.tweaks_active||0)+' / 12 aktif';

  const groups=['Ultrahand','Wheels & Items','Map'];
  let html=`
    <div class="info-banner">
      <b>Kenapa perlu restart game?</b> Pengaturan di tab ini menulis langsung ke file <code>totk.ini</code>, yang hanya dibaca TotK Recomp saat game pertama dibuka.<br>
      <b>Mau langsung aktif tanpa restart?</b> Tekan tombol <b>F1</b> di dalam game → pilih tab <b>Gameplay Tweaks</b> (perubahan di menu F1 langsung aktif secara live!).
    </div>
    <div class="master-card">
      <div>
        <div class="tw-title" style="font-size:14px">${esc(master.label)}</div>
        <div class="tw-desc">${esc(master.desc)}</div>
        <div class="tw-key">${esc(master.key)} = ${master.on?1:0}</div>
      </div>
      <label class="switch">
        <input type="checkbox" ${master.on?'checked':''} onchange="toggleTweak('${master.key}',this.checked)">
        <span class="slider"></span>
      </label>
    </div>`;

  for(const g of groups){
    const gItems=subs.filter(t=>t.group===g);
    if(!gItems.length) continue;
    html+=`<div class="tw-group">${esc(g)}</div><div class="tw-grid">`+gItems.map(t=>`
      <div class="tw-card ${!master.on?'dim':''}">
        <div class="tw-info">
          <div class="tw-title">${esc(t.label)}</div>
          <div class="tw-desc">${esc(t.desc)}</div>
          <div class="tw-key">${esc(t.key)}</div>
        </div>
        <label class="switch">
          <input type="checkbox" ${t.on?'checked':''} onchange="toggleTweak('${t.key}',this.checked)">
          <span class="slider"></span>
        </label>
      </div>`).join('')+'</div>';
  }

  if(!subs.length) html+='<div class="empty">Tidak ada tweak yang cocok dengan filter.</div>';
  wrap.innerHTML=html;
}

function renderShrine(wrap, q){
  const sh=state.shrine||{};
  const p=sh.pos;
  const d=sh.detected;
  document.getElementById('viewSub').textContent=d?(' · di dalam '+d.name):' · tidak di dalam shrine';
  let html=`
    <div class="info-banner">
      <b>Cara pakai:</b> masuk ke shrine di game, berdiri diam (jangan lompat/terbang), lalu klik <b>Teleport ke Altar</b>.
      Shrine terdeteksi otomatis dari posisi Link. Kalau deteksi salah, pilih manual dari daftar di bawah.
      <br><b>Tips:</b> kalau ada gerbang/pagar sebelum altar, teleport langsung menaruh Link di depan altar.
    </div>
    <div class="master-card">
      <div>
        <div class="tw-title" style="font-size:15px">${d?esc(d.name):'Tidak di dalam shrine'}</div>
        <div class="tw-desc">${d?('Terdeteksi '+d.id+' · jarak ke objek shrine '+d.dist+' m'):'Masuk shrine dulu, deteksi otomatis berjalan tiap 2 detik.'}</div>
        <div class="tw-key">Posisi Link: ${p?p.join(', '):'N/A (belum masuk game?)'}</div>
      </div>
      <div style="display:flex;gap:6px">
        <button class="ok" ${d?'':'disabled'} onclick="act('tp_altar')">Teleport ke Altar</button>
        <button ${sh.can_back?'':'disabled'} onclick="act('tp_back')">Balik</button>
      </div>
    </div>
    <div class="tw-group">Pilih manual</div>`;
  const list=(sh.list||[]).map((n,i)=>({n,i})).filter(x=>!q||x.n.toLowerCase().includes(q));
  html+='<div class="tw-grid">'+list.map(x=>`
    <div class="tw-card" style="padding:8px 10px">
      <div class="tw-info"><div class="tw-title">${esc(x.n)}</div><div class="tw-key">Dungeon${String(x.i).padStart(3,'0')}</div></div>
      <button class="sm ${d&&d.idx===x.i?'ok':''}" onclick="act('tp_altar&idx=${x.i}')">TP Altar</button>
    </div>`).join('')+'</div>';
  wrap.innerHTML=html;
}

function toggleTweak(key, on){
  act('tweak_set&key='+encodeURIComponent(key)+'&val='+(on?'1':'0'));
}

async function act(q){
  try{
    const r=await fetch('/api/action?op='+q,{method:'POST'});
    const j=await r.json();
    setToast((j.ok?'[OK] ':'[ERR] ')+j.msg, !j.ok);
    load();
  }catch(e){
    setToast('Gagal mengirim perintah.', true);
  }
}

function setTab(t){
  tab=t; subFilter='all';
  ['materials','zonai','equipment','food','shrine','tweaks'].forEach(x=>{
    document.getElementById('t-'+x).className='nav-btn'+(x===t?' active':'');
  });
  document.getElementById('gridWrap').scrollTop=0;
  load();
}

function setFilter(f){
  subFilter=f;
  renderFilters();
  render();
}

load();
setInterval(load, 2000);
</script></body></html>"#;
