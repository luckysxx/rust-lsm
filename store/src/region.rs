//! region 的记录：一个 region 管哪段 key、当前的版本号、是否已经删除。
//!
//! # region 是什么
//!
//! 整个 key 空间切成若干段左闭右开的范围，互不重叠、首尾相接、没有空洞。每一段是一个
//! region，存在一个独立的 LSM（`lsm::db::Db`）里。LSM 本身不知道自己只存了一部分 key，
//! 范围由这一层记着：写入前检查 key 在范围里，扫描时把结果裁剪到范围里。
//!
//! 例如切分点是 `g` 和 `p` 时有三个 region：
//!
//! ```text
//! key 空间:   ""  ──────── g ──────── p ────────  +∞
//! region:     [ id 1     )[ id 2    )[ id 3        )
//! start_key:  ""          "g"        "p"
//! end_key:    Some("g")   Some("p")  None（没有上界）
//! ```
//!
//! # 磁盘上的样子
//!
//! ```text
//! {根目录}/
//! ├── meta/              元数据库，也是一个 Db：每个 region 一条记录，另有下一个 region ID
//! └── regions/
//!     ├── 1/             region 1 的 LSM：自己的 manifest、WAL、SST
//!     ├── 2/
//!     └── 3/
//! ```
//!
//! region 的目录由 ID 推出来（`regions/{id}/`），不记在记录里。
//!
//! # 一条记录
//!
//! 元数据库里每个 region 一条：
//!
//! ```text
//! key:    "region/" + 8 字节大端序的 ID          ← region_state_key
//! value:  RegionMeta 编码后的字节               ← RegionMeta::encode / decode
//!         { id, start_key, end_key, version, state }
//! ```
//!
//! - `id`：分配后不变，不重复使用。
//! - `start_key`、`end_key`：范围 `[start_key, end_key)`，`end_key` 为 `None` 表示没有上界。
//! - `version`：范围每变一次加一。请求带着 region ID 与版本号，版本号对不上就拒绝，
//!   让路由层更新缓存。
//! - `state`：正常，或墓碑（已删除、目录可能还没清理完）。
//!
//! 记录是权威，目录跟着记录走：创建时先建目录再写记录，删除时先写墓碑再删目录。
//! 打开时以记录为准，删掉没有记录的目录。

use lsm::error::{Error, Result};
use serde::{Deserialize, Serialize};

use bytes::BufMut;

/// 元数据库里所有 region 记录的 key 共用的前缀。后面接 8 字节的 region ID。
pub const REGION_STATE_PREFIX: &[u8] = b"region/";

/// region 的编号。分配后不变，也不重复使用：删掉的 region 的编号不会再分给别的 region。
///
/// 单独做成一个类型，是为了不和 SST 编号、版本号这些同样是 `u64` 的值传混。
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RegionId(pub u64);

/// 一个请求是冲着哪个 region、哪个版本来的。路由层从缓存里取出，随每个读写请求带上；
/// region 拿它与自己当前的记录比对，见 `crate::store::Store::put`。
///
/// 对应 TiKV 每个请求都带的 `kvrpcpb::Context`（里面有 region ID 与 epoch）。以后需要
/// 随请求带的东西（例如事务的时间戳）也放在这里。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegionContext {
    pub region_id: RegionId,
    /// 路由层缓存里这个 region 的版本号。
    pub version: u64,
}

/// 从一条 region 记录组出请求要带的 `RegionContext`：取它的 ID 与版本号。
///
/// 实现了标准库的 `From` 以后，`RegionContext::from(&meta)` 与 `(&meta).into()`
/// 都能用（`Into` 由编译器根据 `From` 自动提供）。
impl From<&RegionMeta> for RegionContext {
    fn from(meta: &RegionMeta) -> Self {
        Self {
            region_id: meta.id,
            version: meta.version,
        }
    }
}

/// region 的状态。
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionState {
    /// 正常提供读写。
    Normal,
    /// 已经删除，目录可能还没清理完。打开时看到这种记录，要先删掉目录，再删掉记录。
    Tombstone,
}

/// 一个 region 的记录。
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct RegionMeta {
    pub id: RegionId,
    /// 范围的下界，包含在内。第一个 region 的下界是空的，即比所有 key 都小。
    pub start_key: Vec<u8>,
    /// 范围的上界，不包含在内。`None` 表示没有上界，最后一个 region 是这样。
    pub end_key: Option<Vec<u8>>,
    /// 范围每变一次（分裂，以后的合并）加一。请求带着的版本号与它不同时拒绝请求。
    pub version: u64,
    pub state: RegionState,
}

