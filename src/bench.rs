// SPDX-License-Identifier: BSD-2-Clause

use crate::{
    board::{advance_read, barrier, driver, request, Board, Mapping, BLOCK, DEFAULT_CORE},
    Result,
};
use clap::ValueEnum;
use std::{
    fs::File,
    time::{Duration, Instant},
};

#[cfg(target_arch = "arm")]
use crate::board::cacheable_staging;
#[cfg(target_arch = "arm")]
mod neon;

const BYTES_PER_ROUND: usize = 1_048_576;
const SIZES: [usize; 3] = [256, 4096, 16384];

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Mode {
    Staging,
    Coherent,
    Copy,
    Mapped,
    Single,
    Double,
    Push,
    WriteSingle,
    WriteDouble,
}

fn pattern(i: usize, pass: u32) -> u32 {
    0xa5c35a96 ^ i as u32 ^ (pass << 24)
}

fn rate(time: Duration) -> f64 {
    BYTES_PER_ROUND as f64 / time.as_secs_f64() / 1_000_000.0
}

fn verify(words: usize, read: impl Fn(usize) -> u32, pass: u32) -> Result {
    for i in 0..words {
        if read(i) != pattern(i, pass) {
            return Err(format!("data mismatch at word {i}").into());
        }
    }
    Ok(())
}

type VectorVerifier = fn(&[u32], u32) -> bool;
type VectorFill = fn(&mut [u32], u32);

fn vector_verifier() -> Option<VectorVerifier> {
    #[cfg(target_arch = "arm")]
    if neon::available() {
        return Some(neon::matches);
    }
    None
}

fn vector_fill(fd: Option<&File>) -> Result<Option<VectorFill>> {
    #[cfg(target_arch = "arm")]
    if let Some(fd) = fd {
        if neon::available() && cacheable_staging(fd)? {
            return Ok(Some(neon::fill));
        }
    }
    #[cfg(not(target_arch = "arm"))]
    let _ = fd;
    Ok(None)
}

fn fill_stage(stage: &mut Mapping, words: usize, seed: u32, fill: Option<VectorFill>) {
    if let Some(fill) = fill {
        // The driver reports a cacheable mapping. The caller owns this slot
        // until submitting it to DMA.
        fill(unsafe { stage.staging_words(words) }, pattern(0, seed));
    } else {
        for i in 0..words {
            stage.write(i, pattern(i, seed));
        }
    }
    barrier();
}

#[inline(never)]
fn verify_cached(view: &Mapping, words: usize, pass: u32, vector: Option<VectorVerifier>) -> Result {
    // Both callers hold CPU ownership of this slot until verification returns.
    let data = unsafe { view.completed_words(words) };
    if vector.is_some_and(|matches| matches(data, pattern(0, pass))) {
        return Ok(());
    }
    verify(words, |i| data[i], pass)
}

fn restore(map: &Mapping, original: &[u32]) -> Result {
    for (i, &word) in original.iter().enumerate() {
        map.write(i, word);
    }
    barrier();
    if original
        .iter()
        .enumerate()
        .any(|(i, &word)| map.read(i) != word)
    {
        return Err("SRAM restoration verification failed".into());
    }
    Ok(())
}

fn transfer(board: &Board, fd: Option<&File>, bytes: usize, write: bool) -> Result {
    if let Some(fd) = fd {
        return request(fd, if write { 1 } else { 2 }, &(bytes as u32));
    }
    board.csr.write(5, (bytes / 4) as u32);
    board.csr.write(4, if write { 3 } else { 1 });
    let start = Instant::now();
    loop {
        let state = board.csr.read(6);
        if state & 4 != 0 && state & 1 == 0 {
            return if state & 2 == 0 {
                Ok(())
            } else {
                Err("staging DMA failed".into())
            };
        }
        if start.elapsed() >= Duration::from_secs(2) {
            return Err("staging DMA timed out".into());
        }
        std::hint::spin_loop();
    }
}

