//! 采集和视频播放共用的 Media Foundation 只读锁。

use crate::frame_layout::PixelRows;
use windows::Win32::Foundation::E_UNEXPECTED;
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer2, IMFMediaBuffer, MF2DBuffer_LockFlags_Read,
};
use windows::core::{Interface, Result};

enum Lock {
    Linear(IMFMediaBuffer),
    Surface(IMF2DBuffer2),
}

pub(crate) struct LockedFrame {
    lock: Option<Lock>,
    start: *const u8,
    len: usize,
    row0: usize,
    stride: i32,
}

impl LockedFrame {
    /// 摄像头优先使用驱动实际返回的首行和行距。
    pub(super) fn new(buffer: IMFMediaBuffer, stride: i32, height: u32) -> Result<Self> {
        let Ok(surface) = buffer.cast::<IMF2DBuffer2>() else {
            return Self::flat(buffer, stride, height as usize);
        };
        let (mut start, mut line) = (std::ptr::null_mut(), std::ptr::null_mut());
        let (mut pitch, mut len) = (0, 0);
        // 输出槽在调用期间有效。锁成功后先建立守卫，再检查返回值。
        unsafe {
            surface.Lock2DSize(
                MF2DBuffer_LockFlags_Read,
                &mut line,
                &mut pitch,
                &mut start,
                &mut len,
            )?;
        }
        let mut locked = Self {
            lock: Some(Lock::Surface(surface)),
            start,
            len: len as usize,
            row0: 0,
            stride: pitch,
        };
        if start.is_null() || line.is_null() {
            return Err(E_UNEXPECTED.into());
        }
        locked.row0 = line
            .addr()
            .checked_sub(start.addr())
            .filter(|&i| i < locked.len)
            .ok_or(E_UNEXPECTED)?;
        Ok(locked)
    }

    /// 线性缓冲区的行距来自协商后的媒体格式。负步幅的显示首行在末尾。
    pub(crate) fn flat(buffer: IMFMediaBuffer, stride: i32, height: usize) -> Result<Self> {
        let (mut start, mut capacity, mut len) = (std::ptr::null_mut(), 0, 0);
        unsafe { buffer.Lock(&mut start, Some(&mut capacity), Some(&mut len))? };
        let mut locked = Self {
            lock: Some(Lock::Linear(buffer)),
            start,
            len: len as usize,
            row0: 0,
            stride,
        };
        if len > capacity || locked.len > isize::MAX as usize || (len != 0 && start.is_null()) {
            return Err(E_UNEXPECTED.into());
        }
        if stride < 0 {
            locked.row0 = (stride.unsigned_abs() as usize)
                .checked_mul(height.checked_sub(1).ok_or(E_UNEXPECTED)?)
                .ok_or(E_UNEXPECTED)?;
        }
        Ok(locked)
    }

    /// # 安全性
    /// 行宽和行数必须来自当前样本的像素格式，不能将填充计入有效行宽。
    pub(crate) unsafe fn rows(&self, row: usize, height: usize) -> Option<PixelRows<'_>> {
        // 视图借用守卫，行距、偏移和末行边界均在创建视图时校验。
        unsafe { PixelRows::from_raw(self.start, self.len, self.row0, self.stride, row, height) }
    }

    fn unlock(&mut self) -> Result<()> {
        // take 保证即使系统报告解锁错误也不会二次调用。
        match self.lock.take() {
            Some(Lock::Linear(buffer)) => unsafe { buffer.Unlock() },
            Some(Lock::Surface(surface)) => unsafe { surface.Unlock2D() },
            None => Ok(()),
        }
    }
}

impl Drop for LockedFrame {
    fn drop(&mut self) {
        let _ = self.unlock();
    }
}

/// 对 MJPEG 或 PCM 的连续有效数据执行一次只读操作，保留正常路径上的解锁错误。
///
/// # 安全性
/// 样本的当前长度范围内必须全部可读且已初始化。含行间填充的视频须使用 rows。
pub(crate) unsafe fn with_bytes<T>(
    buffer: IMFMediaBuffer,
    read: impl FnOnce(&[u8]) -> T,
) -> Result<T> {
    let mut locked = LockedFrame::flat(buffer, 0, 1)?;
    let bytes = if locked.len == 0 {
        &[]
    } else {
        // 已检查指针和当前长度，借用不能逃逸到解锁之后。
        unsafe { std::slice::from_raw_parts(locked.start, locked.len) }
    };
    let result = read(bytes);
    locked.unlock()?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mf::MfThread;
    use windows::Win32::Media::MediaFoundation::{
        MFCreate2DMediaBuffer, MFCreateMemoryBuffer, MFVideoFormat_YUY2,
    };

    #[test]
    fn media_foundation_buffer_lock_uses_actual_pitch_and_unlocks() {
        let _mf = MfThread::init().unwrap();
        unsafe {
            let buffer = MFCreate2DMediaBuffer(6, 2, MFVideoFormat_YUY2.data1, false).unwrap();
            let two_d = buffer.cast::<IMF2DBuffer2>().unwrap();
            let locked = LockedFrame::new(buffer, 12, 2).unwrap();
            assert!(locked.stride >= 12);
            assert!(locked.row0 + locked.stride as usize + 12 <= locked.len);
            drop(locked);
            // 守卫销毁后可再次加锁。
            let mut scanline = std::ptr::null_mut();
            let mut pitch = 0;
            two_d.Lock2D(&mut scanline, &mut pitch).unwrap();
            two_d.Unlock2D().unwrap();
            let flat = MFCreateMemoryBuffer(8).unwrap();
            flat.SetCurrentLength(8).unwrap();
            let locked = LockedFrame::new(flat, -4, 2).unwrap();
            assert_eq!(locked.row0, 4);
            assert_eq!(locked.len, 8);
        }
    }

    #[test]
    fn linear_reads_stop_at_current_length_and_unlock_on_error() {
        let _mf = MfThread::init().unwrap();
        unsafe {
            let buffer = MFCreateMemoryBuffer(16).unwrap();
            let mut start = std::ptr::null_mut();
            buffer.Lock(&mut start, None, None).unwrap();
            start.write_bytes(0x5a, 5);
            buffer.Unlock().unwrap();
            buffer.SetCurrentLength(5).unwrap();
            let read = with_bytes(buffer.clone(), |bytes| {
                assert_eq!(bytes, &[0x5a; 5]);
                Err::<(), _>("解码失败")
            });
            assert_eq!(read.unwrap(), Err("解码失败"));
            buffer.SetCurrentLength(0).unwrap();
            assert!(with_bytes(buffer, <[u8]>::is_empty).unwrap());
        }
    }
}
