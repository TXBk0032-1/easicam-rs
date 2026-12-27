//! 每组处理 8 个 BGRA 像素。亮度索引用 32 位，通道混合用成对的 16 位整数。
use super::{Pass, Ramp, Range, Surface};
use std::arch::x86_64::*;

/// 锐化使用整帧未修改的亮度。每次从 32 个 BGRA 像素生成 32 个亮度值。
#[target_feature(enable = "avx2")]
pub(super) unsafe fn luma(dst: &mut [u8], src: &[[u8; 4]]) -> usize {
    let dst = dst.as_chunks_mut::<32>().0;
    let src = src.as_chunks::<32>().0;
    let weights = _mm256_set1_epi32(0x0001_0201);
    let order = _mm256_setr_epi32(0, 4, 1, 5, 2, 6, 3, 7);
    for (out, block) in dst.iter_mut().zip(src) {
        let groups = block.as_chunks::<8>().0;
        let pairs = |i: usize| {
            // 每组恰好 32 字节。两项分别是 B+2G 和 R，合计最大 1020。
            let bgra = unsafe { _mm256_loadu_si256(groups[i].as_ptr().cast()) };
            _mm256_maddubs_epi16(bgra, weights)
        };
        let grey = |a, b| _mm256_srli_epi16::<2>(_mm256_hadd_epi16(a, b));
        let packed = _mm256_packus_epi16(grey(pairs(0), pairs(1)), grey(pairs(2), pairs(3)));
        // 水平求和与压缩分别在两个 128 位半区内完成，按原像素顺序写回。
        let pixels = _mm256_permutevar8x32_epi32(packed, order);
        unsafe { _mm256_storeu_si256(out.as_mut_ptr().cast(), pixels) };
    }
    dst.len().min(src.len()) * 32
}

