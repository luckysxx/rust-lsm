//! 把结果追加到 CSV 文件：每段负载一行，参数与指标并排（长表）。
//!
//! 多次运行（不同的 region 数、资源分法、改动前后）追加到同一个文件，画图时按列筛选、分组。
//! 数字写原始值，不取整；不适用的格子留空。格式按 RFC 4180：逗号分隔，字段里有逗号、
//! 双引号或换行时整个字段加双引号，里面的双引号写两遍。

use std::fs::OpenOptions;
use std::io::Write;

use crate::runner::WorkloadResult;
use crate::target::SstLayout;

/// 描述这次运行的列，每行都重复一遍。值由调用方按同样的顺序给出。
pub const RUN_COLUMNS: &[&str] = &[
    "run_id",
    "label",
    "target",
    "regions",
    "budget",
    "threads",
    "num",
    "value_size",
    "batch_size",
    "memtable_mb",
    "block_cache_mb",
    "compaction",
    "wal",
    "hot_key_percent",
    "hot_op_percent",
];

/// 每段负载自己的列，值由 `result_fields` 给出。
pub const RESULT_COLUMNS: &[&str] = &[
    "workload",
    "ops",
    "elapsed_s",
    "drain_s",
    "ops_per_s",
    "p50_us",
    "p99_us",
    "p999_us",
    "max_us",
    "found",
    "cpu_s",
    "drain_cpu_s",
    "cores_used",
    "threads_after",
    "user_bytes",
    "disk_bytes",
    "wal_bytes",
    "write_amp",
    "tables_probed_per_get",
    "blocks_read_per_get",
    "sst_bytes",
    "sst_layout",
    "space_amp",
];

/// 表头这一行（不含换行）。
pub fn header_line() -> String {
    let mut columns: Vec<&str> = Vec::new();
    columns.extend_from_slice(RUN_COLUMNS);
    columns.extend_from_slice(RESULT_COLUMNS);
    let fields: Vec<String> = columns.iter().map(|column| column.to_string()).collect();
    format_row(&fields)
}

/// 一段负载的指标，顺序与 `RESULT_COLUMNS` 相同。
///
/// `live_bytes` 是全部 key 各一份的大小，空间放大的分母。
pub fn result_fields(result: &WorkloadResult, live_bytes: u64) -> Vec<String> {
    let has_ops = result.ops > 0;
    let latency = &result.latency_nanos;

    // 没有操作（idle）时，吞吐、延迟与"查到的记录"都不适用。
    let ops_per_second = if has_ops {
        result.ops_per_second().to_string()
    } else {
        String::new()
    };
    let latency_micros = |quantile: f64| {
        if has_ops {
            micros(latency.value_at_quantile(quantile))
        } else {
            String::new()
        }
    };
    let max_micros = if has_ops {
        micros(latency.max())
    } else {
        String::new()
    };
    let found = if has_ops {
        result.found.to_string()
    } else {
        String::new()
    };

    let threads_after = optional(result.threads.map(|count| count.to_string()));

    // 被测对象没有引擎计数器（btreemap、memtable）时，放大的几列都留空。
    let stats = result.stats.as_ref();
    let user_bytes = optional(stats.map(|stats| stats.user_bytes_written.to_string()));
    let disk_bytes = optional(stats.map(|stats| stats.disk_bytes_written().to_string()));
    let wal_bytes = optional(stats.map(|stats| stats.wal_bytes_written.to_string()));
    let write_amp = optional(
        stats
            .and_then(|stats| stats.write_amplification())
            .map(|value| value.to_string()),
    );
    let tables_probed = optional(
        stats
            .and_then(|stats| stats.tables_probed_per_get())
            .map(|value| value.to_string()),
    );
    let blocks_read = optional(
        stats
            .and_then(|stats| stats.blocks_read_per_get())
            .map(|value| value.to_string()),
    );

    let layout = result.sst_layout.as_ref();
    let sst_bytes = optional(layout.map(|layout| layout.total_bytes.to_string()));
    let sst_layout = optional(layout.map(layout_text));
    let space_amp = optional(layout.map(|layout| {
        let amplification = layout.total_bytes as f64 / live_bytes as f64;
        amplification.to_string()
    }));

    vec![
        result.workload.name().to_string(),
        result.ops.to_string(),
        result.elapsed.as_secs_f64().to_string(),
        result.drain.as_secs_f64().to_string(),
        ops_per_second,
        latency_micros(0.50),
        latency_micros(0.99),
        latency_micros(0.999),
        max_micros,
        found,
        result.cpu.as_secs_f64().to_string(),
        result.drain_cpu.as_secs_f64().to_string(),
        result.cores_used().to_string(),
        threads_after,
        user_bytes,
        disk_bytes,
        wal_bytes,
        write_amp,
        tables_probed,
        blocks_read,
        sst_bytes,
        sst_layout,
        space_amp,
    ]
}