impl RegionMeta {
    /// `key` 是否落在这个 region 的范围 `[start_key, end_key)` 里。
    pub fn contains(&self, key: &[u8]) -> bool {
        // 下界为空时任何 key 都不小于它，不用单独判断。
        let start = key >= self.start_key.as_slice();
        let end = match &self.end_key {
            None => true,
            Some(end) => key < end.as_slice(),
        };
        start && end
    }

    /// 编码成写进元数据库的 value。
    pub fn encode(&self) -> Vec<u8> {
        // 帧与校验和由元数据库的 WAL 与 SST 负责，这里只是内容本身。
        serde_json::to_vec(self)
            .expect("字段都是整数、字节数组、Option 与枚举，serde_json 都能表示，编码不会失败")
    }

    /// 从元数据库里读出的 value 还原记录。
    ///
    /// # Errors
    ///
    /// 内容不是 [`RegionMeta::encode`] 写出的格式时返回 [`Error::Corruption`]。
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let value = serde_json::from_slice::<Self>(bytes)
            .map_err(|error| Error::Corruption(format!("region 记录解不出来：{error}")))?;
        Ok(value)
    }
}

/// 某个 region 的记录在元数据库里的 key：[`REGION_STATE_PREFIX`] 后接 ID。
///
/// 按字节比较这些 key，顺序与 ID 的大小顺序相同。
pub fn region_state_key(id: RegionId) -> Vec<u8> {
    let mut key = Vec::new();
    key.put_slice(REGION_STATE_PREFIX);
    key.put_u64(id.0);
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试用的记录：范围 `[start, end)`，版本 1，状态正常。
    fn region(id: u64, start: &[u8], end: Option<&[u8]>) -> RegionMeta {
        RegionMeta {
            id: RegionId(id),
            start_key: start.to_vec(),
            end_key: end.map(|end| end.to_vec()),
            version: 1,
            state: RegionState::Normal,
        }
    }

    // 范围包含下界、不包含上界，两侧之外的 key 都不包含。
    #[test]
    fn contains_includes_start_and_excludes_end() {
        let meta = region(1, b"g", Some(b"p"));
        assert!(meta.contains(b"g"));
        assert!(meta.contains(b"hello"));
        assert!(meta.contains(b"ozzz"));
        assert!(!meta.contains(b"p"));
        assert!(!meta.contains(b"f"));
        assert!(!meta.contains(b"zebra"));
    }

    // 下界为空的 region 从最小的 key 开始。
    #[test]
    fn empty_start_contains_smallest_keys() {
        let meta = region(1, b"", Some(b"g"));
        assert!(meta.contains(&[0x00]));
        assert!(meta.contains(b"apple"));
        assert!(!meta.contains(b"g"));
    }

    // 没有上界的 region 包含下界之后的所有 key。
    #[test]
    fn no_end_contains_largest_keys() {
        let meta = region(1, b"p", None);
        assert!(meta.contains(b"p"));
        assert!(meta.contains(&[0xff; 64]));
        assert!(!meta.contains(b"o"));
    }

    // 编码后再解码，得到同一条记录；墓碑状态和没有上界都能还原。
    #[test]
    fn encode_then_decode_round_trip() {
        let normal = region(7, b"g", Some(b"p"));
        let decoded = RegionMeta::decode(&normal.encode()).unwrap();
        assert_eq!(decoded, normal);

        let mut tombstone = region(u64::MAX, b"", None);
        tombstone.version = 42;
        tombstone.state = RegionState::Tombstone;
        let decoded = RegionMeta::decode(&tombstone.encode()).unwrap();
        assert_eq!(decoded, tombstone);
    }

    // 解码不是记录格式的字节返回 Corruption，不 panic。
    #[test]
    fn decode_garbage_is_corruption() {
        let garbage: &[&[u8]] = &[b"", b"not json", b"{\"id\":1}", &[0xff, 0x00, 0x13]];
        for bytes in garbage {
            let result = RegionMeta::decode(bytes);
            assert!(matches!(result, Err(Error::Corruption(_))), "{bytes:?}");
        }
    }

    // 记录的 key 都以前缀开头，按字节比较的顺序与 ID 的大小顺序相同。
    #[test]
    fn state_keys_sort_by_id() {
        let ids = [0, 1, 2, 10, 255, 256, 1 << 40, u64::MAX];
        let keys: Vec<Vec<u8>> = ids
            .iter()
            .map(|&id| region_state_key(RegionId(id)))
            .collect();
        for key in &keys {
            assert!(key.starts_with(REGION_STATE_PREFIX));
        }
        for pair in keys.windows(2) {
            assert!(pair[0] < pair[1], "{:?} 应排在 {:?} 之前", pair[0], pair[1]);
        }
    }
}
