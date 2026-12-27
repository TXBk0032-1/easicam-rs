//! 8 个 BGRA 像素一组。每个 32 位通道与标量路径使用相同的舍入规则。
use super::{Pass, Ramp};
use std::arch::x86_64::*;

impl Pass<'_> {
    /// 调用前已检测 AVX2。span 不跨行，start 是它在原始帧内的像素下标。
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn avx2<const LOCAL: bool>(
        &self,
        span: &mut [[u8; 4]],
        start: usize,
        w: usize,
        bg: Ramp,
        confidence: Ramp,
    ) -> usize {
        let splat = |v| _mm256_set1_epi32(v);
        let add = _mm256_add_epi32;
        let sub = _mm256_sub_epi32;
        let mul = _mm256_mullo_epi32;
        let min = _mm256_min_epi32;
        let max = _mm256_max_epi32;
        let clamp = |a, lo, hi| min(max(a, splat(lo)), splat(hi));
        let spread = |b, g, r| sub(max(b, max(g, r)), min(b, min(g, r)));
        let grey = |b, g, r| _mm256_srli_epi32::<2>(add(add(b, r), add(g, g)));
        let gain = |c, k| _mm256_srli_epi32::<8>(add(mul(c, splat(k)), splat(128)));
        let lanes = _mm256_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7);
        let ramp = |r: Ramp, offset: i32| {
            let start = splat(r.start + r.step * offset);
            _mm256_srli_epi32::<10>(add(start, mul(lanes, splat(r.step))))
        };
        let sharpen = !self.luma.is_empty() && start >= w && start + w < self.luma.len();
        let first_x = if sharpen { start % w } else { 0 };
        if LOCAL {
            debug_assert!(self.tone.len() >= 256 * 256 + 3);
        }
        let (groups, _) = span.as_chunks_mut::<8>();
        for (block, group) in groups.iter_mut().enumerate() {
            let offset = (block * 8) as i32;
            // 安全性：group 正好包含 32 字节，地址无需对齐。
            let src = unsafe { _mm256_loadu_si256(group.as_ptr().cast()) };
            let byte = |v| _mm256_and_si256(v, splat(255));
            let b = byte(src);
            let g = byte(_mm256_srli_epi32::<8>(src));
            let r = byte(_mm256_srli_epi32::<16>(src));
            let l = grey(b, g, r);
            let mut d = if LOCAL {
                let norm = if self.light == 256 {
                    l
                } else {
                    min(gain(l, self.light), splat(255))
                };
                let index = add(_mm256_slli_epi32::<8>(ramp(bg, offset)), norm);
                // 安全性：亮度和背景均属 0..=255，表末额外 3 字节保证最后一次读取也有效。
                let packed =
                    unsafe { _mm256_i32gather_epi32::<1>(self.tone.as_ptr().cast(), index) };
                let tone = _mm256_srai_epi32::<24>(_mm256_slli_epi32::<24>(packed));
                _mm256_srai_epi32::<8>(add(mul(tone, ramp(confidence, offset)), splat(128)))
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
            let channel = |c, k| clamp(add(gain(c, k), d), 0, 255);
            let [mut ob, mut og, mut or] = [
                channel(b, self.gains[0]),
                channel(g, self.gains[1]),
                channel(r, self.gains[2]),
            ];
            if self.neutral {
                let strength = mul(
                    max(sub(splat(32), spread(ob, og, or)), splat(0)),
                    clamp(sub(l, splat(136)), 0, 64),
                );
                let avg = grey(ob, og, or);
                let neutral = |c| {
                    add(
                        c,
                        _mm256_srai_epi32::<11>(add(mul(sub(avg, c), strength), splat(1024))),
                    )
                };
                [ob, og, or] = [neutral(ob), neutral(og), neutral(or)];
            }
            let chroma = spread(b, g, r);
            if self.protect && _mm256_movemask_epi8(_mm256_cmpgt_epi32(chroma, splat(32))) != 0 {
                let weight = clamp(sub(splat(80), chroma), 0, 48);
                let blend = |orig, enhanced| {
                    let v = add(
                        add(mul(enhanced, weight), mul(orig, sub(splat(48), weight))),
                        splat(24),
                    );
                    // 在 0..=12264 内，乘 43691 右移 21 位精确等于整数除以 48。
                    _mm256_srli_epi32::<21>(mul(v, splat(43691)))
                };
                [ob, og, or] = [blend(b, ob), blend(g, og), blend(r, or)];
            }
            let alpha = _mm256_and_si256(src, splat(-16777216));
            let out = _mm256_or_si256(
                _mm256_or_si256(ob, _mm256_slli_epi32::<8>(og)),
                _mm256_or_si256(alpha, _mm256_slli_epi32::<16>(or)),
            );
            // 安全性：写回刚读取的完整 8 像素组。
            unsafe { _mm256_storeu_si256(group.as_mut_ptr().cast(), out) };
        }
        groups.len() * 8
    }
}
