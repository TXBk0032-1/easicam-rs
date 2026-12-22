//! 在对焦和标定取样之后处理 BGRA，保留原始图像的几何位置与透明度。
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    pub enabled: bool,
    pub balance: bool,
    pub paper: bool,
    pub contrast: bool,
    pub sharpen: bool,
    pub flicker: bool,
    pub shadow: bool,
    pub protect: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            enabled: false,
            balance: true,
            paper: true,
            contrast: false,
            sharpen: false,
            flicker: false,
            shadow: false,
            protect: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Feature {
    Master,
    Balance,
    Paper,
    Contrast,
    Sharpen,
    Flicker,
    Shadow,
    Protect,
}
impl Options {
    pub fn switch(&mut self, f: Feature) -> &mut bool {
        match f {
            Feature::Master => &mut self.enabled,
            Feature::Balance => &mut self.balance,
            Feature::Paper => &mut self.paper,
            Feature::Contrast => &mut self.contrast,
            Feature::Sharpen => &mut self.sharpen,
            Feature::Flicker => &mut self.flicker,
            Feature::Shadow => &mut self.shadow,
            Feature::Protect => &mut self.protect,
        }
    }
}

#[derive(Default)]
pub struct Processor {
    exposure: Option<f32>,
    previous: Vec<i32>,
    luma: Vec<u8>,
    tone: Vec<i8>,
    tone_settings: Option<(bool, bool, bool)>,
}

fn grey([b, g, r, _]: [u8; 4]) -> i32 {
    (i32::from(b) + 2 * i32::from(g) + i32::from(r)) >> 2
}

