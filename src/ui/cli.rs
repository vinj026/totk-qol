use std::io::{self, Write};

use crate::core::duplicator::Duplicator;
use crate::core::inventory::{Category, PouchHandle, PouchItem};
use crate::core::memory::{ProcessMemory, WriteMethod};
use crate::core::process::{self_vm_rss_kib, ProcessInfo};
use crate::core::scanner::{scan_pouches, ScanReport};

pub fn run_cli(
    proc_info: &ProcessInfo,
    mem: &ProcessMemory,
    targets: &[Category],
    read_only: bool,
    dump_candidates: bool,
) -> Result<(), String> {
    let mut report = run_and_print_scan(mem, targets, dump_candidates)?;
    let mut duplicator = Duplicator::new();
    let mut active_idx: usize = 0;
    let mut filter_text = String::new();

    loop {
        let mut live_items: Vec<PouchItem> = Vec::new();

        if report.pouches.is_empty() {
            println!("\n[!] Tidak ada kategori Pouch yang ditemukan di memori.");
            println!("    Pastikan save game sudah dimuat (in-game, bukan di title screen).");
        } else {
            if active_idx >= report.pouches.len() {
                active_idx = 0;
            }
            let handle = &mut report.pouches[active_idx];
            print_pouch_header(proc_info, handle, read_only);

            match handle.read_live(mem) {
                Ok(items) => {
                    print_items_table(&items, &filter_text);
                    live_items = items;
                }
                Err(e) => {
                    println!("  [ERROR] {}", e);
                    if !handle.stock_candidates.is_empty() {
                        print_candidates(handle);
                    }
                }
            }
        }

        println!();
        if read_only {
            println!(
                "[MODE READ-ONLY] Perintah: [r] Refresh  [f] Filter  [c] Ganti Kategori  [i] Info Kandidat  [s] Rescan  [q] Keluar"
            );
        } else {
            println!(
                "[MVP INTERAKTIF] Ketik NOMOR SLOT untuk duplikasi, atau: [r] Refresh  [f] Filter  [c] Ganti Kategori  [l] Log TX  [i] Info Kandidat  [s] Rescan  [q] Keluar"
            );
        }
        print!("> ");
        let _ = io::stdout().flush();

        let mut input = String::new();
        if io::stdin().read_line(&mut input).is_err() {
            break;
        }
        let cmd = input.trim();
        let cmd_lower = cmd.to_lowercase();

        match cmd_lower.as_str() {
            "q" | "quit" | "exit" => {
                println!("Keluar dari TotK Bulk Drop.");
                break;
            }
            "r" | "" => {
                // Re-read live memory on next loop iteration.
            }
            "s" | "rescan" => {
                filter_text.clear();
                report = run_and_print_scan(mem, targets, dump_candidates)?;
            }
            "c" => {
                if report.pouches.len() > 1 {
                    active_idx = (active_idx + 1) % report.pouches.len();
                    filter_text.clear();
                } else {
                    println!("  Hanya ada 1 kategori yang terdeteksi.");
                }
            }
            "f" => {
                print!("Masukkan kata kunci filter (kosongkan untuk reset): ");
                let _ = io::stdout().flush();
                let mut f = String::new();
                if io::stdin().read_line(&mut f).is_ok() {
                    filter_text = f.trim().to_lowercase();
                }
            }
            "i" => {
                if let Some(handle) = report.pouches.get(active_idx) {
                    print_candidates(handle);
                }
            }
            "l" => {
                print_tx_history(&duplicator);
            }
            _ => {
                // If numeric input and write mode is enabled, initiate selective duplication for that slot.
                if let Ok(slot_num) = cmd_lower.parse::<usize>() {
                    if read_only {
                        println!("  [INFO] Program berjalan dalam mode `--read-only`. Jalankan tanpa `--read-only` untuk duplikasi.");
                        continue;
                    }
                    let Some(handle) = report.pouches.get(active_idx) else {
                        println!("  [ERROR] Tidak ada kategori Pouch aktif.");
                        continue;
                    };
                    let Some(item) = live_items.iter().find(|it| it.slot_index == slot_num) else {
                        println!("  [ERROR] Slot {} tidak ditemukan atau kosong pada kategori aktif.", slot_num);
                        continue;
                    };
                    run_duplicate_flow(mem, handle, item, &mut duplicator);
                } else {
                    // Treat non-numeric text as quick filter.
                    filter_text = cmd_lower;
                }
            }
        }
    }

    Ok(())
}

