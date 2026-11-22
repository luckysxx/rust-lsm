# region 分裂

状态：未教学

## 主要内容大纲

- 为什么分裂：一个 region 太大、太热。
- 只改元数据、不搬数据：子 region 共享父 region 的 SST（硬链接或引用计数），读时按子 region 的范围过滤，之后的 compaction 丢掉范围外的 key。
- 分裂时 memtable 与 WAL 的处理。
- 版本号：分裂后旧路由失效。
- 分裂做到一半崩溃：新旧 region 表与文件的先后。

## 资料

- GreptimeDB：`docs/rfcs/2025-06-20-repartition.md`（重写 manifest、文件被多个 region 引用、全局 GC）。
- TiKV raftstore（v1）：分裂只改边界与 `RegionEpoch.version`，数据留在共用的 RocksDB 里；新旧 region 的状态在同一个 write batch 里写下（`components/raftstore/src/store/fsm/apply.rs` 的 `exec_batch_split`）。
- TiKV raftstore-v2（每个 region 一个 tablet，与本项目结构相同）：`components/raftstore-v2/src/operation/command/admin/split.rs` 用 RocksDB checkpoint 给子 region 硬链接 SST，`log_size_for_flush` 为 0 时先 flush memtable；`components/raftstore-v2/src/worker/tablet.rs` 的 `trim` 先用 `DeleteFiles` 去掉完全在范围外的文件，再在低优先级线程池里 `compact_range` 重写横跨边界的文件，可以重复执行。
