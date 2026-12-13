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
}
