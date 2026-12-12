//! 固定机位的桌面梯形校正。A4 只用来标定桌面，随后不再跟踪纸张，也不裁掉桌面。
//! 只保存原始四角，加载时按实际输入尺寸重新校验、构造逆向采样表。

use super::{Pixels, Quad, detect::detect_reference, warp::Homography};

pub type Corners = [(f32, f32); 4];

/// 对每个原始分辨率分别标定，不能把同宽高比的两个采集档当作相同视场。
pub fn key(path: &str, width: u32, height: u32) -> String {
    format!("{}@{width}x{height}", crate::layout::device_instance(path))
}

#[derive(Default)]
pub struct Reference {
    size: Option<(u32, u32)>,
    samples: Vec<Corners>,
    drift: f32,
}
impl Reference {
    pub fn observe(&mut self, picture: &Pixels) -> Result<Option<Corners>, &'static str> {
        self.add((picture.width, picture.height), measure(picture)?, 3)
    }

    #[cfg(any(windows, test))]
    pub(crate) fn still(&mut self, picture: &Pixels) -> Result<Option<Corners>, &'static str> {
        let corners =
            measure(picture).map_err(|_| "高清照片中未识别完整 A4，请在画面中央重试。")?;
        self.add((picture.width, picture.height), corners, 2)
    }

    /// 任意两帧的最大角点位移占短边的百分比。两路分别计算，不假设视场相同。
    pub fn drift_percent(&self) -> f32 {
        self.drift
    }
    fn add(
        &mut self,
        size: (u32, u32),
        q: Corners,
        required: usize,
    ) -> Result<Option<Corners>, &'static str> {
        if *self.size.get_or_insert(size) != size {
            return Err("采集尺寸变化，请重新校正");
        }
        let short = size.0.min(size.1) as f32;
        for prev in &self.samples {
            for ((x, y), &(u, v)) in q.into_iter().zip(prev) {
                let d = (x - u).hypot(y - v);
                if d > (short * 0.006).max(2.) {
                    return Err("纸张或镜头移动，请放稳后重试");
                }
                self.drift = self.drift.max(d * 100. / short);
            }
        }
        self.samples.push(q);
        if self.samples.len() < required {
            return Ok(None);
        }
        let mut mean = [(0., 0.); 4];
        for sample in &self.samples {
            for (p, (x, y)) in mean.iter_mut().zip(sample) {
                p.0 += x;
                p.1 += y;
            }
        }
        let n = self.samples.len() as f32;
        let mean = mean.map(|(x, y)| (x / n, y / n));
        geometry(size.0, size.1, mean).ok_or("纸张边界不稳定，请重新校正")?;
        Ok(Some(mean))
    }
}

/// 预览连续稳定后，静态引脚的原图还要独立检测，不能按分辨率缩放预览四角。
pub fn measure(picture: &Pixels) -> Result<Corners, &'static str> {
    let q = detect_reference(picture).ok_or("未找到纸张四边，请将整张 A4 平放在深色桌面上")?;
    geometry(picture.width, picture.height, q.0)
        .ok_or("请将 A4 横放或竖放，四边留空，纸张占画面至少 15%")?;
    Ok(q.0)
}

