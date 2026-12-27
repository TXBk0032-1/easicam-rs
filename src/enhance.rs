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
    fn needs_background(self) -> bool {
        self.paper || self.shadow || self.contrast
    }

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

mod grid;
#[cfg(target_arch = "x86_64")]
mod x86;

use grid::{Cell, Grid, Range, TILE};
use rayon::prelude::*;
use std::sync::OnceLock;

#[derive(Default)]
pub struct Processor {
    grid: Grid,
    luma: Vec<u8>,
    tone: Vec<i8>,
    tone_settings: Option<(bool, bool, bool)>,
}

fn grey([b, g, r, _]: [u8; 4]) -> i32 {
    (i32::from(b) + 2 * i32::from(g) + i32::from(r)) >> 2
}

fn worker_limit(available: usize, restricted: Option<usize>) -> usize {
    // 显式限制到少数处理器时以可用掩码为准，不在双核环境再退到单线程。
    if let Some(limit) = restricted {
        return available.min(limit).min(6);
    }
    available.saturating_sub(1).min(6)
}

fn restricted_affinity() -> Option<usize> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessAffinityMask};
        // Windows 上 available_parallelism 可能仍为整机核数。跨处理器组时掩码可能为零。
        let (mut process, mut system) = (0, 0);
        if unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut process, &mut system) } != 0
            && process != 0
            && process != system
        {
            return Some(process);
        }
    }
    None
}

// 仅在外部明确限制到每个工作线程恰好一个逻辑核时分配，正常启动交给系统调度。
#[cfg(any(windows, test))]
fn worker_affinity(mask: Option<usize>, workers: usize, index: usize) -> Option<usize> {
    let allowed = mask.filter(|m| m.count_ones() as usize == workers)?;
    (0..usize::BITS)
        .map(|bit| 1usize << bit)
        .filter(|bit| allowed & bit != 0)
        .nth(index)
}

// 高清拍照与直播共用有界线程池，不让两路各自占满所有核心。
fn workers() -> Option<&'static rayon::ThreadPool> {
    static POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        let mask = restricted_affinity();
        let n = worker_limit(
            std::thread::available_parallelism().ok()?.get(),
            mask.map(|m| m.count_ones() as usize),
        );
        if n < 2 {
            return None;
        }
        let builder = rayon::ThreadPoolBuilder::new()
            .num_threads(n)
            .thread_name(|i| format!("enhance-{i}"));
        #[cfg(windows)]
        let builder = builder.start_handler(move |i| {
            use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadAffinityMask};
            if let Some(bit) = worker_affinity(mask, n, i) {
                // 只约束当前工作线程。若进程掩码已改变而调用失败，保留系统安排。
                unsafe {
                    SetThreadAffinityMask(GetCurrentThread(), bit);
                }
            }
        });
        builder.build().ok()
    })
    .as_ref()
}

impl Processor {
    pub fn apply(&mut self, data: &mut [u8], w: usize, opt: Options) {
        let (pixels, rem) = data.as_chunks_mut::<4>();
        if !opt.enabled
            || w < 8
            || !rem.is_empty()
            || !pixels.len().is_multiple_of(w)
            || pixels.len() / w < 8
            || !(opt.balance
                || opt.paper
                || opt.shadow
                || opt.contrast
                || opt.sharpen
                || opt.flicker)
        {
            self.grid.reset();
            return;
        }
        if pixels.len() >= 512 * 1024
            && let Some(pool) = workers()
        {
            pool.install(|| self.process(pixels, w, opt, true, Kernel::detect()));
        } else {
            self.process(pixels, w, opt, false, Kernel::detect());
        }
    }

