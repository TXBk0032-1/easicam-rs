//! Windows 图像接口的字节布局。行距按字节传递，最后一行不要求存在尾部填充。

/// D2D 和 WIC 的行距为 UINT，Rust 切片的总长度还必须能用 isize 表示。
pub(crate) fn packed_layout(width: u32, height: u32) -> Option<(u32, usize)> {
    let pitch = width.checked_mul(4)?;
    let len = (pitch as usize).checked_mul(height as usize)?;
    (len != 0 && len <= isize::MAX as usize).then_some((pitch, len))
}

pub(crate) fn bgra(width: u32, height: u32, data: &[u8]) -> Option<(u32, &[u8])> {
    let (pitch, len) = packed_layout(width, height)?;
    Some((pitch, data.get(..len)?))
}

pub(crate) fn mapped_span(row: usize, height: usize, pitch: usize) -> Option<usize> {
    if row == 0 || pitch < row {
        return None;
    }
    let span = height
        .checked_sub(1)?
        .checked_mul(pitch)?
        .checked_add(row)?;
    (span <= isize::MAX as usize).then_some(span)
}

/// 给定显示上的首行位置，验证正负步幅并返回内存中地址最低的一行。
pub(crate) fn first_in_memory(
    len: usize,
    row0: usize,
    stride: i32,
    row: usize,
    height: usize,
) -> Option<usize> {
    let span = mapped_span(row, height, stride.unsigned_abs() as usize)?;
    let first = if stride < 0 {
        row0.checked_sub(span - row)?
    } else {
        row0
    };
    (first.checked_add(span)? <= len.min(isize::MAX as usize)).then_some(first)
}

/// 图像以外的部分（包括行尾填充）可能不可读，不能对整块映射创建 &[u8]。
pub(crate) struct PixelRows<'a> {
    base: *const u8,
    first: usize,
    stride: i32,
    row: usize,
    height: usize,
    _lock: std::marker::PhantomData<&'a [u8]>,
}

impl<'a> PixelRows<'a> {
    pub(crate) fn from_slice(
        data: &'a [u8],
        row0: usize,
        stride: i32,
        row: usize,
        height: usize,
    ) -> Option<Self> {
        // Rust 切片的整个区间均已初始化，返回的视图不会超出其生命周期。
        unsafe { Self::from_raw(data.as_ptr(), data.len(), row0, stride, row, height) }
    }

    /// # 安全性
    /// base、len 描述同一个映射。布局合法时，调用方须保证每行的前 row 个字节
    /// 在 'a 内已初始化、可读且不被修改。行距以字节计，可为负数。
    pub(crate) unsafe fn from_raw(
        base: *const u8,
        len: usize,
        row0: usize,
        stride: i32,
        row: usize,
        height: usize,
    ) -> Option<Self> {
        if base.is_null() {
            return None;
        }
        let first = first_in_memory(len, row0, stride, row, height)?;
        Some(Self {
            base,
            first,
            stride,
            row,
            height,
            _lock: std::marker::PhantomData,
        })
    }

    pub(crate) fn height(&self) -> usize {
        self.height
    }

    pub(crate) fn row_bytes(&self) -> usize {
        self.row
    }

    pub(crate) fn row(&self, y: usize) -> &[u8] {
        assert!(y < self.height);
        let index = if self.stride < 0 {
            self.height - 1 - y
        } else {
            y
        };
        // 构造时已检查末行末端，每个 index 均小于行数，不会越界或溢出。
        let offset = self.first + index * self.stride.unsigned_abs() as usize;
        unsafe { std::slice::from_raw_parts(self.base.add(offset), self.row) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_packed_and_mapped_layouts() {
        assert_eq!(packed_layout(37, 21), Some((148, 3108)));
        assert_eq!(packed_layout(0, 21), None);
        assert_eq!(packed_layout(37, 0), None);
        assert_eq!(packed_layout(u32::MAX / 4 + 1, 1), None);
        assert_eq!(packed_layout(u32::MAX / 4, u32::MAX), None);
        assert_eq!(packed_layout(u32::MAX, u32::MAX), None);
        assert_eq!(mapped_span(148, 21, 160), Some(3348));
        assert_eq!(mapped_span(148, 21, 147), None);
        assert_eq!(mapped_span(148, 0, 160), None);
        assert_eq!(mapped_span(148, 2, isize::MAX as usize), None);
    }

    #[test]
    fn bgra_excludes_trailing_bytes_and_rejects_short_buffers() {
        assert_eq!(bgra(2, 2, &[1; 17]), Some((8, &[1; 16][..])));
        assert_eq!(bgra(2, 2, &[1; 15]), None);
        assert_eq!(bgra(2, 0, &[]), None);
    }

    #[test]
    fn rows_allow_uninitialized_padding_and_no_trailing_padding() {
        use std::mem::MaybeUninit;
        // 两行各四字节，前缀和两行之间均保留未初始化字节。
        let mut src = [MaybeUninit::<u8>::uninit(); 12];
        for (offset, value) in [(2, 1), (8, 2)] {
            src[offset..offset + 4].fill(MaybeUninit::new(value));
        }
        for (row0, stride, expected) in [(2, 6, [1, 2]), (8, -6, [2, 1])] {
            let rows =
                unsafe { PixelRows::from_raw(src.as_ptr().cast(), src.len(), row0, stride, 4, 2) }
                    .unwrap();
            assert_eq!((rows.height(), rows.row_bytes()), (2, 4));
            assert_eq!(rows.row(0), &[expected[0]; 4]);
            assert_eq!(rows.row(1), &[expected[1]; 4]);
        }
    }

    #[test]
    fn invalid_rows_are_rejected_before_access() {
        for (start, stride, row, height) in [
            (0, 4, 4, 3),
            (4, -5, 4, 2),
            (0, 3, 4, 2),
            (0, 4, 4, 0),
            (0, i32::MIN, 4, 2),
            (usize::MAX, 4, 1, 1),
            (0, 4, 4, usize::MAX),
        ] {
            assert!(PixelRows::from_slice(&[0; 8], start, stride, row, height).is_none());
        }
        assert!(PixelRows::from_slice(&[0; 8], 4, -4, 4, 2).is_some());
    }
}
