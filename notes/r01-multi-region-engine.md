# 多 region 的引擎：路由与 region 表

状态：已有正文（代码在 `store/`）

## 位置

L01～L15 做出的 `Db` 管理整个 key 空间：一个目录、一个 LSM。这一组（R01～R04）把 key 空间切成多个 region，每个 region 是一个独立的 LSM，由一个管理者统一管理。这是走向分布式的第一步：region 是以后能被整块挪到别的进程、别的机器上的单位。分片的一般原理见知识库笔记《分片与 region》。

- 本篇 R01：一个管理者手里有多个 region，请求按 key 找到所属的 region；region 的划分要持久化，重启后恢复。
- 下一篇 R02：N 个 region 不能各起两个线程、各有一份块缓存，资源要共享并设总上限。
- 再下一篇 R03：region 分裂，只改元数据、不搬数据。
- 最后 R04（优化，可选）：把后台任务与写路径换成线程池、worker 模式或异步 Rust，用基准比较。

## 背景：为什么每个 region 一个 LSM

一台机器上的多个 region 有两种存法：所有 region 共用一个 LSM（TiKV 原来的 raftstore，key 本身决定属于哪个 region），或每个 region 一个 LSM（TiKV 的 raftstore-v2 叫 tablet，GreptimeDB 的 mito2 也是这样）。本项目选后者：

- `Db` 已经是一个完整的 LSM，一个 region 直接用一个，不用改 key 的编码。
- 每个文件只属于一个 region，以后迁移、删除一个 region 就是处理它自己的目录。
- 分裂时可以把文件整个共享给子 region（R03），不必在一个大 LSM 里按范围找数据。

代价在 R02 解决：每个 region 有自己的 memtable、flush 与 compaction，数量一多，线程、内存、缓存都要统一管控。

## 全景

```
路由层：一份缓存  key → (region ID, 版本号)
      │  请求带上 region ID 与版本号
      ▼
管理者（TiKV 叫 Store，GreptimeDB 叫 datanode）
  ├─ 内存：region 表（按范围查 ID、按 ID 查 region）
  ├─ meta/        元数据库：每个 region 一条记录，加上"下一个 region ID"
  └─ regions/
       ├─ 1/      一个完整的 LSM（manifest、WAL、SST）
       ├─ 2/
       └─ 3/
```

三条分工：

- **LSM 不知道自己只存了一部分 key。** 范围记在 region 这一层，`Db` 本身不改。
- **元数据库是权威。** "有哪些 region、各管哪段范围、版本是多少"以它为准；region 目录只是数据。
- **路由层只有缓存。** 缓存丢了可以从管理者重建，旧了由版本号发现并纠正。它不是权威，所以说它"无状态"指的是这个意思：手里有一份可以随时丢掉的副本。

## region 记录

一条记录描述一个 region：

| 字段 | 说明 |
| --- | --- |
| region ID | 分配后不变、不重复使用 |
| start key、end key | 左闭右开 `[start, end)`；第一个 region 的 start 为空，最后一个的 end 表示正无穷 |
| 版本号 | 范围变化（分裂、以后的合并）时递增 |
| 状态 | 正常，或墓碑（已删除、目录还没清理完） |

**状态字段**是为崩溃准备的：删除一个 region 要"改记录"和"删目录"两步，崩在中间时，重启后要能看出"这个 region 正在删，要接着删完"。TiKV 的 `RegionLocalState` 也是"状态 + region 信息"，状态里还有 `Applying`（正在接收快照）与合并相关的几种，单机暂时用不到。

**目录路径不存。** 它能由 ID 推出来：`{根目录}/regions/{id}/`。能推出来的东西不存，否则有两个真相来源：记录里的路径与目录的实际名字对不上时不知道信谁；整个数据目录挪到别处后，存下的绝对路径全部失效。TiKV v2 也只存足以推出路径的信息（`tablet_path(id, suffix)`，后缀区分同一个 region 先后用过的几份 tablet）；本项目的 region ID 不重复使用，暂时不需要后缀。

