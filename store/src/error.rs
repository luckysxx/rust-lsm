//! 这个 crate 的错误类型：[`crate::store::Store`] 对外的读写与打开、关闭都返回它。
//!
//! 错误分三类，调用方据此决定怎么办：
//!
//! ```text
//! 缓存过期   EpochNotMatch / RegionNotFound
//!            路由层的缓存旧了。刷新缓存、重新分组后重发，可能就成功。
//! 路由出错   KeyNotInRegion
//!            不重试。检查时先比版本号，走到查范围这一步说明版本号对得上，
//!            路由层记着的就是现在的范围，key 还落在外面，是路由层或调用方的错。
//!            刷新缓存后同样的代码会算出同样的结果，重发只会再错一次。
//! 存储出错   Storage（里面是引擎的错误：IO、损坏、参数不对……）
//!            重试也没用，交给上层报错。
//! ```
//!
//! 元数据库、覆盖检查这些更底层的部件仍返回引擎的 [`lsm::error::Error`]，到 `Store` 的
//! 公开接口时用 `?` 变成 [`Error::Storage`]。TiKV 的 raftstore 也是这样：自己的
//! `Error` 里有一种 `Engine` 包着引擎的错误，再加上 `RegionNotFound`、`EpochNotMatch`、
//! `KeyNotInRegion` 等路由类的错误（`components/raftstore/src/errors.rs`）。

use crate::region::{RegionId, RegionMeta};

/// `Store` 的操作可能失败的原因。
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// 引擎或磁盘上的问题：读写文件失败、内容损坏、参数不对等。
    ///
    /// `transparent`：打印和 `source()` 都直接交给里面的引擎错误，不再多包一层说明。
    /// `#[from]` 让 `?` 能把引擎的错误自动变成这一种。
    #[error(transparent)]
    Storage(#[from] lsm::error::Error),

    /// 请求带着的 region ID 不在当前的表里：region 已经被删掉（以后的合并），
    /// 或者路由层算错了。
    #[error("找不到 region {0:?}")]
    RegionNotFound(RegionId),

    /// 请求带着的版本号与 region 当前的版本号不同：region 的范围变过（R03 的分裂），
    /// 路由层的缓存旧了。
    ///
    /// `current` 是 region 当前的记录，路由层直接用它更新缓存，不必整份重读。
    /// 对应 TiKV 的 `EpochNotMatch`（它带的是分裂后的几个 region）。
    #[error(
        "region {:?} 的版本是 {}，请求带的是 {requested}",
        .current.id,
        .current.version
    )]
    EpochNotMatch {
        /// 请求带着的版本号。
        requested: u64,
        /// region 当前的记录。
        current: RegionMeta,
    },

    /// 版本号对得上，key 却不在 region 的范围里：路由层算错了，或者调用方绕过路由
    /// 直接选了 region。写批次里有一个 key 越界时也是这一种，带的是第一个越界的 key。
    /// 对应 TiKV 的 `KeyNotInRegion`。
    #[error("key {key:?} 不在 region {:?} 的范围里", .region.id)]
    KeyNotInRegion {
        /// 请求里的 key。
        key: Vec<u8>,
        /// region 当前的记录。
        region: RegionMeta,
    },
}

/// 这个 crate 通用的返回类型：成功是 `T`，失败是 [`Error`]。
pub type Result<T> = std::result::Result<T, Error>;
