// SPDX-License-Identifier: BSD-2-Clause

use crate::{
    board::{barrier, driver, Board, Mapping},
    Result,
};
use std::{fs, path::Path};

const SRAM_SIZE: usize = 32 * 1024;
const EPIPHANY: u16 = 0x1223;
const DDR_BASE: usize = 0x8e00_0000;
const DDR_SIZE: usize = 32 * 1024 * 1024;
pub const DDR_MAGIC: u32 = 0x4444_5231;
const PS_DDR_BASE: u32 = 0x3e00_0000;
pub const DDR_SIGNATURE: usize = 0x4c / 4;
pub const DDR_ENABLE: usize = 0x50 / 4;

struct Segment<'a> {
    address: usize,
    size: usize,
    data: &'a [u8],
}

struct Program<'a> {
    local: Vec<u8>,
    external: Vec<Segment<'a>>,
    workgroup: Option<usize>,
    ext_mem: Option<usize>,
    loader: Option<usize>,
}

fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn half(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
}

fn region(bytes: &[u8], start: usize, size: usize) -> Result<&[u8]> {
    let end = start.checked_add(size).ok_or("invalid ELF range")?;
    bytes
        .get(start..end)
        .ok_or_else(|| "ELF range exceeds the file".into())
}

impl<'a> Program<'a> {
    fn parse(elf: &'a [u8]) -> Result<Self> {
        if elf.len() < 52
            || &elf[..7] != b"\x7fELF\x01\x01\x01"
            || half(elf, 16) != 2
            || half(elf, 18) != EPIPHANY
            || word(elf, 20) != 1
            || half(elf, 40) != 52
        {
            return Err("expected a little-endian Epiphany ELF32 executable".into());
        }
        if word(elf, 24) != 0 {
            return Err("the executable must provide its SYNC vector at entry address 0".into());
        }
        let offset = word(elf, 28) as usize;
        if half(elf, 42) != 32 || offset < 52 {
            return Err("invalid ELF program header table".into());
        }
        let headers = region(elf, offset, half(elf, 44) as usize * 32)?;
        let mut segments = Vec::new();
        for header in headers.chunks_exact(32).filter(|hdr| word(hdr, 0) == 1) {
            let address = word(header, 8) as usize;
            let filesz = word(header, 16) as usize;
            let size = word(header, 20) as usize;
            if filesz == 0 && size == 0 {
                continue;
            }
            let end = address.checked_add(size).ok_or("ELF address overflow")?;
            if address != word(header, 12) as usize
                || filesz > size
                || (end > SRAM_SIZE && !(address >= DDR_BASE && end <= DDR_BASE + DDR_SIZE))
            {
                return Err(
                    "LOAD segments must fit in core-local SRAM or 0x8e000000–0x8fffffff DDR".into(),
                );
            }
            let data = if filesz == 0 {
                &[]
            } else {
                region(elf, word(header, 4) as usize, filesz)?
            };
            segments.push(Segment {
                address,
                size,
                data,
            });
        }
        segments.sort_by_key(|seg| seg.address);
        if segments
            .windows(2)
            .any(|pair| pair[0].address + pair[0].size > pair[1].address)
        {
            return Err("overlapping ELF LOAD segments".into());
        }
        if !segments
            .first()
            .is_some_and(|seg| seg.address == 0 && seg.data.len() >= 4)
        {
            return Err("ELF has no file-backed SYNC vector at address 0".into());
        }
        let mut program = Self {
            local: vec![0; SRAM_SIZE],
            external: Vec::new(),
            workgroup: None,
            ext_mem: None,
            loader: None,
        };
        for seg in segments {
            if seg.address < SRAM_SIZE {
                program.local[seg.address..seg.address + seg.data.len()].copy_from_slice(seg.data);
            } else {
                program.external.push(seg);
            }
        }
        program.read_config_sections(elf)?;
        Ok(program)
    }

    fn read_config_sections(&mut self, elf: &[u8]) -> Result {
        let count = half(elf, 48) as usize;
        let strings = half(elf, 50) as usize;
        if count == 0 || strings == 0 {
            return Ok(());
        }
        if half(elf, 46) != 40 || strings >= count {
            return Err("invalid ELF section header table".into());
        }
        let table = region(elf, word(elf, 32) as usize, count * 40)?;
        let names = &table[strings * 40..][..40];
        let names = region(elf, word(names, 16) as usize, word(names, 20) as usize)?;
        let mut configs = Vec::new();
        for section in table.chunks_exact(40) {
            let name = names
                .get(word(section, 0) as usize..)
                .ok_or("invalid ELF section name")?;
            let name = name.split(|&byte| byte == 0).next().unwrap_or_default();
            let (target, required) = match name {
                b"workgroup_cfg" | b".workgroup_cfg" => (&mut self.workgroup, 40),
                b"ext_mem_cfg" | b".ext_mem_cfg" => (&mut self.ext_mem, 8),
                b"loader_cfg" | b".loader_cfg" => (&mut self.loader, 16),
                _ => continue,
            };
            let address = word(section, 12) as usize;
            if address < 0x28
                || address % 4 != 0
                || address > SRAM_SIZE - required
                || (word(section, 20) as usize) < required
                || target.is_some()
                || configs
                    .iter()
                    .any(|&(start, end)| address < end && start < address + required)
            {
                return Err("invalid SDK configuration section in local SRAM".into());
            }
            *target = Some(address);
            configs.push((address, address + required));
        }
        Ok(())
    }
}

