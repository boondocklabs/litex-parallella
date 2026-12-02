// SPDX-License-Identifier: GPL-2.0-only
//! DDR DMA between Linux and Epiphany SRAM through HP0 or the coherent ACP.

use core::{ffi::c_void, hint::spin_loop, pin::Pin, ptr, sync::atomic::{AtomicBool, Ordering}};
use kernel::{
    bindings, c_str,
    error::to_result,
    fs::File,
    io::{Io, IoRaw},
    ioctl::{_IO, _IOW},
    miscdevice::{MiscDevice, MiscDeviceOptions, MiscDeviceRegistration},
    mm::virt::VmaNew,
    new_mutex,
    prelude::*,
    sync::Mutex,
    time::{delay::fsleep, Delta},
    uaccess::UserSlice,
};

const SIZE: usize = 16384;
const TO_EPIPHANY: u32 = _IOW::<u32>(b'E' as u32, 1);
const FROM_EPIPHANY: u32 = _IOW::<u32>(b'E' as u32, 2);
// Two u32s keep the request layout fixed on ARM.
const READ_CACHED: u32 = _IOW::<[u32; 2]>(b'E' as u32, 3);
const READ_MAPPED: u32 = _IOW::<u32>(b'E' as u32, 4);
const SUBMIT_READ: u32 = _IOW::<[u32; 2]>(b'E' as u32, 5);
const SUBMIT_PUSH: u32 = _IOW::<[u32; 2]>(b'E' as u32, 7);
const WAIT_READ: u32 = _IOW::<u32>(b'E' as u32, 6);
const SET_CHIP_ENABLE: u32 = _IOW::<u32>(b'E' as u32, 8);
const ADVANCE_READ: u32 = _IOW::<[u32; 3]>(b'E' as u32, 9);
const CACHEABLE_STAGING: u32 = _IO(b'E' as u32, 10);
const SUBMIT_WRITE: u32 = _IOW::<[u32; 2]>(b'E' as u32, 11);
const WAIT_WRITE: u32 = _IOW::<u32>(b'E' as u32, 12);
const ADVANCE_WRITE: u32 = _IOW::<[u32; 2]>(b'E' as u32, 13);
const REGISTERS_SIZE: usize = 0x58;
const DMA_COHERENT: usize = 0x54;
const ACP_SIGNATURE: u32 = 0x41435031;
const ELINK_STATUS: usize = 8;
const CHIP_OUT_OF_RESET: u32 = 2;
const LINK_READY: u32 = 3;
const OH_RESET_ADDRESS: usize = 0x810f0200;
const OH_RESET_TX_RX: u32 = 3;
const DMA_FROM_DEVICE: bindings::dma_data_direction =
    bindings::dma_data_direction_DMA_FROM_DEVICE;
static OPEN: AtomicBool = AtomicBool::new(false);

module! {
    type: Driver,
    name: "parallella_elink_hp",
    authors: ["LiteX Parallella contributors"],
    description: "Parallella eLink HP0 coherent DMA",
    license: "GPL",
}

#[pin_data]
struct Driver {
    #[pin]
    _registration: MiscDeviceRegistration<Session>,
}

impl kernel::InPlaceModule for Driver {
    fn init(_: &'static ThisModule) -> impl PinInit<Self, Error> {
        try_pin_init!(Self {
            _registration <- MiscDeviceRegistration::register(MiscDeviceOptions {
                name: c_str!("parallella-elink-hp"),
            }),
        })
    }
}

struct Buffer {
    dev: *mut bindings::device,
    staging: Staging,
    second_staging: Option<Staging>,
    registers: IoRaw<REGISTERS_SIZE>,
    reset: IoRaw<4>,
    cached: [Option<CachedRead>; 2],
    pending: Option<Pending>,
    coherent: bool,
    stalled: bool,
}

// SAFETY: The DMA allocation and register mapping remain valid for the session.
// All operations on the driver state are serialized by its mutex.
unsafe impl Send for Buffer {}

impl Buffer {
    fn io(&self) -> &Io<REGISTERS_SIZE> {
        // SAFETY: The owning Buffer holds the ioremap mapping until drop.
        unsafe { Io::from_raw(&self.registers) }
    }
}

struct CachedRead {
    page: *mut bindings::page,
    cpu: *const u8,
    bus: bindings::dma_addr_t,
}

struct Staging {
    cpu: *mut c_void,
    bus: bindings::dma_addr_t,
}