**下一个 region ID 也要持久化。** 它不属于某个 region，而是管理者的：分裂时子 region 要新 ID，且不能与用过的重复。道理与 manifest 记下的下一个 SST 编号相同。TiKV 的新 ID 由 PD 分配，随分裂请求带来；没有集中的分配者时就由管理者自己记。

## region 表的持久化

版本号一变就要"改那一条"，看起来像原地更新。但磁盘上的可变状态几乎从不原地改字节，常见的是三种办法：

| 办法 | 怎么"更新" | 崩溃安全靠什么 | 代价 |
| --- | --- | --- | --- |
| 整份重写 | 整张表写进临时文件，同步，rename 覆盖，再同步目录 | rename 的原子性：读到的要么是旧的一整份，要么是新的一整份 | 每加一种改动都要自己写序列化与换文件；表很小（一千个 region 约一百 KB），速度不是问题 |
| 追加增量 | 追加一条新记录，重放时同一个 ID 以最后一条为准 | 帧校验与截掉残尾 | 记录越积越多，要定期整份写一个新文件再切过去（RocksDB 的 MANIFEST 滚动）；恢复规则要再写一套 |
| 存进一个 KV 引擎 | 每个 region 一个 key，更新就是写入 | 引擎自己的 WAL | 为几条小记录多开一个引擎 |

本项目用第三种，存进另一个 `Db` 实例（`{根目录}/meta/`）。key 是 `region/{id}` 这样的字符串，value 是编码后的记录，另有一条记下一个 region ID。它直接得到：

- **写批次的原子性**（L15）：分裂时"父 region 缩小、子 region 出现、下一个 ID 加一"一次写下，不会出现范围重叠或空洞。
- **同步写**（L14）：元数据的改动都带 `sync`，返回时已经落盘。
- **崩溃恢复**（L13、L14）：重放 WAL、读回 manifest 的代码不用重写。

元数据不能放进某个 region 自己的 `Db`：region 会被创建、删除、分裂，"有哪些 region"这份信息必须在所有 region 之外。TiKV 的两个版本正好对照：v1 所有 region 共用一个 RocksDB，元数据也放在里面（`CF_RAFT` 列族）；v2 每个 region 一个 tablet，元数据就搬到所有 tablet 之外的 raft engine。

元数据库的 `Db` 也有自己的后台线程，数据量很小，可以不开 compaction；R02 再让它与 region 共享线程。

## 与 region 目录的先后

道理与 [L13](13-manifest.md) 的"先写 SST、再记 manifest"相同：**记录是权威，目录跟着记录走。**

- **创建**：先建目录、打开其中的 LSM，再写记录。崩在中间时留下一个没有记录的目录，打开时删掉。
- **删除**：先把记录改成墓碑，再删目录，最后去掉记录。崩在中间时，打开看到墓碑就接着删完。
- **打开**：读出元数据库里的全部记录，处理墓碑，按记录打开各个 region，删掉 `regions/` 里没有记录的目录。

## 内存里的查找

region 互不重叠，按范围排好。找 key 所在的 region 就是"start key ≤ key 的最后一个"。Rust 标准库的 `BTreeMap` 是按 key 排序的映射，能按范围取：

```rust
use std::collections::BTreeMap;

fn main() {
    // 三个 region：["", "g")、["g", "p")、["p", +∞)。键是 start key，值是 region ID。
    let mut by_start: BTreeMap<Vec<u8>, u64> = BTreeMap::new();
    by_start.insert(b"".to_vec(), 1);
    by_start.insert(b"g".to_vec(), 2);
    by_start.insert(b"p".to_vec(), 3);

    for key in [&b"apple"[..], b"g", b"hello", b"zebra"] {
        // 所有 start key <= key 的条目里，取最后一个。
        let found = by_start.range(..=key.to_vec()).next_back();
        let (start, id) = found.unwrap();
        println!("{:<6} -> region {} (start = {:?})",
            String::from_utf8_lossy(key), id, String::from_utf8_lossy(start));
    }
}
```

