//! Fast Float32 Radix-4 IMDCT + fused windowing and overlap-add.
//!
//! Uses SoA (`re`, `im`) stack arrays, fused bit-reversal during pre-modulation,
//! Radix-4 butterflies, and zero heap allocation.
use crate::tables;

/// Digit-reversal table for `512 = 2 * 4^4` (1 Radix-2 stage + 4 Radix-4 stages).
/// Reverses `(b0:1, d1:2, d2:2, d3:2, d4:2)` -> `(d4:2, d3:2, d2:2, d1:2, b0:1)`.
const fn digitrev_512() -> [u16; 512] {
    let mut table = [0u16; 512];
    let mut i = 0usize;
    while i < 512 {
        let d4 = i & 3;
        let d3 = (i >> 2) & 3;
        let d2 = (i >> 4) & 3;
        let d1 = (i >> 6) & 3;
        let b0 = (i >> 8) & 1;
        table[i] = ((d4 << 7) | (d3 << 5) | (d2 << 3) | (d1 << 1) | b0) as u16;
        i += 1;
    }
    table
}

/// Digit-reversal table for `64 = 4^3` (3 Radix-4 stages).
/// Reverses `(d0:2, d1:2, d2:2)` -> `(d2:2, d1:2, d0:2)`.
const fn digitrev_64() -> [u16; 64] {
    let mut table = [0u16; 64];
    let mut i = 0usize;
    while i < 64 {
        let d2 = i & 3;
        let d1 = (i >> 2) & 3;
        let d0 = (i >> 4) & 3;
        table[i] = ((d2 << 4) | (d1 << 2) | d0) as u16;
        i += 1;
    }
    table
}

const BITREV_512: [u16; 512] = digitrev_512();
const BITREV_64: [u16; 64] = digitrev_64();

/// Contiguous, branch-free SoA twiddles for a Radix-4 stage with quarter-size `Q`.
struct StageTwiddles<const Q: usize> {
    c1: [f32; Q],
    s1: [f32; Q],
    c2: [f32; Q],
    s2: [f32; Q],
    c3: [f32; Q],
    s3: [f32; Q],
}

const fn twiddle_const(table: &[[f32; 2]], half_n: usize, k: usize) -> (f32, f32) {
    if k < half_n {
        let p = table[k];
        (p[0], p[1])
    } else {
        let p = table[k - half_n];
        (-p[0], -p[1])
    }
}

const fn build_stage_twiddles<const N: usize, const Q: usize>(
    table: &[[f32; 2]],
) -> StageTwiddles<Q> {
    let stride = N / (4 * Q);
    let half_n = N / 2;
    let mut c1 = [0.0f32; Q];
    let mut s1 = [0.0f32; Q];
    let mut c2 = [0.0f32; Q];
    let mut s2 = [0.0f32; Q];
    let mut c3 = [0.0f32; Q];
    let mut s3 = [0.0f32; Q];
    let mut k = 0;
    while k < Q {
        let idx = k * stride;
        let (a, b) = twiddle_const(table, half_n, idx);
        c1[k] = a;
        s1[k] = b;
        let (a, b) = twiddle_const(table, half_n, idx * 2);
        c2[k] = a;
        s2[k] = b;
        let (a, b) = twiddle_const(table, half_n, idx * 3);
        c3[k] = a;
        s3[k] = b;
        k += 1;
    }
    StageTwiddles {
        c1,
        s1,
        c2,
        s2,
        c3,
        s3,
    }
}

static TW512_Q2: StageTwiddles<2> = build_stage_twiddles::<512, 2>(&tables::SQ_TWIDDLES_1024_F32);
static TW512_Q8: StageTwiddles<8> = build_stage_twiddles::<512, 8>(&tables::SQ_TWIDDLES_1024_F32);
static TW512_Q32: StageTwiddles<32> =
    build_stage_twiddles::<512, 32>(&tables::SQ_TWIDDLES_1024_F32);