fn run_duplicate_flow(
    mem: &ProcessMemory,
    handle: &PouchHandle,
    item: &PouchItem,
    duplicator: &mut Duplicator,
) {
    println!("\n--- Selective Duplication ---");
    println!(
        "Item terpilih : {} ({}) | Slot {}",
        item.display_name, item.actor_name, item.slot_index
    );
    println!(
        "Stok saat ini : {} (Batas stack aman: {})",
        item.quantity, item.max_stack
    );

    if !item.stackable_safe {
        println!(
            "[DIBLOKIR] Item ini adalah Cooked Meal (non-stackable). Diblokir di MVP demi keamanan save file."
        );
        return;
    }

    if item.quantity >= item.max_stack {
        println!(
            "[DIBLOKIR] Stok sudah mencapai batas maksimum ({}).",
            item.max_stack
        );
        return;
    }

    println!("Pilih jumlah TAMBAHAN (bukan total akhir):");
    println!("  [1] +5    [2] +10    [3] +20    [4] +50    [5] Custom    [0] Batal");
    print!("Pilihan > ");
    let _ = io::stdout().flush();

    let mut choice = String::new();
    if io::stdin().read_line(&mut choice).is_err() {
        return;
    }

    let add_qty: i32 = match choice.trim() {
        "1" => 5,
        "2" => 10,
        "3" => 20,
        "4" => 50,
        "5" => {
            print!("Masukkan jumlah tambahan (1..{}): ", item.max_stack - item.quantity);
            let _ = io::stdout().flush();
            let mut custom = String::new();
            if io::stdin().read_line(&mut custom).is_err() {
                return;
            }
            match custom.trim().parse::<i32>() {
                Ok(v) if v > 0 => v,
                _ => {
                    println!("  [BATAL] Input angka tidak valid.");
                    return;
                }
            }
        }
        "0" | "" => {
            println!("  [BATAL] Duplikasi dibatalkan.");
            return;
        }
        other => {
            // Allow typing a direct number like "+25" or "25" if > 5.
            if let Ok(v) = other.trim_start_matches('+').parse::<i32>() {
                if v > 0 {
                    v
                } else {
                    println!("  [BATAL] Pilihan tidak valid.");
                    return;
                }
            } else {
                println!("  [BATAL] Pilihan tidak valid.");
                return;
            }
        }
    };

    let pending = match duplicator.prepare(handle, item, add_qty) {
        Ok(p) => p,
        Err(e) => {
            println!("  [GAGAL] {}", e);
            return;
        }
    };

    if pending.clamped {
        println!(
            "  [PERINGATAN] {} + {} melebihi batas maksimum {}. Jumlah akan di-clamp menjadi {} (+{}).",
            pending.expected_qty,
            pending.requested_value,
            pending.max_stack,
            pending.target_qty,
            pending.effective_delta
        );
    }

    println!(
        "Konfirmasi [TX #{}]: {} (Slot {}): {} + {} -> {} (max {}).",
        pending.tx_id,
        pending.display_name,
        pending.slot_index,
        pending.expected_qty,
        pending.effective_delta,
        pending.target_qty,
        pending.max_stack
    );
    print!("Eksekusi duplikasi sekarang? [y/N]: ");
    let _ = io::stdout().flush();

    let mut confirm = String::new();
    if io::stdin().read_line(&mut confirm).is_err() {
        duplicator.cancel_pending();
        return;
    }

    if !matches!(confirm.trim().to_lowercase().as_str(), "y" | "yes") {
        duplicator.cancel_pending();
        println!("  [BATAL] Transaksi #{} dibatalkan oleh pengguna.", pending.tx_id);
        return;
    }

    match duplicator.commit(mem, handle, pending.tx_id) {
        Ok(r) => {
            let m_str = |m: WriteMethod| match m {
                WriteMethod::ProcessVmWritev => "process_vm_writev",
                WriteMethod::ProcMemFallback => "/proc/pid/mem",
            };
            println!(
                "  [OK] TX #{} BERHASIL: {} (Slot {}) {} -> {} (+{}) | Dual-Buffer Verified ({} / {})",
                r.tx_id,
                r.display_name,
                r.slot_index,
                r.before_qty,
                r.after_qty,
                r.added_qty,
                m_str(r.method_a),
                m_str(r.method_b)
            );
            println!(
                "  [TIP] Jika menu Pouch di game sedang terbuka, tutup & buka ulang Pouch (atau pindah tab) untuk melihat angka terbaru."
            );
        }
        Err(e) => {
            println!("  [GAGAL] {}", e);
        }
    }
}

fn print_tx_history(duplicator: &Duplicator) {
    let hist = duplicator.history();
    if hist.is_empty() {
        println!("\n  Belum ada transaksi duplikasi pada sesi ini.");
        return;
    }
    println!("\n--- Riwayat Transaksi Sesi Ini ({} TX) ---", hist.len());
    for r in hist {
        println!(
            "  TX #{:>2} | Slot {:>3} | {:<22} ({}) | {} -> {} (+{})",
            r.tx_id,
            r.slot_index,
            truncate(&r.display_name, 22),
            r.actor_name,
            r.before_qty,
            r.after_qty,
            r.added_qty
        );
    }
}

