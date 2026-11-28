## 运行条件

- 被测对象：store
- 被测对象说明：64 个 region，资源每个 region 一整份：每个 region 的 memtable 上限 64.00 MB、块缓存 16.00 MB，不写 WAL，L0 之下 4 层，后台按 leveled 合并（L0 触发值 2，层间比例 10，基准大小 128 MB）；结束时各 region 合计：memtable 221.3 MB，0 张冻结的 memtable 等待落盘，L0 有 0 个 SST，L1 往下各层依次有 0 / 0 / 0 / 0 个，块缓存里有 0 个块（0.0 MB）
- 参数：`--target store --regions 64 --budget per-region --threads 4 --batch-size 1 --num 2000000 --value-size 100 --seed 1 --scan-length 100 --hot-key-percent 10 --hot-op-percent 90 --idle-secs 5 --memtable-mb 64 --block-cache-mb 16 --max-levels 4 --compaction leveled --l0-trigger 2 --level-multiplier 10 --base-level-mb 128 --wal off --workloads fillrandom,readrandom,readhot,idle`
- key 16 字节，value 100 字节，4 个线程；范围扫描每次读 100 条；写负载每次调用写 1 条
- 编译：release，工具链 1.98.1-aarch64-apple-darwin
- 系统：macos aarch64，逻辑 CPU 10 个
- CSV：追加到 `bench/results/2026-11-28-r02-before.csv`，label 为 `before`

## 吞吐与延迟

| 负载 | 操作数 | 耗时 (s) | 吞吐 (ops/s) | 写入 (MB/s) | p50 (µs) | p99 (µs) | p99.9 (µs) | 最大 (µs) | 查到或读到的记录 | 之后等后台 (s) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| fillrandom | 2000000 | 0.800 | 2498758 | 276.4 | 1.46 | 3.58 | 7.50 | 173.82 | 0 | 0.001 |
| readrandom | 2000000 | 1.068 | 1871967 | — | 1.75 | 5.29 | 26.09 | 10633.22 | 2000000 | 0.001 |
| readhot | 2000000 | 0.788 | 2538255 | — | 1.33 | 3.58 | 10.46 | 4493.31 | 2000000 | 0.001 |
| idle | 0 | 5.000 | — | — | — | — | — | — | — | 0.005 |

## CPU 与线程

CPU 时间是整个进程的（所有线程合计，含基准自己的工作线程），由 `getrusage` 读出；线程数在计时结束、工作线程退出之后读，基本是被测对象的后台线程加主线程。

| 负载 | 计时期间 CPU (s) | 平均用的核数 | 等后台期间 CPU (s) | 结束时的线程数 |
| --- | ---: | ---: | ---: | ---: |
| fillrandom | 3.193 | 3.99 | 0.001 | 131 |
| readrandom | 3.968 | 3.71 | 0.001 | 131 |
| readhot | 3.107 | 3.94 | 0.001 | 131 |
| idle | 0.125 | 0.03 | 0.005 | 131 |

## 放大

| 负载 | 用户写入 (字节) | 磁盘写入 (字节) | 其中 WAL (字节) | WAL fsync 次数 | 写放大 | 每次点查进入的 SST | 每次点查被 Bloom filter 排除的 SST | 每次点查读的数据块 | 结束时 L0 / L1 / … 的 SST | 结束时 SST 的总字节 | 空间放大 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| fillrandom | 232000000 | 0 | 0 | 0 | 0.00 | — | — | — | 0 / 0 / 0 / 0 / 0 | 0 | 0.00 |
| readrandom | 0 | 0 | 0 | 0 | — | 0.00 | 0.00 | 0.00 | 0 / 0 / 0 / 0 / 0 | 0 | 0.00 |
| readhot | 0 | 0 | 0 | 0 | — | 0.00 | 0.00 | 0.00 | 0 / 0 / 0 / 0 / 0 | 0 | 0.00 |
| idle | 0 | 0 | 0 | 0 | — | — | — | — | 0 / 0 / 0 / 0 / 0 | 0 | 0.00 |
| 合计 | 232000000 | 0 | 0 | 0 | 0.00 | — | — | — | — | — | — |

空间放大 = 结束时 SST 的总字节 ÷ 全部 key 各一份的大小（232000000 字节）。
