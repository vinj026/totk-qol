mod core;
mod features;
mod ui;

use std::env;
use std::process;

use crate::core::config::{config_path, load_or_init_config};
use crate::core::duplicator::{DupMode, Duplicator};
use crate::core::inventory::{Category, PouchItem};
use crate::core::memory::ProcessMemory;
use crate::core::permission::preflight_read_check;
use crate::core::process::locate_totk_process;
use crate::core::scanner::scan_pouches;
use crate::ui::cli::run_cli;
use crate::ui::tui::run_tui;
use crate::ui::web::run_web;

enum OneLiner {
    Dupe(String, i32),
    TopUp(String, i32),
    RepairAll,
}

struct Args {
    pid: Option<i32>,
    read_only: bool,
    cli_mode: bool,
    web_mode: bool,
    web_port: Option<u16>,
    dump_candidates: bool,
    categories: Vec<Category>,
    one_liner: Option<OneLiner>,
}

fn parse_query_qty(spec: &str, flag: &str) -> Result<(String, i32), String> {
    let Some((q, n_str)) = spec.rsplit_once(':') else {
        return Err(format!(
            "Format `{}` tidak valid: '{}'. Gunakan `<query>:<angka>`, contoh `Apple:20`.",
            flag, spec
        ));
    };
    let q = q.trim();
    if q.is_empty() {
        return Err(format!("Query pada `{}` tidak boleh kosong.", flag));
    }
    let val = n_str
        .trim()
        .trim_start_matches('+')
        .parse::<i32>()
        .map_err(|_| format!("Angka tidak valid pada `{}`: '{}'", flag, n_str))?;
    if val <= 0 {
        return Err(format!("Angka pada `{}` harus > 0.", flag));
    }
    Ok((q.to_string(), val))
}

fn parse_args() -> Result<Args, String> {
    let mut pid = None;
    let mut read_only = false;
    let mut cli_mode = false;
    let mut web_mode = false;
    let mut web_port = None;
    let mut dump_candidates = false;
    let mut categories = Category::ALL_SCAN_TARGETS.to_vec();
    let mut one_liner: Option<OneLiner> = None;

    let mut it = env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_help();
                process::exit(0);
            }
            "--read-only" => read_only = true,
            "--cli" => cli_mode = true,
            "--web" => web_mode = true,
            "--port" => {
                let val = it
                    .next()
                    .ok_or_else(|| "Argumen `--port` membutuhkan nomor port.".to_string())?;
                let parsed = val
                    .parse::<u16>()
                    .map_err(|_| format!("Port tidak valid: '{}'", val))?;
                web_port = Some(parsed);
            }
            "--dump-candidates" => {
                dump_candidates = true;
                cli_mode = true;
            }
            "--pid" => {
                let val = it
                    .next()
                    .ok_or_else(|| "Argumen `--pid` membutuhkan angka PID.".to_string())?;
                let parsed = val
                    .parse::<i32>()
                    .map_err(|_| format!("PID tidak valid: '{}'", val))?;
                pid = Some(parsed);
            }
            "--category" => {
                let val = it.next().ok_or_else(|| {
                    "Argumen `--category` membutuhkan: materials, arrows, zonai, equipment, food, atau all."
                        .to_string()
                })?;
                categories = match val.to_lowercase().as_str() {
                    "materials" => vec![Category::Materials],
                    "arrows" => vec![Category::Arrows],
                    "zonai" => vec![Category::ZonaiDevices],
                    "equipment" => vec![Category::Weapons, Category::Bows, Category::Shields],
                    "food" => vec![Category::Food],
                    "all" => Category::ALL_SCAN_TARGETS.to_vec(),
                    _ => {
                        return Err(format!(
                            "Kategori tidak dikenal: '{}'. Pilih: materials, arrows, zonai, equipment, food, atau all.",
                            val
                        ))
                    }
                };
            }
            "--dupe" => {
                let spec = it
                    .next()
                    .ok_or_else(|| "Argumen `--dupe` membutuhkan `<query>:<qty>`.".to_string())?;
                let (q, qty) = parse_query_qty(&spec, "--dupe")?;
                one_liner = Some(OneLiner::Dupe(q, qty));
            }
            "--topup" => {
                let spec = it
                    .next()
                    .ok_or_else(|| "Argumen `--topup` membutuhkan `<query>:<target>`.".to_string())?;
                let (q, target) = parse_query_qty(&spec, "--topup")?;
                one_liner = Some(OneLiner::TopUp(q, target));
            }
            "--repair-all" => {
                one_liner = Some(OneLiner::RepairAll);
            }
            other => {
                return Err(format!(
                    "Argumen tidak dikenal: '{}'. Jalankan dengan `--help` untuk bantuan.",
                    other
                ));
            }
        }
    }

    Ok(Args {
        pid,
        read_only,
        cli_mode,
        web_mode,
        web_port,
        dump_candidates,
        categories,
        one_liner,
    })
}

fn print_help() {
    let cfg_str = config_path()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "~/.config/totk-qol/config.toml".to_string());

    println!(
        "TotK QoL v2.0.0 — Modular Companion (TUI + Phone Web UI + progress.sav Food Cloner)\n\n\
         PENGGUNAAN:\n\
           totk-qol [OPSI]\n\n\
         OPSI:\n\
           (tanpa flag)                Jalankan TUI interaktif (default)\n\
           --web                       Jalankan Web Companion (bisa dibuka dari HP / browser)\n\
           --port <PORT>               Port Web Companion (default: 7070)\n\
           --cli                       Antarmuka teks klasik (fallback)\n\
           --read-only                 Kunci mode baca-saja\n\
           --pid <PID>                 Attach ke PID TotK Recomp secara eksplisit\n\
           --category <cat>            materials | arrows | zonai | equipment | food | all\n\
           --dupe <query>:<qty>        One-liner: tambah stok item\n\
           --topup <query>:<target>    One-liner: isi stok hingga target\n\
           --repair-all                One-liner: repair seluruh Weapon/Bow/Shield\n\
           --dump-candidates           Diagnostik kandidat memori (mode CLI)\n\
           -h, --help                  Tampilkan bantuan ini\n\n\
         KONFIGURASI:\n\
           {}",
        cfg_str
    );
}

