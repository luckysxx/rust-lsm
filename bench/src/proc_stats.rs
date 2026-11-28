//! 读本进程的 CPU 时间与线程数。标准库没有这两样的接口，只能直接问操作系统。
//!
//! - CPU 时间：`getrusage(RUSAGE_SELF)`，macOS 与 Linux 写法相同。它是进程里所有线程
//!   （包括已经退出的）在用户态与内核态花的时间之和，单调增加，前后两次相减得到一段时间的用量。
//! - 线程数：两个系统各有各的办法。Linux 读 `/proc/self/status` 里的 `Threads:` 一行；
//!   macOS 没有 `/proc`，用 `proc_pidinfo` 读 `PROC_PIDTASKINFO`，取其中的 `pti_threadnum`。
//!   其他系统返回 `None`，报告里写"—"。

use std::time::Duration;

/// 本进程到现在为止花掉的 CPU 时间：用户态加内核态，所有线程合计。
///
/// # Panics
///
/// `getrusage` 失败时。参数固定是 `RUSAGE_SELF` 与一块有效的内存，不应失败。
pub fn cpu_time() -> Duration {
    // SAFETY: `rusage` 是只含整数的 C 结构体，全 0 是合法的值；`getrusage` 只往这块
    // 内存里写，指针在调用期间一直有效。
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    let status = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    assert_eq!(status, 0, "getrusage 失败");
    timeval_to_duration(usage.ru_utime) + timeval_to_duration(usage.ru_stime)
}

/// `timeval`（秒加微秒）换成 `Duration`。两项都不会是负数。
fn timeval_to_duration(time: libc::timeval) -> Duration {
    let seconds = time.tv_sec as u64;
    let micros = time.tv_usec as u64;
    Duration::from_secs(seconds) + Duration::from_micros(micros)
}

/// 本进程此刻有几个线程。读不出来（不支持的系统，或者系统调用失败）时返回 `None`。
#[cfg(target_os = "macos")]
pub fn thread_count() -> Option<usize> {
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    // SAFETY: `proc_taskinfo` 是只含整数的 C 结构体，全 0 是合法的值；`proc_pidinfo`
    // 最多往这块内存里写 `size` 个字节，返回实际写了多少。
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let written = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTASKINFO,
            0,
            (&mut info as *mut libc::proc_taskinfo).cast(),
            size,
        )
    };
    // 写得不够一整个结构体，说明没读出来。
    if written != size {
        return None;
    }
    usize::try_from(info.pti_threadnum).ok()
}

/// 本进程此刻有几个线程。读不出来（不支持的系统，或者系统调用失败）时返回 `None`。
#[cfg(target_os = "linux")]
pub fn thread_count() -> Option<usize> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    parse_thread_count(&status)
}

/// 本进程此刻有几个线程。读不出来（不支持的系统，或者系统调用失败）时返回 `None`。
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn thread_count() -> Option<usize> {
    None
}

/// 从 Linux 的 `/proc/<pid>/status` 的内容里找出线程数。
///
/// 这个文件每行是"名字:<空白>值"，例如 `Threads:\t12`。找到以 `Threads:` 开头的那一行，
/// 把冒号后面去掉首尾空白的部分解析成数字。没有这一行，或者值不是非负整数时返回 `None`。
///
/// 放在所有系统上都编译，这样在 macOS 上也能跑它的测试。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn parse_thread_count(status: &str) -> Option<usize> {
    for line in status.lines() {
        // 带上冒号做前缀，`NotThreads:` 这类行不会被误认。
        let Some(value) = line.strip_prefix("Threads:") else {
            continue;
        };
        let trimmed = value.trim();
        // 解析成 usize，负数和非数字都会失败，`.ok()` 把失败变成 None。
        return trimmed.parse::<usize>().ok();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    // CPU 时间单调增加：忙一会儿之后读到的比之前大。
    #[test]
    fn cpu_time_grows_while_busy() {
        let before = cpu_time();
        let mut sum = 0u64;
        let started = std::time::Instant::now();
        while started.elapsed() < Duration::from_millis(50) {
            sum = std::hint::black_box(sum.wrapping_add(1));
        }

        let after = cpu_time();

        assert!(after > before, "忙了 50 ms，CPU 时间应当增加");
    }

    // 在支持的系统上能读出线程数；多起几个线程，读到的数跟着涨。
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn thread_count_sees_new_threads() {
        let before = thread_count().expect("支持的系统上应当读得出线程数");
        // 测试框架自己可能同时在别的线程里跑其他测试，所以只要求"至少多出这么多"。
        let extra = 4;
        let ready = std::sync::Barrier::new(extra + 1);
        let finish = std::sync::Barrier::new(extra + 1);

        std::thread::scope(|scope| {
            for _ in 0..extra {
                scope.spawn(|| {
                    ready.wait();
                    finish.wait();
                });
            }
            ready.wait();
            let during = thread_count().unwrap();
            finish.wait();
            assert!(
                during > extra,
                "读到 {during} 个线程，之前 {before} 个；算上主线程至少应有 {} 个",
                extra + 1
            );
        });
        assert!(before >= 1);
    }

    // 一份真实的 /proc/self/status（节选），线程数在中间一行。
    const STATUS: &str = "Name:\tlsm-bench\n\
                          Umask:\t0022\n\
                          State:\tS (sleeping)\n\
                          Tgid:\t4242\n\
                          Pid:\t4242\n\
                          VmRSS:\t   10240 kB\n\
                          Threads:\t37\n\
                          SigQ:\t0/31398\n";

    #[test]
    fn parses_threads_line() {
        assert_eq!(parse_thread_count(STATUS), Some(37));
    }

    // 冒号后面的空白可以是制表符也可以是空格；只看以 `Threads:` 开头的行。
    #[test]
    fn parses_threads_with_spaces_and_ignores_similar_lines() {
        let status = "NotThreads:\t5\nThreads:   8  \n";
        assert_eq!(parse_thread_count(status), Some(8));
    }

    // 没有这一行，或者值不是非负整数，都返回 None。
    #[test]
    fn missing_or_bad_threads_line_is_none() {
        assert_eq!(parse_thread_count("Name:\tx\nPid:\t1\n"), None);
        assert_eq!(parse_thread_count("Threads:\tmany\n"), None);
        assert_eq!(parse_thread_count("Threads:\t-1\n"), None);
        assert_eq!(parse_thread_count(""), None);
    }
}