fn round_trip(
    board: &Board,
    mode: Mode,
    fd: Option<&File>,
    stage: &mut Mapping,
    sram: &Mapping,
    rounds: u32,
) -> Result {
    let view = if mode == Mode::Mapped {
        let mapping = Mapping::new(fd.unwrap(), BLOCK as u32, BLOCK, false)?;
        mapping.check_read_only()?;
        Some(mapping)
    } else {
        None
    };
    let vector = vector_verifier();
    let fill = vector_fill(fd)?;
    let mut copy = vec![0u32; BLOCK / 4];
    let copy_address = if mode == Mode::Copy {
        u32::try_from(copy.as_mut_ptr() as usize)
            .map_err(|_| "copy mode needs a 32-bit ARM process")?
    } else {
        0
    };
    println!("bytes,round,dma_write_MBps,read_ioctl_MBps,host_write_MBps,host_read_MBps,verify_us_per_block");
    for bytes in SIZES {
        let words = bytes / 4;
        let passes = BYTES_PER_ROUND / bytes;
        for round in 0..rounds {
            if mode == Mode::Mapped {
                request(fd.unwrap(), 4, &(bytes as u32))?;
            }
            let mut dma_write = Duration::ZERO;
            let mut dma_read = Duration::ZERO;
            let mut host_write = Duration::ZERO;
            let mut host_read = Duration::ZERO;
            let mut verification = Duration::ZERO;
            for pass in 0..passes {
                let seed = round.wrapping_add(pass as u32);
                let start = Instant::now();
                fill_stage(stage, words, seed, fill);
                let dma_start = Instant::now();
                transfer(board, fd, bytes, true)?;
                let end = Instant::now();
                dma_write += end - dma_start;
                host_write += end - start;

                if matches!(mode, Mode::Staging | Mode::Coherent) {
                    for i in 0..words {
                        stage.write(i, !pattern(i, seed));
                    }
                    barrier();
                }
                let start = Instant::now();
                match mode {
                    Mode::Copy => request(fd.unwrap(), 3, &[bytes as u32, copy_address])?,
                    Mode::Mapped => request(fd.unwrap(), 4, &(bytes as u32))?,
                    _ => transfer(board, fd, bytes, false)?,
                }
                let end = Instant::now();
                if let Some(view) = &view {
                    verify_cached(view, words, seed, vector)?;
                } else {
                    verify(
                        words,
                        |i| if mode == Mode::Copy { copy[i] } else { stage.read(i) },
                        seed,
                    )?;
                }
                let verified = Instant::now();
                dma_read += end - start;
                host_read += verified - start;
                verification += verified - end;
            }
            verify(
                words,
                |i| sram.read(i),
                round.wrapping_add(passes as u32 - 1),
            )?;
            println!(
                "{bytes},{},{:.3},{:.3},{:.3},{:.3},{:.3}",
                round + 1,
                rate(dma_write),
                rate(dma_read),
                rate(host_write),
                rate(host_read),
                verification.as_secs_f64() * 1e6 / passes as f64
            );
        }
    }
    Ok(())
}

fn pipeline(
    board: &Board,
    mode: Mode,
    fd: &File,
    stage: &Mapping,
    sram: &Mapping,
    core: &Mapping,
    rounds: u32,
) -> Result {
    let push = mode == Mode::Push;
    let double = mode != Mode::Single;
    let views: Vec<Mapping> = (1..=if double { 2 } else { 1 })
        .map(|slot| {
            let mapping = Mapping::new(fd, (slot * BLOCK) as u32, BLOCK, false)?;
            mapping.check_read_only()?;
            Ok(mapping)
        })
        .collect::<Result<_>>()?;
    let desc = if push {
        Some(board.map(0x80801000, 4096)?)
    } else {
        None
    };
    let saved: Vec<u32> = desc
        .iter()
        .flat_map(|map| (0..6).map(|i| map.read(i)))
        .collect();
    let mut pending = None;
    let mut batched = true;
    let vector = vector_verifier();
    let kick_push = || {
        if push {
            core.write(0x500 / 4, (0x1000 << 16) | 8);
            barrier();
        }
    };
    let submit = |slot: usize, bytes: usize| -> Result {
        request(fd, if push { 7 } else { 5 }, &[slot as u32, bytes as u32])?;
        kick_push();
        Ok(())
    };
    let measured = (|| -> Result {
        println!("bytes,round,host_read_MBps");
        for (size, bytes) in SIZES.into_iter().enumerate() {
            let words = bytes / 4;
            let passes = BYTES_PER_ROUND / bytes;
            if let Some(desc) = &desc {
                for (i, word) in [
                    0x63,
                    0x00080008,
                    0x00010000 | (bytes as u32 / 8),
                    0x00080008,
                    0x4000,
                    0x8e000000,
                ]
                .into_iter()
                .enumerate()
                {
                    desc.write(i, word);
                }
                barrier();
                if desc.read(5) != 0x8e000000 {
                    return Err("could not program Epiphany DMA descriptor".into());
                }
            }
            for round in 0..rounds {
                let seed = round.wrapping_add((size as u32).wrapping_mul(rounds));
                for i in 0..words {
                    stage.write(i, pattern(i, seed));
                }
                barrier();
                transfer(board, Some(fd), bytes, true)?;
                verify(words, |i| sram.read(i), seed)?;
                let start = Instant::now();
                for pass in 0..passes {
                    let slot = if double { pass % 2 } else { 0 };
                    if pending.is_none() {
                        submit(slot, bytes)?;
                        pending = Some(slot);
                    }
                    let more = double && pass + 1 < passes;
                    if more && batched {
                        batched = advance_read(fd, slot, bytes, push)?;
                    }
                    if more && batched {
                        pending = Some(slot ^ 1);
                        kick_push();
                    } else {
                        request(fd, 6, &(slot as u32))?;
                        pending = None;
                        if more {
                            submit(slot ^ 1, bytes)?;
                            pending = Some(slot ^ 1);
                        }
                    }
                    verify_cached(&views[slot], words, seed, vector)?;
                }
                println!("{bytes},{},{:.3}", round + 1, rate(start.elapsed()));
            }
        }
        Ok(())
    })();
    let drain = pending.map_or(Ok(()), |slot| request(fd, 6, &(slot as u32)));
    if let Some(desc) = desc {
        if board.csr.read(6) & 1 != 0 || core.read(0x51c / 4) & 15 != 0 {
            return Err("DMA still active; descriptor SRAM was left untouched".into());
        }
        restore(&desc, &saved)?;
        eprintln!("Original DMA descriptor restored and verified.");
    }
    measured.and(drain)
}