impl Staging {
    // SAFETY: The caller owns an exclusive session with a configured DMA device.
    unsafe fn allocate(dev: *mut bindings::device) -> Result<Self> {
        let mut bus = 0;
        // SAFETY: The device and allocation parameters satisfy the DMA API.
        let cpu = unsafe { bindings::dma_alloc_attrs(dev, SIZE, &mut bus, bindings::GFP_KERNEL, 0) };
        if cpu.is_null() {
            return Err(ENOMEM);
        }
        Ok(Self { cpu, bus })
    }
}

#[derive(Clone, Copy)]
enum Pending {
    Read { slot: usize, bytes: usize },
    Write { slot: usize },
}

impl Buffer {
    fn cached_buffer(&mut self, slot: usize) -> Result<&CachedRead> {
        if self.cached[slot].is_none() {
            let mut bus = 0;
            // SAFETY: dev has a configured DMA mask and is held by the open file.
            let page = unsafe {
                bindings::dma_alloc_pages(self.dev, SIZE, &mut bus, DMA_FROM_DEVICE,
                                          bindings::GFP_KERNEL)
            };
            if page.is_null() {
                return Err(ENOMEM);
            }
            // SAFETY: page was returned by dma_alloc_pages and remains allocated.
            let cpu = unsafe { bindings::page_address(page) }.cast::<u8>();
            if cpu.is_null() {
                // SAFETY: These are the matching allocation parameters.
                unsafe { bindings::dma_free_pages(self.dev, SIZE, page, bus, DMA_FROM_DEVICE) };
                return Err(ENOMEM);
            }
            self.cached[slot] = Some(CachedRead { page, cpu, bus });
        }
        self.cached[slot].as_ref().ok_or(ENOMEM)
    }

    fn submit_read(&mut self, slot: usize, bytes: usize, command: u32) -> Result {
        self.check_idle()?;
        let bus = self.cached_buffer(slot)?.bus;
        self.start_read(slot, bus, bytes, command);
        Ok(())
    }

    fn start_read(&mut self, slot: usize, bus: bindings::dma_addr_t, bytes: usize, command: u32) {
        if !self.coherent {
            // SAFETY: The session serializes hardware access. Userspace must
            // relinquish this read-only slot until completion.
            unsafe { bindings::__dma_sync_single_for_device(self.dev, bus, bytes, DMA_FROM_DEVICE) };
        }
        self.start_transfer(bus, bytes as u32, command);
        self.pending = Some(Pending::Read { slot, bytes });
    }

    fn finish_read(&mut self, slot: usize, next: Option<(usize, u32)>) -> Result {
        let Some(Pending::Read { slot: current, bytes }) = self.pending else {
            return Err(EINVAL);
        };
        if current != slot {
            return Err(EINVAL);
        }
        let bus = self.cached[slot].as_ref().ok_or(EIO)?.bus;
        let next = if let Some((bytes, command)) = next {
            let bus = self.cached_buffer(slot ^ 1)?.bus;
            Some((bus, bytes, command))
        } else {
            None
        };
        let result = self.wait_transfer();
        self.pending = None;
        if self.stalled {
            return result;
        }
        let result = result.and_then(|()| {
            if let Some((bus, bytes, command)) = next {
                self.check_link_ready()?;
                // The completed slot and the next DMA slot occupy separate pages.
                // Start DMA before synchronizing the completed slot for the CPU.
                self.start_read(slot ^ 1, bus, bytes, command);
            }
            Ok(())
        });
        if !self.coherent {
            // SAFETY: DMA has finished with this allocation, including on an error.
            unsafe { bindings::__dma_sync_single_for_cpu(self.dev, bus, bytes, DMA_FROM_DEVICE) };
        }
        result
    }

    fn dma_read_cached(&mut self, bytes: usize) -> Result<*const u8> {
        self.submit_read(0, bytes, 1)?;
        self.finish_read(0, None)?;
        Ok(self.cached_buffer(0)?.cpu)
    }

    fn read_cached(&mut self, bytes: usize, destination: UserPtr) -> Result {
        let cpu = self.dma_read_cached(bytes)?;
        // SAFETY: The synchronized region is initialized and kept alive by the session.
        let data = unsafe { core::slice::from_raw_parts(cpu, bytes) };
        UserSlice::new(destination, bytes).writer().write_slice(data)
    }

    fn write_bus(&self, slot: usize) -> Result<bindings::dma_addr_t> {
        if !self.coherent {
            return Err(Error::from_errno(-(bindings::EOPNOTSUPP as i32)));
        }
        match slot {
            0 => Ok(self.staging.bus),
            1 => Ok(self.second_staging.as_ref().ok_or(EINVAL)?.bus),
            _ => Err(EINVAL),
        }
    }