fn verify_reserved_ddr() -> Result {
    let reg = fs::read("/sys/firmware/devicetree/base/memory@0/reg")?;
    if reg.as_slice() != [0, 0, 0, 0, 0x3e, 0, 0, 0] {
        return Err("running device tree must exclude the top 32 MiB of DDR".into());
    }
    for line in fs::read_to_string("/proc/iomem")?.lines() {
        let Some((range, kind)) = line.trim().split_once(" : ") else {
            continue;
        };
        if kind == "System RAM" {
            let (start, end) = range.split_once('-').ok_or("invalid System RAM range")?;
            let start = u64::from_str_radix(start, 16)?;
            let end = u64::from_str_radix(end, 16)?;
            if (start == 0 && end == 0) || (start < 0x4000_0000 && end >= u64::from(PS_DDR_BASE)) {
                return Err("cannot verify that Linux excludes the Epiphany DDR range".into());
            }
        }
    }
    Ok(())
}

fn load_ddr(ddr: &Mapping, segments: &[Segment<'_>]) -> Result {
    // Expand to aligned bus words while preserving bytes outside each segment.
    for seg in segments {
        let start = seg.address - DDR_BASE;
        let end = start + seg.size;
        for index in start / 4..end.div_ceil(4) {
            let base = index * 4;
            let mut data = if base < start || base + 4 > end {
                ddr.read(index).to_le_bytes()
            } else {
                [0; 4]
            };
            for offset in start.max(base)..end.min(base + 4) {
                data[offset - base] = seg.data.get(offset - start).copied().unwrap_or(0);
            }
            ddr.write(index, u32::from_le_bytes(data));
        }
    }
    barrier();
    for seg in segments {
        let start = seg.address - DDR_BASE;
        let end = start + seg.size;
        for index in start / 4..end.div_ceil(4) {
            let data = ddr.read(index).to_le_bytes();
            for offset in start.max(index * 4)..end.min(index * 4 + 4) {
                if data[offset % 4] != seg.data.get(offset - start).copied().unwrap_or(0) {
                    return Err(format!("DDR readback failed at {:#x}", DDR_BASE + offset).into());
                }
            }
        }
    }
    Ok(())
}

fn set_config(image: &mut [u8], offset: Option<usize>, words: &[u32]) {
    if let Some(offset) = offset {
        for (i, value) in words.iter().enumerate() {
            image[offset + i * 4..offset + i * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
    }
}

pub fn run(board: &Board, path: &Path, first: u32, rows: u32, cols: u32) -> Result {
    if (first >> 6) + rows > 36 || (first & 63) + cols > 12 {
        return Err("workgroup extends beyond the E16 mesh".into());
    }
    let elf = fs::read(path)?;
    let program = Program::parse(&elf)?;
    let _driver = driver()?;
    if board.csr.read(6) & 5 != 4 {
        return Err("expected idle HP0 DMA gateware".into());
    }
    let mut cores = Vec::new();
    for row in 0..rows {
        for col in 0..cols {
            let id = first + row * 64 + col;
            cores.push((
                row,
                col,
                id,
                board.idle_core(id)?,
                board.map(id << 20, SRAM_SIZE)?,
            ));
        }
    }

    let external = !program.external.is_empty() || program.ext_mem.is_some();
    if external {
        if board.csr.read(DDR_SIGNATURE) != DDR_MAGIC {
            return Err("external DDR requires the --with-elink-ddr bitstream".into());
        }
        verify_reserved_ddr()?;
        // Shared DDR can also be used by cores outside the selected workgroup.
        for row in 32..36 {
            for col in 8..12 {
                board.idle_core((row << 6) | col)?;
            }
        }
        load_ddr(&board.map(PS_DDR_BASE, DDR_SIZE)?, &program.external)?;
    }

    for (row, col, id, _, sram) in &cores {
        let mut image = program.local.clone();
        set_config(
            &mut image,
            program.workgroup,
            &[
                3,
                0,
                first,
                first >> 6,
                first & 63,
                rows,
                cols,
                *row,
                *col,
                0xdeadbeef,
            ],
        );
        set_config(&mut image, program.ext_mem, &[5, DDR_BASE as u32]);
        set_config(&mut image, program.loader, &[1, 0, 0, 0]);
        let words = image
            .chunks_exact(4)
            .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()));
        for (i, word) in words.clone().enumerate() {
            sram.write(i, word);
        }
        barrier();
        for (i, word) in words.enumerate() {
            if sram.read(i) != word {
                return Err(format!("core {id:#x} SRAM readback failed at {:#x}", i * 4).into());
            }
        }
    }
    for (_, _, _, core, _) in &cores {
        core.write(0x420 / 4, 0); // IRET
        core.write(0x430 / 4, u32::MAX); // ILATCL
        core.write(0x424 / 4, !1); // IMASK
        core.write(0x440 / 4, 0); // FSTATUS
    }
    if external {
        board.csr.write(DDR_ENABLE, 1);
        if board.csr.read(DDR_ENABLE) != 1 {
            return Err("could not enable Epiphany DDR access".into());
        }
    }
    barrier();
    for (_, _, _, core, _) in &cores {
        core.write(0x42c / 4, 1); // ILATST: signal SYNC after all cores are prepared.
    }
    barrier();
    println!(
        "Launched {} on a {rows}x{cols} workgroup at {first:#x}",
        path.display()
    );
    Ok(())
}