fn write_benchmark(
    fd: &File,
    stage: &mut Mapping,
    sram: &Mapping,
    double: bool,
    rounds: u32,
) -> Result {
    let mut second = if double {
        Some(Mapping::new(fd, (3 * BLOCK) as u32, BLOCK, true)?)
    } else {
        None
    };
    let fill = vector_fill(Some(fd))?;
    let mut pending = None;
    let measured = (|| -> Result {
        println!("bytes,round,host_write_MBps");
        for bytes in SIZES {
            let words = bytes / 4;
            let passes = BYTES_PER_ROUND / bytes;
            for round in 0..rounds {
                let start = Instant::now();
                if let Some(second) = &mut second {
                    fill_stage(stage, words, round, fill);
                    request(fd, 11, &[0, bytes as u32])?;
                    pending = Some(0u32);
                    for pass in 1..passes {
                        let slot = (pass & 1) as u32;
                        let buffer = if slot == 0 { &mut *stage } else { &mut *second };
                        fill_stage(buffer, words, round.wrapping_add(pass as u32), fill);
                        request(fd, 13, &[slot ^ 1, bytes as u32])?;
                        pending = Some(slot);
                    }
                    request(fd, 12, &((passes - 1) as u32 & 1))?;
                    pending = None;
                } else {
                    for pass in 0..passes {
                        fill_stage(stage, words, round.wrapping_add(pass as u32), fill);
                        request(fd, 1, &(bytes as u32))?;
                    }
                }
                let final_seed = round.wrapping_add(passes as u32 - 1);
                // A read of the last word accounts for the queued eLink tail.
                let last = sram.read(words - 1);
                let elapsed = start.elapsed();
                verify(words, |i| if i == words - 1 { last } else { sram.read(i) }, final_seed)?;
                println!("{bytes},{},{:.3}", round + 1, rate(elapsed));
            }
        }
        Ok(())
    })();
    let drain = pending.map_or(Ok(()), |slot| request(fd, 12, &slot));
    measured.and(drain)
}

pub fn run(board: &Board, mode: Mode, rounds: u32) -> Result {
    if mode == Mode::Push
        && board.csr.read(crate::program::DDR_SIGNATURE) == crate::program::DDR_MAGIC
        && board.csr.read(crate::program::DDR_ENABLE) != 0
    {
        return Err("reset the chip before benchmarking push DMA; external DDR is enabled".into());
    }
    let fd = if mode == Mode::Staging {
        None
    } else {
        Some(driver()?)
    };
    if board.csr.read(6) & 5 != 4 {
        return Err("expected idle DMA gateware".into());
    }
    let core = board.idle_core(DEFAULT_CORE)?;
    let mut stage = match &fd {
        Some(fd) => Mapping::new(fd, 0, BLOCK, true)?,
        None => board.map(0x40004000, BLOCK)?,
    };
    let sram = board.map(0x80804000, BLOCK)?;
    let saved: Vec<_> = (0..BLOCK / 4).map(|i| sram.read(i)).collect();
    let result = if matches!(mode, Mode::Single | Mode::Double | Mode::Push) {
        pipeline(
            board,
            mode,
            fd.as_ref().unwrap(),
            &stage,
            &sram,
            &core,
            rounds,
        )
    } else if matches!(mode, Mode::WriteSingle | Mode::WriteDouble) {
        write_benchmark(fd.as_ref().unwrap(), &mut stage, &sram, mode == Mode::WriteDouble, rounds)
    } else {
        round_trip(board, mode, fd.as_ref(), &mut stage, &sram, rounds)
    };
    if board.csr.read(6) & 1 != 0 || core.read(0x51c / 4) & 15 != 0 {
        return Err("DMA still active; SRAM was left untouched".into());
    }
    restore(&sram, &saved)?;
    eprintln!("Original 16 KiB SRAM restored and verified.");
    result
}