fn run_and_print_scan(
    mem: &ProcessMemory,
    targets: &[Category],
    dump_candidates: bool,
) -> Result<ScanReport, String> {
    println!("\n[*] Memindai memori heap guest (streaming buffer 4 MiB)...");
    let report = scan_pouches(mem, targets)?;
    let scanned_mb = report.bytes_scanned as f64 / (1024.0 * 1024.0);
    let rss_str = self_vm_rss_kib()
        .map(|kib| format!("{:.2} MiB", kib as f64 / 1024.0))
        .unwrap_or_else(|| "N/A".to_string());

    println!(
        "[OK] Scan selesai dalam {:.2}s | {} region ({:.1} MiB) | {} descriptor | Self VmRSS: {}",
        report.elapsed.as_secs_f64(),
        report.regions_scanned,
        scanned_mb,
        report.descriptors_found,
        rss_str
    );

    if dump_candidates {
        for handle in &report.pouches {
            print_candidates(handle);
        }
    }

    Ok(report)
}

fn print_pouch_header(proc_info: &ProcessInfo, handle: &PouchHandle, read_only: bool) {
    let rss_str = self_vm_rss_kib()
        .map(|kib| format!("{:.2} MiB", kib as f64 / 1024.0))
        .unwrap_or_else(|| "N/A".to_string());

    let mode_tag = if read_only { "READ-ONLY" } else { "MVP WRITE READY" };

    println!("\n================================================================================");
    println!(
        " TotK Bulk Drop [{}] | PID {} ({}) | Self RAM: {}",
        mode_tag, proc_info.pid, proc_info.comm, rss_str
    );
    println!(
        " Kategori : {} | Kapasitas Slot: {}",
        handle.category,
        handle.slot_capacity()
    );
    println!(
        " Name Arr : ptr_a={:#x} | ptr_b={:#x}",
        handle.names_desc.ptr_a, handle.names_desc.ptr_b
    );
    if let Some(ref sd) = handle.stock_desc {
        let scale_note = if handle.category.is_equipment() {
            format!(
                " | Scale: {}x | Mirrors: {}",
                handle.durability_scale,
                handle.live_mirrors.len()
            )
        } else {
            String::new()
        };
        println!(
            " StockNum : ptr_a={:#x} [{}] | ptr_b={:#x} [{}] | Dual-Sync: {}{}",
            sd.ptr_a,
            handle.stock_perm_a,
            sd.ptr_b,
            handle.stock_perm_b,
            if handle.dual_buffers_match {
                "YA (identik)"
            } else {
                "BERBEDA (!)"
            },
            scale_note
        );
    } else {
        println!(
            " StockNum : BELUM TERKUNCI ({} kandidat, ambigu={})",
            handle.stock_candidates.len(),
            handle.stock_ambiguous
        );
    }
    println!("================================================================================");
}

fn print_items_table(items: &[PouchItem], filter: &str) {
    let filtered: Vec<&PouchItem> = items
        .iter()
        .filter(|it| {
            filter.is_empty()
                || it.display_name.to_lowercase().contains(filter)
                || it.actor_name.to_lowercase().contains(filter)
                || it.subcategory.to_lowercase().contains(filter)
        })
        .collect();

    if !filter.is_empty() {
        println!(
            " Filter aktif: \"{}\" ({} dari {} item)",
            filter,
            filtered.len(),
            items.len()
        );
    } else {
        println!(" Total item aktif di kategori ini: {}", items.len());
    }

    println!(
        " {:>4} | {:<24} | {:<24} | {:<14} | {:>5} | {}",
        "Slot", "Nama Item", "Actor ID", "Subkategori", "Stok", "Status"
    );
    println!("------+--------------------------+--------------------------+----------------+-------+-----------");

    for it in filtered {
        let status = if !it.stackable_safe {
            "Non-Stack"
        } else if it.quantity >= it.max_stack {
            "MAX(999)"
        } else {
            "OK"
        };
        println!(
            " {:>4} | {:<24} | {:<24} | {:<14} | {:>5} | {}",
            it.slot_index,
            truncate(&it.display_name, 24),
            truncate(&it.actor_name, 24),
            truncate(it.subcategory, 14),
            it.quantity,
            status
        );
    }
}

fn print_candidates(handle: &PouchHandle) {
    println!(
        "\n--- Diagnostik Kandidat IntArray untuk {} ({} kandidat) ---",
        handle.category.short_name(),
        handle.stock_candidates.len()
    );
    for (idx, c) in handle.stock_candidates.iter().enumerate() {
        println!(
            "  [{}] desc={:#x} ptr_a={:#x} [{}] ptr_b={:#x} [{}] | hash={} | has_zero={} | perm={} | sync={} | sample={:?}",
            idx,
            c.desc.desc_addr,
            c.desc.ptr_a,
            c.perm_a,
            c.desc.ptr_b,
            c.perm_b,
            c.hash_match,
            c.has_zero_in_filled,
            c.is_tight_permutation,
            c.dual_buffers_match,
            c.sample_values
        );
    }
    if !handle.live_mirrors.is_empty() {
        println!("  Live Mirrors ({}):", handle.live_mirrors.len());
        for (idx, m) in handle.live_mirrors.iter().enumerate() {
            println!(
                "    [M{}] base={:#x} stride={:#x} kind={}",
                idx,
                m.base_addr,
                m.stride,
                m.value_kind.label()
            );
        }
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('~');
        out
    }
}
