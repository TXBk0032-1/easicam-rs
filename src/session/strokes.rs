//! 已落笔的笔画及其粗筛边界。应用内写入同步维护边界，外部直接修改则使缓存失效。

use super::{Stroke, StrokeBounds, stroke_id};
use serde::{Deserialize, Serialize};
use std::ops::{Deref, DerefMut};

/// 保持会话文件中的笔画数组格式。每个边界都对应同一位置的笔画。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Strokes {
    pub(super) items: Vec<Stroke>,
    #[serde(skip)]
    pub(super) bounds: Vec<Option<StrokeBounds>>,
    /// 只有改变已完成笔画前缀的操作才更新，供渲染器验证缓存。
    #[serde(skip)]
    pub(super) epoch: u64,
}

impl Strokes {
    /// 返回被替换的原笔画、原位置和替换它的片段数，供合并撤销记录。
    pub(super) fn replace_cuts(
        &mut self,
        cuts: Vec<(usize, Vec<Stroke>)>,
    ) -> Vec<(usize, Stroke, usize)> {
        self.epoch = stroke_id();
        let mut replaced = Vec::with_capacity(cuts.len());
        // 连续擦过笔画末端通常只是缩短已有片段，不搬动其余笔画。
        if cuts.len() == 1 || cuts.iter().all(|(_, pieces)| pieces.len() == 1) {
            for (at, pieces) in cuts {
                let n = pieces.len();
                self.bounds
                    .splice(at..=at, pieces.iter().map(Stroke::bounds));
                let old = self.items.splice(at..=at, pieces).next().unwrap();
                replaced.push((at, old, n));
            }
            return replaced;
        }
        // 一次增删多笔时按区间顺序合并，避免每一笔都要挪动后面整段内存。
        let mut items = std::mem::take(&mut self.items).into_iter();
        let mut bounds = std::mem::take(&mut self.bounds).into_iter();
        self.items.reserve(items.len() + cuts.len());
        self.bounds.reserve(bounds.len() + cuts.len());
        let mut next = 0;
        for (at, pieces) in cuts {
            self.items.extend(items.by_ref().take(at - next));
            self.bounds.extend(bounds.by_ref().take(at - next));
            replaced.push((at, items.next().unwrap(), pieces.len()));
            bounds.next();
            self.bounds.extend(pieces.iter().map(Stroke::bounds));
            self.items.extend(pieces);
            next = at + 1;
        }
        self.items.extend(items);
        self.bounds.extend(bounds);
        replaced
    }

    /// 跳过切出的片段，在原位置插回擦掉的笔画。正常记录的两个位置序列均递增。
    pub(super) fn restore(&mut self, removed: Vec<(usize, Stroke)>, added: Vec<usize>) {
        self.ensure_bounds();
        let old = std::mem::take(self);
        self.epoch = stroke_id();
        self.items.reserve(old.len() + removed.len());
        self.bounds.reserve(old.len() + removed.len());
        let mut added = added.into_iter().peekable();
        let mut kept = old
            .items
            .into_iter()
            .zip(old.bounds)
            .enumerate()
            .filter_map(|(at, pair)| added.next_if_eq(&at).is_none().then_some(pair));
        for (at, stroke) in removed {
            while self.len() < at {
                let Some((s, bounds)) = kept.next() else {
                    break;
                };
                self.items.push(s);
                self.bounds.push(bounds);
            }
            // 对位置越界或乱序的旧文件，也沿用原先逐笔插入的语义。
            let at = at.min(self.len());
            self.bounds.insert(at, stroke.bounds());
            self.items.insert(at, stroke);
        }
        for (s, bounds) in kept {
            self.items.push(s);
            self.bounds.push(bounds);
        }
    }

    pub(super) fn ensure_bounds(&mut self) {
        self.bounds
            .extend(self.items[self.bounds.len()..].iter().map(Stroke::bounds));
    }

    pub(super) fn push_finished(&mut self, stroke: Stroke) {
        self.ensure_bounds();
        self.bounds.push(stroke.bounds());
        self.items.push(stroke);
    }
}

impl Deref for Strokes {
    type Target = Vec<Stroke>;

    fn deref(&self) -> &Self::Target {
        &self.items
    }
}

impl DerefMut for Strokes {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // 即使只改了中间一个坐标，笔画 ID 和点数也可能都没变。
        self.bounds.clear();
        self.epoch = stroke_id();
        &mut self.items
    }
}

impl From<Vec<Stroke>> for Strokes {
    fn from(items: Vec<Stroke>) -> Self {
        Self {
            items,
            epoch: stroke_id(),
            ..Self::default()
        }
    }
}

impl AsRef<[Stroke]> for Strokes {
    fn as_ref(&self) -> &[Stroke] {
        &self.items
    }
}

impl<T: AsRef<[Stroke]> + ?Sized> PartialEq<T> for Strokes {
    fn eq(&self, other: &T) -> bool {
        self.items == other.as_ref()
    }
}

impl<'a> IntoIterator for &'a Strokes {
    type Item = &'a Stroke;
    type IntoIter = std::slice::Iter<'a, Stroke>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a> IntoIterator for &'a mut Strokes {
    type Item = &'a mut Stroke;
    type IntoIter = std::slice::IterMut<'a, Stroke>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

impl IntoIterator for Strokes {
    type Item = Stroke;
    type IntoIter = std::vec::IntoIter<Stroke>;
    fn into_iter(self) -> Self::IntoIter {
        self.items.into_iter()
    }
}
