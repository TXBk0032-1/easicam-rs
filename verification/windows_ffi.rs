//! 直接引用生产模块。Miri 运行其中的测试，Kani 检查 Windows 接口的整数范围。
#![cfg_attr(kani, allow(dead_code))]

#[cfg(test)]
#[path = "../src/device_path.rs"]
mod device_path;
#[path = "../src/frame_layout.rs"]
mod frame_layout;
#[cfg(test)]
#[path = "../src/pending_io.rs"]
mod pending_io;

#[cfg(kani)]
mod proofs {
    use super::frame_layout::{first_in_memory, mapped_span, packed_layout};

    #[kani::proof]
    fn packed_bgra() {
        let (w, h): (u32, u32) = kani::any();
        let pitch = w as u128 * 4;
        let bytes = pitch * h as u128;
        let result = packed_layout(w, h);
        assert_eq!(
            result.is_some(),
            bytes != 0 && pitch <= u32::MAX as u128 && bytes <= isize::MAX as u128
        );
        if let Some((actual_pitch, len)) = result {
            assert_eq!(actual_pitch as u128, pitch);
            assert_eq!(len as u128, bytes);
        }
    }

    #[kani::proof]
    fn mapped_texture() {
        let (row, h, pitch): (u32, u32, u32) = kani::any();
        let result = mapped_span(row as usize, h as usize, pitch as usize);
        if row == 0 || h == 0 || pitch < row {
            assert!(result.is_none());
        } else {
            let bytes = (h as u128 - 1) * pitch as u128 + row as u128;
            assert_eq!(result.is_some(), bytes <= isize::MAX as u128);
            if let Some(span) = result {
                assert_eq!(span as u128, bytes);
            }
        }
    }

    #[kani::proof]
    fn signed_video_stride() {
        let (len, row0, stride, row, h): (u32, u32, i32, u32, u32) = kani::any();
        let result = first_in_memory(
            len as usize,
            row0 as usize,
            stride,
            row as usize,
            h as usize,
        );
        let top = row0 as i128;
        let bottom = top + (h as i128 - 1) * stride as i128;
        let fits = row > 0
            && h > 0
            && (stride as i128).abs() >= row as i128
            && top.min(bottom) >= 0
            && top.max(bottom) + row as i128 <= len as i128;
        assert_eq!(result.is_some(), fits);
        if let Some(first) = result {
            assert_eq!(first as i128, top.min(bottom));
        }
    }
}
