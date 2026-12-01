//! "名字 → 值"的编码：SST 的目录块与属性块都用它。
//!
//! ```text
//! 条数（4 字节）│ 第 0 项 │ 第 1 项 │ …
//! 一项：名字长度（2 字节）│ 名字 │ 标记（1 字节）│ 值的长度（4 字节）│ 值
//! ```
//!
//! - 名字是 UTF-8，带组件前缀（本引擎用 `lsm.`），按字节序严格递增，所以不会重复。
//! - 标记的第 0 位是"必须认得"（[`REQUIRED`]），其余位保留，写 0。
//! - 读的一方只要它认得的名字。遇到不认得的名字：标了"必须认得"就拒绝打开，
//!   因为缺了它读出来的数据可能是错的（例如范围删除块）；没标就跳过，旧代码照样能打开
//!   新代码写的文件（例如多了一项统计）。
//!
//! 整段后面跟一个 crc32，由调用方核对与追加，这里只管内容。

use std::collections::BTreeMap;

use bytes::BufMut;

use super::corrupt_sst;
use crate::{
    codec::{take_bytes, take_u8, take_u16, take_u32},
    error::Result,
};

/// 标记的第 0 位：读的一方必须认得这个名字，不认得就拒绝打开。
pub const REQUIRED: u8 = 0b0000_0001;

/// 一项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedEntry {
    pub name: String,
    pub flags: u8,
    pub value: Vec<u8>,
}

impl NamedEntry {
    /// 一个"必须认得"的项。
    pub fn required(name: &str, value: Vec<u8>) -> Self {
        Self {
            name: name.to_string(),
            flags: REQUIRED,
            value,
        }
    }
}

/// 把 `entries` 编码后接到 `buf` 的末尾。
///
/// 调用方保证名字按字节序严格递增、名字不超过 65535 字节、值不超过 4 GB。
pub fn encode_named_entries(entries: &[NamedEntry], buf: &mut Vec<u8>) {
    for pair in entries.windows(2) {
        assert!(
            pair[0].name.as_bytes() < pair[1].name.as_bytes(),
            "名字没有按字节序严格递增：{} 与 {}",
            pair[0].name,
            pair[1].name
        );
    }
    buf.put_u32(entries.len() as u32);
    for entry in entries {
        let name = entry.name.as_bytes();
        buf.put_u16(u16::try_from(name.len()).expect("名字太长"));
        buf.put_slice(name);
        buf.put_u8(entry.flags);
        buf.put_u32(u32::try_from(entry.value.len()).expect("值太长"));
        buf.put_slice(&entry.value);
    }
}