static TW512_Q128: StageTwiddles<128> =
    build_stage_twiddles::<512, 128>(&tables::SQ_TWIDDLES_1024_F32);

static TW64_Q4: StageTwiddles<4> = build_stage_twiddles::<64, 4>(&tables::SQ_TWIDDLES_128_F32);
static TW64_Q16: StageTwiddles<16> = build_stage_twiddles::<64, 16>(&tables::SQ_TWIDDLES_128_F32);

/// One branch-free, contiguous SoA Radix-4 DIT stage over `(re, im)` of length `N`.
/// Designed for LLVM 4-wide NEON/SSE auto-vectorization over `0..Q`.
#[inline(always)]
fn radix4_stage<const N: usize, const Q: usize>(
    re: &mut [f32; N],
    im: &mut [f32; N],
    tw: &StageTwiddles<Q>,
) {
    let size = Q * 4;
    let mut base = 0;
    while base < N {
        let (re0, rest_r) = re[base..base + size].split_at_mut(Q);
        let (re1, rest_r) = rest_r.split_at_mut(Q);
        let (re2, re3) = rest_r.split_at_mut(Q);

        let (im0, rest_i) = im[base..base + size].split_at_mut(Q);
        let (im1, rest_i) = rest_i.split_at_mut(Q);
        let (im2, im3) = rest_i.split_at_mut(Q);

        for k in 0..Q {
            let r0 = re0[k];
            let j0 = im0[k];

            let x1r = re1[k];
            let x1i = im1[k];
            let c1 = tw.c1[k];
            let s1 = tw.s1[k];
            let r1 = x1r * c1 - x1i * s1;
            let j1 = x1r * s1 + x1i * c1;

            let x2r = re2[k];
            let x2i = im2[k];
            let c2 = tw.c2[k];
            let s2 = tw.s2[k];
            let r2 = x2r * c2 - x2i * s2;
            let j2 = x2r * s2 + x2i * c2;

            let x3r = re3[k];
            let x3i = im3[k];
            let c3 = tw.c3[k];
            let s3 = tw.s3[k];
            let r3 = x3r * c3 - x3i * s3;
            let j3 = x3r * s3 + x3i * c3;

            let a_r = r0 + r2;
            let a_i = j0 + j2;
            let b_r = r0 - r2;
            let b_i = j0 - j2;
            let c_r = r1 + r3;
            let c_i = j1 + j3;
            let d_r = r1 - r3;
            let d_i = j1 - j3;

            re0[k] = a_r + c_r;
            im0[k] = a_i + c_i;
            re1[k] = b_r + d_i;
            im1[k] = b_i - d_r;
            re2[k] = a_r - c_r;
            im2[k] = a_i - c_i;
            re3[k] = b_r - d_i;
            im3[k] = b_i + d_r;
        }
        base += size;
    }
}

/// 512-point forward FFT: 1 Radix-2 stage (trivial) + 4 Radix-4 stages.
#[inline]
fn fft512(re: &mut [f32; 512], im: &mut [f32; 512]) {
    // Stage 0: Radix-2, size=2, all twiddles = 1
    let mut i = 0;
    while i < 512 {
        let a_r = re[i];
        let a_i = im[i];
        let b_r = re[i + 1];
        let b_i = im[i + 1];
        re[i] = a_r + b_r;
        im[i] = a_i + b_i;
        re[i + 1] = a_r - b_r;
        im[i + 1] = a_i - b_i;
        i += 2;
    }
    radix4_stage::<512, 2>(re, im, &TW512_Q2);
    radix4_stage::<512, 8>(re, im, &TW512_Q8);
    radix4_stage::<512, 32>(re, im, &TW512_Q32);
    radix4_stage::<512, 128>(re, im, &TW512_Q128);
}

