//! Vectors are stored as 768 × IEEE-754 float16 (1.5 KB each), kept packed in memory, and scored directly against
//! float32 queries using fused SIMD (AArch64 NEON `fcvtl`+`vfma`, x86_64 AVX+F16C[+FMA], or portable scalar).

pub const DIMENSION: usize = 768;

/// IEEE-754 binary32 to binary16 (round-to-nearest-even).
#[inline]
pub fn f32_to_f16(value: f32) -> u16 {
    let bits = value.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xFF) as i32;
    let frac = bits & 0x007F_FFFF;
    if exp == 255 {
        return if frac == 0 { sign | 0x7C00 } else { sign | 0x7E00 | ((frac >> 13) as u16) };
    }
    let unbiased = exp - 127;
    if unbiased > 15 {
        return sign | 0x7C00;
    }
    if unbiased >= -14 {
        let h_exp = ((unbiased + 15) as u32) << 10;
        let lsb = (frac >> 13) & 1;
        let rounded = (frac >> 13) + u32::from((frac & 0x1000) != 0 && ((frac & 0x0FFF) != 0 || lsb != 0));
        return sign | ((h_exp + rounded) as u16);
    }
    if unbiased >= -25 {
        let total = (13 + (-14 - unbiased)) as u32;
        let sig = frac | 0x0080_0000;
        let q = sig >> total;
        let rem = sig & ((1u32 << total) - 1);
        let half = 1u32 << (total - 1);
        let rounded = q + u32::from(rem > half || (rem == half && (q & 1) != 0));
        return sign | (rounded as u16);
    }
    sign
}

/// IEEE-754 binary16 to binary32.
#[inline]
pub fn f16_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits & 0x8000) << 16;
    let exp = u32::from((bits >> 10) & 0x1F);
    let frac = u32::from(bits & 0x03FF);
    if exp == 0 {
        if frac == 0 {
            return f32::from_bits(sign);
        }
        let shift = frac.leading_zeros() - 21;
        let e = 113 - shift;
        let m = (frac << shift) & 0x03FF;
        return f32::from_bits(sign | (e << 23) | (m << 13));
    }
    if exp == 31 {
        return if frac == 0 {
            f32::from_bits(sign | 0x7F80_0000)
        } else {
            f32::from_bits(sign | 0x7FC0_0000 | (frac << 13))
        };
    }
    f32::from_bits(sign | ((exp + 112) << 23) | (frac << 13))
}

/// A vector as stored: float16, little-endian.
pub fn half(vector: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vector.len() * 2);
    for &value in vector {
        out.extend_from_slice(&f32_to_f16(value).to_le_bytes());
    }
    out
}

/// A stored vector (`half`'s bytes) as float32 again.
pub fn from_half(bytes: &[u8]) -> Vec<f32> {
    bytes.as_chunks::<2>().0.iter().map(|pair| f16_to_f32(u16::from_le_bytes(*pair))).collect()
}

/// Appends little-endian float16 values from `bytes` into `dst`.
#[inline]
pub fn extend_halves_le(dst: &mut Vec<u16>, bytes: &[u8]) {
    let count = bytes.len() / 2;
    if count == 0 {
        return;
    }
    #[cfg(target_endian = "little")]
    {
        dst.reserve(count);
        let len = dst.len();
        // SAFETY: `count * 2 <= bytes.len()`, `dst` has spare capacity for `count` `u16` elements,
        // `u16` allows any bit pattern, and little-endian byte order matches `u16::from_le_bytes`.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst.as_mut_ptr().add(len).cast::<u8>(), count * 2);
            dst.set_len(len + count);
        }
    }
    #[cfg(not(target_endian = "little"))]
    {
        dst.extend(bytes.as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes(*pair)));
    }
}

