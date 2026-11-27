//! YUY2 (Y0 U Y1 V per two pixels) to BGRA, one row at a time.
//!
//! The camera delivers 1080p YUY2 at 30 frames a second, and converting it
//! pixel by pixel costs about 4 ms a frame. On x86-64 the rows go through SSE2
//! (part of every x86-64 CPU, so of x86-64-v2), or AVX2 where the CPU has it;
//! other CPUs, and the few pixels left at the end of a row, take the plain
//! path. Every path gives exactly the same bytes.

/// BT.601/709 conversion in 8-bit fixed point: `luma * (Y - bias)` plus the
/// chroma terms, rounded and shifted right by 8.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Coeffs {
    pub luma: i16,
    pub bias: i16,
    pub rv: i16,
    pub gu: i16,
    pub gv: i16,
    pub bu: i16,
}

impl Coeffs {
    pub const fn new(bt709: bool, full_range: bool) -> Self {
        let (luma, bias, rv, gu, gv, bu) = match (bt709, full_range) {
            (false, false) => (298, 16, 409, -100, -208, 516),
            (true, false) => (298, 16, 459, -55, -136, 541),
            (false, true) => (256, 0, 359, -88, -183, 454),
            (true, true) => (256, 0, 403, -48, -120, 475),
        };
        Self {
            luma,
            bias,
            rv,
            gu,
            gv,
            bu,
        }
    }
}

/// How rows are converted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Path {
    Scalar,
    #[cfg(target_arch = "x86_64")]
    Sse2,
    #[cfg(target_arch = "x86_64")]
    Avx2,
}

impl Path {
    /// The fastest path this CPU runs. `EASICAM_YUY2=scalar` or `=sse2` picks a
    /// slower one, to rule the vector code out when chasing a colour problem.
    pub fn detect() -> Self {
        static PATH: std::sync::OnceLock<Path> = std::sync::OnceLock::new();
        *PATH.get_or_init(|| {
            let wanted = std::env::var("EASICAM_YUY2").unwrap_or_default();
            let best = Self::available().last().copied().unwrap_or(Self::Scalar);
            match wanted.to_ascii_lowercase().as_str() {
                "scalar" => Self::Scalar,
                #[cfg(target_arch = "x86_64")]
                "sse2" => Self::Sse2,
                _ => best,
            }
        })
    }

    /// Every path this CPU can run, slowest first.
    pub fn available() -> Vec<Self> {
        #[allow(unused_mut)]
        let mut paths = vec![Self::Scalar];
        #[cfg(target_arch = "x86_64")]
        {
            paths.push(Self::Sse2);
            if std::arch::is_x86_feature_detected!("avx2") {
                paths.push(Self::Avx2);
            }
        }
        paths
    }
}

/// Convert one row: `src` holds `n` YUY2 pixels (2n bytes), `dst` receives
/// them as BGRA (4n bytes). Extra bytes at the end of either are left alone.
pub fn row(path: Path, src: &[u8], dst: &mut [u8], k: Coeffs) {
    let pixels = (src.len() / 4 * 2).min(dst.len() / 4 / 2 * 2);
    let (src, dst) = (&src[..pixels * 2], &mut dst[..pixels * 4]);
    let done = match path {
        Path::Scalar => 0,
        // SAFETY: x86-64 的基础指令集包含 SSE2。
        #[cfg(target_arch = "x86_64")]
        Path::Sse2 => unsafe { x86::sse2(src, dst, k) },
        // SAFETY: Path 可由调用者直接构造，在调用前检测 AVX2。
        #[cfg(target_arch = "x86_64")]
        Path::Avx2 if std::arch::is_x86_feature_detected!("avx2") => unsafe {
            x86::avx2(src, dst, k)
        },
        #[cfg(target_arch = "x86_64")]
        Path::Avx2 => unsafe { x86::sse2(src, dst, k) },
    };
    scalar(&src[done * 2..], &mut dst[done * 4..], k);
}