/// 64-point forward FFT: 3 Radix-4 stages (stage 0 has all twiddles = 1).
#[inline]
fn fft64(re: &mut [f32; 64], im: &mut [f32; 64]) {
    // Stage 0: Radix-4, q=1, size=4, all twiddles = 1
    let mut i = 0;
    while i < 64 {
        let r0 = re[i];
        let j0 = im[i];
        let r1 = re[i + 1];
        let j1 = im[i + 1];
        let r2 = re[i + 2];
        let j2 = im[i + 2];
        let r3 = re[i + 3];
        let j3 = im[i + 3];

        let a_r = r0 + r2;
        let a_i = j0 + j2;
        let b_r = r0 - r2;
        let b_i = j0 - j2;
        let c_r = r1 + r3;
        let c_i = j1 + j3;
        let d_r = r1 - r3;
        let d_i = j1 - j3;

        re[i] = a_r + c_r;
        im[i] = a_i + c_i;
        re[i + 1] = b_r + d_i;
        im[i + 1] = b_i - d_r;
        re[i + 2] = a_r - c_r;
        im[i + 2] = a_i - c_i;
        re[i + 3] = b_r - d_i;
        im[i + 3] = b_i + d_r;
        i += 4;
    }
    radix4_stage::<64, 4>(re, im, &TW64_Q4);
    radix4_stage::<64, 16>(re, im, &TW64_Q16);
}

/// Compute 1024-point DCT-IV core of the long IMDCT into `dct`.
#[inline]
fn imdct1024_dct(spectrum: &[f32; 1024], dct: &mut [f32; 1024]) {
    let mut re = [0.0f32; 512];
    let mut im = [0.0f32; 512];
    let pre = &tables::SQ_PRE_MOD_1024_F32;
    for k in 0..512 {
        let [sin, cos] = pre[k];
        let a = spectrum[2 * k];
        let b = spectrum[1023 - 2 * k];
        let dst = usize::from(BITREV_512[k]);
        re[dst] = a * cos + b * sin;
        im[dst] = b * cos - a * sin;
    }
    fft512(&mut re, &mut im);
    let post = &tables::SQ_POST_MOD_1024_F32;
    for k in 0..512 {
        let [sin, cos] = post[k];
        let zr = re[k];
        let zi = im[k];
        dct[2 * k] = zr * cos + zi * sin;
        dct[1023 - 2 * k] = zr * sin - zi * cos;
    }
}

/// Compute 128-point DCT-IV core of one short IMDCT into `dct`.
#[inline]
fn imdct128_dct(spectrum: &[f32], dct: &mut [f32; 128]) {
    let mut re = [0.0f32; 64];
    let mut im = [0.0f32; 64];
    let pre = &tables::SQ_PRE_MOD_128_F32;
    for k in 0..64 {
        let [sin, cos] = pre[k];
        let a = spectrum[2 * k];
        let b = spectrum[127 - 2 * k];
        let dst = usize::from(BITREV_64[k]);
        re[dst] = a * cos + b * sin;
        im[dst] = b * cos - a * sin;
    }
    fft64(&mut re, &mut im);
    let post = &tables::SQ_POST_MOD_128_F32;
    for k in 0..64 {
        let [sin, cos] = post[k];
        let zr = re[k];
        let zi = im[k];
        dct[2 * k] = zr * cos + zi * sin;
        dct[127 - 2 * k] = zr * sin - zi * cos;
    }
}

