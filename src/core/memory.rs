use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::FileExt;

#[repr(C)]
struct IoVec {
    iov_base: *mut c_void,
    iov_len: usize,
}

unsafe extern "C" {
    fn process_vm_readv(
        pid: i32,
        local_iov: *const IoVec,
        liovcnt: usize,
        remote_iov: *const IoVec,
        riovcnt: usize,
        flags: usize,
    ) -> isize;

    fn process_vm_writev(
        pid: i32,
        local_iov: *const IoVec,
        liovcnt: usize,
        remote_iov: *const IoVec,
        riovcnt: usize,
        flags: usize,
    ) -> isize;
}

/// Read exact bytes from `pid` at remote virtual address `addr` using `process_vm_readv`.
pub fn read_bytes_raw(pid: i32, addr: u64, buf: &mut [u8]) -> io::Result<()> {
    if buf.is_empty() {
        return Ok(());
    }
    let local = IoVec {
        iov_base: buf.as_mut_ptr() as *mut c_void,
        iov_len: buf.len(),
    };
    let remote = IoVec {
        iov_base: addr as usize as *mut c_void,
        iov_len: buf.len(),
    };

    let n = unsafe { process_vm_readv(pid, &local, 1, &remote, 1, 0) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    if (n as usize) < buf.len() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!(
                "short read at {:#x}: got {} of {} bytes",
                addr,
                n,
                buf.len()
            ),
        ));
    }
    Ok(())
}

/// Read up to `buf.len()` bytes from `pid` at `addr`, returning the number of bytes actually read.
pub fn read_bytes_partial(pid: i32, addr: u64, buf: &mut [u8]) -> io::Result<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    let local = IoVec {
        iov_base: buf.as_mut_ptr() as *mut c_void,
        iov_len: buf.len(),
    };
    let remote = IoVec {
        iov_base: addr as usize as *mut c_void,
        iov_len: buf.len(),
    };

    let n = unsafe { process_vm_readv(pid, &local, 1, &remote, 1, 0) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(n as usize)
}

/// Write exact bytes to `pid` at remote virtual address `addr`.
/// Uses `process_vm_writev` first; if it fails with EFAULT (e.g. TotK Recomp `mem_freeze`
/// temporarily marked the 2 MiB region as PROT_READ), falls back to `/proc/<pid>/mem` `pwrite`.
fn write_bytes_raw(pid: i32, addr: u64, data: &[u8]) -> io::Result<WriteMethod> {
    if data.is_empty() {
        return Ok(WriteMethod::ProcessVmWritev);
    }
    let local = IoVec {
        iov_base: data.as_ptr() as *mut c_void,
        iov_len: data.len(),
    };
    let remote = IoVec {
        iov_base: addr as usize as *mut c_void,
        iov_len: data.len(),
    };

    let n = unsafe { process_vm_writev(pid, &local, 1, &remote, 1, 0) };
    if n >= 0 && (n as usize) == data.len() {
        return Ok(WriteMethod::ProcessVmWritev);
    }

    let err = if n < 0 {
        io::Error::last_os_error()
    } else {
        io::Error::new(
            io::ErrorKind::WriteZero,
            format!("short write at {:#x}: wrote {} of {} bytes", addr, n, data.len()),
        )
    };

    // Fallback to `/proc/<pid>/mem` only on EFAULT (14), which indicates a frozen PROT_READ page.
    if err.raw_os_error() == Some(14) {
        let mem_path = format!("/proc/{}/mem", pid);
        let file = OpenOptions::new().write(true).open(&mem_path).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!(
                    "Halaman memori sedang frozen (PROT_READ) dan fallback {} gagal: {}. \
                     Buka-tutup menu Pouch di game sekali untuk men-thaw memori lalu coba lagi.",
                    mem_path, e
                ),
            )
        })?;
        file.write_all_at(data, addr)?;
        return Ok(WriteMethod::ProcMemFallback);
    }

    Err(err)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteMethod {
    ProcessVmWritev,
    ProcMemFallback,
}

/// Safe memory handle for reading and verified writing to a target Linux process.
#[derive(Debug, Clone, Copy)]
pub struct ProcessMemory {
    pid: i32,
}

impl ProcessMemory {
    pub fn new(pid: i32) -> Self {
        Self { pid }
    }

    pub fn pid(&self) -> i32 {
        self.pid
    }

    pub fn read_exact(&self, addr: u64, buf: &mut [u8]) -> io::Result<()> {
        read_bytes_raw(self.pid, addr, buf)
    }

    pub fn read_partial(&self, addr: u64, buf: &mut [u8]) -> io::Result<usize> {
        read_bytes_partial(self.pid, addr, buf)
    }

    pub fn read_i32(&self, addr: u64) -> io::Result<i32> {
        let mut b = [0u8; 4];
        self.read_exact(addr, &mut b)?;
        Ok(i32::from_le_bytes(b))
    }

    /// Write raw bytes (no read-back verification).
    pub fn write_bytes(&self, addr: u64, data: &[u8]) -> Result<WriteMethod, String> {
        write_bytes_raw(self.pid, addr, data)
            .map_err(|e| format!("Gagal menulis {} byte ke {:#x}: {}", data.len(), addr, e))
    }

    /// Write a 32-bit little-endian integer and immediately verify via read-back.
    pub fn write_i32_verified(&self, addr: u64, value: i32) -> Result<WriteMethod, String> {
        let bytes = value.to_le_bytes();
        let method = write_bytes_raw(self.pid, addr, &bytes)
            .map_err(|e| format!("Gagal menulis i32 ke {:#x}: {}", addr, e))?;

        let read_back = self
            .read_i32(addr)
            .map_err(|e| format!("Gagal read-back verifikasi di {:#x}: {}", addr, e))?;

        if read_back != value {
            return Err(format!(
                "Read-back mismatch di {:#x}: menulis {}, terbaca {}.",
                addr, value, read_back
            ));
        }

        Ok(method)
    }
}