输出：

```
apple  -> region 1 (start = "")
g      -> region 2 (start = "g")
hello  -> region 2 (start = "g")
zebra  -> region 3 (start = "p")
```

`g` 落进 region 2，因为区间左闭右开。若允许空洞，找到之后还要检查 key < end key。

通常配两张表：一张按范围找 ID，一张按 ID 找 region（记录与打开的 `Db`）。TiKV 的 `StoreMeta`（`components/raftstore/src/store/fsm/store.rs`）就是 `region_ranges: BTreeMap<Vec<u8>, u64>` 与 `regions: HashMap<u64, Region>`；它的键用 end key，查法换成"第一个 end key > key 的条目"，效果相同。

这张表每个请求都读，创建与分裂才改，是"读得多、偶尔换一整份"的问题，与 `LsmStorage` 的 `state: RwLock<Arc<LsmStorageState>>` 同类。

## 路由与版本号

请求带上 region ID 与版本号，region 一侧做两道检查：

1. **版本号对得上。** 对不上说明路由层的缓存旧了，返回版本不匹配的错误。错误里直接带上 region 当前的信息，路由层据此更新缓存，不必再整份重读。TiKV 的 `EpochNotMatch` 就带着最新的 region（`components/raftstore/src/store/util.rs` 的 `compare_region_epoch`）。
2. **key 在自己的范围里。** 版本号只能发现"表变了"，发现不了路由本来就算错（代码错误，或者绕过路由直接拿到了 region）。守住"数据只进自己范围"的是这一道。TiKV 的 `check_key_in_region` 返回 `KeyNotInRegion`。

TiKV 的 epoch 有两个数：`version` 在范围变化时递增，`conf_ver` 在副本成员变化时递增；普通读写只查 `version`。单机只需要 `version`。

**检查与写入必须是原子的。** "检查通过 → 分裂发生 → 写进了已经缩小的父 region"会让检查白做。TiKV 靠 Raft 日志把普通写与分裂排成一列，apply 时再查一次；没有 Raft 时靠锁：分裂与"检查加写入"在同一个 region 上互斥。R01 还没有分裂，但接口要按这个约束设计，R03 实现。

## 跨 region 的写批次

L15 的一批写入是 WAL 的一条记录，所以整批原子。落在两个 region 的批次是两份 WAL 的两次追加，中间崩溃就只生效一半。

所以分两层处理：

- **region 一侧只接受落在自己范围里的批次。** 版本号查一次，再逐条查 key，全部通过才交给引擎写成一条 WAL 记录；有一个 key 越界就整批不写，返回"key 不在 region 里"。必须全部查完再写，边查边写会在查到越界那条时已经写下了前面的。空批次也查版本号。
- **客户端按 region 拆开，各组分别发。** region 的边界调用方看不见，而且会变：今天落在一个 region 里的批次，分裂之后可能跨了两个。要求调用方的批次落在一个 region 里，等于让它承担一种它无法预防的错误。拆开以后每组在自己的 region 里原子，组与组之间不原子，中途失败时已经成功的组不会撤回；文档必须写明这一点。同一个 key 总在同一组，组内保持原来的顺序，"后面的覆盖前面的"仍然成立。

工业系统也是这样分层：TiKV 里一个 Raft 命令只能属于一个 region，raw KV 的批量写由客户端按 region 拆开、不保证原子；跨 region 的原子性由上面的事务层提供（Percolator 两阶段提交，以 primary key 的提交为准），对应本项目 L16 起的 MVCC 与事务。

## 路由层（客户端）

调用方只说"写 hello"，路由层把它翻译成"region 几、版本几"，出错时修正缓存再重发：

