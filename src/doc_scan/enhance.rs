//! Cleaning the straightened sheet up (4419 Hexin `enhancePaperByPath` and
//! `enhancePhotoByPath`): the bare paper's colour is estimated over the sheet
//! and divided out, which takes shadows and the light's tint away.
//! 文本模式 then makes the paper white and the writing black, in grey; 彩色模式
//! keeps the colours, a little stronger.

use super::{Kind, Pixels, packed_bgra};

/// The sheet is measured in blocks of about this share of its long side.
const BLOCKS: usize = 40;
/// In a block, the paper is the brightest tenth of the pixels taken.
const PAPER_SHARE: f32 = 0.9;
/// A block says nothing about the paper unless this share of its pixels is
/// taken.
const MIN_TAKEN: f32 = 0.1;
/// 彩色照片延伸到边缘时，灰阶色块的跳变通常比纸面阴影更陡。
const EDGE_LUMA_JUMP: f32 = 24.0;

/// `flat` cleaned up as `kind` asks.
pub fn enhance(flat: &Pixels, kind: Kind) -> Pixels {
    let Some(src) = packed_bgra(flat) else {
        return flat.clone();
    };
    let (w, h) = (flat.width as usize, flat.height as usize);
    let mut data = vec![255u8; src.len()];
    match kind {
        Kind::Text => {
            // Every pixel counts: in grey, a tinted patch may go white too.
            let paper = Backdrop::of(src, w, h, false);
            let curve = Curve::new(0.35, 0.88, 1.6);
            for y in 0..h {
                for x in 0..w {
                    let i = (y * w + x) * 4;
                    let p = &src[i..i + 3];
                    let lum = luma([p[0] as f32, p[1] as f32, p[2] as f32]);
                    let v = curve.at(lum / luma(paper.at(x, y)));
                    data[i..i + 3].fill(v);
                }
            }
        }
        Kind::Color => {
            // 从边缘估计纸面，让大片中性灰的图像内容保留明暗。
            let paper = Backdrop::of(src, w, h, true);
            let curve = Curve::new(0.06, 0.94, 1.1);
            for y in 0..h {
                for x in 0..w {
                    let i = (y * w + x) * 4;
                    let bg = paper.at(x, y);
                    let c: [f32; 3] =
                        std::array::from_fn(|k| curve.at(src[i + k] as f32 / bg[k]) as f32);
                    let grey = luma(c);
                    for k in 0..3 {
                        data[i + k] = (grey + (c[k] - grey) * 1.2).round().clamp(0.0, 255.0) as u8;
                    }
                }
            }
        }
    }
    Pixels {
        data,
        width: flat.width,
        height: flat.height,
    }
}

/// Brightness of a BGR colour.
fn luma(c: [f32; 3]) -> f32 {
    0.114 * c[0] + 0.587 * c[1] + 0.299 * c[2]
}

/// The colour the bare paper has over the sheet, as BGR, measured on a grid
/// of blocks and interpolated between their centres.
struct Backdrop {
    block: usize,
    gw: usize,
    gh: usize,
    v: Vec<[f32; 3]>,
}