/// 各层文件数写成 `L0/L1/L2/…`，用斜杠分隔，免得和逗号冲突。
fn layout_text(layout: &SstLayout) -> String {
    let mut counts = vec![layout.l0_files.to_string()];
    for count in &layout.level_files {
        counts.push(count.to_string());
    }
    counts.join("/")
}

fn micros(nanos: u64) -> String {
    let value = nanos as f64 / 1000.0;
    value.to_string()
}

fn optional(value: Option<String>) -> String {
    value.unwrap_or_default()
}

/// 一个字段按 RFC 4180 转义：有逗号、双引号或换行时整个加双引号，里面的双引号写两遍。
pub fn escape_field(field: &str) -> String {
    let needs_quotes = field.contains([',', '"', '\n', '\r']);
    if !needs_quotes {
        return field.to_string();
    }
    let doubled = field.replace('"', "\"\"");
    format!("\"{doubled}\"")
}

/// 一行（不含换行）：各字段转义后用逗号连起来。
pub fn format_row(fields: &[String]) -> String {
    let escaped: Vec<String> = fields.iter().map(|field| escape_field(field)).collect();
    escaped.join(",")
}

/// 检查文件能不能接着写：不存在或是空的都可以；已有内容时第一行必须与这次的表头相同。
///
/// 开跑之前调一次，免得跑完几分钟才发现写不进去。返回 `true` 表示还要先写表头。
pub fn check_file(path: &str) -> Result<bool, String> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(format!("读 CSV 文件 {path} 失败：{error}")),
    };
    if content.is_empty() {
        return Ok(true);
    }
    let first_line = content.lines().next().unwrap_or("");
    let expected = header_line();
    if first_line != expected {
        return Err(format!(
            "CSV 文件 {path} 的表头与这一版基准的列不同，不能接着写；换一个文件。\n\
             文件里：{first_line}\n这一版：{expected}"
        ));
    }
    Ok(false)
}

