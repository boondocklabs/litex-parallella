// SPDX-License-Identifier: GPL-2.0-only
//! Positional access to the LiteX Parallella HDMI character RAM.

use core::{
    cmp::min,
    ffi::c_void,
    pin::Pin,
    sync::atomic::{AtomicBool, Ordering},
};
use kernel::{
    bindings, c_str,
    fs::{File, Kiocb},
    io::{Io, IoRaw, PhysAddr},
    ioctl::{_IOR, _IOW},
    iov::{IovIterDest, IovIterSource},
    miscdevice::{MiscDevice, MiscDeviceOptions, MiscDeviceRegistration},
    new_mutex,
    prelude::*,
    sync::Mutex,
    time::{delay::fsleep, Delta, Instant, Monotonic},
    uaccess::{UserPtr, UserSlice},
};

const CSR_BASE: PhysAddr = 0x4000_0000;
const CSR_SIZE: usize = 0x94;
const TEXT_BASE: PhysAddr = 0x4000_8000;
const BACK_BASE: PhysAddr = 0x4001_0000;
const TEXT_SIZE: usize = 0x8000;
const TEXT_ID: u32 = 0x5458_5431;
const FLIP_ID: u32 = 0x464c_4950;
const FRONT: usize = 0x8c;
const PRESENT: usize = 0x90;
const PRESENT_FRAME: u32 = _IOW::<[u64; 2]>(b'H' as u32, 1);
const GET_FRONT: u32 = _IOR::<u32>(b'H' as u32, 2);
const GET_GEOMETRY: u32 = _IOR::<[u32; 2]>(b'H' as u32, 0);
static OPEN: AtomicBool = AtomicBool::new(false);

module! {
    type: Driver,
    name: "parallella_hdmi_text",
    authors: ["LiteX Parallella contributors"],
    description: "LiteX Parallella HDMI character RAM",
    license: "GPL",
}

#[pin_data]
struct Driver {
    #[pin]
    _device: MiscDeviceRegistration<Screen>,
}

impl kernel::InPlaceModule for Driver {
    fn init(_: &'static ThisModule) -> impl PinInit<Self, Error> {
        try_pin_init!(Self {
            _device <- MiscDeviceRegistration::register(MiscDeviceOptions {
                name: c_str!("parallella-hdmi-text"),
            }),
        }? Error)
    }
}

struct Mapping<const SIZE: usize>(IoRaw<SIZE>);

impl<const SIZE: usize> Mapping<SIZE> {
    // SAFETY: This function may only map MMIO backed by the active LiteX image.
    unsafe fn new(base: PhysAddr) -> Result<Self> {
        // SAFETY: The caller has verified that this address range is backed by the FPGA.
        let addr = unsafe { bindings::ioremap(base, SIZE) };
        if addr.is_null() {
            return Err(ENOMEM);
        }
        match IoRaw::new(addr as usize, SIZE) {
            Ok(raw) => Ok(Self(raw)),
            Err(error) => {
                // SAFETY: This is the mapping just returned by ioremap.
                unsafe { bindings::iounmap(addr) };
                Err(error)
            }
        }
    }

    fn io(&self) -> &Io<SIZE> {
        // SAFETY: The mapping stays valid for the lifetime of this reference.
        unsafe { Io::from_raw(&self.0) }
    }
}

impl<const SIZE: usize> Drop for Mapping<SIZE> {
    fn drop(&mut self) {
        // SAFETY: Mapping owns the pointer returned by ioremap.
        unsafe { bindings::iounmap(self.0.addr() as *mut c_void) };
    }
}

struct OpenGuard;

impl Drop for OpenGuard {
    fn drop(&mut self) {
        OPEN.store(false, Ordering::Release);
    }
}

#[pin_data]
struct Screen {
    cells: Mapping<TEXT_SIZE>,
    back: Option<Mapping<TEXT_SIZE>>,
    csr: Mapping<CSR_SIZE>,
    geometry: [u32; 2],
    len: usize,
    #[pin]
    io_lock: Mutex<()>,
    _open: OpenGuard,
}

impl Screen {
    fn wait_for_front(&self, page: u32) -> Result {
        let start = Instant::<Monotonic>::now();
        loop {
            if self.csr.io().read32(FRONT) == page {
                return Ok(());
            }
            if start.elapsed() >= Delta::from_millis(50) {
                return Err(ETIMEDOUT);
            }
            fsleep(Delta::from_micros(200));
        }
    }

    fn active_cells(&self) -> Result<&Io<TEXT_SIZE>> {
        if let Some(back) = &self.back {
            let requested = self.csr.io().read32(PRESENT);
            self.wait_for_front(requested)?;
            if requested == 1 {
                return Ok(back.io());
            }
        }
        Ok(self.cells.io())
    }

    fn present(&self, arg: usize) -> Result {
        let back = self.back.as_ref().ok_or(ENOTTY)?;
        let [pointer, len] = UserSlice::new(UserPtr::from_addr(arg), size_of::<[u64; 2]>())
            .reader()
            .read::<[u64; 2]>()?;
        if len != self.len as u64 {
            return Err(EINVAL);
        }
        let pointer = usize::try_from(pointer).map_err(|_| EINVAL)?;
        let mut pixels = UserSlice::new(UserPtr::from_addr(pointer), self.len).reader();

        let _lock = self.io_lock.lock();
        let requested = self.csr.io().read32(PRESENT);
        self.wait_for_front(requested)?;
        let next = requested ^ 1;
        let cells = if next == 0 {
            self.cells.io()
        } else {
            back.io()
        };
        let mut block = [0u8; 128];
        for offset in (0..self.len).step_by(block.len()) {
            let count = min(block.len(), self.len - offset);
            pixels.read_slice(&mut block[..count])?;
            let mut words = block[..count].chunks_exact(4);
            for (index, word) in words.by_ref().enumerate() {
                let word = [word[0], word[1], word[2], word[3]];
                cells.try_write32(u32::from_le_bytes(word), offset + 4 * index)?;
            }
            if let [lo, hi] = words.remainder() {
                cells.try_write16(u16::from_le_bytes([*lo, *hi]), offset + count - 2)?;
            }
        }
        // The ordered CSR write follows all writes to the inactive page.
        self.csr.io().write32(next, PRESENT);
        self.wait_for_front(next)
    }