#[cfg(target_arch = "aarch64")]
fn score_rows_aarch64(halves: &[u16], query: &[f32; DIMENSION], scores: &mut [core::mem::MaybeUninit<f32>]) {
    use core::arch::{aarch64::*, asm};
    // SAFETY: AdvSIMD (fcvtl/fcvtl2/vfmaq_f32) is baseline on all AArch64 targets.
    unsafe {
        let q = query.as_ptr();
        let rows = halves.as_chunks::<DIMENSION>().0;
        let count = rows.len().min(scores.len());
        let mut r = 0;
        // Tile 4 rows at a time so each query vector load is reused across 4 rows while keeping 8
        // independent FMA accumulator chains in registers (18 of 32 NEON registers, zero spills).
        while r + 4 <= count {
            let p0 = rows[r].as_ptr();
            let p1 = rows[r + 1].as_ptr();
            let p2 = rows[r + 2].as_ptr();
            let p3 = rows[r + 3].as_ptr();
            let (mut a0, mut b0) = (vdupq_n_f32(0.0), vdupq_n_f32(0.0));
            let (mut a1, mut b1) = (vdupq_n_f32(0.0), vdupq_n_f32(0.0));
            let (mut a2, mut b2) = (vdupq_n_f32(0.0), vdupq_n_f32(0.0));
            let (mut a3, mut b3) = (vdupq_n_f32(0.0), vdupq_n_f32(0.0));
            let mut i = 0;
            while i < DIMENSION {
                let q0 = vld1q_f32(q.add(i));
                let q1 = vld1q_f32(q.add(i + 4));
                let q2 = vld1q_f32(q.add(i + 8));
                let q3 = vld1q_f32(q.add(i + 12));

                macro_rules! step_row {
                    ($p:expr, $a:expr, $b:expr) => {{
                        let h0 = vld1q_u16($p.add(i));
                        let h1 = vld1q_u16($p.add(i + 8));
                        let (f0, f1, f2, f3): (float32x4_t, float32x4_t, float32x4_t, float32x4_t);
                        asm!(
                            "fcvtl {f0:v}.4s, {h0:v}.4h",
                            "fcvtl2 {f1:v}.4s, {h0:v}.8h",
                            "fcvtl {f2:v}.4s, {h1:v}.4h",
                            "fcvtl2 {f3:v}.4s, {h1:v}.8h",
                            h0 = in(vreg) h0,
                            h1 = in(vreg) h1,
                            f0 = out(vreg) f0,
                            f1 = out(vreg) f1,
                            f2 = out(vreg) f2,
                            f3 = out(vreg) f3,
                            options(pure, nomem, nostack, preserves_flags),
                        );
                        $a = vfmaq_f32($a, f0, q0);
                        $b = vfmaq_f32($b, f1, q1);
                        $a = vfmaq_f32($a, f2, q2);
                        $b = vfmaq_f32($b, f3, q3);
                    }};
                }

                step_row!(p0, a0, b0);
                step_row!(p1, a1, b1);
                step_row!(p2, a2, b2);
                step_row!(p3, a3, b3);
                i += 16;
            }
            scores[r].write(vaddvq_f32(vaddq_f32(a0, b0)));
            scores[r + 1].write(vaddvq_f32(vaddq_f32(a1, b1)));
            scores[r + 2].write(vaddvq_f32(vaddq_f32(a2, b2)));
            scores[r + 3].write(vaddvq_f32(vaddq_f32(a3, b3)));
            r += 4;
        }
        while r < count {
            let p = rows[r].as_ptr();
            let mut acc0 = vdupq_n_f32(0.0);
            let mut acc1 = vdupq_n_f32(0.0);
            let mut acc2 = vdupq_n_f32(0.0);
            let mut acc3 = vdupq_n_f32(0.0);
            let mut i = 0;
            while i < DIMENSION {
                let h0 = vld1q_u16(p.add(i));
                let h1 = vld1q_u16(p.add(i + 8));
                let (f0, f1, f2, f3): (float32x4_t, float32x4_t, float32x4_t, float32x4_t);
                asm!(
                    "fcvtl {f0:v}.4s, {h0:v}.4h",
                    "fcvtl2 {f1:v}.4s, {h0:v}.8h",
                    "fcvtl {f2:v}.4s, {h1:v}.4h",
                    "fcvtl2 {f3:v}.4s, {h1:v}.8h",
                    h0 = in(vreg) h0,
                    h1 = in(vreg) h1,
                    f0 = out(vreg) f0,
                    f1 = out(vreg) f1,
                    f2 = out(vreg) f2,
                    f3 = out(vreg) f3,
                    options(pure, nomem, nostack, preserves_flags),
                );
                acc0 = vfmaq_f32(acc0, f0, vld1q_f32(q.add(i)));
                acc1 = vfmaq_f32(acc1, f1, vld1q_f32(q.add(i + 4)));
                acc2 = vfmaq_f32(acc2, f2, vld1q_f32(q.add(i + 8)));
                acc3 = vfmaq_f32(acc3, f3, vld1q_f32(q.add(i + 12)));
                i += 16;
            }
            let sum = vaddq_f32(vaddq_f32(acc0, acc1), vaddq_f32(acc2, acc3));
            scores[r].write(vaddvq_f32(sum));
            r += 1;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx,f16c,fma")]
unsafe fn score_rows_x86_fma(halves: &[u16], query: &[f32; DIMENSION], scores: &mut [core::mem::MaybeUninit<f32>]) {
    use core::arch::x86_64::*;
    let hsum = |v: __m256| -> f32 {
        let hi = _mm256_extractf128_ps::<1>(v);
        let lo = _mm256_castps256_ps128(v);
        let s4 = _mm_add_ps(lo, hi);
        let s2 = _mm_add_ps(s4, _mm_movehl_ps(s4, s4));
        let s1 = _mm_add_ss(s2, _mm_shuffle_ps::<1>(s2, s2));
        _mm_cvtss_f32(s1)
    };
    let q = query.as_ptr();
    let rows = halves.as_chunks::<DIMENSION>().0;
    let count = rows.len().min(scores.len());
    let mut r = 0;
    // Tile 4 rows × 2 accumulators (8 YMM) + 2 query + 2 temp = 12 of 16 YMM registers.
    while r + 4 <= count {
        let p0 = rows[r].as_ptr();
        let p1 = rows[r + 1].as_ptr();
        let p2 = rows[r + 2].as_ptr();
        let p3 = rows[r + 3].as_ptr();
        let (mut a0, mut b0) = (_mm256_setzero_ps(), _mm256_setzero_ps());
        let (mut a1, mut b1) = (_mm256_setzero_ps(), _mm256_setzero_ps());
        let (mut a2, mut b2) = (_mm256_setzero_ps(), _mm256_setzero_ps());
        let (mut a3, mut b3) = (_mm256_setzero_ps(), _mm256_setzero_ps());
        let mut i = 0;
        while i < DIMENSION {
            let q0 = _mm256_loadu_ps(q.add(i));
            let q1 = _mm256_loadu_ps(q.add(i + 8));
            a0 = _mm256_fmadd_ps(_mm256_cvtph_ps(_mm_loadu_si128(p0.add(i).cast())), q0, a0);
            b0 = _mm256_fmadd_ps(_mm256_cvtph_ps(_mm_loadu_si128(p0.add(i + 8).cast())), q1, b0);
            a1 = _mm256_fmadd_ps(_mm256_cvtph_ps(_mm_loadu_si128(p1.add(i).cast())), q0, a1);
            b1 = _mm256_fmadd_ps(_mm256_cvtph_ps(_mm_loadu_si128(p1.add(i + 8).cast())), q1, b1);
            a2 = _mm256_fmadd_ps(_mm256_cvtph_ps(_mm_loadu_si128(p2.add(i).cast())), q0, a2);
            b2 = _mm256_fmadd_ps(_mm256_cvtph_ps(_mm_loadu_si128(p2.add(i + 8).cast())), q1, b2);
            a3 = _mm256_fmadd_ps(_mm256_cvtph_ps(_mm_loadu_si128(p3.add(i).cast())), q0, a3);
            b3 = _mm256_fmadd_ps(_mm256_cvtph_ps(_mm_loadu_si128(p3.add(i + 8).cast())), q1, b3);
            i += 16;
        }
        scores[r].write(hsum(_mm256_add_ps(a0, b0)));
        scores[r + 1].write(hsum(_mm256_add_ps(a1, b1)));
        scores[r + 2].write(hsum(_mm256_add_ps(a2, b2)));
        scores[r + 3].write(hsum(_mm256_add_ps(a3, b3)));
        r += 4;
    }
    while r < count {
        let p = rows[r].as_ptr();
        let mut acc0 = _mm256_setzero_ps();
        let mut acc1 = _mm256_setzero_ps();
        let mut acc2 = _mm256_setzero_ps();
        let mut acc3 = _mm256_setzero_ps();
        let mut i = 0;
        while i < DIMENSION {
            let f0 = _mm256_cvtph_ps(_mm_loadu_si128(p.add(i).cast()));
            let f1 = _mm256_cvtph_ps(_mm_loadu_si128(p.add(i + 8).cast()));
            let f2 = _mm256_cvtph_ps(_mm_loadu_si128(p.add(i + 16).cast()));
            let f3 = _mm256_cvtph_ps(_mm_loadu_si128(p.add(i + 24).cast()));
            acc0 = _mm256_fmadd_ps(f0, _mm256_loadu_ps(q.add(i)), acc0);
            acc1 = _mm256_fmadd_ps(f1, _mm256_loadu_ps(q.add(i + 8)), acc1);
            acc2 = _mm256_fmadd_ps(f2, _mm256_loadu_ps(q.add(i + 16)), acc2);
            acc3 = _mm256_fmadd_ps(f3, _mm256_loadu_ps(q.add(i + 24)), acc3);
            i += 32;
        }
        scores[r].write(hsum(_mm256_add_ps(_mm256_add_ps(acc0, acc1), _mm256_add_ps(acc2, acc3))));
        r += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx,f16c")]
unsafe fn score_rows_x86_f16c(halves: &[u16], query: &[f32; DIMENSION], scores: &mut [core::mem::MaybeUninit<f32>]) {
    use core::arch::x86_64::*;
    let hsum = |v: __m256| -> f32 {
        let hi = _mm256_extractf128_ps::<1>(v);
        let lo = _mm256_castps256_ps128(v);
        let s4 = _mm_add_ps(lo, hi);
        let s2 = _mm_add_ps(s4, _mm_movehl_ps(s4, s4));
        let s1 = _mm_add_ss(s2, _mm_shuffle_ps::<1>(s2, s2));
        _mm_cvtss_f32(s1)
    };
    let q = query.as_ptr();
    let rows = halves.as_chunks::<DIMENSION>().0;
    let count = rows.len().min(scores.len());
    let mut r = 0;
    while r + 4 <= count {
        let p0 = rows[r].as_ptr();
        let p1 = rows[r + 1].as_ptr();
        let p2 = rows[r + 2].as_ptr();
        let p3 = rows[r + 3].as_ptr();
        let (mut a0, mut b0) = (_mm256_setzero_ps(), _mm256_setzero_ps());
        let (mut a1, mut b1) = (_mm256_setzero_ps(), _mm256_setzero_ps());
        let (mut a2, mut b2) = (_mm256_setzero_ps(), _mm256_setzero_ps());
        let (mut a3, mut b3) = (_mm256_setzero_ps(), _mm256_setzero_ps());
        let mut i = 0;
        while i < DIMENSION {
            let q0 = _mm256_loadu_ps(q.add(i));
            let q1 = _mm256_loadu_ps(q.add(i + 8));
            a0 = _mm256_add_ps(a0, _mm256_mul_ps(_mm256_cvtph_ps(_mm_loadu_si128(p0.add(i).cast())), q0));
            b0 = _mm256_add_ps(b0, _mm256_mul_ps(_mm256_cvtph_ps(_mm_loadu_si128(p0.add(i + 8).cast())), q1));
            a1 = _mm256_add_ps(a1, _mm256_mul_ps(_mm256_cvtph_ps(_mm_loadu_si128(p1.add(i).cast())), q0));
            b1 = _mm256_add_ps(b1, _mm256_mul_ps(_mm256_cvtph_ps(_mm_loadu_si128(p1.add(i + 8).cast())), q1));
            a2 = _mm256_add_ps(a2, _mm256_mul_ps(_mm256_cvtph_ps(_mm_loadu_si128(p2.add(i).cast())), q0));
            b2 = _mm256_add_ps(b2, _mm256_mul_ps(_mm256_cvtph_ps(_mm_loadu_si128(p2.add(i + 8).cast())), q1));
            a3 = _mm256_add_ps(a3, _mm256_mul_ps(_mm256_cvtph_ps(_mm_loadu_si128(p3.add(i).cast())), q0));
            b3 = _mm256_add_ps(b3, _mm256_mul_ps(_mm256_cvtph_ps(_mm_loadu_si128(p3.add(i + 8).cast())), q1));
            i += 16;
        }
        scores[r].write(hsum(_mm256_add_ps(a0, b0)));
        scores[r + 1].write(hsum(_mm256_add_ps(a1, b1)));
        scores[r + 2].write(hsum(_mm256_add_ps(a2, b2)));
        scores[r + 3].write(hsum(_mm256_add_ps(a3, b3)));
        r += 4;
    }
    while r < count {
        let p = rows[r].as_ptr();
        let mut acc0 = _mm256_setzero_ps();
        let mut acc1 = _mm256_setzero_ps();
        let mut acc2 = _mm256_setzero_ps();
        let mut acc3 = _mm256_setzero_ps();
        let mut i = 0;
        while i < DIMENSION {
            let f0 = _mm256_cvtph_ps(_mm_loadu_si128(p.add(i).cast()));
            let f1 = _mm256_cvtph_ps(_mm_loadu_si128(p.add(i + 8).cast()));
            let f2 = _mm256_cvtph_ps(_mm_loadu_si128(p.add(i + 16).cast()));
            let f3 = _mm256_cvtph_ps(_mm_loadu_si128(p.add(i + 24).cast()));
            acc0 = _mm256_add_ps(acc0, _mm256_mul_ps(f0, _mm256_loadu_ps(q.add(i))));
            acc1 = _mm256_add_ps(acc1, _mm256_mul_ps(f1, _mm256_loadu_ps(q.add(i + 8))));
            acc2 = _mm256_add_ps(acc2, _mm256_mul_ps(f2, _mm256_loadu_ps(q.add(i + 16))));
            acc3 = _mm256_add_ps(acc3, _mm256_mul_ps(f3, _mm256_loadu_ps(q.add(i + 24))));
            i += 32;
        }
        scores[r].write(hsum(_mm256_add_ps(_mm256_add_ps(acc0, acc1), _mm256_add_ps(acc2, acc3))));
        r += 1;
    }
}

#[cfg(not(target_arch = "aarch64"))]
fn score_rows_scalar(halves: &[u16], query: &[f32; DIMENSION], scores: &mut [core::mem::MaybeUninit<f32>]) {
    for (row, score) in halves.as_chunks::<DIMENSION>().0.iter().zip(scores.iter_mut()) {
        let mut sums = [0f32; 8];
        for (a, b) in row.as_chunks::<8>().0.iter().zip(query.as_chunks::<8>().0.iter()) {
            for lane in 0..8 {
                sums[lane] += f16_to_f32(a[lane]) * b[lane];
            }
        }
        score.write(sums.iter().sum());
    }
}

fn score_rows_chunk(halves: &[u16], query: &[f32; DIMENSION], scores: &mut [core::mem::MaybeUninit<f32>]) {
    #[cfg(target_arch = "aarch64")]
    score_rows_aarch64(halves, query, scores);
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx") && std::arch::is_x86_feature_detected!("f16c") {
            if std::arch::is_x86_feature_detected!("fma") {
                // SAFETY: runtime-checked avx, f16c, fma.
                unsafe { score_rows_x86_fma(halves, query, scores) };
            } else {
                // SAFETY: runtime-checked avx, f16c.
                unsafe { score_rows_x86_f16c(halves, query, scores) };
            }
        } else {
            score_rows_scalar(halves, query, scores);
        }
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    score_rows_scalar(halves, query, scores);
}

/// Minimum rows before fanning out across cores: below this a single-thread scan is well under 1 ms.
const PARALLEL_MIN_ROWS: usize = 16_384;
/// Rows per dynamic work-stealing block (~0.75 MB each, aligned to 4-row SIMD tiles).
const PARALLEL_BLOCK_ROWS: usize = 512;

/// The vectors search scores, as stored (float16): half the memory of float32 (70,000 vectors: 108 MB instead of 215).
pub struct VectorStorage {
    pub rows: usize,
    pub halves: Vec<u16>,
}

impl VectorStorage {
    pub const BLOCK_ROWS: usize = 1024;

    pub fn new(rows: usize) -> Self {
        Self { rows, halves: Vec::with_capacity(rows * DIMENSION) }
    }

    /// Cosine similarity of `query` with every row (all are L2-normalized), writing into `scores`.
    pub fn score_into(&self, query: &[f32], scores: &mut Vec<f32>) {
        let rows = self.halves.len() / DIMENSION;
        scores.clear();
        let Ok(query): Result<&[f32; DIMENSION], _> = query.try_into() else {
            scores.resize(rows, 0.0);
            return;
        };
        scores.reserve(rows);
        let out = &mut scores.spare_capacity_mut()[..rows];
        let threads = if rows >= PARALLEL_MIN_ROWS {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
                .min(8)
                .min(rows / (PARALLEL_BLOCK_ROWS * 4))
        } else {
            1
        };
        let halves = &self.halves[..rows * DIMENSION];
        if threads <= 1 {
            score_rows_chunk(halves, query, out);
        } else {
            // Lock-free dynamic work-stealing over small blocks avoids mutex overhead and tail stragglers on
            // heterogeneous P+E cores or busy machines.
            struct OutPtr(*mut core::mem::MaybeUninit<f32>);
            // SAFETY: Each iteration claims a disjoint `[start..start + len)` slice via `AtomicUsize::fetch_add`.
            unsafe impl Sync for OutPtr {}
            impl OutPtr {
                unsafe fn ptr(&self, start: usize) -> *mut core::mem::MaybeUninit<f32> {
                    self.0.add(start)
                }
            }

            let next_row = std::sync::atomic::AtomicUsize::new(0);
            let out_ptr = OutPtr(out.as_mut_ptr());
            std::thread::scope(|scope| {
                let run = || loop {
                    let start = next_row.fetch_add(PARALLEL_BLOCK_ROWS, std::sync::atomic::Ordering::Relaxed);
                    if start >= rows {
                        break;
                    }
                    let len = (rows - start).min(PARALLEL_BLOCK_ROWS);
                    let h_block = &halves[start * DIMENSION..(start + len) * DIMENSION];
                    // SAFETY: `[start..start + len)` is within `out[..rows]` and owned exclusively by this worker.
                    let s_block = unsafe { std::slice::from_raw_parts_mut(out_ptr.ptr(start), len) };
                    score_rows_chunk(h_block, query, s_block);
                };
                for _ in 1..threads {
                    scope.spawn(run);
                }
                run();
            });
        }
        // SAFETY: `score_rows_chunk` wrote every element of `out[..rows]`.
        unsafe { scores.set_len(rows) };
    }

    /// Cosine similarity of `query` with every row (all are L2-normalized), converting fp16 on the fly.
    pub fn score(&self, query: &[f32]) -> Vec<f32> {
        let mut scores = Vec::new();
        self.score_into(query, &mut scores);
        scores
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f16_ieee754_round_trips_all_values_and_rounds_to_nearest_even() {
        for bits in 0u16..=u16::MAX {
            let val = f16_to_f32(bits);
            if val.is_nan() {
                assert!(f16_to_f32(f32_to_f16(val)).is_nan(), "bits={bits:#06x}");
            } else {
                assert_eq!(f32_to_f16(val), bits, "bits={bits:#06x} val={val}");
            }
        }
        // Special rounding edge cases: ties to even, subnormal boundary, overflow.
        assert_eq!(f32_to_f16(1.0 + 2f32.powi(-11)), 0x3C00); // exact tie to even (0)
        assert_eq!(f32_to_f16(1.0 + 3.0 * 2f32.powi(-11)), 0x3C02); // exact tie to even (2)
        assert_eq!(f32_to_f16(2f32.powi(-25)), 0x0000); // exact tie to even (0)
        assert_eq!(f32_to_f16(2f32.powi(-25) * 1.0001), 0x0001); // just above half smallest subnormal
        assert_eq!(f32_to_f16(65536.0), 0x7C00); // overflow -> +inf
        assert_eq!(f32_to_f16(-65536.0), 0xFC00); // overflow -> -inf
    }

    #[test]
    fn halves_round_trip_and_score_across_blocks() {
        let rows = VectorStorage::BLOCK_ROWS + 37;
        let mut storage = VectorStorage::new(rows);
        let mut target = vec![0f32; DIMENSION];
        for row in 0..rows {
            let mut vector = vec![0f32; DIMENSION];
            vector[row % DIMENSION] = 1.0;
            if row == rows - 5 {
                target = vector.clone();
            }
            for pair in half(&vector).as_chunks::<2>().0.iter() {
                storage.halves.push(u16::from_le_bytes(*pair));
            }
        }
        let scores = storage.score(&target);
        assert_eq!(scores.len(), rows);
        assert!((scores[rows - 5] - 1.0).abs() < 0.002);

        // Dense vectors verify every SIMD lane (both low and high halves) against exact scalar f16 dot product.
        let mut dense = VectorStorage::new(4);
        let mut query = vec![0f32; DIMENSION];
        for (i, q) in query.iter_mut().enumerate() {
            *q = ((i as f32 * 0.37).sin()) * 0.1;
        }
        let mut expected = Vec::new();
        for r in 0..4 {
            let row: Vec<f32> = (0..DIMENSION).map(|i| (((i + r * 17) as f32 * 0.19).cos()) * 0.1).collect();
            let mut dot = 0f32;
            for (&a, &b) in row.iter().zip(&query) {
                let h = f32_to_f16(a);
                dense.halves.push(h);
                dot += f16_to_f32(h) * b;
            }
            expected.push(dot);
        }
        let got = dense.score(&query);
        for (a, b) in got.iter().zip(&expected) {
            assert!((a - b).abs() < 1e-4, "simd={a} expected={b}");
        }
    }

    #[test]
    fn extend_halves_and_parallel_tiled_scoring_match_scalar() {
        // Verify extend_halves_le matches byte-by-byte decoding (including odd trailing byte ignored).
        let vec: Vec<f32> = (0..DIMENSION).map(|i| ((i as f32 * 0.23).sin()) * 0.1).collect();
        let mut bytes = half(&vec);
        bytes.push(0xFF); // odd trailing byte
        let mut loaded = Vec::new();
        extend_halves_le(&mut loaded, &bytes);
        let expected_u16: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|p| u16::from_le_bytes(*p)).collect();
        assert_eq!(loaded, expected_u16);

        // Verify 4-row SIMD tiling + remainder counts (1..=7) and parallel multi-block path (> PARALLEL_MIN_ROWS).
        let query: Vec<f32> = (0..DIMENSION).map(|i| ((i as f32 * 0.11).cos()) * 0.05).collect();
        for count in [1usize, 2, 3, 4, 5, 7, PARALLEL_MIN_ROWS + 37] {
            let mut storage = VectorStorage::new(count);
            let mut base = vec![0f32; DIMENSION];
            for (i, v) in base.iter_mut().enumerate() {
                *v = ((i as f32 * 0.17).sin()) * 0.05;
            }
            let base_halves: Vec<u16> = base.iter().map(|&v| f32_to_f16(v)).collect();
            let base_dot: f32 = base_halves.iter().zip(&query).map(|(&h, &q)| f16_to_f32(h) * q).sum();
            for r in 0..count {
                if r == 0 || r == count - 1 || r == count / 2 {
                    let mut special = vec![0f32; DIMENSION];
                    special[r % DIMENSION] = 1.0;
                    extend_halves_le(&mut storage.halves, &half(&special));
                } else {
                    storage.halves.extend_from_slice(&base_halves);
                }
            }
            let mut scores = Vec::new();
            storage.score_into(&query, &mut scores);
            assert_eq!(scores.len(), count);
            for &idx in &[0, count / 2, count - 1] {
                let expected = f16_to_f32(f32_to_f16(1.0)) * query[idx % DIMENSION];
                assert!((scores[idx] - expected).abs() < 1e-4, "count={count} idx={idx}");
            }
            if count > 3 {
                assert!((scores[1] - base_dot).abs() < 1e-4, "count={count}");
            }
        }
    }
}