fn run_one_liner(
    mem: &ProcessMemory,
    action: OneLiner,
    max_stack: i32,
) -> Result<(), String> {
    let scan_cats = match &action {
        OneLiner::RepairAll => &[Category::Weapons, Category::Bows, Category::Shields][..],
        OneLiner::Dupe(_, _) | OneLiner::TopUp(_, _) => &Category::ALL_SCAN_TARGETS[..],
    };

    let mut report = scan_pouches(mem, scan_cats)?;
    let mut dup = Duplicator::new();

    match action {
        OneLiner::RepairAll => {
            let mut all_eq: Vec<PouchItem> = Vec::new();
            for handle in &mut report.pouches {
                if handle.category.is_equipment() {
                    if let Ok(mut list) = handle.read_live(mem) {
                        all_eq.append(&mut list);
                    }
                }
            }
            let refs: Vec<&PouchItem> = all_eq.iter().collect();
            let (batch_id, _, skipped) =
                dup.prepare_batch(&report.pouches, &refs, DupMode::Repair, 0, max_stack)?;
            let (receipts, errors) = dup.commit_batch(mem, &report.pouches, batch_id)?;
            for r in &receipts {
                println!(
                    "[OK] Repaired {} (Slot {}): {} -> {} (+{})",
                    r.display_name, r.slot_index, r.before_qty, r.after_qty, r.added_qty
                );
            }
            if !skipped.is_empty() {
                println!("[INFO] Sudah full: {} item.", skipped.len());
            }
            if !errors.is_empty() {
                return Err(errors.join("; "));
            }
            Ok(())
        }
        OneLiner::Dupe(query, qty) => run_item_one_liner(mem, &mut report.pouches, &mut dup, &query, qty, DupMode::Add, max_stack),
        OneLiner::TopUp(query, qty) => run_item_one_liner(mem, &mut report.pouches, &mut dup, &query, qty, DupMode::TopUp, max_stack),
    }
}

fn run_item_one_liner(
    mem: &ProcessMemory,
    pouches: &mut [crate::core::inventory::PouchHandle],
    dup: &mut Duplicator,
    query: &str,
    qty: i32,
    mode: DupMode,
    max_stack: i32,
) -> Result<(), String> {
    let q_lower = query.to_lowercase();
    let q_slot = query.parse::<usize>().ok();

    let mut matched: Option<PouchItem> = None;
    for handle in pouches.iter_mut() {
        if handle.category.is_equipment() {
            continue;
        }
        let Ok(items) = handle.read_live(mem) else {
            continue;
        };
        if let Some(it) = items.into_iter().find(|it| {
            q_slot == Some(it.slot_index)
                || it.actor_name.eq_ignore_ascii_case(query)
                || it.display_name.to_lowercase() == q_lower
                || it.display_name.to_lowercase().contains(&q_lower)
        }) {
            matched = Some(it);
            break;
        }
    }

    let Some(item) = matched else {
        return Err(format!("Item '{}' tidak ditemukan di inventory aktif.", query));
    };

    let (batch_id, _, _) = dup.prepare_batch(pouches, &[&item], mode, qty, max_stack)?;
    let (receipts, errors) = dup.commit_batch(mem, pouches, batch_id)?;
    if let Some(r) = receipts.first() {
        println!(
            "[OK] {} TX #{}: {} (Slot {}) {} -> {} (+{})",
            mode.label(),
            r.tx_id,
            r.display_name,
            r.slot_index,
            r.before_qty,
            r.after_qty,
            r.added_qty
        );
        return Ok(());
    }
    Err(errors.join("; "))
}

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("[ERROR] {}", e);
            process::exit(2);
        }
    };

    let config = load_or_init_config();

    let proc_info = match locate_totk_process(args.pid) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[ERROR] {}", e);
            process::exit(1);
        }
    };

    if let Err(e) = preflight_read_check(proc_info.pid) {
        eprintln!("[ERROR] {}", e);
        process::exit(1);
    }

    let mem = ProcessMemory::new(proc_info.pid);

    if let Some(one_liner) = args.one_liner {
        if args.read_only {
            eprintln!("[ERROR] CLI one-liner tidak dapat digabung dengan --read-only.");
            process::exit(2);
        }
        if let Err(e) = run_one_liner(&mem, one_liner, config.max_stack) {
            eprintln!("[ERROR] {}", e);
            process::exit(1);
        }
        return;
    }

    if args.web_mode {
        if let Err(e) = run_web(proc_info, mem, config, args.read_only, args.web_port) {
            eprintln!("[ERROR] {}", e);
            process::exit(1);
        }
    } else if args.cli_mode {
        if let Err(e) = run_cli(
            &proc_info,
            &mem,
            &args.categories,
            args.read_only,
            args.dump_candidates,
        ) {
            eprintln!("[ERROR] {}", e);
            process::exit(1);
        }
    } else if let Err(e) = run_tui(proc_info, mem, config, args.read_only) {
        eprintln!("[ERROR] {}", e);
        process::exit(1);
    }
}
