//! 定长整数与字节段的解码，引擎里每一种文件格式（数据块、SST、WAL、manifest）共用。
//!
//! 所有整数都是大端、无符号。两组函数：
//!
//! - **游标式**（`take_*`）：从一段还没读的字节开头取走一个值，游标随之往后挪。用于解码
//!   来自磁盘、不可信的字节：不够时返回 [`Error::Corruption`]，不会 panic。
//! - **按位置读**（`read_*`）：读 `bytes[at..]` 开头的一个值，不挪任何东西。调用方必须先
//!   确认过长度；越界是调用方写错了，直接 panic。
//!
//! 游标是 `&mut &'a [u8]`：外层的 `&mut` 借的是游标变量本身，函数才能把它改成"剩下的那一截"；
//! 内层的 `'a` 是底下那块字节的生命周期，`take_bytes` 返回的切片借的是那块字节，不是游标，
//! 所以拿着取出的切片的同时，游标还能继续往后取。

use bytes::Buf;

use crate::error::{Error, Result};

/// 截断的错误。`what` 说明读的是什么，例如 "SST 文件：索引"。
fn truncated(what: &str, requested: usize, available: usize) -> Error {
    Error::Corruption(format!(
        "{what}被截断：还要 {requested} 个字节，只剩 {available} 个"
    ))
}

/// 从 `buf` 的开头取走 `len` 个字节，`buf` 随之缩短；不够时返回截断的错误，`buf` 不动。
pub(crate) fn take_bytes<'a>(buf: &mut &'a [u8], len: usize, what: &str) -> Result<&'a [u8]> {
    let available = buf.len();
    let Some((taken, rest)) = buf.split_at_checked(len) else {
        return Err(truncated(what, len, available));
    };
    *buf = rest;
    Ok(taken)
}

/// 从 `buf` 的开头取走 1 个字节。
pub(crate) fn take_u8(buf: &mut &[u8], what: &str) -> Result<u8> {
    buf.try_get_u8()
        .map_err(|error| truncated(what, error.requested, error.available))
}

/// 从 `buf` 的开头取走一个 2 字节的整数。
pub(crate) fn take_u16(buf: &mut &[u8], what: &str) -> Result<u16> {
    buf.try_get_u16()
        .map_err(|error| truncated(what, error.requested, error.available))
}

/// 从 `buf` 的开头取走一个 4 字节的整数。
pub(crate) fn take_u32(buf: &mut &[u8], what: &str) -> Result<u32> {
    buf.try_get_u32()
        .map_err(|error| truncated(what, error.requested, error.available))
}

/// 读出 `bytes[at..at + N]`，调用方保证这一段在范围内。
fn fixed<const N: usize>(bytes: &[u8], at: usize) -> [u8; N] {
    let mut word = [0u8; N];
    word.copy_from_slice(&bytes[at..at + N]);
    word
}

/// 读出 `bytes[at..at + 2]` 表示的整数。调用方保证这一段在范围内，否则 panic。
pub(crate) fn read_u16(bytes: &[u8], at: usize) -> u16 {
    u16::from_be_bytes(fixed(bytes, at))
}

/// 读出 `bytes[at..at + 4]` 表示的整数。调用方保证这一段在范围内，否则 panic。
pub(crate) fn read_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(fixed(bytes, at))
}

/// 读出 `bytes[at..at + 8]` 表示的整数。调用方保证这一段在范围内，否则 panic。
pub(crate) fn read_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(fixed(bytes, at))
}

#[cfg(test)]
mod tests {
    use super::*;

    // 依次取走各种长度的值，游标跟着往后挪，最后正好取完。
    #[test]
    fn takes_values_in_order() {
        let bytes = [7, 0, 2, 0, 0, 0, 3, 0, 0, 0, 4, b'h', b'i'];
        let mut buf = &bytes[..];

        assert_eq!(take_u8(&mut buf, "测试").unwrap(), 7);
        assert_eq!(take_u16(&mut buf, "测试").unwrap(), 2);
        assert_eq!(take_u32(&mut buf, "测试").unwrap(), 3);
        assert_eq!(take_u32(&mut buf, "测试").unwrap(), 4);
        assert_eq!(take_bytes(&mut buf, 2, "测试").unwrap(), b"hi");
        assert!(buf.is_empty());
    }

    // 取出的切片借的是底下的字节，不是游标：拿着它的同时游标还能继续取。
    #[test]
    fn taken_slices_outlive_the_cursor_borrow() {
        let bytes = [b'a', b'b', 9];
        let mut buf = &bytes[..];

        let name = take_bytes(&mut buf, 2, "测试").unwrap();
        let flag = take_u8(&mut buf, "测试").unwrap();

        assert_eq!(name, b"ab");
        assert_eq!(flag, 9);
    }

    // 不够时返回截断的错误，说明读的是什么、差多少；游标不动。
    #[test]
    fn short_input_is_truncation_and_leaves_the_cursor() {
        let bytes = [1, 2, 3];
        let mut buf = &bytes[..];

        let Err(Error::Corruption(message)) = take_u32(&mut buf, "SST 文件：索引") else {
            panic!("应当报告截断");
        };
        assert!(message.contains("SST 文件：索引被截断"), "{message}");
        assert!(message.contains("还要 4"), "{message}");
        assert!(message.contains("只剩 3"), "{message}");
        assert_eq!(buf.len(), 3);

        assert!(take_bytes(&mut buf, 4, "测试").is_err());
        assert_eq!(buf.len(), 3);
        let mut empty: &[u8] = &[];
        assert!(take_u8(&mut empty, "测试").is_err());
        assert!(take_u16(&mut empty, "测试").is_err());
    }

    // 按位置读：大端，不要求从开头读。
    #[test]
    fn reads_at_a_position() {
        let bytes = [0xff, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];

        assert_eq!(read_u16(&bytes, 1), 0x0102);
        assert_eq!(read_u32(&bytes, 1), 0x0102_0304);
        assert_eq!(read_u64(&bytes, 1), 0x0102_0304_0506_0708);
    }

    // 按位置读越界是调用方的错：panic。
    #[test]
    #[should_panic]
    fn read_past_the_end_panics() {
        read_u32(&[1, 2, 3], 0);
    }
}