impl Processor {
    pub fn apply(&mut self, data: &mut [u8], w: usize, opt: Options) {
        let (pixels, rem) = data.as_chunks_mut::<4>();
        if !opt.enabled
            || w < 8
            || !rem.is_empty()
            || !pixels.len().is_multiple_of(w)
            || pixels.len() / w < 8
        {
            self.exposure = None;
            return;
        }
        let h = pixels.len() / w;
        // 每格只读 64 个样本，用亮度的 80 分位估计纸色，抑制文字和反光的影响。
        const N: usize = 64;
        let cols = w.div_ceil(N);
        let rows = h.div_ceil(N);
        let mut paper = Vec::with_capacity(cols * rows);
        let mut sum = [0u64; 3];
        let mut count = 0;
        for y in 0..rows {
            for x in 0..cols {
                let mut tile = [0; 64];
                for (k, l) in tile.iter_mut().enumerate() {
                    let at = |i: usize, j: usize, n: usize| {
                        i * N + ((2 * j + 1) * (n - i * N).min(N) / 16)
                    };
                    let p = pixels[at(y, k / 8, h) * w + at(x, k % 8, w)];
                    *l = grey(p);
                    let [b, g, r, _] = p;
                    if opt.balance
                        && *l >= 142
                        && b.max(g).max(r) < 253
                        && b.max(g).max(r) - b.min(g).min(r) <= 46
                    {
                        for i in 0..3 {
                            sum[i] += u64::from(p[i]);
                        }
                        count += 1;
                    }
                }
                paper.push(*tile.select_nth_unstable(51).1);
            }
        }
        let level = paper.iter().sum::<i32>() as f32 / paper.len() as f32;
        // 只平滑同一场景的小幅全局亮度波动。翻页或大幅光变时立即重置。
        let mut light = 256;
        if opt.flicker {
            let similar = self.previous.len() == paper.len()
                && self
                    .previous
                    .iter()
                    .zip(&paper)
                    .filter(|(a, b)| a.abs_diff(**b) > 24)
                    .count()
                    * 8
                    <= paper.len();
            let avg = self
                .exposure
                .filter(|v| similar && (v - level).abs() < 20.)
                .map_or(level, |v| v * 0.8 + level * 0.2);
            self.exposure = Some(avg);
            self.previous.clone_from(&paper);
            if level > 64. {
                light = (256. * avg / level).round().clamp(236., 276.) as i32;
            }
        } else {
            self.exposure = None;
        }
        let mut gains = [light; 3];
        if count >= paper.len() * 4 {
            let mean = sum.iter().sum::<u64>() / 3;
            gains = sum.map(|s| ((mean * light as u64 + s / 2) / s).clamp(216, 300) as i32);
        }
        if gains == [256; 3] && !(opt.paper || opt.shadow || opt.contrast || opt.sharpen) {
            return;
        }
        // 三种局部增益只依赖纸色和原始亮度。配置变化时生成查表，省去逐像素除法。
        let key = (opt.paper, opt.shadow, opt.contrast);
        if self.tone_settings != Some(key) {
            self.tone.resize(256 * 256, 0);
            // 暗区逐渐引入补偿，避免纸色跨过 80 时整片跳亮。
            for bg in 49i32..=255 {
                let weight = (bg - 48).min(64);
                let mut lift = 0;
                if opt.paper {
                    // 只在较亮的纸面提高补偿上限，深色物体仍沿用较低增益。
                    let cap = 30 + (bg - 120).clamp(0, 42) * 4 / 5;
                    lift += ((239 - bg) * 9 / 10).clamp(-8, cap);
                }
                if opt.shadow {
                    lift += ((212 - bg) / 2).clamp(0, 36);
                }
                let mut previous = 0;
                for l in 0..=255 {
                    let mut d = lift.min(64) * l.min(bg) / bg;
                    if opt.paper {
                        // 轻压纸色附近的透字，随笔画加深退回原曲线。
                        let delta = bg - l;
                        let faint = (delta / 2).min((36 - delta) / 5).clamp(0, 5);
                        d += faint * (bg - 120).clamp(0, 48) / 48;
                    }
                    if opt.contrast {
                        d -= ((bg - l - 8) / 5).clamp(0, 22);
                    }
                    // 多项整数舍入叠加时，仍保持灰阶单调。
                    let value = (l + ((d * weight + 32) >> 6)).max(previous);
                    self.tone[(bg * 256 + l) as usize] = (value - l) as i8;
                    previous = value;
                }
            }
            self.tone_settings = Some(key);
        }
        if opt.sharpen {
            self.luma.clear();
            self.luma.extend(pixels.iter().map(|p| grey(*p) as u8));
        }
        // 在网格中心之间做双线性插值，避免分块边界出现在照片上。
        for (y, row) in pixels.chunks_exact_mut(w).enumerate() {
            let v = y.saturating_sub(N / 2);
            let top = v / N;
            let bottom = (top + 1).min(rows - 1);
            let dy = (v % N) as i32;
            let vertical =
                |x: usize| paper[top * cols + x] * (64 - dy) + paper[bottom * cols + x] * dy;
            let mut left = vertical(0);
            let mut right = left;
            for (x, pixel) in row.iter_mut().enumerate() {
                if x % N == N / 2 {
                    left = right;
                    right = vertical((x / N + 1).min(cols - 1));
                }
                let [b, g, r, a] = *pixel;
                // 低饱和区域保留增强，彩色笔迹逐渐过渡到原色。
                let chroma = if opt.protect {
                    b.max(g).max(r) - b.min(g).min(r)
                } else {
                    0
                };
                if chroma >= 80 {
                    continue;
                }
                let dx = ((x + N / 2) % N) as i32;
                let bg = (left * (64 - dx) + right * dx + 2048) >> 12;
                let l = grey(*pixel);
                let mut d = i32::from(self.tone[(bg * 256 + l) as usize]);
                if opt.sharpen && x > 0 && x + 1 < w && y > 0 && y + 1 < h {
                    let i = y * w + x;
                    let at = |i: usize| i32::from(self.luma[i]);
                    let edge = 4 * l - at(i - 1) - at(i + 1) - at(i - w) - at(i + w);
                    if edge.abs() > 16 {
                        d += (edge / 8).clamp(-16, 16);
                    }
                }
                let adjust = |c: u8, gain: i32| {
                    let c = i32::from(c);
                    let enhanced = (((c * gain + 128) >> 8) + d).clamp(0, 255);
                    if chroma <= 32 {
                        enhanced as u8
                    } else {
                        let weight = i32::from(80 - chroma);
                        ((enhanced * weight + c * (48 - weight) + 24) / 48) as u8
                    }
                };
                let mut out = [
                    adjust(b, gains[0]),
                    adjust(g, gains[1]),
                    adjust(r, gains[2]),
                    a,
                ];
                // 混合光源下，整帧白平衡仍可能让纸面一端偏青、另一端偏红。
                // 仅对明亮且接近中性的纸面收窄色差。
                if opt.balance && opt.paper && l > 136 {
                    let [b, g, r, _] = out;
                    let spread = i32::from(b.max(g).max(r) - b.min(g).min(r));
                    let strength = (32 - spread).max(0) * (l - 136).min(64);
                    let grey = grey(out);
                    for c in &mut out[..3] {
                        let v = i32::from(*c);
                        *c = (v + (((grey - v) * strength + 1024) >> 11)) as u8;
                    }
                }
                *pixel = out;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dark_paper_and_colour_protection_have_no_abrupt_steps() {
        let mut processor = Processor::default();
        let mut sample = |bg: u8, chroma: u8| {
            let mut pixels = [bg, bg, bg, 255].repeat(64);
            pixels[2] += chroma;
            processor.apply(
                &mut pixels,
                8,
                Options {
                    enabled: true,
                    balance: false,
                    ..Default::default()
                },
            );
            pixels[0]
        };
        let dark: Vec<_> = (40..=120).map(|bg| sample(bg, 0)).collect();
        assert_eq!((dark[0], dark[80]), (40, 150));
        assert!(dark.windows(2).all(|p| p[0].abs_diff(p[1]) <= 2));
        let colour: Vec<_> = (0..=90).map(|c| sample(120, c)).collect();
        assert_eq!((colour[0], colour[90]), (150, 120));
        assert!(colour.windows(2).all(|p| p[0].abs_diff(p[1]) <= 1));
    }

    #[test]
    fn paper_tone_keeps_faint_marks_and_balances_uneven_light() {
        let mut processor = Processor::default();
        let options = Options {
            enabled: true,
            balance: false,
            ..Default::default()
        };
        let mut sample = |bg: u8| {
            let mut pixels = [bg, bg, bg, 255].repeat(64);
            pixels[..3].fill(bg - 10);
            processor.apply(&mut pixels, 8, options);
            assert!(pixels[0] + 4 <= pixels[4] && pixels[4] < 255);
            pixels[4]
        };
        assert!(sample(175).abs_diff(sample(220)) <= 5);
        for row in processor.tone.as_chunks::<256>().0 {
            assert!(row.windows(2).all(|p| p[0] <= p[1] + 1));
        }
    }

    #[test]
    fn defaults_and_disabled_switch_keep_original_pixels() {
        let mut o: Options = serde_json::from_str("{}").unwrap();
        let mut p = [180, 194, 210, 13].repeat(129 * 97);
        let old = p.clone();
        Processor::default().apply(&mut p, 129, o);
        assert_eq!(p, old);
        *o.switch(Feature::Master) = true;
        o.paper = false;
        p[..4].copy_from_slice(&[10, 40, 230, 50]);
        Processor::default().apply(&mut p, 129, o);
        assert_eq!(&p[..4], &[10, 40, 230, 50]);
        assert!(p[4].abs_diff(p[6]) <= 2);
        assert_eq!(p[7], 13);
        assert_eq!(
            serde_json::from_str::<Options>(&serde_json::to_string(&o).unwrap()).unwrap(),
            o
        );
    }
    #[test]
    fn background_text_and_edge_controls_are_independent() {
        for f in [
            Feature::Shadow,
            Feature::Paper,
            Feature::Contrast,
            Feature::Sharpen,
        ] {
            let mut o = Options {
                enabled: true,
                balance: false,
                paper: false,
                ..Default::default()
            };
            *o.switch(f) = true;
            let mut p = vec![165; 128 * 100 * 4];
            let i = 4 * (128 * 20 + 23);
            p[i..i + 4].fill(90);
            Processor::default().apply(&mut p, 128, o);
            if matches!(f, Feature::Shadow | Feature::Paper) {
                assert!(p[0] > 165);
            } else {
                assert!(p[i] < 90);
            }
        }
    }
    #[test]
    fn global_flicker_is_damped_but_scene_cut_is_immediate() {
        let o = Options {
            enabled: true,
            balance: false,
            paper: false,
            flicker: true,
            ..Default::default()
        };
        let mut proc = Processor::default();
        let mut run = |v| {
            let mut p = vec![v; 320 * 240 * 4];
            proc.apply(&mut p, 320, o);
            p[0]
        };
        assert_eq!(run(190), 190);
        assert!((190..200).contains(&run(200)));
        assert_eq!(run(110), 110);
    }
}
