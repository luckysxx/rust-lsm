//! SST 的属性块：关于文件本身的几个小值，按名字存（编码见 `named_entries`）。
//!
//! - `lsm.unique_id`：16 字节，写文件时向操作系统要的随机数。块缓存的键用它，manifest
//!   用它核对文件的身份。硬链接只是多一个名字，谁打开都读到同一个 ID。
//! - `lsm.file_number`：8 字节，写文件时的编号。只记来历、方便排查，不用来核对：
//!   文件被硬链接进别的目录（R03 分裂）后可能换一个编号。
//! - `lsm.created_at`：8 字节，写文件时的 Unix 时间，毫秒。同样只记来历。
//!
//! 以后加属性就是多一个名字。

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use super::corrupt_sst;
use super::named_entries::NamedEntry;
use crate::error::{Error, Result};

pub const UNIQUE_ID: &str = "lsm.unique_id";
pub const FILE_NUMBER: &str = "lsm.file_number";
pub const CREATED_AT: &str = "lsm.created_at";

/// 本引擎认得的属性名，按字节序排好。
pub const KNOWN: [&str; 3] = [CREATED_AT, FILE_NUMBER, UNIQUE_ID];

/// 一个 SST 的属性。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Properties {
    pub unique_id: u128,
    pub file_number: u64,
    pub created_at_millis: u64,
}

impl Properties {
    /// 为一个正要写出的文件生成属性：新的随机 ID、给定的编号、现在的时间。
    ///
    /// 向操作系统要随机数失败时返回 [`Error::Io`]。
    pub fn for_new_file(file_number: u64) -> Result<Self> {
        let unique_id = generate_unique_id()?;
        // 系统时间早于 1970 年时记 0：它只用来排查，不参与任何判断。
        let created_at_millis = match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(elapsed) => elapsed.as_millis() as u64,
            Err(_) => 0,
        };
        Ok(Self {
            unique_id,
            file_number,
            created_at_millis,
        })
    }

    /// 写进属性块的各项，按名字的字节序排好。全部标为"必须认得"。
    pub fn to_entries(&self) -> Vec<NamedEntry> {
        vec![
            NamedEntry::required(CREATED_AT, self.created_at_millis.to_be_bytes().to_vec()),
            NamedEntry::required(FILE_NUMBER, self.file_number.to_be_bytes().to_vec()),
            NamedEntry::required(UNIQUE_ID, self.unique_id.to_be_bytes().to_vec()),
        ]
    }

    /// 从解码出的"名字 → 值"里取出属性。缺了哪一项、或者长度不对时返回
    /// [`Error::Corruption`]。
    pub fn from_entries(entries: &BTreeMap<String, Vec<u8>>) -> Result<Self> {
        let unique_id = u128::from_be_bytes(fixed_value(entries, UNIQUE_ID)?);
        let file_number = u64::from_be_bytes(fixed_value(entries, FILE_NUMBER)?);
        let created_at_millis = u64::from_be_bytes(fixed_value(entries, CREATED_AT)?);
        Ok(Self {
            unique_id,
            file_number,
            created_at_millis,
        })
    }
}

/// 取出名为 `name` 的属性，它的值必须正好 `N` 个字节。
fn fixed_value<const N: usize>(entries: &BTreeMap<String, Vec<u8>>, name: &str) -> Result<[u8; N]> {
    let Some(value) = entries.get(name) else {
        return Err(corrupt_sst(&format!("属性块里没有 {name}")));
    };
    <[u8; N]>::try_from(value.as_slice()).map_err(|_| {
        corrupt_sst(&format!(
            "属性 {name} 应当是 {N} 字节，实际是 {} 字节",
            value.len()
        ))
    })
}

/// 向操作系统要 16 字节随机数，拼成一个文件 ID。
///
/// 每次都问操作系统，而不是在进程里用自己的伪随机数发生器：发生器的状态在进程内存里，
/// `fork` 或从同一个虚拟机快照启动之后会被复制，几份副本生成整串相同的 ID。
pub fn generate_unique_id() -> Result<u128> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| Error::Io(std::io::Error::from(error)))?;
    Ok(u128::from_be_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    // 写出的各项按名字排好，与 KNOWN 一致，取回来不变。
    #[test]
    fn entries_round_trip() {
        let properties = Properties {
            unique_id: 0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10,
            file_number: 42,
            created_at_millis: 1_700_000_000_000,
        };

        let entries = properties.to_entries();
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, KNOWN);

        let mut map = BTreeMap::new();
        for entry in entries {
            map.insert(entry.name, entry.value);
        }
        assert_eq!(Properties::from_entries(&map).unwrap(), properties);
    }

    // 缺一项或者长度不对都是损坏。
    #[test]
    fn missing_or_wrong_sized_property_is_corruption() {
        let properties = Properties::for_new_file(1).unwrap();
        let mut map = BTreeMap::new();
        for entry in properties.to_entries() {
            map.insert(entry.name, entry.value);
        }

        let mut missing = map.clone();
        missing.remove(UNIQUE_ID);
        assert!(matches!(
            Properties::from_entries(&missing),
            Err(Error::Corruption(_))
        ));

        let mut short = map.clone();
        short.insert(FILE_NUMBER.to_string(), vec![1, 2, 3]);
        assert!(matches!(
            Properties::from_entries(&short),
            Err(Error::Corruption(_))
        ));
    }

    // 两次生成的 ID 不同；编号照给的记，时间不为 0。
    #[test]
    fn new_files_get_fresh_ids() {
        let first = Properties::for_new_file(7).unwrap();
        let second = Properties::for_new_file(7).unwrap();

        assert_ne!(first.unique_id, second.unique_id);
        assert_eq!(first.file_number, 7);
        assert!(first.created_at_millis > 0);
    }
}