/// Synthesize one channel directly into windowed `first_half` (samples 0..1024)
/// and `second_half` (samples 1024..2048), independent of previous overlap.
/// Suitable for packet-level parallel workers.
#[inline]
pub(crate) fn synthesize_windowed(
    spectrum: &[f32; 1024],
    block: u8,
    first_half: &mut [f32; 1024],
    second_half: &mut [f32; 1024],
) {
    if block == 2 {
        let mut time = [0.0f32; 2048];
        let win = &tables::SQ_WINDOW_128_F32;
        let mut dct = [0.0f32; 128];
        for w in 0..8 {
            imdct128_dct(&spectrum[w * 128..(w + 1) * 128], &mut dct);
            let base = 448 + w * 128;
            for i in 0..64 {
                time[base + i] += dct[64 + i] * win[i];
            }
            for i in 0..128 {
                time[base + 64 + i] -= dct[127 - i] * win[64 + i];
            }
            for i in 0..64 {
                time[base + 192 + i] -= dct[i] * win[192 + i];
            }
        }
        first_half.copy_from_slice(&time[..1024]);
        second_half.copy_from_slice(&time[1024..]);
        return;
    }

    let mut dct = [0.0f32; 1024];
    imdct1024_dct(spectrum, &mut dct);
    let win_long = &tables::SQ_WINDOW_1024_F32;
    let win_short = &tables::SQ_WINDOW_128_F32;

    // First half (0..1024)
    if block == 3 {
        // LONG_STOP: 0..448 zero, 448..576 short rising, 576..1024 unity.
        first_half[..448].fill(0.0);
        for i in 448..512 {
            first_half[i] = dct[512 + i] * win_short[i - 448];
        }
        for i in 512..576 {
            first_half[i] = -dct[1535 - i] * win_short[i - 448];
        }
        for i in 576..1024 {
            first_half[i] = -dct[1535 - i];
        }
    } else {
        // ONLY_LONG (0) or LONG_START (1): 0..1024 long rising.
        for i in 0..512 {
            first_half[i] = dct[512 + i] * win_long[i];
        }
        for i in 0..512 {
            first_half[512 + i] = -dct[1023 - i] * win_long[512 + i];
        }
    }

    // Second half (1024..2048 -> index j = 0..1024)
    if block == 1 {
        // LONG_START: 0..448 unity, 448..576 short falling, 576..1024 zero.
        for j in 0..448 {
            second_half[j] = -dct[511 - j];
        }
        for j in 448..512 {
            second_half[j] = -dct[511 - j] * win_short[128 + j - 448];
        }
        for j in 512..576 {
            second_half[j] = -dct[j - 512] * win_short[128 + j - 448];
        }
        second_half[576..1024].fill(0.0);
    } else {
        // ONLY_LONG (0) or LONG_STOP (3): 1024..2048 long falling.
        for j in 0..512 {
            second_half[j] = -dct[511 - j] * win_long[1024 + j];
        }
        for j in 0..512 {
            second_half[512 + j] = -dct[j] * win_long[1536 + j];
        }
    }
}

/// Fused single-thread synthesis: IMDCT + windowing + overlap-add directly into
/// `out_ch` and updating `overlap` in place.
#[inline]
pub(crate) fn synthesize_overlap_add(
    spectrum: &[f32; 1024],
    block: u8,
    overlap: &mut [f32; 1024],
    out_ch: &mut [f32; 1024],
) {
    if block == 2 {
        let mut time = [0.0f32; 2048];
        let win = &tables::SQ_WINDOW_128_F32;
        let mut dct = [0.0f32; 128];
        for w in 0..8 {
            imdct128_dct(&spectrum[w * 128..(w + 1) * 128], &mut dct);
            let base = 448 + w * 128;
            for i in 0..64 {
                time[base + i] += dct[64 + i] * win[i];
            }
            for i in 0..128 {
                time[base + 64 + i] -= dct[127 - i] * win[64 + i];
            }
            for i in 0..64 {
                time[base + 192 + i] -= dct[i] * win[192 + i];
            }
        }
        for i in 0..1024 {
            out_ch[i] = time[i] + overlap[i];
        }
        overlap.copy_from_slice(&time[1024..]);
        return;
    }

    let mut dct = [0.0f32; 1024];
    imdct1024_dct(spectrum, &mut dct);
    let win_long = &tables::SQ_WINDOW_1024_F32;
    let win_short = &tables::SQ_WINDOW_128_F32;

    if block == 3 {
        out_ch[..448].copy_from_slice(&overlap[..448]);
        for i in 448..512 {
            out_ch[i] = overlap[i] + dct[512 + i] * win_short[i - 448];
        }
        for i in 512..576 {
            out_ch[i] = overlap[i] - dct[1535 - i] * win_short[i - 448];
        }
        for i in 576..1024 {
            out_ch[i] = overlap[i] - dct[1535 - i];
        }
    } else {
        for i in 0..512 {
            out_ch[i] = overlap[i] + dct[512 + i] * win_long[i];
        }
        for i in 0..512 {
            out_ch[512 + i] = overlap[512 + i] - dct[1023 - i] * win_long[512 + i];
        }
    }

    if block == 1 {
        for j in 0..448 {
            overlap[j] = -dct[511 - j];
        }
        for j in 448..512 {
            overlap[j] = -dct[511 - j] * win_short[128 + j - 448];
        }
        for j in 512..576 {
            overlap[j] = -dct[j - 512] * win_short[128 + j - 448];
        }
        overlap[576..1024].fill(0.0);
    } else {
        for j in 0..512 {
            overlap[j] = -dct[511 - j] * win_long[1024 + j];
        }
        for j in 0..512 {
            overlap[512 + j] = -dct[j] * win_long[1536 + j];
        }
    }
}

