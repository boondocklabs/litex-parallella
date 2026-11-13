use crate::{
    board::{barrier, driver, Board},
    Result,
};
use std::{fs, path::Path};

const SRAM_SIZE: usize = 32 * 1024;
const EPIPHANY: u16 = 0x1223;

fn local_image(elf: &[u8]) -> Result<Vec<u8>> {
    let word = |offset| u32::from_le_bytes(elf[offset..offset + 4].try_into().unwrap());
    let half = |offset| u16::from_le_bytes(elf[offset..offset + 2].try_into().unwrap());
    if elf.len() < 52
        || &elf[..7] != b"\x7fELF\x01\x01\x01"
        || half(16) != 2
        || half(18) != EPIPHANY
        || word(20) != 1
        || half(40) != 52
    {
        return Err("expected a little-endian Epiphany ELF32 executable".into());
    }
    if word(24) != 0 {
        return Err("the executable must provide its SYNC vector at entry address 0".into());
    }
    let offset = word(28) as usize;
    let count = half(44) as usize;
    if half(42) != 32
        || offset < 52
        || offset
            .checked_add(count * 32)
            .is_none_or(|end| end > elf.len())
    {
        return Err("invalid ELF program header table".into());
    }
    let mut image = vec![0; SRAM_SIZE];
    let mut occupied = [false; SRAM_SIZE];
    let mut vector = false;
    for header in (offset..offset + count * 32).step_by(32) {
        if word(header) != 1 {
            continue;
        }
        let file = word(header + 4) as usize;
        let address = word(header + 8) as usize;
        let physical = word(header + 12) as usize;
        let filesz = word(header + 16) as usize;
        let memsz = word(header + 20) as usize;
        if memsz == 0 && filesz == 0 {
            continue;
        }
        if address != physical
            || filesz > memsz
            || address.checked_add(memsz).is_none_or(|end| end > SRAM_SIZE)
            || file.checked_add(filesz).is_none_or(|end| end > elf.len())
        {
            return Err("ELF LOAD segments must fit in 32 KiB of core-local SRAM".into());
        }
        if occupied[address..address + memsz].iter().any(|&used| used) {
            return Err("overlapping ELF LOAD segments".into());
        }
        occupied[address..address + memsz].fill(true);
        image[address..address + filesz].copy_from_slice(&elf[file..file + filesz]);
        vector |= address == 0 && filesz >= 4;
    }
    if !vector {
        return Err("ELF has no file-backed SYNC vector at address 0".into());
    }
    Ok(image)
}

pub fn run(board: &Board, path: &Path, id: u32) -> Result {
    let image = local_image(&fs::read(path)?)?;
    // Hold the exclusive driver session to prevent DMA while replacing SRAM.
    let _driver = driver()?;
    let core = board.idle_core(id)?;
    let sram = board.map(id << 20, SRAM_SIZE)?;
    let words = image
        .chunks_exact(4)
        .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()));
    for (i, word) in words.clone().enumerate() {
        sram.write(i, word);
    }
    barrier();
    for (i, word) in words.enumerate() {
        if sram.read(i) != word {
            return Err(format!("program verification failed at SRAM offset {:#x}", i * 4).into());
        }
    }
    // Match the Epiphany SDK launch ABI: unmask SYNC, clear stale interrupts,
    // and signal SYNC through ILATST. The vector at zero starts the program.
    core.write(0x420 / 4, 0); // IRET
    core.write(0x430 / 4, u32::MAX); // ILATCL
    core.write(0x424 / 4, !1); // IMASK
    core.write(0x440 / 4, 0); // FSTATUS
    barrier();
    core.write(0x42c / 4, 1); // ILATST
    barrier();
    println!("Launched {} on Epiphany core {id:#x}", path.display());
    Ok(())
}
