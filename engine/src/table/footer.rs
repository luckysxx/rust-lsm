//! SST 的末尾：文件最后固定的 44 个字节，指向目录块与索引块。
//!
//! ```text
//! ┌────────────┬────────────┬────────────┬────────────┬───────┬───────┬──────┐
//! │ 目录的起点   │ 目录的长度   │ 索引的起点  │ 索引的长度   │ crc32 │ 版本号 │ 魔数 │
//! └────────────┴────────────┴────────────┴────────────┴───────┴───────┴──────┘
//!     8 字节       8 字节       8 字节       8 字节     4 字节  4 字节  4 字节
//! ```
//!
//! crc32 只算前面 32 个字节（两个位置）。版本号与魔数不在校验和里，各自核对：
//! 先认魔数（"是不是本引擎的 SST"），再认版本（"按哪一版格式写的"），这两步的读法
//! 以后不会变，所以它们一直待在最后 8 个字节。
//!
//! 末尾只记目录与索引在哪；filter、属性块以及以后新加的各种块都登记在目录里，
//! 按名字找。加一种新的块不用改末尾。

use bytes::BufMut;

use super::{SST_FORMAT_VERSION, SST_MAGIC, corrupt_sst};
use crate::codec::{read_u32, read_u64};
use crate::error::Result;

/// 末尾的长度：两个位置各 16 字节，crc32、版本号、魔数各 4 字节。
pub const FOOTER_SIZE: usize = 44;

/// 两个位置一共多少字节，也就是 crc32 覆盖的范围。
const HANDLES_SIZE: usize = 32;

/// 文件里的一段：从 `offset` 开始，长 `len` 个字节（包括这一段末尾的 crc32）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockHandle {
    pub offset: u64,
    pub len: u64,
}

impl BlockHandle {
    /// 编码后的长度：起点与长度各 8 字节。
    pub const ENCODED_SIZE: usize = 16;

    /// 起点与长度，各 8 字节，接到 `buf` 的末尾。
    pub fn encode(&self, buf: &mut Vec<u8>) {
        buf.put_u64(self.offset);
        buf.put_u64(self.len);
    }

    /// 从恰好 16 个字节里读出一个位置。长度不对时返回 [`crate::error::Error::Corruption`]。
    pub fn decode(bytes: &[u8], what: &str) -> Result<Self> {
        if bytes.len() != Self::ENCODED_SIZE {
            return Err(corrupt_sst(&format!(
                "{what} 的位置应当是 16 字节，实际是 {} 字节",
                bytes.len()
            )));
        }
        let offset = read_u64(bytes, 0);
        let len = read_u64(bytes, 8);
        Ok(Self { offset, len })
    }

    /// 这一段的终点。起点加长度溢出时返回 `None`。
    pub fn end(&self) -> Option<u64> {
        self.offset.checked_add(self.len)
    }

    /// 检查这一段整个落在 `[0, limit)` 里；`what` 写进错误信息。
    pub fn check_within(&self, limit: usize, what: &str) -> Result<()> {
        let inside = match self.end() {
            Some(end) => end <= limit as u64,
            None => false,
        };
        if !inside {
            return Err(corrupt_sst(&format!("{what} 的位置超出了范围")));
        }
        Ok(())
    }
}

/// 末尾记下的两个位置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Footer {
    /// 目录块：按名字登记 filter、属性块等。
    pub directory: BlockHandle,
    /// 索引块：每个数据块一项。它的起点同时是数据区的终点。
    pub index: BlockHandle,
}

impl Footer {
    /// 编码成 44 个字节接到 `buf` 的末尾，版本号总是 [`SST_FORMAT_VERSION`]。
    pub fn encode(&self, buf: &mut Vec<u8>) {
        let start = buf.len();
        self.directory.encode(buf);
        self.index.encode(buf);
        let checksum = crc32fast::hash(&buf[start..]);
        buf.put_u32(checksum);
        buf.put_u32(SST_FORMAT_VERSION);
        buf.put_u32(SST_MAGIC);
    }