    fn submit_write(&mut self, slot: usize, bytes: u32) -> Result {
        self.check_idle()?;
        let bus = self.write_bus(slot)?;
        self.start_transfer(bus, bytes, 3);
        self.pending = Some(Pending::Write { slot });
        Ok(())
    }

    fn finish_write(&mut self, slot: usize, next_bytes: Option<u32>) -> Result {
        if !matches!(self.pending, Some(Pending::Write { slot: current }) if current == slot) {
            return Err(EINVAL);
        }
        // Validate the next slot before completing the current transfer.
        let next = next_bytes
            .map(|bytes| self.write_bus(slot ^ 1).map(|bus| (bus, bytes)))
            .transpose()?;
        let result = self.wait_transfer();
        self.pending = None;
        result?;
        if let Some((bus, bytes)) = next {
            self.check_link_ready()?;
            self.start_transfer(bus, bytes, 3);
            self.pending = Some(Pending::Write { slot: slot ^ 1 });
        }
        Ok(())
    }

    fn check_dma_idle(&self) -> Result {
        if self.stalled || self.pending.is_some() || self.io().read32(24) & 1 != 0 {
            return Err(EBUSY);
        }
        Ok(())
    }

    fn check_idle(&self) -> Result {
        self.check_dma_idle()?;
        self.check_link_ready()
    }

    fn check_link_ready(&self) -> Result {
        if self.io().read32(ELINK_STATUS) & LINK_READY != LINK_READY {
            return Err(EBUSY);
        }
        Ok(())
    }

    fn set_chip_enable(&self, enable: u32) -> Result {
        let (reset_bits, status_mask, expected) = match enable {
            0 => (OH_RESET_TX_RX, CHIP_OUT_OF_RESET, 0),
            1 => (0, LINK_READY, LINK_READY),
            _ => return Err(EINVAL),
        };
        self.check_dma_idle()?;
        // SAFETY: Buffer owns the GP1 mapping for this session.
        let reset = unsafe { Io::from_raw(&self.reset) };
        reset.write32(reset_bits, 0);

        // SAFETY: ktime_get is callable in process context.
        let deadline = unsafe { bindings::ktime_get() } + 100_000_000;
        loop {
            if self.io().read32(ELINK_STATUS) & status_mask == expected {
                return Ok(());
            }
            // SAFETY: ktime_get is callable in process context.
            if unsafe { bindings::ktime_get() } >= deadline {
                return Err(ETIMEDOUT);
            }
            fsleep(Delta::from_micros(100));
        }
    }

    fn transfer(&mut self, bus: bindings::dma_addr_t, bytes: u32, command: u32) -> Result {
        self.check_idle()?;
        self.start_transfer(bus, bytes, command);
        self.wait_transfer()
    }

    fn start_transfer(&self, bus: bindings::dma_addr_t, bytes: u32, command: u32) {
        let io = self.io();
        io.write32(bus as u32, 28);
        io.write32(bytes / 4, 20);
        io.write32(command, 16);
    }

    fn wait_transfer(&mut self) -> Result {
        let io = self.io();
        // SAFETY: ktime_get is callable in process context.
        let deadline = unsafe { bindings::ktime_get() } + 50_000_000;
        loop {
            let status = io.read32(24);
            if status & 4 != 0 {
                return if status & 2 == 0 { Ok(()) } else { Err(EIO) };
            }
            if unsafe { bindings::ktime_get() } >= deadline {
                self.stalled = true;
                return Err(ETIMEDOUT);
            }
            spin_loop();
        }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        match self.pending {
            Some(Pending::Read { slot, .. }) => { let _ = self.finish_read(slot, None); }
            Some(Pending::Write { slot }) => { let _ = self.finish_write(slot, None); }
            None => (),
        }
        if self.stalled {
            // Keep the allocation pinned if hardware may still reference it.
            // Keep OPEN set to prevent a new session touching a wedged engine.
            pr_err!("eLink HP DMA stalled; retaining its DMA buffer\n");
            return;
        }
        // SAFETY: The transfer has completed and the last file/VMA reference is gone.
        unsafe {
            for cached in self.cached.iter_mut().filter_map(Option::take) {
                bindings::dma_free_pages(self.dev, SIZE, cached.page, cached.bus, DMA_FROM_DEVICE);
            }
            if let Some(staging) = self.second_staging.take() {
                bindings::dma_free_attrs(self.dev, SIZE, staging.cpu, staging.bus, 0);
            }
            bindings::dma_free_attrs(self.dev, SIZE, self.staging.cpu, self.staging.bus, 0);
            bindings::iounmap(self.reset.addr() as *mut c_void);
            bindings::iounmap(self.registers.addr() as *mut c_void);
        }
        OPEN.store(false, Ordering::Release);
    }
}

