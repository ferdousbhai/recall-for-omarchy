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

#[cfg(target_arch = "aarch64")]
fn score_rows_aarch64(halves: &[u16], query: &[f32; DIMENSION], scores: &mut [f32]) {
    use core::arch::{aarch64::*, asm};
    // SAFETY: AdvSIMD (fcvtl/fcvtl2/vfmaq_f32) is baseline on all AArch64 targets.
    unsafe {
        let q = query.as_ptr();
        for (row, score) in halves.as_chunks::<DIMENSION>().0.iter().zip(scores.iter_mut()) {
            let p = row.as_ptr();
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
            *score = vaddvq_f32(sum);
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx,f16c,fma")]
unsafe fn score_rows_x86_fma(halves: &[u16], query: &[f32; DIMENSION], scores: &mut [f32]) {
    use core::arch::x86_64::*;
    let q = query.as_ptr();
    for (row, score) in halves.as_chunks::<DIMENSION>().0.iter().zip(scores.iter_mut()) {
        let p = row.as_ptr();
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
        let sum = _mm256_add_ps(_mm256_add_ps(acc0, acc1), _mm256_add_ps(acc2, acc3));
        let hi = _mm256_extractf128_ps::<1>(sum);
        let lo = _mm256_castps256_ps128(sum);
        let s4 = _mm_add_ps(lo, hi);
        let s2 = _mm_add_ps(s4, _mm_movehl_ps(s4, s4));
        let s1 = _mm_add_ss(s2, _mm_shuffle_ps::<1>(s2, s2));
        *score = _mm_cvtss_f32(s1);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx,f16c")]
unsafe fn score_rows_x86_f16c(halves: &[u16], query: &[f32; DIMENSION], scores: &mut [f32]) {
    use core::arch::x86_64::*;
    let q = query.as_ptr();
    for (row, score) in halves.as_chunks::<DIMENSION>().0.iter().zip(scores.iter_mut()) {
        let p = row.as_ptr();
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
        let sum = _mm256_add_ps(_mm256_add_ps(acc0, acc1), _mm256_add_ps(acc2, acc3));
        let hi = _mm256_extractf128_ps::<1>(sum);
        let lo = _mm256_castps256_ps128(sum);
        let s4 = _mm_add_ps(lo, hi);
        let s2 = _mm_add_ps(s4, _mm_movehl_ps(s4, s4));
        let s1 = _mm_add_ss(s2, _mm_shuffle_ps::<1>(s2, s2));
        *score = _mm_cvtss_f32(s1);
    }
}

#[cfg(not(target_arch = "aarch64"))]
fn score_rows_scalar(halves: &[u16], query: &[f32; DIMENSION], scores: &mut [f32]) {
    for (row, score) in halves.as_chunks::<DIMENSION>().0.iter().zip(scores.iter_mut()) {
        let mut sums = [0f32; 8];
        for (a, b) in row.as_chunks::<8>().0.iter().zip(query.as_chunks::<8>().0.iter()) {
            for lane in 0..8 {
                sums[lane] += f16_to_f32(a[lane]) * b[lane];
            }
        }
        *score = sums.iter().sum();
    }
}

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

    /// Cosine similarity of `query` with every row (all are L2-normalized), converting fp16 on the fly.
    pub fn score(&mut self, query: &[f32]) -> Vec<f32> {
        let rows = self.halves.len() / DIMENSION;
        let Ok(query): Result<&[f32; DIMENSION], _> = query.try_into() else {
            return vec![0f32; rows];
        };
        let mut scores = vec![0f32; rows];
        #[cfg(target_arch = "aarch64")]
        score_rows_aarch64(&self.halves, query, &mut scores);
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("avx") && std::arch::is_x86_feature_detected!("f16c") {
                if std::arch::is_x86_feature_detected!("fma") {
                    // SAFETY: runtime-checked avx, f16c, fma.
                    unsafe { score_rows_x86_fma(&self.halves, query, &mut scores) };
                } else {
                    // SAFETY: runtime-checked avx, f16c.
                    unsafe { score_rows_x86_f16c(&self.halves, query, &mut scores) };
                }
            } else {
                score_rows_scalar(&self.halves, query, &mut scores);
            }
        }
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        score_rows_scalar(&self.halves, query, &mut scores);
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
}
