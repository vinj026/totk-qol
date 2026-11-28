use std::fs;
use std::io;
use std::path::Path;

/// Fixed base address of `main` in TotK Recomp v0.5.0 (verified from recomp/layout.py: FIRST_BASE = 0x7000000000).
pub const MOD_MAIN_BASE: u64 = 0x70_0000_0000;
/// Upper bound of guest address space (verified from recomp/layout.py: ADDRESS_LIMIT = 1 << 39).
pub const GUEST_ADDRESS_LIMIT: u64 = 1u64 << 39;

#[derive(Debug, Clone)]
pub struct MemoryRegion {
    pub start: u64,
    pub end: u64,
    pub readable: bool,
    pub writable: bool,
    pub executable: bool,
    pub private: bool,
    pub pathname: String,
}

impl MemoryRegion {
    pub fn size(&self) -> u64 {
        self.end.saturating_sub(self.start)
    }

    pub fn perms_str(&self) -> String {
        format!(
            "{}{}{}{}",
            if self.readable { 'r' } else { '-' },
            if self.writable { 'w' } else { '-' },
            if self.executable { 'x' } else { '-' },
            if self.private { 'p' } else { 's' },
        )
    }

    /// True if this region is a candidate guest heap/alias mapping below 2^39.
    /// Includes both `rw-p` and `r--p` because TotK Recomp v0.5.0's `mem_freeze`
    /// can temporarily mark idle 2 MiB regions as PROT_READ.
    pub fn is_guest_heap_candidate(&self) -> bool {
        if !self.readable || !self.private || self.executable {
            return false;
        }
        if self.start < 0x10000 || self.end > GUEST_ADDRESS_LIMIT {
            return false;
        }
        // Exclude static module window starting at MOD_MAIN_BASE (0x7000000000..0x7040000000 approx)
        // when it is not part of the lower heap, though only named files are skipped here;
        // anonymous regions inside [0x10000, MOD_MAIN_BASE) are the primary heap & alias pool.
        if !self.pathname.is_empty() {
            return false;
        }
        if self.start >= MOD_MAIN_BASE && self.start < MOD_MAIN_BASE + 0x2000_0000 {
            return false;
        }
        self.size() >= 0x1000
    }
}

#[derive(Debug, Clone)]
pub struct ProcessInfo {
    pub pid: i32,
    pub comm: String,
}

unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

/// Check if a process is still alive (returns true if PID exists).
pub fn is_pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    let ret = unsafe { kill(pid, 0) };
    if ret == 0 {
        return true;
    }
    // EPERM (1) means the process exists even if we can't signal it.
    io::Error::last_os_error().raw_os_error() == Some(1)
}

/// Parse `/proc/<pid>/maps` into structured `MemoryRegion` entries.
pub fn parse_proc_maps(pid: i32) -> io::Result<Vec<MemoryRegion>> {
    let content = fs::read_to_string(format!("/proc/{}/maps", pid))?;
    let mut regions = Vec::new();

    for line in content.lines() {
        let mut parts = line.splitn(6, ' ');
        let Some(range) = parts.next() else { continue };
        let Some(perms) = parts.next() else { continue };
        let _offset = parts.next();
        let _dev = parts.next();
        let _inode = parts.next();
        let pathname = parts.next().unwrap_or("").trim().to_string();

        let Some((s_hex, e_hex)) = range.split_once('-') else {
            continue;
        };
        let (Ok(start), Ok(end)) = (
            u64::from_str_radix(s_hex, 16),
            u64::from_str_radix(e_hex, 16),
        ) else {
            continue;
        };

        let pb = perms.as_bytes();
        if pb.len() < 4 {
            continue;
        }

        regions.push(MemoryRegion {
            start,
            end,
            readable: pb[0] == b'r',
            writable: pb[1] == b'w',
            executable: pb[2] == b'x',
            private: pb[3] == b'p',
            pathname,
        });
    }

    Ok(regions)
}

/// Verify that `pid` has a mapping covering `MOD_MAIN_BASE` (0x7000000000).
pub fn has_totk_recomp_base(regions: &[MemoryRegion]) -> bool {
    regions
        .iter()
        .any(|r| r.start <= MOD_MAIN_BASE && MOD_MAIN_BASE < r.end)
}

/// Find the memory region containing `addr`.
pub fn find_region_for_addr(regions: &[MemoryRegion], addr: u64) -> Option<&MemoryRegion> {
    regions.iter().find(|r| r.start <= addr && addr < r.end)
}

/// Verify an explicit PID or auto-detect a running TotK Recomp v0.5.0 process.
pub fn locate_totk_process(explicit_pid: Option<i32>) -> Result<ProcessInfo, String> {
    if let Some(pid) = explicit_pid {
        if !is_pid_alive(pid) {
            return Err(format!("PID {} tidak aktif atau tidak ditemukan.", pid));
        }
        let regions = parse_proc_maps(pid).map_err(|e| {
            format!(
                "Gagal membaca /proc/{}/maps: {} (periksa izin ptrace / kepemilikan proses)",
                pid, e
            )
        })?;
        if !has_totk_recomp_base(&regions) {
            return Err(format!(
                "PID {} tidak memiliki mapping di MOD_MAIN_BASE ({:#x}). Pastikan PID adalah proses TotK Recomp v0.5.0.",
                pid, MOD_MAIN_BASE
            ));
        }
        return Ok(read_process_info(pid));
    }

    let proc_dir = fs::read_dir("/proc").map_err(|e| format!("Gagal membaca /proc: {}", e))?;
    let mut matches = Vec::new();
    let self_pid = std::process::id() as i32;

    for entry in proc_dir.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name_str.parse::<i32>() else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        if let Ok(regions) = parse_proc_maps(pid) {
            if has_totk_recomp_base(&regions) {
                matches.push(read_process_info(pid));
            }
        }
    }

    match matches.len() {
        0 => Err(
            "Tidak ditemukan proses TotK Recomp v0.5.0 yang sedang berjalan (tidak ada proses dengan mapping di 0x7000000000).\n\
             Pastikan game sudah dijalankan dan sudah memuat save file, atau gunakan `--pid <PID>`."
                .to_string(),
        ),
        1 => Ok(matches.remove(0)),
        _ => {
            let list = matches
                .iter()
                .map(|p| format!("  PID {} ({})", p.pid, p.comm))
                .collect::<Vec<_>>()
                .join("\n");
            Err(format!(
                "Ditemukan lebih dari satu proses dengan base 0x7000000000:\n{}\nGunakan `--pid <PID>` untuk memilih salah satu.",
                list
            ))
        }
    }
}

fn read_process_info(pid: i32) -> ProcessInfo {
    let comm = fs::read_to_string(format!("/proc/{}/comm", pid))
        .unwrap_or_default()
        .trim()
        .to_string();

    ProcessInfo { pid, comm }
}

/// Read current process VmRSS in KiB from `/proc/self/status` (for RAM budget verification).
pub fn self_vm_rss_kib() -> Option<u64> {
    let status = fs::read_to_string(Path::new("/proc/self/status")).ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let num = rest.split_whitespace().next()?;
            return num.parse::<u64>().ok();
        }
    }
    None
}
