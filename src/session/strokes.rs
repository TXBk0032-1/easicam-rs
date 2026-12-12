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
