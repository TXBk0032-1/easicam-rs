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
        for (p, prev) in data
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(self.history.as_chunks_mut::<4>().0)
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