    /// 从文件最后的 44 个字节里读出末尾。
    ///
    /// 魔数不对、版本不是 [`SST_FORMAT_VERSION`]、两个位置的 crc32 对不上时返回
    /// [`crate::error::Error::Corruption`]。格式宣布稳定之前只认当前一版，旧版本的文件
    /// 也在这里被拒绝。
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        assert_eq!(
            bytes.len(),
            FOOTER_SIZE,
            "末尾应当正好是 {FOOTER_SIZE} 字节"
        );

        // 先认魔数，再认版本：魔数不对说明根本不是 SST，版本不对说明是别的版本写的 SST。
        let magic = read_u32(bytes, FOOTER_SIZE - 4);
        if magic != SST_MAGIC {
            return Err(corrupt_sst("末尾的魔数不对，这不是引擎写的 SST"));
        }
        let format_version = read_u32(bytes, FOOTER_SIZE - 8);
        if format_version != SST_FORMAT_VERSION {
            return Err(corrupt_sst(&format!(
                "格式版本是 {format_version}，只认得版本 {SST_FORMAT_VERSION}\
                 （格式宣布稳定之前只认当前一版，旧文件请重建）"
            )));
        }

        let handles = &bytes[..HANDLES_SIZE];
        let stored = read_u32(bytes, HANDLES_SIZE);
        if stored != crc32fast::hash(handles) {
            return Err(corrupt_sst("末尾的校验和不对"));
        }

        let directory = BlockHandle::decode(&handles[..16], "目录块")?;
        let index = BlockHandle::decode(&handles[16..], "索引")?;
        Ok(Self { directory, index })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;

    fn sample() -> Footer {
        Footer {
            directory: BlockHandle {
                offset: 1000,
                len: 60,
            },
            index: BlockHandle {
                offset: 700,
                len: 120,
            },
        }
    }

    fn encoded(footer: &Footer) -> Vec<u8> {
        let mut buf = Vec::new();
        footer.encode(&mut buf);
        buf
    }

    // 编码之后正好 44 字节，字段按文档的顺序排，解码还原。
    #[test]
    fn footer_layout_is_exact() {
        let bytes = encoded(&sample());

        assert_eq!(bytes.len(), FOOTER_SIZE);
        assert_eq!(read_u64(&bytes, 0), 1000);
        assert_eq!(read_u64(&bytes, 8), 60);
        assert_eq!(read_u64(&bytes, 16), 700);
        assert_eq!(read_u64(&bytes, 24), 120);
        assert_eq!(read_u32(&bytes, 32), crc32fast::hash(&bytes[..32]));
        assert_eq!(read_u32(&bytes, 36), SST_FORMAT_VERSION);
        assert_eq!(read_u32(&bytes, 40), SST_MAGIC);
        assert_eq!(Footer::decode(&bytes).unwrap(), sample());
    }

    // 魔数、版本、位置任何一处坏了都拒绝；旧版本也拒绝。
    #[test]
    fn footer_rejects_damage_and_old_versions() {
        let good = encoded(&sample());

        let mut wrong_magic = good.clone();
        wrong_magic[43] ^= 1;
        let mut old_version = good.clone();
        old_version[36..40].copy_from_slice(&2u32.to_be_bytes());
        let mut damaged_handle = good.clone();
        damaged_handle[5] ^= 1;

        for bytes in [wrong_magic, old_version, damaged_handle] {
            assert!(matches!(Footer::decode(&bytes), Err(Error::Corruption(_))));
        }
    }

    // 位置的终点不能超过上限，起点加长度溢出也算超出。
    #[test]
    fn handle_must_fit_within_the_limit() {
        let handle = BlockHandle { offset: 10, len: 5 };
        assert!(handle.check_within(15, "测试").is_ok());
        assert!(handle.check_within(14, "测试").is_err());

        let overflowing = BlockHandle {
            offset: u64::MAX,
            len: 2,
        };
        assert!(overflowing.check_within(usize::MAX, "测试").is_err());
    }
}