    fn process(
        &mut self,
        pixels: &mut [[u8; 4]],
        w: usize,
        opt: Options,
        parallel: bool,
        kernel: Kernel,
    ) {
        let (light, gains) = self.grid.measure(pixels, w, opt, parallel);
        if gains == [256; 3] && !(opt.paper || opt.shadow || opt.contrast || opt.sharpen) {
            return;
        }
        if opt.needs_background() {
            self.prepare_tone(opt);
        }
        // 锐化需要相邻行的原始亮度。只在开启时保留这一份只读快照。
        if opt.sharpen {
            self.luma.resize(pixels.len(), 0);
            let fill = |(dst, src): (&mut [u8], &[[u8; 4]])| {
                #[cfg(target_arch = "x86_64")]
                let used = if matches!(kernel, Kernel::Avx2) {
                    // 安全性：内核已检测 AVX2，只处理完整的 32 像素块。
                    unsafe { x86::luma(dst, src) }
                } else {
                    0
                };
                #[cfg(not(target_arch = "x86_64"))]
                let used = 0;
                for (v, p) in dst[used..].iter_mut().zip(&src[used..]) {
                    *v = grey(*p) as u8;
                }
            };
            if parallel {
                self.luma
                    .par_chunks_mut(32768)
                    .zip(pixels.par_chunks(32768))
                    .for_each(fill);
            } else {
                fill((&mut self.luma, pixels));
            }
        }
        let pass = Pass {
            grid: &self.grid,
            tone: if opt.needs_background() {
                &self.tone
            } else {
                &[]
            },
            luma: if opt.sharpen { &self.luma } else { &[] },
            gains,
            light,
            protect: opt.protect,
            neutral: opt.balance && opt.paper,
            kernel,
        };
        if parallel {
            // 每个任务独占连续行，列方向顺序读写，跨任务只共享只读数据。
            pixels
                .par_chunks_mut(w)
                .with_min_len(16)
                .enumerate()
                .for_each(|(y, row)| pass.row(y, row));
        } else {
            for (y, row) in pixels.chunks_exact_mut(w).enumerate() {
                pass.row(y, row);
            }
        }
    }

    fn prepare_tone(&mut self, opt: Options) {
        let key = (opt.paper, opt.shadow, opt.contrast);
        if self.tone_settings == Some(key) {
            return;
        }
        // AVX2 从一个字节下标读取 4 字节，只用低字节；末端补齐最后一次读取。
        self.tone.resize(256 * 256 + 3, 0);
        for bg in 49i32..=255 {
            let weight = (bg - 48).min(64);
            // 开启阴影时放宽暗纸的补偿上限。直接叠加两个增益会使亮纸反而变暗。
            let lift = if opt.paper {
                let cap = if opt.shadow {
                    64
                } else {
                    30 + (bg - 120).clamp(0, 42) * 4 / 5
                };
                ((239 - bg) * 9 / 10).clamp(-8, cap)
            } else if opt.shadow {
                ((212 - bg) / 2).clamp(0, 36)
            } else {
                0
            };
            let mut previous = 0;
            for l in 0..=255 {
                let mut d = lift * l.min(bg) / bg;
                if opt.paper {
                    let delta = bg - l;
                    let faint = (delta / 2).min((36 - delta) / 5).clamp(0, 5);
                    d += faint * (bg - 120).clamp(0, 48) / 48;
                }
                if opt.contrast {
                    d -= ((bg - l - 8) / 5).clamp(0, 22);
                }
                let value = (l + ((d * weight + 32) >> 6)).max(previous);
                self.tone[(bg * 256 + l) as usize] = (value - l) as i8;
                previous = value;
            }
        }
        self.tone_settings = Some(key);
    }
}

#[derive(Clone, Copy)]
enum Kernel {
    Scalar,
    #[cfg(target_arch = "x86_64")]
    Avx2,
}

impl Kernel {
    fn detect() -> Self {
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2") {
            return Self::Avx2;
        }
        Self::Scalar
    }
}

struct Pass<'a> {
    grid: &'a Grid,
    tone: &'a [i8],
    luma: &'a [u8],
    gains: [i32; 3],
    light: i32,
    protect: bool,
    neutral: bool,
    kernel: Kernel,
}

// 两个网格中心之间，以 10 位小数递增，避免逐像素定位与双线性乘法。
#[derive(Clone, Copy, Default)]
struct Ramp {
    start: i32,
    step: i32,
}
impl Ramp {
    fn new(left: i32, right: i32) -> Self {
        Self {
            start: left * TILE as i32 + 512,
            step: right - left,
        }
    }

    fn at(self, i: usize) -> i32 {
        (self.start + i as i32 * self.step) >> 10
    }
}

#[derive(Default, Clone, Copy)]
struct Surface {
    bg: Ramp,
    confidence: Ramp,
    range: Range,
}

impl Surface {
    // 平缓区域仍做双线性插值。在大亮差处只校正接近两种底色的像素，
    // 使分界跟随原图，远离两端亮度的笔迹沿用原来的背景估计。
    fn background(self, i: usize, norm: i32) -> i32 {
        let bg = self.bg.at(i);
        let Range { low, high } = self.range;
        let delta = high - low;
        if delta <= 20 {
            return bg;
        }
        let anchor = if norm * 2 < low + high { low } else { high };
        let radius = (delta / 2).min(24);
        let weight = (radius - (anchor - norm).abs()).clamp(0, 16) * (delta - 20).min(16);
        bg + (((anchor - bg) * weight + 128) >> 8)
    }
}

