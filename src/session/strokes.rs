//! 已落笔的笔画及其粗筛边界。应用内写入同步维护边界，外部直接修改则使缓存失效。

use super::{Stroke, StrokeBounds, stroke_id};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::ops::{Deref, DerefMut};

/// 只保留最近若干次命中。渲染落后更多时直接重画。
const DAMAGE_LIMIT: usize = 32;

impl StrokeBounds {
    fn union(self, other: Self) -> Self {
        use super::Point;
        Self {
            min: Point {
                x: self.min.x.min(other.min.x),
                y: self.min.y.min(other.min.y),
            },
            max: Point {
                x: self.max.x.max(other.max.x),
                y: self.max.y.max(other.max.y),
            },
            radius: self.radius.max(other.radius),
        }
    }
}

// 两层包围盒索引。笔画按书写顺序分组，组内精确检查。
// 每组记录笔数而非绝对下标，切断一笔不需要给后面所有笔重新编号。
const GROUP: usize = 24;
#[derive(Debug, Clone)]
struct Block {
    len: usize,
    area: Option<StrokeBounds>,
}
impl Block {
    fn of(bounds: &[Option<StrokeBounds>]) -> Self {
        let area =
            bounds[0].and_then(|a| bounds[1..].iter().try_fold(a, |a, b| Some(a.union((*b)?))));
        Self {
            len: bounds.len(),
            area,
        }
    }
}
/// 保持会话文件中的笔画数组格式。每个边界都对应同一位置的笔画。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Strokes {
    pub(super) items: Vec<Stroke>,
    #[serde(skip)]
    pub(super) bounds: Vec<Option<StrokeBounds>>,
    #[serde(skip)]
    blocks: Vec<Block>,
    /// 只有改变已完成笔画前缀的操作才更新，供渲染器验证缓存。
    #[serde(skip)]
    pub(super) epoch: u64,
    /// 擦除之前的前缀和被切原笔画的范围。独立于撤销记录，一帧可合并多个触点。
    #[serde(skip)]
    damage: VecDeque<((u64, u64), StrokeBounds)>,
}

impl Strokes {
    #[cfg(windows)]
    pub(crate) fn bounds_at(&self, index: usize) -> Option<StrokeBounds> {
        self.bounds.get(index).copied().flatten()
    }

    #[cfg(any(windows, test))]
    pub(crate) fn erased_since(&self, prefix: (u64, u64)) -> Option<StrokeBounds> {
        self.damage
            .iter()
            .skip_while(|(key, _)| *key != prefix)
            .map(|(_, area)| *area)
            .reduce(StrokeBounds::union)
    }

    fn track_erasure(&mut self, cuts: &[(usize, Vec<Stroke>)]) {
        // 片段的点都来自原笔画或其线段上的插值点。记录整笔，覆盖切断后
        // 重新拟合的曲线、线宽和端帽变化；不能只清除橡皮经过的矩形。
        let mut area = None;
        for &(index, _) in cuts {
            let Some(bounds) = self.bounds[index] else {
                self.damage.clear();
                return;
            };
            area = Some(area.map_or(bounds, |old: StrokeBounds| old.union(bounds)));
        }
        if let (Some(area), Some(last)) = (area, self.last()) {
            let prefix = (self.epoch, last.id);
            if self.damage.len() == DAMAGE_LIMIT {
                self.damage.pop_front();
            }
            self.damage.push_back((prefix, area));
        }
    }

    pub(super) fn candidates<'a>(
        &'a self,
        ground: &'a super::Swept,
        tolerance: f32,
    ) -> impl Iterator<Item = usize> + 'a {
        let mut offset = 0;
        self.blocks
            .iter()
            .flat_map(move |block| {
                let start = offset;
                offset += block.len;
                let end = if ground.may_intersect(block.area, tolerance) {
                    offset
                } else {
                    start
                };
                start..end
            })
            .filter(move |&at| ground.may_intersect(self.bounds[at], tolerance))
    }

    fn rebuild(&mut self) {
        self.blocks.clear();
        self.blocks.extend(self.bounds.chunks(GROUP).map(Block::of));
    }
    fn refresh(&mut self, changes: &[(usize, Stroke, usize)]) {
        let (mut before, mut after) = (0, 0);
        let mut changes = changes.iter().peekable();
        let mut prune = false;
        for block in &mut self.blocks {
            before += block.len;
            let mut count = block.len;
            let mut dirty = false;
            while let Some((_, _, pieces)) = changes.next_if(|c| c.0 < before) {
                count = count - 1 + *pieces;
                dirty = true;
            }
            if dirty {
                if count == 0 {
                    block.len = 0;
                    prune = true;
                    continue;
                }
                if count > GROUP * 2 {
                    self.rebuild();
                    return;
                }
                *block = Block::of(&self.bounds[after..after + count]);
            }
            after += count;
            if changes.peek().is_none() {
                break;
            }
        }
        if prune {
            self.blocks.retain(|b| b.len > 0);
        }
    }
    pub(super) fn pop_finished(&mut self) {
        self.damage.clear();
        self.epoch = stroke_id();
        self.items.pop();
        self.bounds.pop();
        self.blocks.clear();
    }

    /// 返回被替换的原笔画、原位置和替换它的片段数，供合并撤销记录。
    pub(super) fn replace_cuts(
        &mut self,
        cuts: Vec<(usize, Vec<Stroke>)>,
    ) -> Vec<(usize, Stroke, usize)> {
        self.track_erasure(&cuts);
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
            self.refresh(&replaced);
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
        self.refresh(&replaced);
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
        if self.blocks.is_empty() && !self.bounds.is_empty() {
            self.rebuild();
        }
    }

    pub(super) fn push_finished(&mut self, stroke: Stroke) {
        self.damage.clear();
        self.ensure_bounds();
        let area = stroke.bounds();
        if let Some(last) = self.blocks.last_mut().filter(|b| b.len < GROUP) {
            last.len += 1;
            last.area = last.area.zip(area).map(|(a, b)| a.union(b));
        } else {
            self.blocks.push(Block { len: 1, area });
        }
        self.bounds.push(area);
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
        self.damage.clear();
        self.bounds.clear();
        self.blocks.clear();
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
