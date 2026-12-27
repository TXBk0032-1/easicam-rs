//! 稀疏采样得到纸面亮度和可信度。所有邻域操作都在小网格上完成。
use super::{Options, grey};
use rayon::prelude::*;

pub(super) const TILE: usize = 32;
const SIDE: usize = 6;
const SAMPLES: usize = SIDE * SIDE;

/// 插值区域里实际出现的两端底色。文字等孤立极值不参与扩展范围。
#[derive(Default, Clone, Copy, Debug)]
pub(super) struct Range {
    pub low: i32,
    pub high: i32,
}

impl Range {
    pub fn new(v: i32) -> Self {
        Self { low: v, high: v }
    }

    pub fn union(self, other: Self) -> Self {
        Self {
            low: self.low.min(other.low),
            high: self.high.max(other.high),
        }
    }

    // 斜切或偏离格子中心的分界可能被 80 分位数完全忽略。沿格子四边取三点，
    // 只有同一条边上的亮度足够一致时，才把它当成一片底色。
    fn sides(samples: &[i32; SAMPLES]) -> Self {
        let end = SIDE - 1;
        let mut low = 255;
        let mut high = 0;
        for (start, stride) in [(0, 1), (SIDE * end, 1), (0, SIDE), (end, SIDE)] {
            let a = samples[start];
            let b = samples[start + SIDE / 2 * stride];
            let c = samples[start + end * stride];
            if a.max(b).max(c) - a.min(b).min(c) <= 12 {
                let v = (a + b + c + 1) / 3;
                low = low.min(v);
                high = high.max(v);
            }
        }
        Self { low, high }
    }
}

#[derive(Default, Clone, Copy, Debug)]
pub(super) struct Cell {
    pub bg: i32,
    /// 0 表示不做纸面补偿，256 表示完整补偿。
    pub confidence: i32,
    pub range: Range,
}

#[derive(Default)]
pub(super) struct Grid {
    raw: Vec<Cell>,
    pub cells: Vec<Cell>,
    pub cols: usize,
    size: (usize, usize),
    previous: Vec<i32>,
    exposure: Option<f32>,
}

#[derive(Default)]
struct White {
    sum: [u64; 3],
    weight: u64,
    squared: u64,
}

impl White {
    fn sample(&mut self, p: [u8; 4], l: i32, spread: i32) {
        // 在原来的白平衡取样阈值两侧渐变，避免翻页时少数样本决定整帧增益。
        let headroom = 255 - i32::from(p[0].max(p[1]).max(p[2]));
        let w = (l - 126).min(60 - spread).min(headroom * 2).clamp(0, 16) as u64;
        for (s, c) in self.sum.iter_mut().zip(p) {
            *s += u64::from(c) * w;
        }
        self.weight += w;
        self.squared += w * w;
    }

    fn merge(mut self, rhs: Self) -> Self {
        self.weight += rhs.weight;
        self.squared += rhs.squared;
        for (s, t) in self.sum.iter_mut().zip(rhs.sum) {
            *s += t;
        }
        self
    }

    fn gains(self, light: i32, tiles: usize) -> [i32; 3] {
        if self.weight == 0 {
            return [light; 3];
        }
        // 同时限制有效样本数量和单点可信度。整帧刚跨过取样阈值时，
        // 即使有效样本很多，白平衡也只施加约 1/16 的强度。
        let full = self.weight.max((tiles * SAMPLES) as u64) * 16;
        let mean = self.sum.iter().sum::<u64>() / 3;
        self.sum.map(|s| {
            let gain = ((mean * light as u64 + s / 2) / s).clamp(216, 300) as i32;
            light + ((gain - light) as i64 * self.squared as i64 / full as i64) as i32
        })
    }
}