impl Pass<'_> {
    /// 调用前已检测 AVX2。span 不跨行，start 是它在原始帧内的像素下标。
    #[target_feature(enable = "avx2")]
    #[inline]
    pub(super) unsafe fn avx2<const LOCAL: bool, const PAPER: bool, const EDGE: bool>(
        &self,
        span: &mut [[u8; 4]],
        start: usize,
        w: usize,
        surface: Surface,
    ) -> usize {
        let splat = |v| _mm256_set1_epi32(v);
        let add = _mm256_add_epi32;
        let sub = _mm256_sub_epi32;
        // 每个 32 位槽内的两个因数都在 i16 范围内，且至少一个非负，
        // 所以高半字的积恒为零。用一次成对乘加得到完整的 32 位积。
        let mul = _mm256_madd_epi16;
        let min = _mm256_min_epi32;
        let max = _mm256_max_epi32;
        let clamp = |a, lo, hi| min(max(a, splat(lo)), splat(hi));
        let words = |v| _mm256_set1_epi16(v);
        let sum = _mm256_add_epi16;
        let diff = _mm256_sub_epi16;
        let delta = _mm256_subs_epu16;
        let pair = |v| {
            _mm256_shuffle_epi8(
                v,
                _mm256_broadcastsi128_si256(_mm_setr_epi8(
                    0, 1, 0, 1, 4, 5, 4, 5, 8, 9, 8, 9, 12, 13, 12, 13,
                )),
            )
        };
        let swap = |v| {
            _mm256_shuffle_epi8(
                v,
                _mm256_broadcastsi128_si256(_mm_setr_epi8(
                    2, -1, 0, -1, 6, -1, 4, -1, 10, -1, 8, -1, 14, -1, 12, -1,
                )),
            )
        };
        let spread = |br, rb, gg| {
            diff(
                _mm256_max_epi16(_mm256_max_epi16(br, rb), gg),
                _mm256_min_epi16(_mm256_min_epi16(br, rb), gg),
            )
        };
        // mulhrs(a,b) = (a*b + 16384) >> 15。先减单位增益，所有乘数均可由 i16 表示。
        let [bk, gk, rk] = self.gains.map(|v| ((v - 256) << 7) as i16);
        let br_gain = splat(i32::from(bk as u16) | (i32::from(rk) << 16));
        let g_gain = words(gk);
        let gain = |c, k| _mm256_srli_epi32::<8>(add(mul(c, splat(k)), splat(128)));
        let lanes = _mm256_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7);
        let ramp = |r: Ramp, offset: i32| {
            let start = splat(r.start + r.step * offset);
            _mm256_srli_epi32::<10>(add(start, mul(lanes, splat(r.step))))
        };
        let sharpen = !PAPER && !self.luma.is_empty() && start >= w && start + w < self.luma.len();
        let first_x = if sharpen { start % w } else { 0 };
        if LOCAL {
            debug_assert!(self.tone.len() >= 256 * 256 + 3);
        }
        let (groups, _) = span.as_chunks_mut::<8>();
        for (block, group) in groups.iter_mut().enumerate() {
            let offset = (block * 8) as i32;
            // 安全性：group 正好包含 32 字节，地址无需对齐。
            let src = unsafe { _mm256_loadu_si256(group.as_ptr().cast()) };
            let br = _mm256_and_si256(src, words(255));
            let gg = _mm256_shuffle_epi8(
                src,
                _mm256_broadcastsi128_si256(_mm_setr_epi8(
                    1, -1, 1, -1, 5, -1, 5, -1, 9, -1, 9, -1, 13, -1, 13, -1,
                )),
            );
            let chroma = spread(br, swap(br), gg);
            // 全组都受护色保护时不必查表、锐化和写回。
            if (PAPER || self.protect)
                && _mm256_movemask_epi8(_mm256_cmpgt_epi16(chroma, words(79))) == -1
            {
                continue;
            }
            let l = _mm256_srli_epi32::<2>(_mm256_madd_epi16(sum(br, gg), words(1)));
            let mut d = if LOCAL {
                let norm = if PAPER || self.light == 256 {
                    l
                } else {
                    min(gain(l, self.light), splat(255))
                };
                let mut bg = ramp(surface.bg, offset);
                let Range { low, high } = surface.range;
                let delta = high - low;
                if EDGE && delta > 20 {
                    // 与 Surface::background 共用相同的定点权重和舍入。
                    let dark = _mm256_cmpgt_epi32(splat(low + high), add(norm, norm));
                    let anchor = _mm256_blendv_epi8(splat(high), splat(low), dark);
                    let radius = splat((delta / 2).min(24));
                    let distance = _mm256_abs_epi32(sub(anchor, norm));
                    let weight = mul(
                        clamp(sub(radius, distance), 0, 16),
                        splat((delta - 20).min(16)),
                    );
                    bg = add(
                        bg,
                        _mm256_srai_epi32::<8>(add(mul(sub(anchor, bg), weight), splat(128))),
                    );
                }
                let index = add(_mm256_slli_epi32::<8>(bg), norm);
                // 安全性：亮度和背景均属 0..=255，表末额外 3 字节保证最后一次读取也有效。
                let packed =
                    unsafe { _mm256_i32gather_epi32::<1>(self.tone.as_ptr().cast(), index) };
                let tone = _mm256_srai_epi32::<24>(_mm256_slli_epi32::<24>(packed));
                _mm256_srai_epi32::<8>(add(mul(tone, ramp(surface.confidence, offset)), splat(128)))
            } else {
                splat(0)
            };
            if sharpen {
                let i = start + block * 8;
                // 安全性：这里只处理有上下邻行的完整 8 像素组。左右端越到相邻行的
                // 一个字节在缓冲区内，稍后由边界掩码排除。
                let at = |j: usize| unsafe {
                    _mm256_cvtepu8_epi32(_mm_loadl_epi64(self.luma.as_ptr().add(j).cast()))
                };
                let edge = sub(
                    _mm256_slli_epi32::<2>(l),
                    add(add(at(i - 1), at(i + 1)), add(at(i - w), at(i + w))),
                );
                let x = add(lanes, splat(first_x as i32 + offset));
                let valid = _mm256_and_si256(
                    _mm256_cmpgt_epi32(x, splat(0)),
                    _mm256_cmpgt_epi32(splat(w as i32 - 1), x),
                );
                let mag = _mm256_abs_epi32(edge);
                let mask = _mm256_and_si256(valid, _mm256_cmpgt_epi32(mag, splat(16)));
                let inc = _mm256_sign_epi32(min(_mm256_srli_epi32::<3>(mag), splat(16)), edge);
                d = add(d, _mm256_and_si256(mask, inc));
            }
            let d = pair(d);
            let channel = |c, k| {
                let v = sum(sum(c, _mm256_mulhrs_epi16(c, k)), d);
                _mm256_min_epi16(words(255), _mm256_max_epi16(v, words(0)))
            };
            let mut out_br = channel(br, br_gain);
            let mut out_g = channel(gg, g_gain);
            if (PAPER || self.neutral)
                && _mm256_movemask_epi8(_mm256_cmpgt_epi32(l, splat(136))) != 0
            {
                let rb = swap(out_br);
                let strength = _mm256_mullo_epi16(
                    delta(words(32), spread(out_br, rb, out_g)),
                    _mm256_min_epi16(delta(pair(l), words(136)), words(64)),
                );
                let avg = _mm256_srli_epi16::<2>(sum(sum(out_br, rb), sum(out_g, out_g)));
                // 以均值为基准，乘数 (strength - 2048) * 16 包含 -32768，不会正溢出。
                let factor = _mm256_slli_epi16::<4>(diff(strength, words(2048)));
                let neutral = |c| sum(avg, _mm256_mulhrs_epi16(diff(avg, c), factor));
                out_br = neutral(out_br);
                out_g = neutral(out_g);
            }
            if (PAPER || self.protect)
                && _mm256_movemask_epi8(_mm256_cmpgt_epi16(chroma, words(32))) != 0
            {
                let weight = _mm256_min_epi16(delta(words(80), chroma), words(48));
                let blend = |orig, enhanced| {
                    let v = sum(
                        sum(
                            _mm256_mullo_epi16(enhanced, weight),
                            _mm256_mullo_epi16(orig, diff(words(48), weight)),
                        ),
                        words(24),
                    );
                    // 在 0..=12264 内，乘 43691 右移 21 位精确等于整数除以 48。
                    _mm256_srli_epi16::<5>(_mm256_mulhi_epu16(v, words(43691u16 as i16)))
                };
                out_br = blend(br, out_br);
                out_g = blend(gg, out_g);
            }
            let bgra = _mm256_or_si256(out_br, _mm256_slli_epi16::<8>(out_g));
            let out = _mm256_blendv_epi8(bgra, src, splat(-16777216));
            // 安全性：写回刚读取的完整 8 像素组。
            unsafe { _mm256_storeu_si256(group.as_mut_ptr().cast(), out) };
        }
        groups.len() * 8
    }
}
