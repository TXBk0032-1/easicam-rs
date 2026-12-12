//! 在原始对焦和标定取样之后降噪。直播只混合静止像素，独立照片不借用预览坐标。
use crate::storage::Pixels;

/// 稀疏采样 2×2 对角差分。水平、垂直边缘互相抵消，取中位数排除少量纹理。
fn threshold(data: &[u8], width: usize) -> u8 {
    let pixels = data.as_chunks::<4>().0;
    if width < 2 || pixels.len() / width < 2 || !pixels.len().is_multiple_of(width) {
        return 0;
    }
    let h = pixels.len() / width;
    let mut histogram = [0u32; 64];
    let mut count = 0;
    for y in (0..h - 1).step_by((h / 60).max(1)) {
        for x in (0..width - 1).step_by((width / 80).max(1)) {
            let i = y * width + x;
            let l = |j: usize| {
                let [b, g, r, _] = pixels[j];
                (i16::from(b) + 2 * i16::from(g) + i16::from(r)) / 4
            };
            let (a, b, c, d) = (l(i), l(i + 1), l(i + width), l(i + width + 1));
            if a.abs_diff(b).max(a.abs_diff(c)).max(a.abs_diff(d)) > 48 {
                continue;
            }
            histogram[((a + d - b - c).unsigned_abs() as usize).min(63)] += 1;
            count += 1;
        }
    }
    if count < 64 {
        return 0;
    }
    let mut sum = 0;
    for (i, n) in histogram.into_iter().enumerate() {
        sum += n;
        if sum > count / 2 {
            return if i < 2 { 0 } else { (3 * i + 4).min(32) as u8 };
        }
    }
    0
}
#[inline]
fn close(a: [u8; 4], b: [u8; 4], limit: u8) -> bool {
    a[0].abs_diff(b[0])
        .max(a[1].abs_diff(b[1]))
        .max(a[2].abs_diff(b[2]))
        <= limit
}

#[derive(Default)]
pub(crate) struct Temporal {
    history: Vec<u8>,
    width: usize,
}
impl Temporal {
    pub fn apply(&mut self, data: &mut [u8], width: usize) {
        let limit = threshold(data, width);
        if limit == 0 {
            self.history.clear();
            return;
        }
        if self.history.len() != data.len() || self.width != width {
            self.width = width;
            self.history.clear();
            self.history.extend_from_slice(data);
            return;
        }
        blend(data, &mut self.history, limit);
    }
}

fn blend(data: &mut [u8], history: &mut [u8], limit: u8) {
    // x64 保证支持 SSE2。逐字节饱和减检测变化，再按整个像素选择，避免单通道残影。
    #[cfg(target_arch = "x86_64")]
    let (data, history) = {
        use std::arch::x86_64::*;
        let (frames, tail) = data.as_chunks_mut::<16>();
        let (previous, old_tail) = history.as_chunks_mut::<16>();
        // 安全性：两组切片互不重叠，每次访问完整的 16 字节块，允许非对齐地址。
        unsafe {
            let zero = _mm_setzero_si128();
            let alpha = _mm_set1_epi32(0xff000000u32 as i32);
            let threshold = _mm_or_si128(alpha, _mm_set1_epi8(limit as i8));
            for (p, prev) in frames.iter_mut().zip(previous) {
                let a = _mm_loadu_si128(p.as_ptr().cast());
                let b = _mm_loadu_si128(prev.as_ptr().cast());
                let diff = _mm_or_si128(_mm_subs_epu8(a, b), _mm_subs_epu8(b, a));
                let mask =
                    _mm_andnot_si128(alpha, _mm_cmpeq_epi32(_mm_subs_epu8(diff, threshold), zero));
                let avg = _mm_avg_epu8(a, b);
                let result = _mm_or_si128(_mm_and_si128(mask, avg), _mm_andnot_si128(mask, a));
                _mm_storeu_si128(p.as_mut_ptr().cast(), result);
                _mm_storeu_si128(prev.as_mut_ptr().cast(), result);
            }
        }
        (tail, old_tail)
    };
    scalar(data, history, limit);
}