/// 把 `encode_named_entries` 写出的字节还原，只留下 `known` 里列出的名字：名字 → 值。
///
/// `what` 说明是哪一段（"目录块"或"属性块"），写进错误信息。下面任何一种情况都返回
/// [`crate::error::Error::Corruption`]：
///
/// - 字节被截断，或者最后一项之后还有多余的字节；
/// - 名字不是 UTF-8；
/// - 名字没有按字节序严格递增（包括重复）；
/// - 遇到不在 `known` 里的名字，并且它的标记带着 [`REQUIRED`]。
///
/// 不在 `known` 里、也没带 [`REQUIRED`] 的项直接跳过。`known` 里的名字不一定都出现：
/// 缺了哪个由调用方判断。
pub fn decode_named_entries(
    raw: &[u8],
    known: &[&str],
    what: &str,
) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut entries: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let context = format!("SST 文件：{what}");
    let mut buf = raw;
    let num = take_u32(&mut buf, &context)?;
    let mut previous: Option<&str> = None;
    for _ in 0..num {
        let name_len = take_u16(&mut buf, &context)? as usize;
        let name_bytes = take_bytes(&mut buf, name_len, &context)?;
        let name = std::str::from_utf8(name_bytes)
            .map_err(|_| corrupt_sst(&format!("{what}的名字不是 UTF-8")))?;
        if let Some(previous_name) = previous
            && name <= previous_name
        {
            return Err(corrupt_sst(&format!(
                "{what}里的名字没有严格递增：{name} 排在 {previous_name} 后面"
            )));
        }
        previous = Some(name);
        let flags = take_u8(&mut buf, &context)?;
        let value_len = take_u32(&mut buf, &context)? as usize;
        let value_bytes = take_bytes(&mut buf, value_len, &context)?;
        if !known.contains(&name) {
            if flags & REQUIRED != 0 {
                return Err(corrupt_sst(&format!("{what}里有不认得的必须项 {name}")));
            }
            continue;
        }
        // 认得的项才复制出来；跳过的项从头到尾只借用 `raw`，不分配。
        entries.insert(name.to_string(), value_bytes.to_vec());
    }
    if !buf.is_empty() {
        let remaining = buf.len();
        return Err(corrupt_sst(&format!(
            "{what}的最后一项之后还有{remaining}个多余字节"
        )));
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;

    fn optional(name: &str, value: &[u8]) -> NamedEntry {
        NamedEntry {
            name: name.to_string(),
            flags: 0,
            value: value.to_vec(),
        }
    }

    fn encode(entries: &[NamedEntry]) -> Vec<u8> {
        let mut buf = Vec::new();
        encode_named_entries(entries, &mut buf);
        buf
    }

    fn is_corruption(result: Result<BTreeMap<String, Vec<u8>>>) -> bool {
        matches!(result, Err(Error::Corruption(_)))
    }

    // 编码的字节与文档一致。
    #[test]
    fn encoding_is_exact() {
        let bytes = encode(&[NamedEntry::required("lsm.a", vec![7, 8])]);

        let mut expected = vec![0, 0, 0, 1, 0, 5];
        expected.extend_from_slice(b"lsm.a");
        expected.extend_from_slice(&[REQUIRED, 0, 0, 0, 2, 7, 8]);
        assert_eq!(bytes, expected);
    }

    // 解码是编码的逆过程；空的值、空的条目列表都可以。
    #[test]
    fn decoding_is_the_inverse_of_encoding() {
        let entries = [
            NamedEntry::required("lsm.filter", vec![1, 2, 3]),
            NamedEntry::required("lsm.properties", Vec::new()),
        ];
        let known = ["lsm.filter", "lsm.properties"];

        let decoded = decode_named_entries(&encode(&entries), &known, "目录块").unwrap();

        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded["lsm.filter"], vec![1, 2, 3]);
        assert_eq!(decoded["lsm.properties"], Vec::<u8>::new());
        let empty = decode_named_entries(&encode(&[]), &known, "目录块").unwrap();
        assert!(empty.is_empty());
    }

    // 不认得、也不必认得的名字跳过；known 里没出现的名字不算错。
    #[test]
    fn unknown_optional_names_are_skipped() {
        let entries = [
            optional("lsm.future_stat", &[9]),
            NamedEntry::required("lsm.unique_id", vec![1]),
            optional("tikv.size_index", &[5, 5]),
        ];

        let decoded =
            decode_named_entries(&encode(&entries), &["lsm.unique_id", "lsm.other"], "属性块")
                .unwrap();

        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded["lsm.unique_id"], vec![1]);
    }

    // 不认得但必须认得的名字：拒绝。
    #[test]
    fn unknown_required_name_is_rejected() {
        let entries = [NamedEntry::required("lsm.range_del", vec![1])];
        assert!(is_corruption(decode_named_entries(
            &encode(&entries),
            &["lsm.filter"],
            "目录块"
        )));
    }

    // 名字乱序或重复：拒绝。编码时会断言，所以手工拼字节。
    // 每一对相邻的名字都要比：只有第三项乱序（a、c、b）也要发现。
    #[test]
    fn unsorted_or_duplicate_names_are_rejected() {
        let a = encode(&[optional("lsm.a", &[1])]);
        let b = encode(&[optional("lsm.b", &[2])]);
        let c = encode(&[optional("lsm.c", &[3])]);
        // 去掉各自 4 字节的条数，接在一起，前面写上总条数。
        let concat = |parts: &[&[u8]]| {
            let count = parts.len() as u32;
            let mut bytes = count.to_be_bytes().to_vec();
            for part in parts {
                bytes.extend_from_slice(&part[4..]);
            }
            bytes
        };
        let known = ["lsm.a", "lsm.b", "lsm.c"];

        for (parts, label) in [
            (vec![&b[..], &a[..]], "b、a"),
            (vec![&b[..], &b[..]], "b、b"),
            (vec![&a[..], &c[..], &b[..]], "a、c、b"),
            (vec![&a[..], &b[..], &b[..]], "a、b、b"),
        ] {
            assert!(
                is_corruption(decode_named_entries(&concat(&parts), &known, "属性块")),
                "{label} 应当被拒绝"
            );
        }
        let sorted = concat(&[&a[..], &b[..], &c[..]]);
        assert!(decode_named_entries(&sorted, &known, "属性块").is_ok());
    }

    // 截断在任何位置、末尾多出字节、名字不是 UTF-8：都拒绝。
    #[test]
    fn malformed_bytes_are_rejected() {
        let good = encode(&[NamedEntry::required("lsm.a", vec![1, 2, 3])]);
        let known = ["lsm.a"];

        for cut in 0..good.len() {
            assert!(
                is_corruption(decode_named_entries(&good[..cut], &known, "属性块")),
                "截到 {cut} 字节时应当报错"
            );
        }

        let mut trailing = good.clone();
        trailing.push(0);
        assert!(is_corruption(decode_named_entries(
            &trailing,
            &known,
            "属性块"
        )));

        let mut bad_utf8 = good.clone();
        bad_utf8[6] = 0xff;
        assert!(is_corruption(decode_named_entries(
            &bad_utf8,
            &known,
            "属性块"
        )));
    }

    // 错误信息说明是哪一段。
    #[test]
    fn errors_name_the_section() {
        let entries = [NamedEntry::required("lsm.x", vec![1])];
        let Err(Error::Corruption(message)) =
            decode_named_entries(&encode(&entries), &[], "目录块")
        else {
            panic!("应当报错");
        };
        assert!(message.contains("目录块"), "错误信息是：{message}");
    }
}