fn sample_row<const BACKGROUND: bool, const FLICKER: bool>(
    row: &mut [Cell],
    pixels: &[[u8; 4]],
    w: usize,
    y: usize,
    balance: bool,
) -> White {
    let mut white = White::default();
    let coords = |start: usize, end: usize| {
        let size = (end - start).min(TILE);
        let mut points =
            std::array::from_fn::<_, SIDE, _>(|i| start + (2 * i + 1) * size / (2 * SIDE));
        // 最外侧没有相邻网格可供参考，采到图边才能识别只露出一两像素的底色。
        if start == 0 {
            points[0] = start;
        }
        if start + size == end {
            points[SIDE - 1] = end - 1;
        }
        points
    };
    let ys = coords(y * TILE, pixels.len() / w);
    for (x, cell) in row.iter_mut().enumerate() {
        let xs = coords(x * TILE, w);
        let mut samples = [0; SAMPLES];
        let mut neutral = 0;
        let mut texture = 0;
        for (values, iy) in samples.as_chunks_mut::<SIDE>().0.iter_mut().zip(ys) {
            let line = &pixels[iy * w..][..w];
            for (value, ix) in values.iter_mut().zip(xs) {
                let p = line[ix];
                let [b, g, r, _] = p;
                let l = grey(p);
                if BACKGROUND || FLICKER {
                    *value = l;
                }
                let spread = i32::from(b.max(g).max(r) - b.min(g).min(r));
                if balance {
                    white.sample(p, l, spread);
                }
                if BACKGROUND {
                    // 深色皮肤和印刷色块在暗处的绝对色差也会变小。
                    neutral += (16 + l / 5 - spread).clamp(0, 20);
                    let slope = (l - grey(line[if ix + 1 < w { ix + 1 } else { ix - 1 }])).abs();
                    texture += (slope - 4).clamp(0, 16);
                }
            }
        }
        if !BACKGROUND && !FLICKER {
            continue;
        }
        let sides = if BACKGROUND {
            Range::sides(&samples)
        } else {
            Range::default()
        };
        let bg = *samples.select_nth_unstable(SAMPLES * 4 / 5).1;
        if !BACKGROUND {
            cell.bg = bg;
            continue;
        }
        // 白纸上容许少量笔画。缺少均匀底色、纹理密集时连续降权。
        let range = if sides.high - sides.low >= 36 {
            sides.union(Range::new(bg))
        } else {
            Range::new(bg)
        };
        let flat: i32 = samples
            .iter()
            .map(|v| {
                let dist = (v - range.low).abs().min((v - range.high).abs());
                (24 - dist).clamp(0, 12)
            })
            .sum();
        let n = SAMPLES as i32;
        let confidence = (neutral * 256 / (n * 16))
            .min(flat * 256 / (n * 6))
            .min(352 - texture * 24 / n)
            .clamp(0, 256);
        *cell = Cell {
            bg,
            confidence,
            range,
        };
    }
    white
}

// 32 像素网格保留阴影边缘，96、160 像素两级邻域抑制笔画和采样噪声。
// 亮度相差 36 级以上时禁止跨边界借光，可信度低的块对邻居影响也更小。
fn smooth(raw: &[Cell], cols: usize, x: usize, y: usize) -> Cell {
    let cell = raw[y * cols + x];
    let mut sum = 0;
    let mut total = 0;
    let mut confidence = 0;
    let mut area = 0;
    for j in y.saturating_sub(2)..=(y + 2).min(raw.len() / cols - 1) {
        for i in x.saturating_sub(2)..=(x + 2).min(cols - 1) {
            let c = raw[j * cols + i];
            let spatial = [12, 4, 1][j.abs_diff(y).max(i.abs_diff(x))];
            let k = spatial * (36 - (cell.bg - c.bg).abs()).max(0);
            let weight = k * (32 + c.confidence);
            sum += c.bg * weight;
            total += weight;
            confidence += c.confidence * k;
            area += k;
        }
    }
    let bg = (sum + total / 2) / total;
    Cell {
        bg,
        range: if cell.range.low == cell.range.high {
            Range::new(bg)
        } else {
            cell.range
        },
        confidence: (2 * cell.confidence + (confidence + area / 2) / area + 1) / 3,
    }
}