#[pin_data]
struct Session {
    #[pin]
    buffer: Mutex<Buffer>,
}

#[vtable]
impl MiscDevice for Session {
    type Ptr = Pin<KBox<Self>>;

    fn open(_: &File, misc: &MiscDeviceRegistration<Self>) -> Result<Self::Ptr> {
        // SAFETY: This checks the caller's capability without accessing user memory.
        if !unsafe { bindings::capable(bindings::CAP_SYS_RAWIO as i32) } {
            return Err(EPERM);
        }
        if OPEN.swap(true, Ordering::AcqRel) {
            return Err(EBUSY);
        }
        let buffer = match allocate(misc) {
            Ok(buffer) => buffer,
            Err(error) => {
                OPEN.store(false, Ordering::Release);
                return Err(error);
            }
        };
        KBox::try_pin_init(try_pin_init!(Self { buffer <- new_mutex!(buffer) }), GFP_KERNEL)
    }

    fn mmap(me: Pin<&Self>, _: &File, vma: &VmaNew) -> Result {
        let mut buffer = me.buffer.lock();
        // SAFETY: vma is in initial setup. Its file reference keeps the allocation alive.
        unsafe {
            let raw = vma.as_ptr();
            let offset = (*raw).vm_pgoff;
            if vma.end() - vma.start() != SIZE {
                return Err(EINVAL);
            }
            vma.set_dontexpand();
            vma.set_dontcopy();
            match offset {
                0 => to_result(bindings::dma_mmap_attrs(buffer.dev, raw, buffer.staging.cpu,
                                                        buffer.staging.bus, SIZE, 0)),
                offset if offset == SIZE / kernel::page::PAGE_SIZE
                    || offset == 2 * SIZE / kernel::page::PAGE_SIZE => {
                    let slot = offset / (SIZE / kernel::page::PAGE_SIZE) - 1;
                    if vma.flags() & bindings::VM_SHARED as usize == 0 {
                        return Err(EINVAL);
                    }
                    vma.try_clear_maywrite()?;
                    vma.set_io();
                    vma.set_dontdump();
                    let dev = buffer.dev;
                    let page = buffer.cached_buffer(slot)?.page;
                    // The file offset selects the buffer; map from page zero within it.
                    (*raw).vm_pgoff = 0;
                    to_result(bindings::dma_mmap_pages(dev, raw, SIZE, page))
                }
                offset if offset == 3 * SIZE / kernel::page::PAGE_SIZE => {
                    if !buffer.coherent {
                        return Err(Error::from_errno(-(bindings::EOPNOTSUPP as i32)));
                    }
                    if vma.flags() & bindings::VM_SHARED as usize == 0 {
                        return Err(EINVAL);
                    }
                    let dev = buffer.dev;
                    if buffer.second_staging.is_none() {
                        buffer.second_staging = Some(Staging::allocate(dev)?);
                    }
                    let staging = buffer.second_staging.as_ref().ok_or(ENOMEM)?;
                    (*raw).vm_pgoff = 0;
                    to_result(bindings::dma_mmap_attrs(dev, raw, staging.cpu, staging.bus, SIZE, 0))
                }
                _ => Err(EINVAL),
            }
        }
    }