fn scalar(src: &[u8], dst: &mut [u8], k: Coeffs) {
    let [luma, bias, rv, gu, gv, bu] = [k.luma, k.bias, k.rv, k.gu, k.gv, k.bu].map(i32::from);
    for (pair, out) in src
        .as_chunks::<4>()
        .0
        .iter()
        .zip(dst.as_chunks_mut::<8>().0)
    {
        let u = pair[1] as i32 - 128;
        let v = pair[3] as i32 - 128;
        let r = rv * v + 128;
        let g = gu * u + gv * v + 128;
        let b = bu * u + 128;
        let px = |y: u8| {
            let l = luma * (y as i32 - bias);
            let c = |x: i32| (x >> 8).clamp(0, 255) as u8;
            [c(l + b), c(l + g), c(l + r), 255]
        };
        out[..4].copy_from_slice(&px(pair[0]));
        out[4..].copy_from_slice(&px(pair[2]));
    }
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    //! Eight pixels per 128-bit lane: the luma products and the chroma terms
    //! (`pmaddwd` over U, V pairs) in 32 bits, then packed with saturation,
    //! which is the plain path's clamp.
    use super::Coeffs;
    use std::arch::x86_64::*;

    /// The two coefficients a `pmaddwd` lane applies to (U, V).
    const fn pair(u: i16, v: i16) -> i32 {
        ((v as u16 as i32) << 16) | u as u16 as i32
    }

    macro_rules! convert {
        ($v:expr, $k:expr, $set1_16:ident, $set1_32:ident, $and:ident, $srli16:ident,
         $sub16:ident, $mullo:ident, $mulhi:ident, $unpacklo16:ident, $unpackhi16:ident,
         $unpacklo32:ident, $unpackhi32:ident, $madd:ident, $add32:ident, $srai32:ident,
         $shuffle32:ident, $packs32:ident, $packus16:ident) => {{
            let k = $k;
            let v = $v;
            let y = $sub16($and(v, $set1_16(0x00FF)), $set1_16(k.bias));
            let uv = $sub16($srli16::<8>(v), $set1_16(128));
            let lo = $mullo(y, $set1_16(k.luma));
            let hi = $mulhi(y, $set1_16(k.luma));
            let (l03, l47) = ($unpacklo16(lo, hi), $unpackhi16(lo, hi));
            let round = $set1_32(128);
            let r = $add32($madd(uv, $set1_32(pair(0, k.rv))), round);
            let g = $add32($madd(uv, $set1_32(pair(k.gu, k.gv))), round);
            let b = $add32($madd(uv, $set1_32(pair(k.bu, 0))), round);
            // Chroma pair j belongs to pixels 2j and 2j + 1.
            macro_rules! channel {
                ($c:expr) => {
                    $packs32(
                        $srai32::<8>($add32(l03, $shuffle32::<0b01_01_00_00>($c))),
                        $srai32::<8>($add32(l47, $shuffle32::<0b11_11_10_10>($c))),
                    )
                };
            }
            let (r, g, b, a) = (channel!(r), channel!(g), channel!(b), $set1_16(255));
            let (bg_lo, bg_hi) = ($unpacklo16(b, g), $unpackhi16(b, g));
            let (ra_lo, ra_hi) = ($unpacklo16(r, a), $unpackhi16(r, a));
            (
                $packus16($unpacklo32(bg_lo, ra_lo), $unpackhi32(bg_lo, ra_lo)),
                $packus16($unpacklo32(bg_hi, ra_hi), $unpackhi32(bg_hi, ra_hi)),
            )
        }};
    }

    /// Converts whole blocks of 8 pixels and returns how many pixels it did.
    ///
    /// # Safety
    /// SSE2 must be available, which it is on every x86-64 CPU.
    #[target_feature(enable = "sse2")]
    pub unsafe fn sse2(src: &[u8], dst: &mut [u8], k: Coeffs) -> usize {
        let blocks = (src.len() / 16).min(dst.len() / 32);
        for i in 0..blocks {
            // SAFETY: block i lies within both slices.
            unsafe {
                let v = _mm_loadu_si128(src.as_ptr().add(i * 16).cast());
                let (p03, p47) = convert!(
                    v,
                    k,
                    _mm_set1_epi16,
                    _mm_set1_epi32,
                    _mm_and_si128,
                    _mm_srli_epi16,
                    _mm_sub_epi16,
                    _mm_mullo_epi16,
                    _mm_mulhi_epi16,
                    _mm_unpacklo_epi16,
                    _mm_unpackhi_epi16,
                    _mm_unpacklo_epi32,
                    _mm_unpackhi_epi32,
                    _mm_madd_epi16,
                    _mm_add_epi32,
                    _mm_srai_epi32,
                    _mm_shuffle_epi32,
                    _mm_packs_epi32,
                    _mm_packus_epi16
                );
                let out = dst.as_mut_ptr().add(i * 32);
                _mm_storeu_si128(out.cast(), p03);
                _mm_storeu_si128(out.add(16).cast(), p47);
            }
        }
        blocks * 8
    }

    /// As [`sse2`], 16 pixels at a time.
    ///
    /// # Safety
    /// The CPU must support AVX2.
    #[target_feature(enable = "avx2")]
    pub unsafe fn avx2(src: &[u8], dst: &mut [u8], k: Coeffs) -> usize {
        let blocks = (src.len() / 32).min(dst.len() / 64);
        for i in 0..blocks {
            // SAFETY: block i lies within both slices.
            unsafe {
                let v = _mm256_loadu_si256(src.as_ptr().add(i * 32).cast());
                // Lane 0 holds pixels 0-7 and lane 1 pixels 8-15, so `a` is
                // pixels 0-3 and 8-11 and `b` pixels 4-7 and 12-15.
                let (a, b) = convert!(
                    v,
                    k,
                    _mm256_set1_epi16,
                    _mm256_set1_epi32,
                    _mm256_and_si256,
                    _mm256_srli_epi16,
                    _mm256_sub_epi16,
                    _mm256_mullo_epi16,
                    _mm256_mulhi_epi16,
                    _mm256_unpacklo_epi16,
                    _mm256_unpackhi_epi16,
                    _mm256_unpacklo_epi32,
                    _mm256_unpackhi_epi32,
                    _mm256_madd_epi16,
                    _mm256_add_epi32,
                    _mm256_srai_epi32,
                    _mm256_shuffle_epi32,
                    _mm256_packs_epi32,
                    _mm256_packus_epi16
                );
                let out = dst.as_mut_ptr().add(i * 64);
                _mm256_storeu_si256(out.cast(), _mm256_permute2x128_si256::<0x20>(a, b));
                _mm256_storeu_si256(out.add(32).cast(), _mm256_permute2x128_si256::<0x31>(a, b));
            }
        }
        blocks * 16
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reproducible bytes covering every Y, U and V value.
    fn noise(n: usize, seed: u32) -> Vec<u8> {
        let mut x = seed.wrapping_mul(2_654_435_761).max(1);
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x >> 7) as u8
            })
            .collect()
    }

    #[test]
    fn every_path_matches_the_plain_one() {
        let paths = Path::available();
        assert!(paths.contains(&Path::Scalar));
        for (bt709, full) in [(false, false), (true, false), (false, true), (true, true)] {
            let k = Coeffs::new(bt709, full);
            // Rows of whole blocks, with leftovers, and shorter than a block.
            for pixels in [2usize, 6, 8, 14, 16, 18, 30, 32, 34, 1922] {
                let src = noise(pixels * 2, pixels as u32 + bt709 as u32 * 7 + full as u32);
                let mut want = vec![0u8; pixels * 4];
                row(Path::Scalar, &src, &mut want, k);
                for &path in &paths {
                    let mut got = vec![1u8; pixels * 4];
                    row(path, &src, &mut got, k);
                    assert_eq!(got, want, "{path:?}, {pixels} pixels, {k:?}");
                }
            }
        }
    }

    #[test]
    fn plain_path_keeps_the_known_colours() {
        let k = Coeffs::new(false, false);
        let mut out = [0u8; 16];
        row(
            Path::Scalar,
            &[16, 128, 235, 128, 81, 90, 81, 240],
            &mut out,
            k,
        );
        assert_eq!(&out[..8], &[0, 0, 0, 255, 255, 255, 255, 255]);
        assert!(out[8] <= 2 && out[9] <= 2 && out[10] >= 253);
    }

    #[test]
    fn short_or_odd_buffers_stay_in_bounds() {
        let k = Coeffs::new(true, false);
        for path in Path::available() {
            // Room for one pixel pair only: the rest is untouched.
            let mut out = [7u8; 13];
            row(path, &[16, 128, 235, 128, 16], &mut out, k);
            assert_eq!(&out[8..], &[7; 5]);
            row(path, &[], &mut out, k);
        }
    }

    /// cargo test --release --lib yuy2_cost -- --ignored --nocapture
    #[test]
    #[ignore]
    fn yuy2_cost() {
        let (w, h) = (1920usize, 1080usize);
        let src = noise(w * h * 2, 3);
        let mut out = vec![0u8; w * h * 4];
        let k = Coeffs::new(true, false);
        for path in Path::available() {
            let frame = |out: &mut [u8]| {
                for (s, d) in src.chunks_exact(w * 2).zip(out.chunks_exact_mut(w * 4)) {
                    row(path, s, d, k);
                }
            };
            for _ in 0..5 {
                frame(&mut out);
            }
            let n = 60;
            let start = std::time::Instant::now();
            for _ in 0..n {
                frame(&mut out);
            }
            let ms = start.elapsed().as_secs_f64() * 1000.0 / n as f64;
            println!("{path:?}: {ms:.3} ms per 1080p frame");
        }
    }
}

#[cfg(test)]
#[path = "fuzz/yuy2.rs"]
mod fuzz;
