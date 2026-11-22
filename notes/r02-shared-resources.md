# 多个 region 共享资源

状态：未教学

## 主要内容大纲

- 每个 `Db` 各起一个 flush 线程、一个 compaction 线程、各有一份块缓存：region 多了之后线程数、内存与缓存都失控。
- 共享的块缓存（按 region 与 SST 编号区分条目）。
- flush 与 compaction 交给固定数量的线程，并设引擎级的并发上限；对照 mito2 的 worker 与 GreptimeDB #9932（`CompactDispatcher` 的上限按 worker 计算的问题）。
- 全局的 memtable 内存上限：总量超过时挑 region flush（对照 mito2 的 `WriteBufferManager`）。
- 本篇用同步线程做到共享与总上限；换成线程池、worker 模式或异步 Rust 留到 [R04](r04-concurrency-model.md)，用基准比较。

## 资料

- GreptimeDB：`src/mito2/src/worker.rs`（`WorkerGroup::start`、`region_id_to_index`）、`src/mito2/src/memtable/bulk.rs`（`CompactDispatcher`）、`src/mito2/src/flush.rs`（`WriteBufferManager`）。