```text
查缓存：哪个 region 包含这个 key？没命中 → 问服务端要包含它的那个 region，放进缓存
用缓存里的 (region ID, 版本号) 发请求
  成功              → 返回
  版本不匹配        → 用错误带回的当前记录更新缓存，重来
  region 不存在     → 从缓存里删掉用过的那一项，重来
  key 不在 region 里 → 不重试
  存储错误          → 不重试
最多试固定次数，用完返回最后一次的错误
```

- **按需、逐个 region 加载。** 启动时缓存是空的，查不到才问；不需要整张表。TiKV 的客户端（client-go）就是这样，问的对象是 PD（`GetRegion`）。本项目在服务端加一个"包含这个 key 的 region"的查询，返回记录的副本而不是服务端的对象，隔上网络也能用。
- **放进新记录前删掉与它重叠的旧项。** 分裂后父 region 缩小，缓存里可能还是旧的大范围；不删的话同一个 key 被两项覆盖。重叠的旧项有两种：下界在新记录之前、上界伸进来的前一项（上界为空也算），以及下界落在新范围里的项。首尾相接（前一项的上界等于新下界）不算重叠。删完之后缓存里的范围互不重叠，但可以有空洞：按 key 找到的"下界不大于它的最后一项"只是候选，还要确认它的范围包含这个 key。
- **删除只删自己用过的那一项。** "region 不存在"时删掉请求用的那条记录；如果别的线程已经在同一个下界上换成了别的 region，就不动。
- **重试要有上限。** 正常情况下刷新一次就成功；没有上限的话，别的错误会让请求无限循环。同一进程里刷新后立刻重发即可；隔上网络以后，有些错误要等对方恢复（例如 leader 切换），TiKV 客户端改为限制总等待时间、两次之间退避（`Backoffer`）。
- **写批次失败的那一组要重新分组。** 收到版本不匹配说明 region 可能已经分裂，这一组的 key 可能分散到了几个 region，按刷新后的缓存重新分组再发，不能原样重发。

## 跨 region 的扫描

扫描是第一个天然跨 region 的操作：扫 `["apple", "zebra")` 依次经过好几个 region。要定三件事：范围怎么表示、一个 region 怎么只交出自己的数据、几段怎么接起来。

### 范围统一成左闭右开

用户的范围两端各是 `Included`、`Excluded`、`Unbounded` 之一，九种组合；region 的范围只有 `[start, end)` 一种形状（`end` 为空表示没有上界）。在入口把请求也换成这种形状，求交集、找 region、判断何时换下一个 region 就都是同一种比较。TiKV 的 `raw_scan` 只接受 `start_key` 与 `end_key: Option`。

转换靠"紧挨着的下一个 key"：`successor(k) = k + [0x00]`。

```text
下界 Included(k) → start = k               上界 Excluded(k) → end = k
下界 Excluded(k) → start = k + [0x00]      上界 Included(k) → end = k + [0x00]
下界 Unbounded   → start = []              上界 Unbounded   → 没有上界
```

没有 key 严格夹在 `k` 与 `k + [0x00]` 之间：比 `k` 大的 `x`，要么以 `k` 为真前缀，至少多一个字节，最小就是多一个 `0x00`；要么在某一位第一次比 `k` 大，而 `k + [0x00]` 在那一位与 `k` 相同。所以"大于 `k`"与"不小于 `k + [0x00]`"是一回事。

### 服务端：一个 region、一批

region 一侧的扫描请求是 `(region ID, 版本号, start, end, limit)`，返回最多 `limit` 条记录：

```text
拿 region 的读锁（一整批都在锁里）
  版本号不对                              → 版本不匹配
  start 不在 [start_key, end_key) 里      → key 不在 region 里（start 等于上界也算）
  end 取请求的 end 与 region 上界中较小的
  范围为空、limit 为 0                    → 空的一批
  建引擎游标，读最多 limit 条，复制出来
放锁
```