fn geometry(width: u32, height: u32, corners: Corners) -> Option<Homography> {
    let (w, h) = (width as f64, height as f64);
    if width < 16 || height < 16 || u64::from(width) * u64::from(height) > 1 << 24 {
        return None;
    }
    let quad = Quad(corners);
    if !quad.is_convex() || quad.ordered() != quad || quad.area() < (w * h * 0.15) as f32 {
        return None;
    }
    let src = corners.map(|(x, y)| (x as f64, y as f64));
    if !src
        .iter()
        .all(|&(x, y)| x >= 2. && x <= w - 2. && y >= 2. && y <= h - 2.)
    {
        return None;
    }
    let distance = |i: usize, j: usize| (src[i].0 - src[j].0).hypot(src[i].1 - src[j].1);
    let (top, btm, left, right) = (
        distance(0, 1),
        distance(3, 2),
        distance(0, 3),
        distance(1, 2),
    );
    // 不把桌垫、细长边框、倒置或严重遮挡的区域当作 A4。
    let aspect = (top + btm) / (left + right);
    let ratio = if aspect >= 1. {
        297. / 210.
    } else {
        210. / 297.
    };
    if !(0.73..=1.37).contains(&(aspect / ratio))
        || [top / btm, left / right]
            .iter()
            .any(|v| !(0.55..=1.82).contains(v))
        || src[0].0 >= src[1].0
        || src[3].0 >= src[2].0
        || src[0].1 >= src[3].1
        || src[1].1 >= src[2].1
    {
        return None;
    }
    let paper = [(0., 0.), (ratio, 0.), (ratio, 1.), (0., 1.)];
    let map = Homography::between(src, paper)?;
    let boundary = [(0., 0.), (w, 0.), (w, h), (0., h)].map(|(x, y)| map.apply(x, y));
    if !Quad(boundary.map(|(x, y)| (x as f32, y as f32))).is_convex() {
        return None;
    }
    let mut lo = (f64::INFINITY, f64::INFINITY);
    let mut hi = (f64::NEG_INFINITY, f64::NEG_INFINITY);
    for (x, y) in boundary {
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        lo = (lo.0.min(x), lo.1.min(y));
        hi = (hi.0.max(x), hi.1.max(y));
    }
    // 把整个桌面放进原画布，等比缩放，保留画布尺寸和批注坐标系。
    let scale = (w / (hi.0 - lo.0)).min(h / (hi.1 - lo.1));
    if scale * scale * ratio < 0.32 * f64::from(quad.area()) {
        return None;
    }
    let dest = paper.map(|(x, y)| {
        (
            (x - (hi.0 + lo.0) / 2.) * scale + w / 2.,
            (y - (hi.1 + lo.1) / 2.) * scale + h / 2.,
        )
    });
    Homography::between(dest, src)
}

/// 低 24 位是左上采样点索引，另两组 4 位是双线性权重。最多支持 1600 万像素。
pub struct DeskMap {
    width: usize,
    table: Vec<u32>,
    scratch: Vec<u8>,
}

impl DeskMap {
    pub fn build(width: u32, height: u32, corners: Corners) -> Option<Self> {
        let map = geometry(width, height, corners)?;
        let count = width as usize * height as usize;
        let mut table = Vec::new();
        let mut scratch = Vec::new();
        table.try_reserve_exact(count).ok()?;
        scratch.try_reserve_exact(count * 4).ok()?;
        scratch.resize(count * 4, 0);
        for y in 0..height {
            for x in 0..width {
                let (u, v) = map.apply(x as f64 + 0.5, y as f64 + 0.5);
                if !(0.0..width as f64).contains(&u) || !(0.0..height as f64).contains(&v) {
                    table.push(u32::MAX);
                    continue;
                }
                let sx = (((u - 0.5) * 16.).round() as u32).min((width - 1) * 16);
                let sy = (((v - 0.5) * 16.).round() as u32).min((height - 1) * 16);
                let index = (sy >> 4) * width + (sx >> 4);
                if sx >> 4 == width - 1 || sy >> 4 == height - 1 {
                    table.push(index);
                    continue;
                }
                table.push(index | ((sx & 15) << 24) | ((sy & 15) << 28));
            }
        }
        Some(Self {
            width: width as usize,
            table,
            scratch,
        })
    }

    /// 高清连拍只保留映射表，避免把上一次原图留在缓存中。
    #[cfg(any(windows, test))]
    pub(crate) fn clear_source(&mut self) {
        self.scratch.fill(0);
    }

    pub fn apply(&mut self, data: &mut Vec<u8>) {
        if data.len() != self.scratch.len() {
            return;
        }
        let input = data.as_chunks::<4>().0;
        let output = self.scratch.as_chunks_mut::<4>().0;
        for (&entry, pixel) in self.table.iter().zip(output) {
            if entry == u32::MAX {
                // 与原版校正资源的 padding_color 一致。
                *pixel = [51, 51, 51, 255];
                continue;
            }
            let i = (entry & 0xffffff) as usize;
            if entry >> 24 == 0 {
                *pixel = input[i];
                pixel[3] = 255;
                continue;
            }
            *pixel = bilinear(input, i, self.width, entry);
            pixel[3] = 255;
        }
        std::mem::swap(data, &mut self.scratch);
    }
}