    fn ioctl(me: Pin<&Self>, _: &File, cmd: u32, arg: usize) -> Result<isize> {
        let arg = UserPtr::from_addr(arg);
        if cmd == TO_EPIPHANY || cmd == FROM_EPIPHANY {
            let bytes = UserSlice::new(arg, 4).reader().read::<u32>()?;
            validate_size(bytes)?;
            let mut buffer = me.buffer.lock();
            let bus = buffer.staging.bus;
            buffer.transfer(bus, bytes, if cmd == TO_EPIPHANY { 3 } else { 1 })?;
            return Ok(0);
        }
        if cmd == SET_CHIP_ENABLE {
            let enable = UserSlice::new(arg, 4).reader().read::<u32>()?;
            me.buffer.lock().set_chip_enable(enable)?;
            return Ok(0);
        }
        if cmd == CACHEABLE_STAGING {
            return Ok(me.buffer.lock().coherent as isize);
        }
        if cmd == SUBMIT_WRITE || cmd == WAIT_WRITE || cmd == ADVANCE_WRITE {
            let mut request = UserSlice::new(arg, if cmd == WAIT_WRITE { 4 } else { 8 }).reader();
            let slot = request.read::<u32>()? as usize;
            if slot >= 2 {
                return Err(EINVAL);
            }
            if cmd == WAIT_WRITE {
                me.buffer.lock().finish_write(slot, None)?;
            } else {
                let bytes = request.read::<u32>()?;
                validate_size(bytes)?;
                if cmd == ADVANCE_WRITE {
                    me.buffer.lock().finish_write(slot, Some(bytes))?;
                } else {
                    me.buffer.lock().submit_write(slot, bytes)?;
                }
            }
            return Ok(0);
        }
        if cmd == READ_CACHED {
            let mut request = UserSlice::new(arg, 8).reader();
            let bytes = request.read::<u32>()?;
            let destination = UserPtr::from_addr(request.read::<u32>()? as usize);
            validate_size(bytes)?;
            me.buffer.lock().read_cached(bytes as usize, destination)?;
            return Ok(0);
        }
        if cmd == ADVANCE_READ || cmd == SUBMIT_READ || cmd == SUBMIT_PUSH || cmd == WAIT_READ {
            let size = match cmd {
                ADVANCE_READ => 12,
                WAIT_READ => 4,
                _ => 8,
            };
            let mut request = UserSlice::new(arg, size).reader();
            let slot = request.read::<u32>()? as usize;
            if slot >= 2 {
                return Err(EINVAL);
            }
            if cmd == WAIT_READ {
                me.buffer.lock().finish_read(slot, None)?;
                return Ok(0);
            }
            let bytes = request.read::<u32>()?;
            validate_size(bytes)?;
            let push = if cmd == ADVANCE_READ {
                match request.read::<u32>()? {
                    0 => false,
                    1 => true,
                    _ => return Err(EINVAL),
                }
            } else {
                cmd == SUBMIT_PUSH
            };
            if push && bytes % 8 != 0 {
                return Err(EINVAL);
            }
            let command = if push { 5 } else { 1 };
            if cmd == ADVANCE_READ {
                me.buffer.lock().finish_read(slot, Some((bytes as usize, command)))?;
            } else {
                me.buffer.lock().submit_read(slot, bytes as usize, command)?;
            }
            return Ok(0);
        }
        if cmd == READ_MAPPED {
            let bytes = UserSlice::new(arg, 4).reader().read::<u32>()?;
            validate_size(bytes)?;
            me.buffer.lock().dma_read_cached(bytes as usize)?;
            return Ok(0);
        }
        Err(ENOTTY)
    }
}

fn validate_size(bytes: u32) -> Result {
    if bytes == 0 || bytes as usize > SIZE || bytes % 4 != 0 {
        return Err(EINVAL);
    }
    Ok(())
}

fn allocate(misc: &MiscDeviceRegistration<Session>) -> Result<Buffer> {
    // SAFETY: The misc registration keeps this device alive. Opens are exclusive.
    unsafe {
        let dev = (*misc.as_raw()).this_device;
        if (*dev).dma_mask.is_null() {
            (*dev).dma_mask = ptr::addr_of_mut!((*dev).coherent_dma_mask);
        }
        to_result(bindings::dma_set_mask(dev, u32::MAX as u64))?;
        to_result(bindings::dma_set_coherent_mask(dev, u32::MAX as u64))?;
        let mmio = bindings::ioremap(0x40000000, REGISTERS_SIZE);
        if mmio.is_null() {
            return Err(ENOMEM);
        }
        let registers = IoRaw::new(mmio as usize, REGISTERS_SIZE).expect("constant MMIO size");
        let io = Io::from_raw(&registers);
        if io.read32(0) != 0x4c545850 {
            bindings::iounmap(mmio);
            return Err(ENODEV);
        }
        let coherent = io.read32(DMA_COHERENT) == ACP_SIGNATURE;
        // The fabric identifies the DMA port. Set the DMA device's mapping
        // attributes before allocating any buffers used through that port.
        bindings::device::set_dma_coherent_raw(dev, coherent);
        let reset = bindings::ioremap(OH_RESET_ADDRESS as _, 4);
        if reset.is_null() {
            bindings::iounmap(mmio);
            return Err(ENOMEM);
        }
        let staging = match Staging::allocate(dev) {
            Ok(staging) => staging,
            Err(error) => {
                bindings::iounmap(reset);
                bindings::iounmap(mmio);
                return Err(error);
            }
        };
        Ok(Buffer {
            dev, staging,
            second_staging: None,
            registers,
            reset: IoRaw::new(reset as usize, 4).expect("constant MMIO size"),
            coherent,
            stalled: false,
            cached: [None, None],
            pending: None,
        })
    }
}
