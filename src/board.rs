// SPDX-License-Identifier: BSD-2-Clause

use crate::Result;
use std::{
    fs::{File, OpenOptions},
    io,
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    ptr::NonNull,
};

pub const BLOCK: usize = 16384;
pub const DEFAULT_CORE: u32 = 0x808;

pub struct Mapping {
    ptr: NonNull<u32>,
    len: usize,
    writable: bool,
}

impl Mapping {
    pub fn new(file: &File, offset: u32, len: usize, writable: bool) -> Result<Self> {
        let prot = libc::PROT_READ | if writable { libc::PROT_WRITE } else { 0 };
        // mmap64 preserves physical addresses above 2 GiB on armhf.
        let raw = unsafe {
            libc::mmap64(
                std::ptr::null_mut(),
                len,
                prot,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                offset.into(),
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(format!("mmap at {offset:#x}: {}", io::Error::last_os_error()).into());
        }
        Ok(Self {
            ptr: NonNull::new(raw.cast()).expect("non-null mmap"),
            len,
            writable,
        })
    }

    pub fn read(&self, word: usize) -> u32 {
        assert!(word < self.len / 4);
        // The mapping is live and each access is aligned and in bounds.
        unsafe { self.ptr.as_ptr().add(word).read_volatile() }
    }

    /// # Safety
    /// The mapping must be a completed, CPU-owned cached DMA buffer. The
    /// driver must not reuse this slot while the returned slice is borrowed.
    pub unsafe fn completed_words(&self, words: usize) -> &[u32] {
        assert!(!self.writable && words <= self.len / 4);
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), words) }
    }

    /// # Safety
    /// This must be a cacheable staging buffer with exclusive CPU ownership.
    /// No DMA or other alias may access the slice while it is borrowed.
    pub unsafe fn staging_words(&mut self, words: usize) -> &mut [u32] {
        assert!(self.writable && words <= self.len / 4);
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), words) }
    }

    pub fn write(&self, word: usize, value: u32) {
        assert!(self.writable && word < self.len / 4);
        unsafe { self.ptr.as_ptr().add(word).write_volatile(value) }
    }

    pub fn check_read_only(&self) -> Result {
        let rc = unsafe {
            libc::mprotect(
                self.ptr.as_ptr().cast(),
                self.len,
                libc::PROT_READ | libc::PROT_WRITE,
            )
        };
        if rc == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::EACCES) {
            Ok(())
        } else {
            Err("cached DMA mapping failed the read-only check".into())
        }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.ptr.as_ptr().cast(), self.len) };
    }
}

pub fn barrier() {
    #[cfg(target_arch = "arm")]
    unsafe {
        std::arch::asm!("dsb sy", options(nostack, preserves_flags));
    }
    #[cfg(not(target_arch = "arm"))]
    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
}

pub fn driver() -> Result<File> {
    Ok(OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/parallella-elink-hp")?)
}

#[cfg(target_arch = "arm")]
pub fn cacheable_staging(fd: &File) -> Result<bool> {
    // _IO('E', 10) reports the allocation attributes for this file.
    let value = unsafe { libc::ioctl(fd.as_raw_fd(), 0x450a, 0) };
    if value >= 0 {
        return Ok(value == 1);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ENOTTY) {
        return Ok(false);
    }
    Err(format!("eLink ioctl 10: {error}").into())
}

fn ioctl<T>(fd: &File, nr: u32, payload: &T) -> io::Result<()> {
    let cmd = (1 << 30) | ((size_of::<T>() as u32) << 16) | (u32::from(b'E') << 8) | nr;
    if unsafe { libc::ioctl(fd.as_raw_fd(), cmd as _, std::ptr::from_ref(payload)) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn request<T>(fd: &File, nr: u32, payload: &T) -> Result {
    ioctl(fd, nr, payload).map_err(|err| format!("eLink ioctl {nr}: {err}").into())
}

pub fn advance_read(fd: &File, slot: usize, bytes: usize, push: bool) -> Result<bool> {
    match ioctl(fd, 9, &[slot as u32, bytes as u32, u32::from(push)]) {
        Ok(()) => Ok(true),
        Err(err) if err.raw_os_error() == Some(libc::ENOTTY) => Ok(false),
        Err(err) => Err(format!("eLink ioctl 9: {err}").into()),
    }
}

pub struct Board {
    mem: File,
    pub csr: Mapping,
}

impl Board {
    pub fn open() -> Result<Self> {
        let state = std::fs::read_to_string("/sys/class/fpga_manager/fpga0/state")?;
        if state.trim() != "operating" {
            return Err("load the LiteX Parallella bitstream before accessing the board".into());
        }
        let mem = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_SYNC)
            .open("/dev/mem")?;
        if unsafe { libc::flock(mem.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(format!("lock /dev/mem: {}", io::Error::last_os_error()).into());
        }
        let csr = Mapping::new(&mem, 0x40000000, 4096, true)?;
        if csr.read(0) != 0x4c545850 {
            return Err("unexpected LiteX CSR signature".into());
        }
        Ok(Self { mem, csr })
    }

    pub fn map(&self, addr: u32, len: usize) -> Result<Mapping> {
        Mapping::new(&self.mem, addr, len, true)
    }

    pub fn idle_core(&self, id: u32) -> Result<Mapping> {
        if self.csr.read(2) & 3 != 3 {
            return Err("Epiphany link is inactive".into());
        }
        let core = self.map((id << 20) | 0xf0000, 4096)?;
        if core.read(0x704 / 4) & 0xfff != id || core.read(0x404 / 4) & 1 != 0 {
            return Err(format!("expected idle Epiphany core {id:#x}").into());
        }
        if core.read(0x51c / 4) & 15 != 0 || core.read(0x53c / 4) & 15 != 0 {
            return Err("expected idle Epiphany DMA channels".into());
        }
        Ok(core)
    }

    pub fn test_sram(&self) -> Result {
        self.idle_core(DEFAULT_CORE)?;
        let version = self.map(0x810f0000, 4096)?.read(0x20c / 4);
        let sram = self.map(0x80807000, 4096)?;
        let word = 4096 / 4 - 1;
        let original = sram.read(word);
        let passed = [0xa5c35a96, 0x5a3ca569].into_iter().all(|pattern| {
            sram.write(word, pattern);
            barrier();
            sram.read(word) == pattern
        });
        sram.write(word, original);
        barrier();
        if sram.read(word) != original || !passed {
            return Err("Epiphany SRAM test or restoration failed".into());
        }
        println!("eLink version {version:#010x}; SRAM patterns passed and original word restored");
        Ok(())
    }
}