/// 四个 16 位通道同时累加。权重之和为 256，含舍入偏移时每通道最大 65408，不会串位。
#[inline]
fn bilinear(input: &[[u8; 4]], i: usize, width: usize, entry: u32) -> [u8; 4] {
    const LANES: u64 = 0x00ff_00ff_00ff_00ff;
    let expand = |p: [u8; 4]| {
        let word = u64::from(u32::from_le_bytes(p));
        (word | (word << 24)) & LANES
    };
    let (x, y) = (u64::from((entry >> 24) & 15), u64::from(entry >> 28));
    let upper = expand(input[i]) * (16 - x) + expand(input[i + 1]) * x;
    let lower = expand(input[i + width]) * (16 - x) + expand(input[i + width + 1]) * x;
    let value = ((upper * (16 - y) + lower * y + 0x0080_0080_0080_0080) >> 8) & LANES;
    ((value | (value >> 24)) as u32).to_le_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc_scan::synth::{self, Sheet};

    #[test]
    fn packed_interpolation_matches_scalar_for_all_weights() {
        let samples = [
            [255, 0, 3, 255],
            [40, 200, 61, 255],
            [255, 255, 115, 255],
            [254, 134, 0, 255],
        ];
        for x in 0..16u32 {
            for y in 0..16u32 {
                let out = bilinear(&samples, 0, 2, x << 24 | y << 28);
                for (i, &actual) in out.iter().enumerate() {
                    let [a, b, c, d] = samples.map(|p| u32::from(p[i]));
                    let value =
                        ((a * (16 - x) + b * x) * (16 - y) + (c * (16 - x) + d * x) * y + 128) >> 8;
                    assert_eq!(u32::from(actual), value);
                }
            }
        }
    }

    #[test]
    fn a4_reference_is_stable_and_preserves_the_desk() {
        let mut sheet = Sheet::upright(120., 100., 400., 280.);
        sheet.corners = [(138., 102.), (505., 96.), (540., 380.), (100., 386.)];
        let mut reference = Reference::default();
        let mut frame = synth::picture(640, 480, &sheet, 18);
        for _ in 0..2 {
            assert!(reference.observe(&frame).unwrap().is_none());
        }
        let corners = reference.observe(&frame).unwrap().unwrap();
        let mut map = DeskMap::build(640, 480, corners).unwrap();
        map.apply(&mut frame.data);
        // 直接测量成像的白纸边缘。扫描从未重采样的原始帧取纸，避免把填充边识别成纸边。
        let span = |points: Vec<usize>| {
            (
                *points.first().unwrap() as i32,
                *points.last().unwrap() as i32,
            )
        };
        let horizontal = |y: usize| {
            span(
                (0..640)
                    .filter(|x| frame.data[(y * 640 + x) * 4] > 145)
                    .collect(),
            )
        };
        let vertical = |x: usize| {
            span(
                (0..480)
                    .filter(|y| frame.data[(y * 640 + x) * 4] > 145)
                    .collect(),
            )
        };
        let (l, r) = horizontal(180);
        let (t, b) = vertical(280);
        let (l2, r2) = horizontal(320);
        let (t2, b2) = vertical(400);
        assert!((l - l2).abs() < 3 && (r - r2).abs() < 3);
        assert!((t - t2).abs() < 3 && (b - b2).abs() < 3);
        assert!(((r - l) as f32 / (b - t) as f32 - 297. / 210.).abs() < 0.035);
        assert!(l > 20 && b < 460);
        assert_eq!(&frame.data[..4], &[51, 51, 51, 255]);
        assert!(frame.data.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
        let mut moved = Reference::default();
        moved
            .observe(&synth::picture(640, 480, &sheet, 19))
            .unwrap();
        let other = Sheet::upright(90., 80., 420., 297.);
        assert!(
            moved
                .observe(&synth::picture(640, 480, &other, 20))
                .is_err()
        );
    }

    #[test]
    fn original_camera_sizes_keep_the_whole_desk_and_a4_proportions() {
        for (w, h) in [
            (2400, 2096),
            (3264, 2448),
            (4224, 3120),
            (4208, 3120),
            (1920, 1080),
        ] {
            let (x, y) = (w as f64, h as f64);
            let corners = [(0.22, 0.19), (0.78, 0.19), (0.83, 0.8), (0.17, 0.8)]
                .map(|(u, v)| ((u * x) as f32, (v * y) as f32));
            let inverse = geometry(w, h, corners).unwrap();
            let desk = [(0., 0.), (x, 0.), (x, y), (0., y)];
            let forward =
                Homography::between(desk.map(|(u, v)| inverse.apply(u, v)), desk).unwrap();
            for (u, v) in desk {
                let (a, b) = forward.apply(u, v);
                assert!((-0.01..=x + 0.01).contains(&a) && (-0.01..=y + 0.01).contains(&b));
            }
            let [a, b, c, d] = corners.map(|(u, v)| forward.apply(u as f64, v as f64));
            assert!((a.1 - b.1).abs() < 0.01 && (c.0 - b.0).abs() < 0.01);
            assert!((a.0 - d.0).abs() < 0.01 && (c.1 - d.1).abs() < 0.01);
            assert!(((b.0 - a.0) / (d.1 - a.1) - 297. / 210.).abs() < 0.001);
        }
    }

    #[test]
    fn sloping_still_images_keep_their_own_corners() {
        // 同一张横放的 A4，两条侧边夹角约 24 度。缩小到两款静态引脚的四分之一。
        for w in [1056, 1052] {
            let cx = w as f32 / 2.;
            let mut paper = Sheet::upright(0., 0., 700., 495.);
            paper.corners = [
                (cx - 297.5, 142.),
                (cx + 297.5, 142.),
                (cx + 402.5, 637.),
                (cx - 402.5, 637.),
            ];
            let image = synth::picture(w, 780, &paper, 42);
            let q = measure(&image).unwrap();
            for ((x, y), (u, v)) in q.into_iter().zip(paper.corners) {
                assert!((x - u).hypot(y - v) < 4.);
            }
            assert!(measure(&synth::desk(w, 780, 51)).is_err());
        }
    }

    #[test]
    fn separate_still_samples_are_averaged_and_require_pairwise_stability() {
        let sheet = Sheet::upright(120., 100., 400., 280.);
        let p = synth::picture(640, 480, &sheet, 18);
        let mut hd = Reference::default();
        assert!(hd.still(&p).unwrap().is_none());
        let q = measure(&p).unwrap();
        let shifted = |d: f32| q.map(|(x, y)| (x + d, y));
        let avg = hd.add((640, 480), shifted(2.), 2).unwrap().unwrap();
        assert!((avg[0].0 - q[0].0 - 1.).abs() < 0.001);
        assert!((hd.drift_percent() - 0.4167).abs() < 0.001);
        let mut r = Reference::default();
        r.add((640, 480), q, 3).unwrap();
        r.add((640, 480), shifted(-2.), 3).unwrap();
        assert!(r.add((640, 480), shifted(2.), 3).is_err());
        assert!(r.add((1280, 960), q, 3).is_err());
    }
    #[test]
    fn invalid_calibration_never_allocates_a_map() {
        for corners in [
            [(0., 0.); 4],
            [(f32::NAN, 1.); 4],
            [(10., 10.), (11., 10.), (11., 11.), (10., 11.)],
            [(5., 5.), (5., 275.), (410., 275.), (410., 5.)],
        ] {
            assert!(DeskMap::build(640, 480, corners).is_none());
        }
        assert!(DeskMap::build(u32::MAX, u32::MAX, [(0., 0.); 4]).is_none());
        assert_ne!(key("A", 640, 480), key("B", 640, 480));
        assert_ne!(key("A", 640, 480), key("A", 1280, 960));
    }

    #[test]
    fn upright_portrait_has_identity_geometry_and_no_row_wrap() {
        let q = [(80., 50.), (290., 50.), (290., 347.), (80., 347.)];
        let mut map = DeskMap::build(380, 400, q).unwrap();
        let mut pixels = vec![0; 380 * 400 * 4];
        for (i, p) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            p.copy_from_slice(&[(i % 211) as u8, 21, 49, 255]);
        }
        let before = pixels.clone();
        map.apply(&mut pixels);
        assert_eq!(before, pixels);
    }
}
