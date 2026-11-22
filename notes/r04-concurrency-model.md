# 并发模型：线程池、worker 与异步 Rust

状态：未教学

## 位置

R01～R03 做完以后，引擎能管多个 region，R02 用最直接的同步线程把后台任务与缓存共享出来、设了总上限。本篇是在此之上的优化，不改对外的读写语义：换一种并发模型，并用基准说明换了之后好在哪里、差在哪里。三部分可以分开做，也可以只做其中一部分。

- 上一篇 R03：region 分裂。
- 本篇 R04：通用线程池、worker 模式、异步 Rust。
- 下一组：MVCC（L16 起）。

## 主要内容大纲

### 线程池

- 起点：R02 之后后台任务由固定的几个线程处理。把它们换成一个通用的线程池：任务队列、固定数量的工作线程、可关闭（等正在做的任务做完）。
- 有界队列与提交失败：队列满了是阻塞提交方、拒绝，还是丢弃；后台任务不能静默丢失。
- 优先级：flush 比 compaction 急（flush 跟不上会让内存涨、写入停顿），对照 RocksDB 的 HIGH/LOW 两个线程池。
- 引擎级的并发上限放在哪：池子的线程数本身，或者池子外再加一个计数信号量；对照 mito2 的 `LocalScheduler`（N 个循环共用一个队列）与 `CompactDispatcher`（信号量）。
- 自己写一个可关闭的线程池，还是用现成的（`rayon`、`threadpool`）；数据并行与任务队列是两种不同的需要。

### worker 模式

- 现在的写路径：调用线程拿锁直接写 WAL 与 memtable，L15 的 group commit 让并发的同步写入共用 fsync。
- worker 模式：固定 W 个 worker，region 按 id 映射到其中一个；写请求经 channel 发给 worker，worker 一次取一批，合成一次 WAL 写入，再逐个回复。线程数与 region 数脱钩，同一个 region 的修改只有一个循环在做。
- 读不经过 worker：读只需要一个不变的快照（当前的 memtable 与 SST 集合），排进 worker 会被写入挡住。
- 代价：多一次线程切换与 channel 往返，单个写入的延迟变长；映射固定，热 region 会拖慢同一个 worker 上的其他 region。
- 与 group commit 的关系：两者都是攒批，一个在调用线程之间排队选领头，一个在 worker 的队列里自然成批。
- 对照：mito2 的 `RegionWorkerLoop`、TiKV 的 batch-system（每个 region 一个状态机，固定的 poller 线程轮流处理）、RocksDB 的写组（没有分片 worker）。

### 异步 Rust

- 什么时候值得用：等待多、计算少的场景（网络、对象存储、大量并发连接）。本地文件 I/O 在 tokio 里本来就是交给阻塞线程池做的，单机引擎换成异步不会自动变快。
- 运行时里的两类线程：跑异步任务的工作线程不能被长时间占住；文件 I/O、压缩、归并这类重活用 `spawn_blocking` 或专门的线程池。
- 异步的限流：`tokio::sync::Semaphore` 的 `acquire_owned`，许可随重活一起移进阻塞任务，做完才归还；对照 mito2 的 `CompactDispatcher`。
- 持锁跨 `.await`：标准库的锁守卫不能跨 `.await` 持有；什么时候换成异步锁，什么时候缩小临界区。
- 接口怎么给：对外仍是同步接口、内部用异步，还是对外提供 `async fn`；两套接口都提供的维护成本。
- 关闭与取消：任务被取消时做到一半的 flush、compaction 怎样收尾；对照 Rust 笔记《超时与取消》《综合练习：正常退出的异步服务》。

### 测量

- 用 L01 的基准对比改动前后：线程数、写吞吐、写入延迟的 P50 与 P99、region 数从 1 增长到上千时的变化。
- 只有在数字上能说明好处的改动才保留；说明不了的，记下结论后回退。

## 资料

- GreptimeDB：`src/mito2/src/worker.rs`（`WorkerGroup::start`、`RegionWorkerLoop::run` 的攒批）、`src/mito2/src/schedule/scheduler.rs`（`LocalScheduler`）、`src/mito2/src/memtable/bulk.rs`（`CompactDispatcher`）、`src/common/runtime/`（全局运行时与阻塞线程池）。
- TiKV：`components/batch-system/`（router、poller、FSM）。
- RocksDB：`db/write_thread.cc`（写组）、`util/threadpool_imp.cc`（线程池与优先级）。
- tokio 文档：`spawn_blocking`、`Semaphore`。
- Rust 笔记：《综合练习：可关闭的线程池》《通道与有界队列》《Tokio 运行时与任务》《阻塞 I/O 与 CPU 工作》《异步锁与持锁跨 await》。