impl Backdrop {
    /// 彩色模式只从边缘的中性像素估计纸面。
    fn of(src: &[u8], w: usize, h: usize, color: bool) -> Self {
        let block = (w.max(h) / BLOCKS).max(8);
        let (gw, gh) = (w.div_ceil(block), h.div_ceil(block));
        let mut cells: Vec<Option<[f32; 3]>> = vec![None; gw * gh];
        let mut hist = [0u32; 256];
        for by in 0..gh {
            for bx in 0..gw {
                if color && bx > 0 && bx + 1 < gw && by > 0 && by + 1 < gh {
                    continue;
                }
                let (x0, y0) = (bx * block, by * block);
                let (x1, y1) = ((x0 + block).min(w), (y0 + block).min(h));
                let pixels = || {
                    (y0..y1).flat_map(move |y| {
                        src[(y * w + x0) * 4..(y * w + x1) * 4]
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .filter(move |p| {
                                let (hi, lo) = (p[0].max(p[1]).max(p[2]), p[0].min(p[1]).min(p[2]));
                                !color || (hi - lo) as f32 <= 0.2 * hi as f32 + 8.0
                            })
                    })
                };
                hist.fill(0);
                let mut taken = 0u32;
                for p in pixels() {
                    hist[luma([p[0] as f32, p[1] as f32, p[2] as f32]) as usize] += 1;
                    taken += 1;
                }
                let all = ((x1 - x0) * (y1 - y0)) as f32;
                if taken == 0 || (taken as f32) < all * MIN_TAKEN {
                    continue;
                }
                let target = (taken as f32 * PAPER_SHARE) as u32;
                let mut seen = 0;
                let mut level = 255;
                for (l, &c) in hist.iter().enumerate() {
                    seen += c;
                    if seen > target {
                        level = l;
                        break;
                    }
                }
                let (mut sum, mut count) = ([0f32; 3], 0f32);
                for p in pixels() {
                    if luma([p[0] as f32, p[1] as f32, p[2] as f32]) as usize >= level {
                        for k in 0..3 {
                            sum[k] += p[k] as f32;
                        }
                        count += 1.0;
                    }
                }
                cells[by * gw + bx] = Some(sum.map(|s| s / count.max(1.0)));
            }
        }
        let around = |x: usize, y: usize| {
            (y.saturating_sub(1)..(y + 2).min(gh)).flat_map(move |ny| {
                (x.saturating_sub(1)..(x + 2).min(gw)).map(move |nx| ny * gw + nx)
            })
        };
        if color
            && cells.iter().enumerate().any(|(i, cell)| {
                cell.is_some_and(|c| {
                    around(i % gw, i / gw)
                        .filter_map(|j| cells[j])
                        .any(|d| (luma(c) - luma(d)).abs() > EDGE_LUMA_JUMP)
                })
            })
        {
            // 色块铺到纸边时，整张图沿用同一白平衡。
            let white = cells
                .iter()
                .copied()
                .flatten()
                .max_by(|a, b| luma(*a).total_cmp(&luma(*b)));
            cells.fill(white);
        }
        // Blocks with no paper take their neighbours', spreading inwards.
        if cells.iter().all(Option::is_none) {
            cells.fill(Some([255.0; 3]));
        }
        while cells.iter().any(Option::is_none) {
            let was = cells.clone();
            for (i, cell) in cells.iter_mut().enumerate().filter(|(_, c)| c.is_none()) {
                let known: Vec<[f32; 3]> = around(i % gw, i / gw).filter_map(|j| was[j]).collect();
                if !known.is_empty() {
                    let n = known.len() as f32;
                    *cell = Some(std::array::from_fn(|k| {
                        known.iter().map(|c| c[k]).sum::<f32>() / n
                    }));
                }
            }
        }
        let cells: Vec<[f32; 3]> = cells.into_iter().flatten().collect();
        // A block mostly writing borrows the brightest neighbour; then smooth.
        let brightest: Vec<[f32; 3]> = (0..gw * gh)
            .map(|i| {
                around(i % gw, i / gw)
                    .map(|j| cells[j])
                    .max_by(|a, b| luma(*a).total_cmp(&luma(*b)))
                    .unwrap_or(cells[i])
            })
            .collect();
        let v = (0..gw * gh)
            .map(|i| {
                let near: Vec<[f32; 3]> = around(i % gw, i / gw).map(|j| brightest[j]).collect();
                let n = near.len() as f32;
                std::array::from_fn(|k| (near.iter().map(|c| c[k]).sum::<f32>() / n).max(16.0))
            })
            .collect();
        Self { block, gw, gh, v }
    }

    fn at(&self, x: usize, y: usize) -> [f32; 3] {
        let fx = ((x as f32 + 0.5) / self.block as f32 - 0.5).clamp(0.0, (self.gw - 1) as f32);
        let fy = ((y as f32 + 0.5) / self.block as f32 - 0.5).clamp(0.0, (self.gh - 1) as f32);
        let (x0, y0) = (fx as usize, fy as usize);
        let (x1, y1) = ((x0 + 1).min(self.gw - 1), (y0 + 1).min(self.gh - 1));
        let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
        let g = |x: usize, y: usize| self.v[y * self.gw + x];
        std::array::from_fn(|k| {
            let top = g(x0, y0)[k] * (1.0 - tx) + g(x1, y0)[k] * tx;
            let bottom = g(x0, y1)[k] * (1.0 - tx) + g(x1, y1)[k] * tx;
            top * (1.0 - ty) + bottom * ty
        })
    }
}

/// From brightness over the paper's to output: black up to `black`, white
/// from `white`, bent by `gamma` between, looked up in steps of 1/1024.
struct Curve(Vec<u8>);

impl Curve {
    fn new(black: f32, white: f32, gamma: f32) -> Self {
        Self(
            (0..=1536)
                .map(|i| {
                    let t = ((i as f32 / 1024.0 - black) / (white - black)).clamp(0.0, 1.0);
                    (255.0 * t.powf(gamma)).round() as u8
                })
                .collect(),
        )
    }

    fn at(&self, ratio: f32) -> u8 {
        self.0[((ratio.max(0.0) * 1024.0) as usize).min(self.0.len() - 1)]
    }
}

