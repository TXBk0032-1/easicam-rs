//! Windows 7 音频和视频共用的 Media Foundation 流操作。
use super::failed;
use std::io;
use windows::Win32::Media::MediaFoundation::{
    IMFMediaType, IMFSample, IMFSourceReader, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READERF_ERROR, MFCreateMediaType,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::core::GUID;

/// 音视频分别使用自己的读取器。只选中需要的流，具体格式的回退交给各自的解码器。
pub(super) fn select_output(
    reader: &IMFSourceReader,
    stream: u32,
    major: &GUID,
    subtype: &GUID,
) -> io::Result<IMFMediaType> {
    unsafe {
        reader
            .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)
            .map_err(failed)?;
        reader.SetStreamSelection(stream, true).map_err(failed)?;
        let output = MFCreateMediaType().map_err(failed)?;
        output.SetGUID(&MF_MT_MAJOR_TYPE, major).map_err(failed)?;
        output.SetGUID(&MF_MT_SUBTYPE, subtype).map_err(failed)?;
        Ok(output)
    }
}

pub(super) fn set_position(reader: &IMFSourceReader, ticks: i64) -> io::Result<()> {
    let position = PROPVARIANT::from(ticks);
    unsafe { reader.SetCurrentPosition(&GUID::zeroed(), &position) }.map_err(failed)
}

/// 即使没有样本，也应保留流结束、格式变化等事件供调用者处理。
pub(super) fn read_sample(
    reader: &IMFSourceReader,
    stream: u32,
    error: &str,
) -> io::Result<(u32, i64, Option<IMFSample>)> {
    let (mut flags, mut pts, mut sample) = (0, 0, None);
    unsafe {
        reader.ReadSample(
            stream,
            0,
            None,
            Some(&mut flags),
            Some(&mut pts),
            Some(&mut sample),
        )
    }
    .map_err(failed)?;
    if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
        return Err(failed(error));
    }
    Ok((flags, pts, sample))
}
