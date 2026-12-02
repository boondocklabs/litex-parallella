// SPDX-License-Identifier: BSD-2-Clause

use std::arch::global_asm;

// Keep NEON out of the rest of the armhf binary. The verifier works on four
// words at a time and accumulates mismatches across every lane.
global_asm!(
    r#"
    .pushsection .text.parallella_neon_diff, "ax", %progbits
    .syntax unified
    .arm
    .fpu neon
    .p2align 4
    .global parallella_neon_diff
    .hidden parallella_neon_diff
    .type parallella_neon_diff, %function
parallella_neon_diff:
    adr     r3, 2f
    vld1.32 {q0}, [r3]
    vdup.32 q1, r2
    vmov.i32 q2, #4
    veor    q3, q3, q3
1:
    vld1.32 {q8}, [r0]!
    veor    q8, q8, q0
    veor    q8, q8, q1
    vorr    q3, q3, q8
    vadd.i32 q0, q0, q2
    subs    r1, r1, #1
    bne     1b
    vorr    d6, d6, d7
    vpmax.u32 d6, d6, d6
    vmov.32 r0, d6[0]
    bx      lr
    .size parallella_neon_diff, . - parallella_neon_diff
    .p2align 4
2:
    .word 0, 1, 2, 3
    .popsection

    .pushsection .text.parallella_neon_fill, "ax", %progbits
    .p2align 4
    .global parallella_neon_fill
    .hidden parallella_neon_fill
    .type parallella_neon_fill, %function
parallella_neon_fill:
    adr     r3, 4f
    vld1.32 {q0, q1}, [r3]
    vdup.32 q2, r2
    vmov.i32 q3, #8
3:
    veor    q8, q0, q2
    veor    q9, q1, q2
    vst1.32 {q8, q9}, [r0]!
    vadd.i32 q0, q0, q3
    vadd.i32 q1, q1, q3
    subs    r1, r1, #1
    bne     3b
    bx      lr
    .size parallella_neon_fill, . - parallella_neon_fill
    .p2align 4
4:
    .word 0, 1, 2, 3, 4, 5, 6, 7
    .popsection
    "#,
    options(raw),
);

extern "C" {
    fn parallella_neon_diff(input: *const u32, groups: usize, seed: u32) -> u32;
    fn parallella_neon_fill(output: *mut u32, groups: usize, seed: u32);
}

pub(super) fn available() -> bool {
    // HWCAP_NEON from Linux's ARM uapi/asm/hwcap.h.
    const HWCAP_NEON: libc::c_ulong = 1 << 12;
    unsafe { libc::getauxval(libc::AT_HWCAP) & HWCAP_NEON != 0 }
}

pub(super) fn matches(input: &[u32], seed: u32) -> bool {
    let groups = input.len() / 4;
    // SAFETY: Callers select this verifier only if NEON is available. There
    // are at least groups * 4 aligned words, and zero groups skip assembly.
    if groups != 0 && unsafe { parallella_neon_diff(input.as_ptr(), groups, seed) } != 0 {
        return false;
    }
    input[groups * 4..]
        .iter()
        .enumerate()
        .all(|(i, &word)| word == seed ^ (groups * 4 + i) as u32)
}

pub(super) fn fill(output: &mut [u32], seed: u32) {
    let groups = output.len() / 8;
    if groups != 0 {
        // SAFETY: This is selected only for a NEON CPU and a writable cached
        // mapping. The assembly stores exactly groups * 8 words.
        unsafe { parallella_neon_fill(output.as_mut_ptr(), groups, seed) };
    }
    for (i, word) in output[groups * 8..].iter_mut().enumerate() {
        *word = seed ^ (groups * 8 + i) as u32;
    }
}

#[cfg(test)]
mod tests {
    use super::{available, fill, matches};

    #[test]
    fn detects_mismatches_in_all_lanes_and_tail() {
        if !available() {
            return;
        }
        let seed = 0xa5c35a96;
        for words in 0..20 {
            let mut input: Vec<u32> = (0..words).map(|i| seed ^ i as u32).collect();
            assert!(matches(&input, seed));
            for i in 0..words {
                input[i] ^= 0x80000001;
                assert!(!matches(&input, seed));
                input[i] ^= 0x80000001;
            }
        }
    }

    #[test]
    fn fills_unaligned_vectors_and_preserves_the_tail() {
        if !available() {
            return;
        }
        for words in 0..25 {
            let mut output = [u32::MAX; 26];
            fill(&mut output[1..1 + words], 0x12345678);
            assert_eq!(output[0], u32::MAX);
            for (i, &word) in output[1..1 + words].iter().enumerate() {
                assert_eq!(word, 0x12345678 ^ i as u32);
            }
            assert!(output[1 + words..].iter().all(|&word| word == u32::MAX));
        }
    }
}