#[cfg(test)]
mod tests {
    use super::super::rectify;
    use super::super::synth::{self, Content, Sheet};
    use super::*;
    use crate::doc_scan::Quad;

    fn px(p: &Pixels, x: usize, y: usize) -> [u8; 3] {
        let i = (y * p.width as usize + x) * 4;
        [p.data[i], p.data[i + 1], p.data[i + 2]]
    }

    #[test]
    fn text_mode_makes_shaded_paper_white_and_writing_black() {
        let mut s = Sheet::upright(0.0, 0.0, 480.0, 360.0);
        s.light = 0.55;
        let picture = synth::picture(480, 360, &s, 9);
        let flat = rectify(&picture, &Quad(s.corners)).unwrap();
        let out = enhance(&flat, Kind::Text);
        let (w, h) = (out.width as usize, out.height as usize);
        let (mut paper, mut ink) = (vec![], vec![]);
        for y in (4..h - 4).step_by(3) {
            for x in (4..w - 4).step_by(3) {
                let (u, v) = (x as f32 / w as f32, y as f32 / h as f32);
                let c = px(&out, x, y);
                assert!(c[0] == c[1] && c[1] == c[2], "grey");
                // Clear of the words' edges.
                let same =
                    |du: f32, dv: f32| Content::is_ink(u + du, v + dv) == Content::is_ink(u, v);
                if [(-0.006, 0.0), (0.006, 0.0), (0.0, -0.006), (0.0, 0.006)]
                    .iter()
                    .all(|&(a, b)| same(a, b))
                {
                    if Content::is_ink(u, v) {
                        ink.push(c[0]);
                    } else {
                        paper.push(c[0]);
                    }
                }
            }
        }
        let at = |v: &mut Vec<u8>, p: f32| {
            v.sort();
            v[(v.len() as f32 * p) as usize]
        };
        assert!(
            at(&mut paper, 0.02) >= 235,
            "paper turns white even in the shade"
        );
        assert!(at(&mut ink, 0.98) <= 60, "writing turns black");
    }

    #[test]
    fn colour_mode_keeps_the_colours_and_lifts_the_shade() {
        let s = Sheet {
            corners: [(0.0, 0.0), (400.0, 0.0), (400.0, 300.0), (0.0, 300.0)],
            content: Content::Quarters,
            light: 0.6,
        };
        let picture = synth::picture(400, 300, &s, 3);
        let flat = rectify(&picture, &Quad(s.corners)).unwrap();
        let out = enhance(&flat, Kind::Color);
        let strongest = |c: [u8; 3]| (0..3).max_by_key(|&k| c[k]).unwrap();
        for ((x, y), colour) in [(120, 100), (280, 100), (280, 200), (120, 200)]
            .into_iter()
            .zip(Content::QUARTERS)
        {
            let c = px(&out, x, y);
            assert_eq!(strongest(c), strongest(colour), "at {x},{y}: {c:?}");
        }
        // The margin was grey in the shade on the left; now it is white.
        let margin = px(&out, 10, 150);
        assert!(margin.iter().all(|&v| v >= 235), "{margin:?}");
        assert!(px(&flat, 10, 150).iter().all(|&v| v < 180));
        // And the shaded quarter is as bright as it would be in full light.
        let sum = |c: [u8; 3]| c.iter().map(|&v| v as i32).sum::<i32>();
        assert!(sum(px(&out, 100, 200)) * 10 >= sum(px(&flat, 100, 200)) * 13);
    }

    #[test]
    fn colour_mode_keeps_large_grey_steps_with_or_without_a_margin() {
        let (width, height) = (320, 240);
        for margin in [0, 16] {
            let mut p = Pixels {
                data: Vec::new(),
                width,
                height,
            };
            for y in 0..height {
                for x in 0..width {
                    let level = if x < margin
                        || x >= width - margin
                        || y < margin
                        || y >= height - margin
                    {
                        235
                    } else {
                        [48, 96, 144, 192][(x / (width / 4)) as usize]
                    };
                    p.data.extend_from_slice(&[level, level, level, 255]);
                }
            }
            let out = enhance(&p, Kind::Color);
            let grey = [40, 120, 200, 280].map(|x| px(&out, x, 120)[0]);
            assert!(
                grey.windows(2)
                    .all(|pair| pair[1].saturating_sub(pair[0]) >= 30),
                "{grey:?}"
            );
        }
    }

    #[test]
    fn an_empty_picture_is_left_alone() {
        let empty = Pixels {
            data: vec![],
            width: 0,
            height: 0,
        };
        assert_eq!(enhance(&empty, Kind::Text), empty);
    }
}