- **裁剪必须在 region 一侧做。** 分裂之后子 region 共享父 region 的 SST，父 region 的 `Db` 里留着已经划出去的 key；把引擎游标直接交出去就会读到别人的数据。裁剪就是把交集的上界交给引擎，由引擎在上界处停下，不逐条过滤。TiKV 建 region 的游标时把上下界与 region 的范围取更紧的一个（`region_snapshot.rs` 的 `update_lower_bound`、`update_upper_bound`），`seek` 的起点必须在 region 里（`should_seekable`）。
- **起点等于上界也算不在 region 里。** 正向扫描从上界开始什么也读不到，按"key 不在 region 里"处理，由客户端在发请求前判断。TiKV 的检查包含上界（`check_key_in_region_inclusive`），因为反向扫描的起点就是上界；支持反向扫描时要放宽。
- **空的请求照样检查。** 范围为空或 `limit` 为 0 时返回空的一批，但先查版本号与起点：带着错误版本号或错误起点的请求总是报错，与空写批次照样查版本号是同一条规则。
- **一批都在锁里。** 一批最多 `limit` 条，耗时有限，可以整批持锁，分裂插不进来；每一批对应它那一刻的 region 范围。

### 为什么返回一批而不是游标

服务端与客户端以后隔着网络。游标是服务端内存里的对象，持有内存表与 SST 的引用，交不到另一台机器上。跨网络扫描有三种做法：

| 做法 | 服务端状态 | 代价 | 例子 |
|---|---|---|---|
| 分批：每次最多 `limit` 条，客户端从最后一个 key 的下一个接着要 | 无 | 每批重建一次游标、每条复制一次 | TiKV `raw_scan` |
| 服务端游标：返回编号，客户端带编号要下一批 | 有 | 游标引用的文件删不掉；要超时；服务端重启或换 leader 就丢了 | MongoDB `getMore`、Elasticsearch scroll |
| 流式：一次请求，服务端沿长连接持续推送 | 流的期间有 | 整个流期间游标开着 | TiKV coprocessor 的流式接口 |

接口从一开始就做成"一个请求、一个回复"的形状（参数与返回值都是自己拥有的数据），中间插进网络时不用改。

### 客户端：一批批地要，接起来

```text
cur = start
要下一条时缓冲空了，才要下一批：
  cur 已经到达 end → 结束
  region = 包含 cur 的 region（每批都重新找）
  批 = 向它要 [cur, end) 的最多 limit 条（缓存过期时修正后重试）
  满 limit 条 → cur = 最后一个 key 的下一个
  不满        → 这个 region 扫完了，cur = 这次所用记录的上界；没有上界就结束
```

- **每批都按 `cur` 重新找 region。** 不记"当前是哪个 region"，换 region、途中分裂都由这一条处理。一批正好满、最后一个 key 的下一个恰好等于 region 的上界时，按 `cur` 找到的就是下一个 region，不会把落在上界上的起点发给原来的 region。
- **"不满就跳到上界"用这次成功请求所用的记录。** 它的版本号对得上，范围就是服务端此刻的范围。如果用的是没核对过的旧记录（例如分裂前的"一直到 +∞"），不满一批就会被误当成扫完了整个范围，后面的数据悄悄漏掉。扫描比写入更依赖版本号：写错地方有范围检查挡着，少读一段没有任何检查能发现。
- **惰性。** 只在缓冲空了时才要下一批，调用方只取前几条时不会多要后面的 region。在 Rust 里做成标准库的 `Iterator`，每项是 `Result<(key, value)>`：批已经复制成自己拥有的数据，每项能脱离扫描器单独存在，不像引擎游标那样借用内部数据、到下一次前进就失效。调用方用 `take(n)` 限制条数，用 `collect::<Result<Vec<_>>>()` 收齐（中途出错时整体是那个错误）。
- **批大小不能为 0。** 一批 0 条永远推进不了 `cur`，扫描会卡住；这是调用方的编程错误，直接拒绝。