    fn range(&self, offset: i64, len: usize) -> Result<(usize, usize)> {
        if offset < 0 || offset & 1 != 0 || len & 1 != 0 {
            return Err(EINVAL);
        }
        let start = min(offset as u64, self.len as u64) as usize;
        Ok((start, min(len, self.len - start)))
    }
}

#[vtable]
impl MiscDevice for Screen {
    type Ptr = Pin<KBox<Self>>;

    fn open(_: &File, _: &MiscDeviceRegistration<Self>) -> Result<Self::Ptr> {
        OPEN.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .map_err(|_| EBUSY)?;
        let open = OpenGuard;
        // SAFETY: This board module is opened only after configuring the LiteX FPGA image.
        // The ID below checks the character RAM ABI before the driver accesses the buffer.
        let csr = unsafe { Mapping::<CSR_SIZE>::new(CSR_BASE) }?;
        if csr.io().read32(0x80) != TEXT_ID {
            return Err(ENODEV);
        }
        let dimensions = csr.io().read32(0x84);
        let geometry = [dimensions & 0xffff, dimensions >> 16];
        let len = (geometry[0] as usize)
            .checked_mul(geometry[1] as usize)
            .and_then(|cells| cells.checked_mul(2))
            .filter(|&bytes| bytes != 0 && bytes <= TEXT_SIZE)
            .ok_or(ENODEV)?;
        // SAFETY: The text ID identifies the AXI character RAM at TEXT_BASE.
        let cells = unsafe { Mapping::<TEXT_SIZE>::new(TEXT_BASE) }?;
        let back = if csr.io().read32(0x88) == FLIP_ID {
            // SAFETY: The flip signature identifies the second character page.
            Some(unsafe { Mapping::new(BACK_BASE) }?)
        } else {
            None
        };
        KBox::try_pin_init(
            try_pin_init!(Self {
            cells,
            back,
            csr,
            geometry,
            len,
            io_lock <- new_mutex!(()),
            _open: open,
        }? Error),
            GFP_KERNEL,
        )
    }

    fn read_iter(mut kiocb: Kiocb<'_, Self::Ptr>, iov: &mut IovIterDest<'_>) -> Result<usize> {
        let screen = kiocb.file();
        let (start, len) = screen.range(kiocb.ki_pos(), iov.len())?;
        let _lock = screen.io_lock.lock();
        let cells = screen.active_cells()?;
        let mut block = [0; 128];
        let mut done = 0;
        while done < len {
            let count = min(block.len(), len - done);
            for (index, cell) in block[..count].chunks_exact_mut(2).enumerate() {
                let value = cells.try_read16(start + done + 2 * index)?;
                cell.copy_from_slice(&value.to_le_bytes());
            }
            let copied = iov.copy_to_iter(&block[..count]);
            done += copied & !1;
            if copied != count {
                break;
            }
        }
        *kiocb.ki_pos_mut() += done as i64;
        if done == 0 && len != 0 {
            Err(EFAULT)
        } else {
            Ok(done)
        }
    }

    fn write_iter(mut kiocb: Kiocb<'_, Self::Ptr>, iov: &mut IovIterSource<'_>) -> Result<usize> {
        let screen = kiocb.file();
        let (start, len) = screen.range(kiocb.ki_pos(), iov.len())?;
        if len == 0 && iov.len() != 0 {
            return Err(ENOSPC);
        }
        let _lock = screen.io_lock.lock();
        let cells = screen.active_cells()?;
        let mut block = [0; 128];
        let mut done = 0;
        while done < len {
            let count = min(block.len(), len - done);
            let copied = iov.copy_from_iter(&mut block[..count]);
            for (index, cell) in block[..copied].chunks_exact(2).enumerate() {
                let value = u16::from_le_bytes([cell[0], cell[1]]);
                cells.try_write16(value, start + done + 2 * index)?;
            }
            done += copied & !1;
            if copied != count {
                break;
            }
        }
        *kiocb.ki_pos_mut() += done as i64;
        if done == 0 && len != 0 {
            Err(EFAULT)
        } else {
            Ok(done)
        }
    }

    fn ioctl(screen: Pin<&Self>, _: &File, cmd: u32, arg: usize) -> Result<isize> {
        match cmd {
            GET_GEOMETRY => {
                UserSlice::new(UserPtr::from_addr(arg), size_of::<[u32; 2]>())
                    .writer()
                    .write(&screen.geometry)?;
            }
            GET_FRONT if screen.back.is_some() => {
                let page = screen.csr.io().read32(FRONT);
                UserSlice::new(UserPtr::from_addr(arg), size_of::<u32>())
                    .writer()
                    .write(&page)?;
            }
            PRESENT_FRAME => screen.present(arg)?,
            _ => return Err(ENOTTY),
        }
        Ok(0)
    }
}
