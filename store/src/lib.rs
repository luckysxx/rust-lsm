//! 多 region 的存储：一个管理者手里有多个 region，每个 region 是一个独立的 `lsm::db::Db`。
//!
//! 引擎本身不知道自己只存了一部分 key，范围记在这一层。"有哪些 region、各管哪段范围"
//! 记在元数据库里（另一个 `Db`），每个 region 一条 [`region::RegionMeta`]。
//! 设计见 `lsm/notes/r01-multi-region-engine.md`。

pub mod error;
pub mod meta;
pub mod range;
pub mod region;
pub mod router;
pub mod store;
pub mod table;