- **按 key 接着找，不按 region ID。** 途中发生分裂时，按 `cur` 找总能找到当时真正包含它的 region，不漏也不重复。
- **不是一致快照。** 每一批在不同时刻读，拼起来不是同一时刻的视图。TiKV 的 raw scan 也不保证；事务读能保证，是因为 MVCC 让每个 region 都按同一个时间戳读。引擎自己的游标也不是严格的数据快照：可写的内存表在冻结前还在接收写入。
- **错误分三类。** 版本不匹配、region 不存在说明缓存旧了：刷新缓存，从 `cur` 重新要，已经交出的都小于 `cur`，不会重复。key 不在 region 里说明版本号对得上（路由层记着的就是现在的范围）却算错了，是路由层的错误，重试只会再错一次。存储错误让整个扫描失败。
- **交出去的收不回来。** 中途出错时，调用方已经拿到前面几批；它们不能当作完整结果。需要"要么全有、要么全无"的调用方自己先收齐。

## 代码放在哪

- **crate** 是 Rust 的编译单位，也是可见性的边界：别的 crate 只能用标了 `pub` 的东西。
- **模块**是 crate 内部的分组，例如 `engine/src/wal.rs`。
- **workspace** 把几个 crate 放在一起管理；`lsm/` 现在有 `engine`（库）、`bench` 与 `cli`（两个程序，依赖 `engine`）。

判断标准是**依赖方向**：上层知道下层，下层不知道上层。region 管理在 LSM 之上，放进 `engine` 就反了：引擎里出现它本不该知道的概念。所以 region 管理放在 `engine` 之上的新 crate，依赖 `engine`。

新 crate 只能用 `engine` 的公开接口，编译器替你守住边界：R03 需要"丢掉某个范围内的 key"时，必须在 `engine` 里加一个正式的、与 region 无关的公开接口，而不是在 region 的代码里碰引擎的内部。代价是多一个 `Cargo.toml`，以及要把一些现在是内部的东西正式公开。

工业对照：TiKV 的引擎是 `engine_traits`（接口）与 `engine_rocks`（实现），region 管理是另一个 crate `raftstore`，依赖 `engine_traits`；GreptimeDB 的 `datanode` 依赖 `mito2`，反过来不依赖。mito2 自己内部也管多个 region，因为它的引擎一开始就按多 region 设计；本项目的 LSM 是先写好的单个引擎，TiKV 的分法更贴近。

## 本项目的做法

- 每个 region 一个独立的 `Db`，目录 `{根目录}/regions/{id}/`；`engine` 不改。
- region 记录：ID、`[start, end)`、版本号、状态（正常、墓碑）；路径由 ID 推出，不存。
- 元数据库是 `{根目录}/meta/` 里的另一个 `Db`：每个 region 一条记录，加一条下一个 region ID；改动用写批次、带同步。
- 创建先建目录再写记录，删除先写墓碑再删目录；打开时以记录为准，清理多余的目录。
- 内存里按范围找 ID、按 ID 找 region 两张表，换表的方式与 `LsmStorageState` 相同。
- 请求带 region ID 与版本号；region 检查版本号与 key 的范围，版本不匹配的错误带上当前的 region。
- 跨 region 的写批次返回错误；扫描每次只针对一个 region、返回最多 `limit` 条，region 一侧裁剪到交集；跨 region 由客户端一批批地要、按 key 接起来，不保证一致快照。
- 错误分三类：缓存过期（版本不匹配、region 不存在）刷新后重发；路由出错（key 不在 region 里）不重试；存储出错不重试。
- 路由层的缓存按需、逐个 region 加载，放进新记录前删掉重叠的旧项；重试固定次数；写批次按 region 拆开、组间不原子，失败的组刷新后重新分组。
- 代码放在 `engine` 之上的新 crate。

## 给分裂留下的约束

