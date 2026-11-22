//! key 范围的两种写法之间的转换：用户给的 `Bound` 与本 crate 内部统一用的左闭右开 `[start, end)`。
//!
//! 引擎的 `Db::scan` 接受两个 `Bound`，每端三种（`Included`、`Excluded`、`Unbounded`），
//! 组合起来九种。region 的范围只有一种形状：`[start_key, end_key)`，`end_key` 为 `None`
//! 表示没有上界。扫描请求也统一成这种形状，求交集、找 region、判断何时换下一个 region
//! 就都是同一种比较。TiKV 的 `raw_scan` 也只接受 `start_key` 与 `end_key: Option`。
//!
//! 转换要用到"紧挨着的下一个 key"，见 [`successor`]：
//!
//! ```text
//! 下界 Included(k) → start = k               上界 Excluded(k) → end = Some(k)
//! 下界 Excluded(k) → start = successor(k)    上界 Included(k) → end = Some(successor(k))
//! 下界 Unbounded   → start = []              上界 Unbounded   → end = None
//! ```

use bytes::BufMut;
use std::ops::Bound;

/// 按字节比较时紧挨在 `key` 后面的 key：`key` 后接一个 `0x00`。
///
/// 没有 key 严格夹在 `key` 与它之间：比 `key` 大的 `x`，要么以 `key` 为真前缀（至少多一个
/// 字节，最小就是多一个 `0x00`），要么在某一位第一次比 `key` 大（`successor(key)` 在同一位
/// 与 `key` 相同，所以也比它小）。于是"大于 `key`"与"不小于 `successor(key)`"是一回事。
///
/// 用途：把 `Excluded` 下界、`Included` 上界换成左闭右开的形状；分批扫描时从上一批最后
/// 一个 key 的下一个接着要。
pub fn successor(key: &[u8]) -> Vec<u8> {
    let mut successor = key.to_vec();
    successor.put_u8(0x00);
    successor
}

/// 把用户给的两个 `Bound` 换成左闭右开的 `(start, end)`，转换规则见模块文档。
///
/// 只换形状，不检查是否为空：`[m, c)` 原样返回 `(m, Some(c))`，由扫描时返回空的结果。
pub fn normalize_range(lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> (Vec<u8>, Option<Vec<u8>>) {
    let start = match lower {
        Bound::Included(start) => start.to_vec(),
        Bound::Excluded(start) => successor(start),
        Bound::Unbounded => Vec::new(),
    };
    let end = match upper {
        Bound::Included(end) => Some(successor(end)),
        Bound::Excluded(end) => Some(end.to_vec()),
        Bound::Unbounded => None,
    };
    (start, end)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一个下界与它换成的 start。
    type LowerCase<'a> = (Bound<&'a [u8]>, Vec<u8>);
    /// 一个上界与它换成的 end。
    type UpperCase<'a> = (Bound<&'a [u8]>, Option<Vec<u8>>);

    // successor 就是在末尾加一个 0x00，空 key 与 0xff 结尾的 key 也一样。
    #[test]
    fn successor_appends_zero_byte() {
        assert_eq!(successor(b""), vec![0x00]);
        assert_eq!(successor(b"k"), b"k\x00".to_vec());
        assert_eq!(successor(&[0xff, 0xff]), vec![0xff, 0xff, 0x00]);
    }

    // successor(k) 紧挨着 k：比 k 大的 key 都不小于它，比它小的 key 都不大于 k。
    #[test]
    fn nothing_between_key_and_successor() {
        let keys: &[&[u8]] = &[
            b"",
            &[0x00],
            &[0x00, 0x00],
            b"a",
            b"a\x00",
            b"a\x00\x00",
            b"a\x01",
            b"ab",
            b"b",
            &[0xff],
            &[0xff, 0x00],
        ];
        for &k in keys {
            let next = successor(k);
            assert!(next.as_slice() > k, "{k:?}");
            for &x in keys {
                if x > k {
                    assert!(x >= next.as_slice(), "{x:?} 夹在 {k:?} 与它的后继之间");
                }
            }
        }
    }

    // 九种 Bound 组合都换成对应的左闭右开范围。
    #[test]
    fn normalize_all_bound_combinations() {
        let k: &[u8] = b"k";
        let p: &[u8] = b"p";
        let lowers: [LowerCase; 3] = [
            (Bound::Included(k), b"k".to_vec()),
            (Bound::Excluded(k), b"k\x00".to_vec()),
            (Bound::Unbounded, Vec::new()),
        ];
        let uppers: [UpperCase; 3] = [
            (Bound::Excluded(p), Some(b"p".to_vec())),
            (Bound::Included(p), Some(b"p\x00".to_vec())),
            (Bound::Unbounded, None),
        ];
        for (lower, expected_start) in &lowers {
            for (upper, expected_end) in &uppers {
                let (start, end) = normalize_range(*lower, *upper);
                assert_eq!(&start, expected_start, "{lower:?} {upper:?}");
                assert_eq!(&end, expected_end, "{lower:?} {upper:?}");
            }
        }
    }

    // 空范围只换形状，不报错也不改成别的值。
    #[test]
    fn normalize_keeps_empty_ranges() {
        let m: &[u8] = b"m";
        let c: &[u8] = b"c";
        let (start, end) = normalize_range(Bound::Included(m), Bound::Excluded(c));
        assert_eq!(start, b"m");
        assert_eq!(end, Some(b"c".to_vec()));
        let (start, end) = normalize_range(Bound::Excluded(m), Bound::Included(m));
        assert_eq!(start, b"m\x00");
        assert_eq!(end, Some(b"m\x00".to_vec()));
    }
}