fn scalar(data: &mut [u8], history: &mut [u8], limit: u8) {
    for (p, prev) in data
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(history.as_chunks_mut::<4>().0)
    {
        if close(*p, *prev, limit) {
            // 当前帧权重一半，历史几何衰减。任一颜色通道变化明显就立即更新。
            for c in 0..3 {
                p[c] = ((u16::from(p[c]) + u16::from(prev[c])).div_ceil(2)) as u8;
            }
        }
        *prev = *p;
    }
}

/// 独立高清只有一帧。在同色区域沿上下左右平滑，跨越笔画的方向不参与计算。
pub(crate) fn spatial(photo: &mut Pixels) {
    let w = photo.width as usize;
    let limit = threshold(&photo.data, w);
    if limit == 0 || w < 3 {
        return;
    }
    let src = photo.data.as_chunks::<4>().0;
    let mut out = src.to_vec();
    for i in w..src.len() - w {
        if i % w == 0 || i % w == w - 1 {
            continue;
        }
        let center = src[i];
        let mut sum = center.map(|v| u16::from(v) * 2);
        let mut weight = 2;
        for other in [src[i - 1], src[i + 1], src[i - w], src[i + w]] {
            if close(center, other, limit) {
                for c in 0..3 {
                    sum[c] += u16::from(other[c]);
                }
                weight += 1;
            }
        }
        for (c, value) in sum.iter().take(3).enumerate() {
            out[i][c] = ((value + weight / 2) / weight) as u8;
        }
    }
    photo.data.copy_from_slice(out.as_flattened());
}

#[cfg(test)]
mod tests {
    use super::*;
    fn page(seed: u32) -> Pixels {
        let mut seed = seed;
        let mut data = Vec::new();
        for i in 0..160 * 120 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let v = 180 + (seed >> 28) as u8;
            data.extend(if i % 160 == 80 {
                [180, 20, 220, 255]
            } else {
                [v, v, v, 255]
            });
        }
        Pixels {
            width: 160,
            height: 120,
            data,
        }
    }
    fn error(p: &Pixels) -> i64 {
        p.data
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
            .filter(|(i, _)| i % 160 != 80)
            .map(|(_, x)| (i64::from(x[1]) * 2 - 375).pow(2))
            .sum()
    }
    #[test]
    fn reduces_noise_without_erasing_coloured_lines_or_leaving_trails() {
        let mut f = Temporal::default();
        f.apply(&mut page(1).data, 160);
        let raw = page(2);
        let mut still = raw.clone();
        spatial(&mut still);
        let mut live = raw.clone();
        f.apply(&mut live.data, 160);
        assert!(error(&live) < error(&raw) * 7 / 10);
        assert!(error(&still) < error(&raw) / 2);
        for p in [live, still] {
            for row in p.data.as_chunks::<640>().0 {
                assert_eq!(&row[320..324], &[180, 20, 220, 255]);
            }
        }
        let mut moved = page(3);
        moved.data.rotate_left(4);
        f.apply(&mut moved.data, 160);
        assert_eq!(&moved.data[316..320], &[180, 20, 220, 255]);
        assert!(moved.data[321] >= 180);
    }
    #[test]
    fn vectorized_matches_scalar_including_alpha_and_tails() {
        let mut seed = 17u32;
        let mut bytes = |n: usize| {
            (0..n)
                .map(|_| {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    (seed >> 24) as u8
                })
                .collect::<Vec<_>>()
        };
        for n in 0..100 {
            for limit in [0, 10, 20, 32, 128, 255] {
                let mut a = bytes(4 * n);
                let mut b = bytes(4 * n);
                let (mut c, mut d) = (a.clone(), b.clone());
                blend(&mut a, &mut b, limit);
                scalar(&mut c, &mut d, limit);
                assert_eq!(a, c);
                assert_eq!(b, d);
            }
        }
    }
    #[test]
    fn clean_paper_and_tiny_buffers_are_unchanged() {
        for n in [0, 4, 40000] {
            let mut p = Pixels {
                width: 100,
                height: 100,
                data: vec![198; n],
            };
            spatial(&mut p);
            assert_eq!(p.data, vec![198; n]);
        }
    }
}