R03 的做法（子 region 硬链接共享父 region 的 SST、分裂前先 flush memtable、之后在后台删掉范围外的数据）对本篇提出三点要求，本篇的设计已经满足：

- 扫描在 region 层裁剪到自己的范围；
- 检查版本号与写入在同一个 region 上互斥；
- "父缩小、子出现、ID 加一"能一次原子写下（元数据库的写批次）。

## 工业对照

- **TiKV**：
  - region 的范围是 `[start_key, end_key)`，`RegionEpoch` 的 `version` 在分裂、合并时递增；分裂时父 region 的版本加上新 region 的个数，子 region 抄父 region 的新 epoch（`components/raftstore/src/store/fsm/apply.rs` 的 `exec_batch_split`）。
  - region 状态 `RegionLocalState` 由 `peer_storage.rs` 的 `write_peer_state` 写进 `CF_RAFT`，key 是 `keys::region_state_key(region_id)`；分裂时新旧 region 的状态在同一个 write batch 里写下；启动时 `fsm/store.rs` 扫描 `CF_RAFT` 恢复所有 region，遇到 `Tombstone` 清理残留。
  - raftstore-v2 每个 region 一个 tablet，目录名由 `engine_traits/src/tablet.rs` 的 `tablet_path(id, suffix)` 拼出；region 状态存在 raft engine（`put_region_state`）。
  - 检查：`util.rs` 的 `check_key_in_region`、`check_region_epoch`、`compare_region_epoch`。
- **GreptimeDB**：datanode 的 `RegionServer`（`src/datanode/src/region_server.rs`）按 region ID 找到引擎；`RegionId` 是表 ID 加 region 编号（`src/store-api/src/storage/descriptors.rs`）；数据目录 `{table_id}/{region_id}/`。datanode 自己不存范围表：范围由表的分区规则决定，存在 metasrv；每个 region 自己的元数据在它目录里的 manifest。

## 常见错误

- **只靠路由层算对 region。** region 自己不检查 key 的范围，路由一出错数据就写进了别的 region，而且之后很难发现。
- **检查版本号与写入分开做。** 中间插进一次分裂，带旧版本的写入落进已经缩小的父 region。
- **把能推出来的东西存进记录。** 存了绝对路径，数据目录一挪就打不开。
- **先写记录再建目录。** 崩在中间，记录指向一个不存在的 region，打开时只能报错。
- **跨 region 的批次拆开却不说明。** 调用方以为整批原子，崩溃后只看到一半。拆开可以，组间不原子必须写进接口文档。
- **缓存放进新记录时不删重叠的旧项。** 分裂前的大范围还留着，同一个 key 时而路由到旧项、时而路由到新项。
- **重试没有上限。** 别的 bug 让缓存永远修不好时，请求在路由层无限循环。
- **扫描把 LSM 的游标直接交出去。** 分裂之后读到范围外的 key。
- **续扫时按 region ID 找下一段。** 途中分裂过的话会漏掉或重复一段；应该按下一个要读的 key 找。
- **把"key 不在 region 里"也当缓存过期来重试。** 版本号先查过，走到查范围说明缓存是新的，重试只会反复失败。
- **扫描接口返回游标。** 进程内能用，隔上网络就交不出去，只能改接口。

## 资料

- 知识库笔记《分片与 region》：切法、路由与版本号、分裂合并、迁移、引擎里的两种组织。
- TiKV（commit `6cdd89619`）：`components/raftstore/src/store/util.rs`、`region_snapshot.rs`（扫描时的上下界与起点检查）、`src/storage/mod.rs` 的 `raw_scan`、`fsm/store.rs`（`StoreMeta`、启动时的扫描）、`fsm/apply.rs`（分裂）、`peer_storage.rs`（`write_peer_state`）、`components/keys/src/lib.rs`、`components/raftstore-v2/src/operation/command/admin/split.rs`。
- GreptimeDB：`src/store-api/src/region_engine.rs`、`src/datanode/src/region_server.rs`。