impl Grid {
    pub fn reset(&mut self) {
        self.exposure = None;
    }

    fn exposure(&mut self) -> i32 {
        let len = self.raw.len();
        let level = self.raw.iter().map(|v| v.bg as i64).sum::<i64>() as f32 / len as f32;
        let avg = self
            .exposure
            .filter(|prev| {
                (prev - level).abs() < 20.
                    && self.previous.len() == len
                    && self
                        .previous
                        .iter()
                        .zip(&self.raw)
                        .filter(|(a, b)| a.abs_diff(b.bg) > 24)
                        .count()
                        * 8
                        <= len
            })
            .map_or(level, |v| v * 0.8 + level * 0.2);
        self.exposure = Some(avg);
        self.previous.clear();
        self.previous.extend(self.raw.iter().map(|v| v.bg));
        // 低照度下逐渐引入补偿，避免刚越过 64 级时整帧亮度反跳。
        let weight = ((level - 48.) / 32.).clamp(0., 1.);
        let delta = (256. * (avg - level) / level.max(1.)).clamp(-20., 20.);
        (256. + weight * delta).round() as i32
    }

    pub fn measure(
        &mut self,
        pixels: &[[u8; 4]],
        w: usize,
        opt: Options,
        parallel: bool,
    ) -> (i32, [i32; 3]) {
        let h = pixels.len() / w;
        if (w, h) != self.size || !opt.flicker {
            self.reset();
        }
        self.size = (w, h);
        if !(opt.needs_background() || opt.balance || opt.flicker) {
            return (256, [256; 3]);
        }
        let cols = w.div_ceil(TILE);
        self.cols = cols;
        self.raw.resize(cols * h.div_ceil(TILE), Cell::default());
        let sample = |(y, row): (usize, &mut [Cell])| {
            // 白平衡只需累加颜色。抑闪需要亮度分位数，但不需要计算纹理与置信度。
            if opt.needs_background() {
                sample_row::<true, false>(row, pixels, w, y, opt.balance)
            } else if opt.flicker {
                sample_row::<false, true>(row, pixels, w, y, opt.balance)
            } else {
                sample_row::<false, false>(row, pixels, w, y, true)
            }
        };
        let white = if parallel {
            self.raw
                .par_chunks_mut(cols)
                .enumerate()
                .map(sample)
                .reduce(White::default, White::merge)
        } else {
            self.raw
                .chunks_mut(cols)
                .enumerate()
                .map(sample)
                .fold(White::default(), White::merge)
        };
        let light = if opt.flicker { self.exposure() } else { 256 };
        let gains = white.gains(light, self.raw.len());
        if !opt.needs_background() {
            return (light, gains);
        }
        // 先把纸面和像素换算到同一曝光下，再查局部增益。历史只保存未校正的测量值。
        if light != 256 {
            let adjust = |v: i32| ((v * light + 128) >> 8).min(255);
            for cell in &mut self.raw {
                cell.bg = adjust(cell.bg);
                cell.range.low = adjust(cell.range.low);
                cell.range.high = adjust(cell.range.high);
            }
        }
        self.cells.resize(self.raw.len(), Cell::default());
        let filter = |(y, row): (usize, &mut [Cell])| {
            for (x, cell) in row.iter_mut().enumerate() {
                *cell = smooth(&self.raw, cols, x, y);
                if !(opt.paper || opt.shadow) {
                    cell.confidence = 256;
                }
            }
        };
        if parallel {
            self.cells.par_chunks_mut(cols).enumerate().for_each(filter);
        } else {
            self.cells.chunks_mut(cols).enumerate().for_each(filter);
        }
        (light, gains)
    }
}