/// 把这次运行的各行追加到文件末尾，需要时先写表头。
///
/// `run_fields` 的顺序与 `RUN_COLUMNS` 相同，每段负载的一行都以它开头。
pub fn append(
    path: &str,
    run_fields: &[String],
    results: &[WorkloadResult],
    live_bytes: u64,
) -> Result<(), String> {
    assert_eq!(
        run_fields.len(),
        RUN_COLUMNS.len(),
        "描述运行的字段数与 RUN_COLUMNS 不一致"
    );
    let needs_header = check_file(path)?;

    let mut text = String::new();
    if needs_header {
        text.push_str(&header_line());
        text.push('\n');
    }
    for result in results {
        let mut fields = run_fields.to_vec();
        fields.extend(result_fields(result, live_bytes));
        text.push_str(&format_row(&fields));
        text.push('\n');
    }

    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| format!("打开 CSV 文件 {path} 失败：{error}"))?;
    file.write_all(text.as_bytes())
        .map_err(|error| format!("写 CSV 文件 {path} 失败：{error}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workload::Workload;
    use hdrhistogram::Histogram;
    use lsm::stats::StatsSnapshot;
    use std::time::Duration;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    fn result(workload: Workload, ops: u64) -> WorkloadResult {
        let mut latency_nanos = Histogram::<u64>::new(3).unwrap();
        if ops > 0 {
            latency_nanos.record(1500).unwrap();
            latency_nanos.record(2500).unwrap();
        }
        WorkloadResult {
            workload,
            ops,
            elapsed: Duration::from_millis(500),
            drain: Duration::from_millis(250),
            cpu: Duration::from_millis(1000),
            drain_cpu: Duration::from_millis(100),
            threads: Some(5),
            latency_nanos,
            found: ops,
            user_bytes: 0,
            stats: None,
            sst_layout: None,
        }
    }

    // 普通字段原样写；有逗号、引号、换行的字段加引号，里面的引号写两遍。
    #[test]
    fn escapes_only_when_needed() {
        assert_eq!(escape_field("before"), "before");
        assert_eq!(escape_field(""), "");
        assert_eq!(escape_field("a,b"), "\"a,b\"");
        assert_eq!(escape_field("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(escape_field("two\nlines"), "\"two\nlines\"");
        assert_eq!(format_row(&strings(&["x", "a,b", ""])), "x,\"a,b\",");
    }

    // 表头的列数与每行的字段数相同。
    #[test]
    fn rows_match_the_header() {
        let header_columns = RUN_COLUMNS.len() + RESULT_COLUMNS.len();
        assert_eq!(header_line().split(',').count(), header_columns);

        let fields = result_fields(&result(Workload::ReadRandom, 2), 100);
        assert_eq!(fields.len(), RESULT_COLUMNS.len());
    }

    // 有操作时吞吐与延迟写原始值；没有引擎计数器时放大的几列留空。
    #[test]
    fn result_fields_write_raw_values() {
        let fields = result_fields(&result(Workload::ReadRandom, 2), 100);
        let column = |name: &str| {
            let index = RESULT_COLUMNS.iter().position(|c| *c == name).unwrap();
            fields[index].clone()
        };

        assert_eq!(column("workload"), "readrandom");
        assert_eq!(column("elapsed_s"), "0.5");
        assert_eq!(column("ops_per_s"), "4");
        assert_eq!(column("cores_used"), "2");
        assert_eq!(column("found"), "2");
        assert_eq!(column("threads_after"), "5");
        assert_eq!(column("write_amp"), "");
        assert_eq!(column("sst_layout"), "");
        // 直方图有 3 位有效数字的精度，1500 ns 落在 1.5 µs 附近。
        let p50: f64 = column("p50_us").parse().unwrap();
        assert!((1.49..=1.51).contains(&p50), "p50 是 {p50}");
    }

    // idle 没有操作：吞吐、延迟与查到的记录留空，CPU 照常写。
    #[test]
    fn idle_leaves_throughput_and_latency_empty() {
        let fields = result_fields(&result(Workload::Idle, 0), 100);
        let column = |name: &str| {
            let index = RESULT_COLUMNS.iter().position(|c| *c == name).unwrap();
            fields[index].clone()
        };

        assert_eq!(column("ops"), "0");
        assert_eq!(column("ops_per_s"), "");
        assert_eq!(column("p50_us"), "");
        assert_eq!(column("max_us"), "");
        assert_eq!(column("found"), "");
        assert_eq!(column("cpu_s"), "1");
    }

    // 有计数器与 SST 时：写放大、读放大、各层文件数与空间放大。
    #[test]
    fn result_fields_include_amplification() {
        let mut fill = result(Workload::FillRandom, 2);
        fill.stats = Some(StatsSnapshot {
            user_bytes_written: 1000,
            flush_bytes_written: 1500,
            gets: 4,
            blocks_read: 2,
            ..StatsSnapshot::default()
        });
        fill.sst_layout = Some(SstLayout {
            l0_files: 3,
            level_files: vec![5, 0],
            total_bytes: 150,
        });

        let fields = result_fields(&fill, 100);
        let column = |name: &str| {
            let index = RESULT_COLUMNS.iter().position(|c| *c == name).unwrap();
            fields[index].clone()
        };

        assert_eq!(column("user_bytes"), "1000");
        assert_eq!(column("disk_bytes"), "1500");
        assert_eq!(column("write_amp"), "1.5");
        assert_eq!(column("blocks_read_per_get"), "0.5");
        assert_eq!(column("sst_bytes"), "150");
        assert_eq!(column("sst_layout"), "3/5/0");
        assert_eq!(column("space_amp"), "1.5");
    }

    fn run_fields(label: &str) -> Vec<String> {
        let mut fields = vec!["1".to_string(), label.to_string()];
        while fields.len() < RUN_COLUMNS.len() {
            fields.push("x".to_string());
        }
        fields
    }

    // 第一次写表头，之后只追加数据行；每行以描述运行的字段开头。
    #[test]
    fn append_writes_header_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("results.csv");
        let path = path.to_str().unwrap();
        let results = [result(Workload::FillRandom, 2), result(Workload::Idle, 0)];

        append(path, &run_fields("before"), &results, 100).unwrap();
        append(path, &run_fields("a,b"), &results[..1], 100).unwrap();

        let content = std::fs::read_to_string(path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], header_line());
        assert!(lines[1].starts_with("1,before,"));
        assert!(lines[2].contains(",idle,0,"));
        assert!(lines[3].starts_with("1,\"a,b\","));
    }

    // 不存在或空的文件可以写；表头不同的文件拒绝，内容不动。
    #[test]
    fn check_file_rejects_a_different_header() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.csv");
        assert_eq!(check_file(missing.to_str().unwrap()), Ok(true));

        let empty = dir.path().join("empty.csv");
        std::fs::write(&empty, "").unwrap();
        assert_eq!(check_file(empty.to_str().unwrap()), Ok(true));

        let old = dir.path().join("old.csv");
        std::fs::write(&old, "run_id,workload\n1,fillrandom\n").unwrap();
        let old = old.to_str().unwrap();
        assert!(check_file(old).is_err());
        let results = [result(Workload::FillRandom, 2)];
        assert!(append(old, &run_fields("x"), &results, 100).is_err());
        let content = std::fs::read_to_string(old).unwrap();
        assert_eq!(content, "run_id,workload\n1,fillrandom\n");
    }
}
