//! 字节在 JSON 里写成十六进制字符串：manifest 里 SST 的 ID 与最小、最大 key 用它。
//!
//! 每个字节写成两个小写的十六进制字符，高 4 位在前：`[0x00, 0xab, 0x10]` 写成 `"00ab10"`。
//! 读的时候只认这种写法：长度必须是偶数，每个字符必须是 `0-9` 或 `a-f`。不认大写，
//! 是为了让一个值只有一种写法（manifest 是程序写的，不会出现大写）。
//!
//! 在字段上用 `#[serde(with = "crate::serde_hex::bytes")]`（[`Bytes`]）或
//! `#[serde(with = "crate::serde_hex::id128")]`（`u128`）。

use std::fmt;

/// 十六进制字符串解不出字节的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HexError {
    /// 字符个数是奇数，最后一个字节只有一半。里面是字符个数。
    OddLength(usize),
    /// 第 `index` 个字符（从 0 数，按字节算）不是 `0-9`、`a-f`。
    InvalidChar { index: usize, ch: char },
}

impl fmt::Display for HexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OddLength(len) => write!(f, "十六进制字符串的长度 {len} 是奇数"),
            Self::InvalidChar { index, ch } => {
                write!(f, "十六进制字符串的第 {index} 个字符 {ch:?} 不是 0-9、a-f")
            }
        }
    }
}

impl std::error::Error for HexError {}

/// 把字节写成十六进制字符串：每个字节两个小写字符，高 4 位在前。空切片得到空字符串。
pub(crate) fn encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        let high = (byte >> 4) as usize;
        let low = (byte & 0x0f) as usize;
        text.push(DIGITS[high] as char);
        text.push(DIGITS[low] as char);
    }
    text
}

/// 把十六进制字符串读回字节，[`encode`] 的反过程。空字符串得到空的 `Vec`。
///
/// # Errors
///
/// - 长度是奇数：[`HexError::OddLength`]。
/// - 有字符不是 `0-9`、`a-f`（包括大写字母和非 ASCII 字符）：[`HexError::InvalidChar`]，
///   报第一个不合法的字符。
pub(crate) fn decode(text: &str) -> Result<Vec<u8>, HexError> {
    if !text.len().is_multiple_of(2) {
        return Err(HexError::OddLength(text.len()));
    }
    // 每个字符一个半字节（0..15）；能走到下面说明全是 ASCII，字符数就是字节数。
    let mut nibbles = Vec::with_capacity(text.len());
    for (index, ch) in text.char_indices() {
        let value = match ch {
            '0'..='9' => ch as u8 - b'0', // '7' 的字节是 55，b'0' 是 48，相减得 7
            'a'..='f' => ch as u8 - b'a' + 10, // 'b' 是 98，减 97 得 1，加 10 得 11
            _ => return Err(HexError::InvalidChar { index, ch }),
        };
        nibbles.push(value);
    }
    // 两个半字节拼成一个字节，高 4 位在前。长度已经确认是偶数，每组正好两个。
    let mut result = Vec::with_capacity(nibbles.len() / 2);
    for pair in nibbles.chunks(2) {
        result.push((pair[0] << 4) | pair[1]);
    }
    Ok(result)
}

/// 给 [`Bytes`] 字段用的 `serialize` / `deserialize`。
///
/// [`Bytes`]: bytes::Bytes
pub(crate) mod bytes {
    use bytes::Bytes;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(crate) fn serialize<S: Serializer>(
        value: &Bytes,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&super::encode(value))
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Bytes, D::Error> {
        // 用 `String` 而不是借用 `&str`：JSON 字符串里有转义（`a`）时借不到，`&str` 会报错。
        let text = String::deserialize(deserializer)?;
        let bytes = super::decode(&text).map_err(serde::de::Error::custom)?;
        Ok(Bytes::from(bytes))
    }
}

