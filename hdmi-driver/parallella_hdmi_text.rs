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
    ioctl::_IOR,
    iov::{IovIterDest, IovIterSource},
    miscdevice::{MiscDevice, MiscDeviceOptions, MiscDeviceRegistration},
    new_mutex,
    prelude::*,
    sync::Mutex,
    uaccess::{UserPtr, UserSlice},
};

const CSR_BASE: PhysAddr = 0x4000_0000;
const CSR_SIZE: usize = 0x88;
const TEXT_BASE: PhysAddr = 0x4000_8000;
const TEXT_SIZE: usize = 0x8000;
const TEXT_ID: u32 = 0x5458_5431;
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
    geometry: [u32; 2],
    len: usize,
    #[pin]
    io_lock: Mutex<()>,
    _open: OpenGuard,
}

impl Screen {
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
        KBox::try_pin_init(
            try_pin_init!(Self {
            cells,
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
        let mut block = [0; 128];
        let mut done = 0;
        while done < len {
            let count = min(block.len(), len - done);
            for (index, cell) in block[..count].chunks_exact_mut(2).enumerate() {
                let value = screen.cells.io().try_read16(start + done + 2 * index)?;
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
        let mut block = [0; 128];
        let mut done = 0;
        while done < len {
            let count = min(block.len(), len - done);
            let copied = iov.copy_from_iter(&mut block[..count]);
            for (index, cell) in block[..copied].chunks_exact(2).enumerate() {
                let value = u16::from_le_bytes([cell[0], cell[1]]);
                screen
                    .cells
                    .io()
                    .try_write16(value, start + done + 2 * index)?;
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
        if cmd != GET_GEOMETRY {
            return Err(ENOTTY);
        }
        UserSlice::new(UserPtr::from_addr(arg), size_of::<[u32; 2]>())
            .writer()
            .write(&screen.geometry)?;
        Ok(0)
    }
}