/// Interleave `channels` planar 1024-sample buffers into `out` using a
/// cache-friendly block order (avoids stride-24 cache-set thrashing).
#[inline]
pub(crate) fn interleave_planar(planar: &[[f32; 1024]], out: &mut [f32]) {
    let canonical = |v: f32| if v == 0.0 { 0.0 } else { v };
    let ch = planar.len();
    match ch {
        1 => {
            for (dst, &src) in out.iter_mut().zip(&planar[0]) {
                *dst = canonical(src);
            }
        }
        2 => {
            let l = &planar[0];
            let r = &planar[1];
            for (i, dst) in out[..2048].as_chunks_mut::<2>().0.iter_mut().enumerate() {
                dst[0] = canonical(l[i]);
                dst[1] = canonical(r[i]);
            }
        }
        _ => {
            const BLOCK: usize = 64;
            let mut f = 0;
            while f < 1024 {
                for (c, src) in planar.iter().enumerate() {
                    let s = &src[f..f + BLOCK];
                    for k in 0..BLOCK {
                        out[(f + k) * ch + c] = canonical(s[k]);
                    }
                }
                f += BLOCK;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_imdct_block(spectrum: &[f32; 1024], block: u8) -> ([f32; 1024], [f32; 1024]) {
        // Compute reference in f64 matching synthesis/mod.rs
        fn fft_ref(data: &mut [(f64, f64)]) {
            let n = data.len();
            let twiddles = crate::numeric::tables().transform(2 * n).twiddles;
            let mut j = 0;
            for i in 1..n {
                let mut bit = n >> 1;
                while j & bit != 0 {
                    j ^= bit;
                    bit >>= 1;
                }
                j ^= bit;
                if i < j {
                    data.swap(i, j);
                }
            }
            let mut size = 2;
            while size <= n {
                for chunk in data.chunks_exact_mut(size) {
                    for k in 0..size / 2 {
                        let [cos, sin] = twiddles[k * n / size];
                        let (ar, ai) = chunk[k];
                        let (br, bi) = chunk[k + size / 2];
                        let re = br * cos - bi * sin;
                        let im = br * sin + bi * cos;
                        chunk[k] = (ar + re, ai + im);
                        chunk[k + size / 2] = (ar - re, ai - im);
                    }
                }
                size *= 2;
            }
        }
        fn imdct_ref(input: &[f32]) -> alloc::vec::Vec<f64> {
            let n = input.len();
            let t = crate::numeric::tables().transform(n);
            let norm = 1.0 / (n as f64 * 32768.0);
            let mut data = alloc::vec![(0.0, 0.0); n / 2];
            for (k, z) in data.iter_mut().enumerate() {
                let [sin, cos] = t.modulation[k];
                let a = f64::from(input[2 * k]) * norm;
                let b = f64::from(input[n - 1 - 2 * k]) * norm;
                *z = (a * cos + b * sin, b * cos - a * sin);
            }
            fft_ref(&mut data);
            let mut dct = alloc::vec![0.0; n];
            for (k, &(zr, zi)) in data.iter().enumerate() {
                let [sin, cos] = t.modulation[k];
                dct[2 * k] = zr * cos + zi * sin;
                dct[n - 1 - 2 * k] = zr * sin - zi * cos;
            }
            (0..2 * n)
                .map(|i| {
                    let m = i + n / 2;
                    if m < n {
                        dct[m]
                    } else if m < 2 * n {
                        -dct[2 * n - 1 - m]
                    } else {
                        -dct[m - 2 * n]
                    }
                })
                .collect()
        }

        let mut time = [0.0f64; 2048];
        let w128 = crate::numeric::tables().transform(128).window;
        let w1024 = crate::numeric::tables().transform(1024).window;
        if block == 2 {
            for w in 0..8 {
                let samples = imdct_ref(&spectrum[w * 128..(w + 1) * 128]);
                for (i, &s) in samples.iter().enumerate() {
                    time[448 + w * 128 + i] += s * w128[i];
                }
            }
        } else {
            let samples = imdct_ref(spectrum);
            for i in 0..2048 {
                let g = match block {
                    1 if i >= 1024 => {
                        if i < 1472 {
                            1.0
                        } else if i < 1600 {
                            w128[128 + i - 1472]
                        } else {
                            0.0
                        }
                    }
                    3 if i < 1024 => {
                        if i < 448 {
                            0.0
                        } else if i < 576 {
                            w128[i - 448]
                        } else {
                            1.0
                        }
                    }
                    _ => w1024[i],
                };
                time[i] = samples[i] * g;
            }
        }
        let mut a = [0.0f32; 1024];
        let mut b = [0.0f32; 1024];
        for i in 0..1024 {
            a[i] = time[i] as f32;
            b[i] = time[1024 + i] as f32;
        }
        (a, b)
    }

    #[test]
    fn fast_imdct_matches_reference_across_all_block_types() {
        let mut spectrum = [0.0f32; 1024];
        let mut state = 0x1234_5678_9abc_def0u64;
        for v in &mut spectrum {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *v = ((state as i64) as f64 / (i64::MAX as f64) * 5000.0) as f32;
        }
        for block in 0..=3u8 {
            let (ref_a, ref_b) = reference_imdct_block(&spectrum, block);
            let mut fast_a = [0.0f32; 1024];
            let mut fast_b = [0.0f32; 1024];
            synthesize_windowed(&spectrum, block, &mut fast_a, &mut fast_b);

            let mut max_err = 0.0f32;
            for i in 0..1024 {
                max_err = max_err.max((ref_a[i] - fast_a[i]).abs());
                max_err = max_err.max((ref_b[i] - fast_b[i]).abs());
            }
            assert!(
                max_err < 1e-5,
                "block={block} max_err={max_err} exceeded tolerance"
            );

            // Also verify fused overlap-add matches windowed + overlap
            let mut overlap = [0.25f32; 1024];
            let mut out = [0.0f32; 1024];
            synthesize_overlap_add(&spectrum, block, &mut overlap, &mut out);
            let mut ola_err = 0.0f32;
            for i in 0..1024 {
                ola_err = ola_err.max(((ref_a[i] + 0.25) - out[i]).abs());
                ola_err = ola_err.max((ref_b[i] - overlap[i]).abs());
            }
            assert!(ola_err < 1e-5, "block={block} ola_err={ola_err}");
        }
    }
}