/// 给 `u128` 字段（SST 的唯一 ID）用的 `serialize` / `deserialize`：大端的 16 个字节，
/// 也就是正好 32 个字符，与 `format!("{:032x}", id)` 相同。
pub(crate) mod id128 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub(crate) fn serialize<S: Serializer>(value: &u128, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&super::encode(&value.to_be_bytes()))
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<u128, D::Error> {
        let text = String::deserialize(deserializer)?;
        let bytes = super::decode(&text).map_err(serde::de::Error::custom)?;
        let array: [u8; 16] = bytes.try_into().map_err(|bytes: Vec<u8>| {
            serde::de::Error::custom(format!(
                "ID 应当是 16 个字节（32 个字符），实际是 {} 个字节",
                bytes.len()
            ))
        })?;
        Ok(u128::from_be_bytes(array))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---------- encode ----------

    #[test]
    fn encode_writes_two_lowercase_chars_per_byte() {
        assert_eq!(encode(&[]), "");
        assert_eq!(encode(&[0x00]), "00");
        assert_eq!(encode(&[0x0f]), "0f");
        assert_eq!(encode(&[0xf0]), "f0");
        assert_eq!(encode(&[0x00, 0xab, 0x10, 0xff]), "00ab10ff");
        assert_eq!(encode(b"key"), "6b6579");
    }

    // ---------- decode ----------

    #[test]
    fn decode_reads_back_what_encode_wrote() {
        let every_byte: Vec<u8> = (0..=255).collect();
        assert_eq!(decode(&encode(&every_byte)).unwrap(), every_byte);
        assert_eq!(decode("").unwrap(), Vec::<u8>::new());
        assert_eq!(decode("6b6579").unwrap(), b"key");
    }

    #[test]
    fn decode_rejects_an_odd_length() {
        assert_eq!(decode("a"), Err(HexError::OddLength(1)));
        assert_eq!(decode("abc"), Err(HexError::OddLength(3)));
    }

    // 报的是第一个不合法的字符，位置按字节算。
    #[test]
    fn decode_rejects_characters_outside_lowercase_hex() {
        assert_eq!(
            decode("0g"),
            Err(HexError::InvalidChar { index: 1, ch: 'g' })
        );
        // 大写不认：一个值只有一种写法。
        assert_eq!(
            decode("AB"),
            Err(HexError::InvalidChar { index: 0, ch: 'A' })
        );
        assert_eq!(
            decode("00 1"),
            Err(HexError::InvalidChar { index: 2, ch: ' ' })
        );
        // 前面的都合法，坏在后面的字节里。
        assert_eq!(
            decode("00ffz0"),
            Err(HexError::InvalidChar { index: 4, ch: 'z' })
        );
    }

    // 非 ASCII 字符：一个字符占几个字节，长度按字节算；报出的字符是完整的那一个。
    #[test]
    fn decode_rejects_non_ascii_characters() {
        // "é" 是 2 个字节，总长 4，是偶数，要报字符不合法而不是长度。
        assert_eq!(
            decode("00é"),
            Err(HexError::InvalidChar { index: 2, ch: 'é' })
        );
        // "好" 是 3 个字节，总长 3，是奇数：先报长度。
        assert_eq!(decode("好"), Err(HexError::OddLength(3)));
    }

    // ---------- 接到 serde 上 ----------

    #[derive(serde::Serialize, serde::Deserialize, Debug, PartialEq)]
    struct Sample {
        #[serde(with = "crate::serde_hex::id128")]
        id: u128,
        #[serde(with = "crate::serde_hex::bytes")]
        key: ::bytes::Bytes,
    }

    #[test]
    fn serde_round_trip() {
        let sample = Sample {
            id: 0x0123_4567_89ab_cdef_0011_2233_4455_6677,
            key: ::bytes::Bytes::from_static(b"k\x00\xff"),
        };
        let json = serde_json::to_string(&sample).unwrap();
        assert_eq!(
            json,
            r#"{"id":"0123456789abcdef0011223344556677","key":"6b00ff"}"#
        );
        assert_eq!(serde_json::from_str::<Sample>(&json).unwrap(), sample);
    }

    // ID 不足 32 个字符（前导零也要写出来）、超过、不是十六进制：都解不出来。
    #[test]
    fn serde_rejects_a_bad_id() {
        let short = r#"{"id":"1","key":""}"#;
        let too_long = format!(r#"{{"id":"{}","key":""}}"#, "00".repeat(17));
        let not_hex = format!(r#"{{"id":"{}","key":""}}"#, "zz".repeat(16));
        for json in [short.to_string(), too_long, not_hex] {
            assert!(serde_json::from_str::<Sample>(&json).is_err(), "{json}");
        }
        let id_one = format!(r#"{{"id":"{}01","key":""}}"#, "00".repeat(15));
        assert_eq!(serde_json::from_str::<Sample>(&id_one).unwrap().id, 1);
    }
}