impl Pass<'_> {
    fn row(&self, y: usize, row: &mut [[u8; 4]]) {
        #[cfg(target_arch = "x86_64")]
        if matches!(self.kernel, Kernel::Avx2) {
            // 在行首选择 AVX2，让每行的多个分段共用向量常量与寄存器。
            unsafe {
                self.row_avx2(y, row);
            }
            return;
        }
        self.row_impl::<false, false>(y, row);
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn row_avx2(&self, y: usize, row: &mut [[u8; 4]]) {
        if self.neutral && self.protect && self.light == 256 && self.luma.is_empty() {
            self.row_impl::<true, true>(y, row);
        } else {
            self.row_impl::<true, false>(y, row);
        }
    }

    #[inline(always)]
    fn row_impl<const SIMD: bool, const PAPER: bool>(&self, y: usize, row: &mut [[u8; 4]]) {
        let w = row.len();
        // 只有全局增益或锐化时整行处理，跳过背景插值和查表。
        if self.tone.is_empty() {
            self.span::<false, SIMD, false>(row, y * w, w, Surface::default());
            return;
        }
        let v = y.saturating_sub(TILE / 2);
        let cols = self.grid.cols;
        let top = v / TILE * cols;
        let bottom = (top + cols).min(self.grid.cells.len() - cols);
        let dy = (v % TILE) as i32;
        let vertical = |x: usize| {
            let a = self.grid.cells[top + x];
            let b = self.grid.cells[bottom + x];
            let mix = |a: i32, b: i32| a * TILE as i32 + (b - a) * dy;
            Cell {
                bg: mix(a.bg, b.bg),
                confidence: mix(a.confidence, b.confidence),
                range: a.range.union(b.range),
            }
        };
        let mut left = vertical(0);
        let mut x = 0;
        for col in 0..=cols {
            let end = (TILE / 2 + col * TILE).min(w);
            let right = vertical(col.min(cols - 1));
            let surface = Surface {
                bg: Ramp::new(left.bg, right.bg),
                confidence: Ramp::new(left.confidence, right.confidence),
                range: left.range.union(right.range),
            };
            self.span::<true, SIMD, PAPER>(&mut row[x..end], y * w + x, w, surface);
            if end == w {
                break;
            }
            left = right;
            x = end;
        }
    }

    #[inline(always)]
    fn span<const LOCAL: bool, const SIMD: bool, const PAPER: bool>(
        &self,
        span: &mut [[u8; 4]],
        start: usize,
        w: usize,
        surface: Surface,
    ) {
        #[cfg(target_arch = "x86_64")]
        let used = if SIMD {
            // 安全性：仅 row_avx2 会实例化 SIMD 路径，span 为本行内的完整像素。
            unsafe {
                if surface.range.high - surface.range.low <= 20 {
                    self.avx2::<LOCAL, PAPER, false>(span, start, w, surface)
                } else {
                    self.avx2::<LOCAL, PAPER, true>(span, start, w, surface)
                }
            }
        } else {
            0
        };
        #[cfg(not(target_arch = "x86_64"))]
        let used = 0;
        for (i, p) in span.iter_mut().enumerate().skip(used) {
            self.pixel::<LOCAL>(p, start + i, w, surface, i);
        }
    }

    fn pixel<const LOCAL: bool>(
        &self,
        pixel: &mut [u8; 4],
        i: usize,
        w: usize,
        surface: Surface,
        offset: usize,
    ) {
        let [b, g, r, a] = *pixel;
        let chroma = if self.protect {
            i32::from(b.max(g).max(r) - b.min(g).min(r))
        } else {
            0
        };
        if chroma >= 80 {
            return;
        }
        let l = grey(*pixel);
        let mut d = if LOCAL {
            let norm = ((l * self.light + 128) >> 8).min(255);
            let bg = surface.background(offset, norm);
            let confidence = surface.confidence.at(offset);
            (i32::from(self.tone[(bg * 256 + norm) as usize]) * confidence + 128) >> 8
        } else {
            0
        };
        if !self.luma.is_empty()
            && i >= w
            && i + w < self.luma.len()
            && !i.is_multiple_of(w)
            && i % w != w - 1
        {
            let at = |k: usize| i32::from(self.luma[k]);
            let edge = 4 * l - at(i - 1) - at(i + 1) - at(i - w) - at(i + w);
            if edge.abs() > 16 {
                d += (edge / 8).clamp(-16, 16);
            }
        }
        let mut out = [b, g, r].map(i32::from);
        for (c, gain) in out.iter_mut().zip(self.gains) {
            *c = (((*c * gain + 128) >> 8) + d).clamp(0, 255);
        }
        if self.neutral && l > 136 {
            let [b, g, r] = out;
            let spread = b.max(g).max(r) - b.min(g).min(r);
            let strength = (32 - spread).max(0) * (l - 136).min(64);
            let avg = (b + 2 * g + r) >> 2;
            for c in &mut out {
                *c += ((avg - *c) * strength + 1024) >> 11;
            }
        }
        if chroma <= 32 {
            *pixel = [out[0] as u8, out[1] as u8, out[2] as u8, a];
            return;
        }
        let weight = 80 - chroma;
        for (dst, enhanced) in pixel[..3].iter_mut().zip(out) {
            *dst = ((enhanced * weight + i32::from(*dst) * (48 - weight) + 24) / 48) as u8;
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
    fn white_balance_fades_in_when_a_whole_surface_crosses_the_threshold() {
        let mut processor = Processor::default();
        let options = Options {
            enabled: true,
            paper: false,
            protect: false,
            ..Default::default()
        };
        for scan in [true, false] {
            let mut last = None::<[u8; 4]>;
            for i in 0..=18 {
                let color = if scan {
                    [111 + i, 126 + i, 141 + i, 81]
                } else {
                    [150, 180, 210 - i, 81]
                };
                let mut pixels = color.repeat(32 * 32);
                processor.apply(&mut pixels, 32, options);
                let p = pixels.as_chunks::<4>().0[0];
                if let Some(prev) = last {
                    assert!(
                        p.iter().zip(prev).all(|(a, b)| a.abs_diff(b) <= 4),
                        "{prev:?} -> {p:?}"
                    );
                }
                last = Some(p);
            }
        }
        assert!(processor.tone.is_empty() && processor.grid.cells.is_empty());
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

    #[test]
    fn flicker_compensation_does_not_reverse_brightness_near_64() {
        let options = Options {
            enabled: true,
            balance: false,
            paper: false,
            flicker: true,
            ..Default::default()
        };
        for levels in [[50, 64, 65], [63, 64, 65], [75, 65, 64]] {
            let mut proc = Processor::default();
            let output = levels.map(|v| {
                let mut pixels = [v, v, v, 255].repeat(64 * 32);
                proc.apply(&mut pixels, 64, options);
                pixels[0]
            });
            assert!(
                output[1].abs_diff(output[2]) <= 1,
                "{levels:?} -> {output:?}"
            );
            if levels[1] < levels[2] {
                assert!(output[1] <= output[2], "{levels:?} -> {output:?}");
            } else {
                assert!(output[1] >= output[2], "{levels:?} -> {output:?}");
            }
        }
    }

    #[test]
    fn paper_lift_has_no_halo_at_horizontal_or_vertical_light_steps() {
        let options = Options {
            enabled: true,
            ..Default::default()
        };
        let mut proc = Processor::default();
        for (w, h) in [(96, 64), (64, 96)] {
            for split in [1, 17, 31, 32, 38, 63, 64, 79, 95] {
                for reverse in [false, true] {
                    let dark = |i: usize| ((if w > h { i % w } else { i / w }) < split) ^ reverse;
                    let mut pixels: Vec<_> = (0..w * h)
                        .map(|i| {
                            let v = if dark(i) { 120 } else { 230 };
                            [v, v, v, 123]
                        })
                        .collect();
                    proc.process(&mut pixels, w, options, false, Kernel::detect());
                    for (i, pixel) in pixels.iter().enumerate() {
                        let v = if dark(i) { 150 } else { 238 };
                        assert_eq!(
                            *pixel,
                            [v, v, v, 123],
                            "w={w} split={split} i={i} reverse={reverse}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn worker_count_respects_restricted_process_affinity() {
        assert_eq!(worker_limit(32, Some(1)), 1);
        assert_eq!(worker_limit(32, Some(2)), 2);
        assert_eq!(worker_limit(32, Some(4)), 4);
        assert_eq!(worker_limit(2, Some(4)), 2);
        assert_eq!(worker_limit(32, Some(12)), 6);
        assert_eq!(worker_limit(4, None), 3);
        let mask = Some(0b1010010);
        assert_eq!(worker_affinity(mask, 3, 0), Some(0b10));
        assert_eq!(worker_affinity(mask, 3, 1), Some(0b10000));
        assert_eq!(worker_affinity(mask, 3, 2), Some(0b1000000));
        assert_eq!(worker_affinity(mask, 3, 3), None);
        assert_eq!(worker_affinity(mask, 2, 0), None);
        assert_eq!(worker_affinity(None, 6, 0), None);
    }

    #[test]
    fn combined_tone_is_monotone_and_exposure_is_applied_once() {
        let mut proc = Processor::default();
        for shadow in [false, true] {
            let mut o = Options {
                enabled: true,
                shadow,
                ..Default::default()
            };
            let mut run = |v: u8, w, options| {
                let mut data = [v, v, v, 255].repeat(w * 9);
                proc.apply(&mut data, w, options);
                data[0]
            };
            let mut last = 0;
            for v in 0..=255 {
                let out = run(v, 16, o);
                assert!(out >= last, "输入 {v}，上一档 {last}，本档 {out}");
                last = out;
            }
            o.flicker = true;
            let levels = [190, 200, 190, 200, 190, 200].map(|v| run(v, 16, o));
            assert!(
                levels.windows(2).all(|v| v[0].abs_diff(v[1]) <= 1),
                "{levels:?}"
            );
            // 即使网格数量相同，分辨率改变也不能继承前一帧的曝光值。
            assert_eq!(
                run(205, 17, o),
                run(
                    205,
                    17,
                    Options {
                        flicker: false,
                        ..o
                    }
                )
            );
        }
    }

    #[test]
    fn paper_weights_preserve_objects_and_smooth_small_variations() {
        let (w, h) = (32 * 9, 64);
        let mut p = [170, 170, 170, 255].repeat(w * h);
        for row in p.chunks_exact_mut(w * 4) {
            row[64 * 4..96 * 4].fill(178);
            for px in row[128 * 4..192 * 4].as_chunks_mut::<4>().0 {
                px.copy_from_slice(&[90, 90, 90, 255]);
            }
            for px in row[192 * 4..].as_chunks_mut::<4>().0 {
                px.copy_from_slice(&[73, 102, 130, 255]);
            }
        }
        let mut proc = Processor::default();
        proc.apply(
            &mut p,
            w,
            Options {
                enabled: true,
                balance: false,
                ..Default::default()
            },
        );
        let grid = &proc.grid.cells;
        assert!((170..178).contains(&grid[2].bg));
        assert_eq!(grid[4].bg, 90);
        assert_eq!(grid[1].confidence, 256);
        assert!(grid[7].confidence < 32);
        assert!(p[4 * 48] > 220);
        assert!(p[4 * 240].abs_diff(73) <= 2);
    }

    #[test]
    fn scalar_and_accelerated_rows_match_including_edges_and_alpha() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let (mut scalar, mut fast) = (Processor::default(), Processor::default());
        let mut seed = 21u32;
        let mut next = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 24) as u8
        };
        for (w, h) in [(8, 8), (17, 23), (32, 65), (99, 36), (259, 129)] {
            let mut src: Vec<_> = (0..w * h)
                .map(|_| {
                    let l = next();
                    [
                        l,
                        l.saturating_add(next() % 45),
                        l.saturating_sub(next() % 60),
                        next(),
                    ]
                })
                .collect();
            src[..8].fill([255; 4]);
            for flags in [
                0, 1, 2, 3, 4, 7, 8, 9, 15, 31, 37, 40, 47, 63, 64, 100, 101, 127,
            ] {
                let o = Options {
                    enabled: true,
                    paper: flags & 1 != 0,
                    contrast: flags & 2 != 0,
                    balance: flags & 4 != 0,
                    sharpen: flags & 8 != 0,
                    shadow: flags & 16 != 0,
                    protect: flags & 32 != 0,
                    flicker: flags & 64 != 0,
                };
                for delta in [0, 6] {
                    let mut a = src.clone();
                    for p in &mut a {
                        for c in &mut p[..3] {
                            *c = c.saturating_add(delta);
                        }
                    }
                    let mut b = a.clone();
                    scalar.process(&mut a, w, o, false, Kernel::Scalar);
                    pool.install(|| fast.process(&mut b, w, o, true, Kernel::detect()));
                    if o.sharpen {
                        assert_eq!(scalar.luma, fast.luma, "w={w} flags={flags}");
                    }
                    for (i, (pa, pb)) in a.iter().zip(&b).enumerate() {
                        assert_eq!(pa, pb, "w={w} i={i} flags={flags}");
                        assert_eq!(pa[3], src[i][3]);
                    }
                }
            }
        }
    }
}
