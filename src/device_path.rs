//! 设备接口标识必须完整、非空，并且能无损转换回 Windows 宽字符串。

pub(crate) const MAX_BYTES: usize = 1024 * 1024;

pub(crate) fn decode(units: impl IntoIterator<Item = u16>) -> Option<String> {
    let mut path = String::new();
    for ch in char::decode_utf16(units) {
        let ch = ch.ok()?;
        if ch == '\0' {
            return (!path.is_empty()).then_some(path);
        }
        path.push(ch);
    }
    None
}

/// 从整个设备通知的基址读取变长的 dbcc_name。字段声明中的单元素数组
/// 只描述起点，不能从它的借用推导出整个字符串的指针。
///
/// # 安全性
/// base 必须指向在本次调用期间有效的通知，前 size 字节属于同一分配。
/// 名称部分直到第一个零或末尾必须可读且已初始化。无需读取结尾的对齐填充。
pub(crate) unsafe fn broadcast(base: *const u8, size: usize, offset: usize) -> Option<String> {
    let len = size.checked_sub(offset)?;
    if base.is_null() || size > MAX_BYTES || len < 4 || !len.is_multiple_of(2) {
        return None;
    }
    decode((offset..size).step_by(2).map(|i| {
        // 每次只读当前的两个字节。系统消息的基址无需满足 Rust 结构体的对齐。
        unsafe { base.add(i).cast::<u16>().read_unaligned() }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broadcast_uses_the_whole_message_and_stops_at_the_terminator() {
        let name = r"USB#展台📷";
        let mut message = vec![0u8; 29];
        message.extend(
            name.encode_utf16()
                .chain([0, 0xd800])
                .flat_map(u16::to_ne_bytes),
        );
        // 故意让消息首地址未对齐，并在结尾放入无效代理项。
        let base = message[1..].as_ptr();
        let size = message.len() - 1;
        unsafe {
            assert_eq!(broadcast(base, size, 28).as_deref(), Some(name));
            for truncated in 0..size - 2 {
                assert_eq!(broadcast(base, truncated, 28), None);
            }
        }
    }

    #[test]
    fn rejects_ambiguous_device_identifiers() {
        assert_eq!(decode([0]), None);
        assert_eq!(decode([65]), None);
        assert_eq!(decode([0xd800, 0]), None);
        assert_eq!(decode([0xdc00, 0]), None);
        assert_eq!(decode([65, 0, 66]).as_deref(), Some("A"));
    }
}
