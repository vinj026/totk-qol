use std::fs;
use std::io;

use crate::core::memory::read_bytes_raw;
use crate::core::process::MOD_MAIN_BASE;

#[derive(Debug, Clone)]
pub struct PermissionReport {
    pub ptrace_scope: Option<u8>,
    pub has_cap_sys_ptrace: bool,
    pub is_root: bool,
}

/// Inspect Linux ptrace_scope and current process capabilities.
pub fn inspect_permissions() -> PermissionReport {
    let ptrace_scope = fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope")
        .ok()
        .and_then(|s| s.trim().parse::<u8>().ok());

    let (has_cap_sys_ptrace, is_root) = parse_self_status();

    PermissionReport {
        ptrace_scope,
        has_cap_sys_ptrace,
        is_root,
    }
}

fn parse_self_status() -> (bool, bool) {
    let Ok(status) = fs::read_to_string("/proc/self/status") else {
        return (false, false);
    };

    let mut has_cap = false;
    let mut is_root = false;

    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("CapEff:") {
            if let Ok(mask) = u64::from_str_radix(rest.trim(), 16) {
                // CAP_SYS_PTRACE is capability bit 19 on Linux.
                has_cap = (mask & (1u64 << 19)) != 0;
            }
        } else if let Some(rest) = line.strip_prefix("Uid:") {
            // Format: Real Effective Saved FS
            if let Some(euid) = rest.split_whitespace().nth(1) {
                is_root = euid == "0";
            }
        }
    }

    (has_cap, is_root)
}

/// Verify we can actually read 8 bytes from MOD_MAIN_BASE (0x7000000000) of `pid`.
pub fn preflight_read_check(pid: i32) -> Result<(), String> {
    let mut probe = [0u8; 8];
    match read_bytes_raw(pid, MOD_MAIN_BASE, &mut probe) {
        Ok(_) => Ok(()),
        Err(err) => {
            let report = inspect_permissions();
            let raw_os = err.raw_os_error();
            let mut msg = format!(
                "Preflight read check gagal pada PID {} alamat {:#x}: {}",
                pid, MOD_MAIN_BASE, err
            );

            if raw_os == Some(1) /* EPERM */ || err.kind() == io::ErrorKind::PermissionDenied {
                msg.push_str("\n\n[Diagnostik Izin Memori Arch Linux]\n");
                msg.push_str(&format!(
                    "  kernel.yama.ptrace_scope : {}\n  CAP_SYS_PTRACE           : {}\n  Effective root (euid=0)  : {}\n",
                    report
                        .ptrace_scope
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "tidak terbaca".to_string()),
                    report.has_cap_sys_ptrace,
                    report.is_root
                ));
                msg.push_str(
                    "\nSolusi yang direkomendasikan di Arch Linux:\n\
                     1) [Direkomendasikan - per-binary capability, tanpa mengubah kebijakan global]:\n\
                        sudo setcap cap_sys_ptrace=ep ./target/release/totk-bulk-drop\n\
                     2) [Sementara untuk sesi saat ini saja, reset saat reboot]:\n\
                        sudo sysctl -w kernel.yama.ptrace_scope=0\n",
                );
            }
            Err(msg)
        }
    }
}
