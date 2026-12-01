//! SST 的构建器：记录按 key 从小到大一条一条加进来，最后写成一个文件。

use std::path::Path;
use std::sync::Arc;

use bytes::{BufMut, Bytes};

use super::footer::{BlockHandle, Footer};
use super::named_entries::{NamedEntry, encode_named_entries};
use super::properties::Properties;
use super::{
    BLOOM_FALSE_POSITIVE_RATE, BlockCache, BlockMeta, Bloom, CHECKSUM_SIZE, FILTER_ENTRY,
    FileObject, MAX_SST_SIZE, PROPERTIES_ENTRY, SsTable, encode_block_meta, key_hash,
};
use crate::block::BlockBuilder;
use crate::error::{Error, Result};

/// 构建一个 SST。
///
/// 手里有一个正在装的块；它装满了就封口、编码，接到已经攒下的字节后面，
/// 在索引里记一项，再换一个新的空块。每加一条记录，还记下它的 key 的哈希值，
/// `build` 时用来做 Bloom filter。全部内容攒在内存里，`build` 时一次写出。
/// 调用方保证记录按 key 从小到大加入，同一个 key 不出现两次。
pub struct SsTableBuilder {
    /// 正在装的块。
    builder: BlockBuilder,
    /// 正在装的块里的第一个 key；块还是空的时候为空。
    first_key: Vec<u8>,
    /// 正在装的块里最后加入的 key；块还是空的时候为空。
    last_key: Vec<u8>,
    /// 已经封口的块，编码之后首尾相接。
    data: Vec<u8>,
    /// 已经封口的块的索引，每个块一项。
    block_meta: Vec<BlockMeta>,
    /// 已经加入的每条记录的 key 的哈希值，按加入的顺序。
    key_hashes: Vec<u32>,
    /// 每个块的目标大小。只算块本身，不算跟在后面的校验和。
    block_size: usize,
}

impl SsTableBuilder {
    /// 创建一个空的构建器。`block_size` 是每个数据块的目标大小。
    pub fn new(block_size: usize) -> Self {
        Self {
            builder: BlockBuilder::new(block_size),
            first_key: Vec::new(),
            last_key: Vec::new(),
            data: Vec::new(),
            block_meta: Vec::new(),
            key_hashes: Vec::new(),
            block_size,
        }
    }

    /// 给 `self.data` 里从 `section_start` 到末尾的这一段接上它的校验和，
    /// 返回这一段（连同校验和）的位置。
    fn append_checksum(&mut self, section_start: usize) -> BlockHandle {
        let checksum = crc32fast::hash(&self.data[section_start..]);
        self.data.put_u32(checksum);
        BlockHandle {
            offset: section_start as u64,
            len: (self.data.len() - section_start) as u64,
        }
    }

    /// 还没有加入任何记录。
    pub fn is_empty(&self) -> bool {
        self.builder.is_empty() && self.block_meta.is_empty()
    }

    /// 已经加入的记录编码后大约占多少字节：封口的块（连同校验和）加上正在装的块与它的校验和。
    ///
    /// 不含索引、Bloom filter、属性块、目录块与文件末尾的 44 字节，所以写出的文件会比它稍大。
    /// 用来判断一个文件写得够不够大、该不该换下一个。
    pub fn estimated_size(&self) -> usize {
        self.data.len() + self.builder.encoded_size() + CHECKSUM_SIZE
    }

    /// 加入一条记录。value 为空表示墓碑，照常加入。
    pub fn add(&mut self, key: &[u8], value: &[u8]) {
        // 调用方保证 key 严格递增。调试编译下检查一下：喂数据的循环忘了让游标前进时，
        // 这里会立刻报错，而不是把同一条记录无休止地加进来。
        debug_assert!(
            self.is_after_last_key(key),
            "加入 SST 的 key 没有比上一条大：记录没有按顺序加入，或者同一条加了两次"
        );

        // 先让这条记录进到某个块里：当前的块放不下，就封口，换一个新的块再加。
        if !self.builder.add(key, value) {
            self.finish_block();
            let added = self.builder.add(key, value);
            assert!(added, "空的块应当收下任何一条记录");
        }

        // 再更新这条记录所在的块的首末 key。
        // 首 key 为空说明它是块里的第一条，不管这个块是刚换上的还是一开始就有的。
        if self.first_key.is_empty() {
            self.first_key.extend_from_slice(key);
        }
        self.last_key.clear();
        self.last_key.extend_from_slice(key);

        self.key_hashes.push(key_hash(key));
    }

    /// `key` 是否比已经加入的最后一条记录的 key 大。还没有加入过记录时为真。
    fn is_after_last_key(&self, key: &[u8]) -> bool {
        // 正在装的块里有记录：和它的末 key 比。
        if !self.last_key.is_empty() {
            return key > &self.last_key[..];
        }
        // 正在装的块是空的：和上一个封口的块的末 key 比。
        match self.block_meta.last() {
            Some(meta) => key > &meta.last_key[..],
            None => true,
        }
    }

    /// 把正在装的块封口：编码后接到 `data` 后面，再接上它的校验和，在索引里记一项，
    /// 换上一个新的空块。
    ///
    /// 调用时正在装的块里至少要有一条记录。
    fn finish_block(&mut self) {
        // 把正在装的构建器拿出来，原地换上一个新的。`build` 要拿走整个构建器，
        // 而它是 `self` 的一个字段，不能直接拿走不还，所以用"换一个进去"的办法。
        let new_builder = BlockBuilder::new(self.block_size);
        let full_builder = std::mem::replace(&mut self.builder, new_builder);
        let encoded_block = full_builder.build().encode();

        // 先记索引，再接数据：块的起点就是接上去之前 `data` 的长度。
        let new_block_meta = BlockMeta {
            offset: self.data.len(),
            first_key: Bytes::copy_from_slice(&self.first_key),
            last_key: Bytes::copy_from_slice(&self.last_key),
        };
        let block_start = self.data.len();
        self.block_meta.push(new_block_meta);
        self.data.put_slice(&encoded_block);
        self.append_checksum(block_start);

        // 新的块还是空的。
        self.first_key.clear();
        self.last_key.clear();
    }

    /// 封口并写成文件，返回这个 SST。`id` 是文件的编号，`path` 是文件的路径。
    ///
    /// 写之前向操作系统要一个新的唯一 ID，连同编号与现在的时间记进属性块。
    /// 至少要加入过一条记录。
    ///
    /// - 整个文件超过 [`MAX_SST_SIZE`] 字节：[`Error::InvalidArgument`]，不创建文件。
    /// - 要随机数或写文件失败：[`Error::Io`]。
    pub fn build(
        mut self,
        id: usize,
        block_cache: Option<Arc<BlockCache>>,
        path: &Path,
    ) -> Result<SsTable> {
        assert!(
            !self.builder.is_empty() || !self.block_meta.is_empty(),
            "SST 里至少要有一条记录"
        );

        // 最后一个块还没有封口。
        self.finish_block();

        // 数据块之后依次是索引、filter、属性块、目录块，各跟着校验和，最后是 44 字节的末尾。
        // 每一段的起点都要在接上这一段之前取；校验和只算这一段，不算前面已经攒下的字节。
        let block_meta_start = self.data.len();
        encode_block_meta(&self.block_meta, &mut self.data);
        let index_handle = self.append_checksum(block_meta_start);

        let bloom_start = self.data.len();
        let bits_per_key = Bloom::bits_per_key(BLOOM_FALSE_POSITIVE_RATE);
        let bloom = Bloom::build(&self.key_hashes, bits_per_key);
        bloom.encode(&mut self.data);
        let filter_handle = self.append_checksum(bloom_start);

        let properties = Properties::for_new_file(id as u64)?;
        let properties_start = self.data.len();
        encode_named_entries(&properties.to_entries(), &mut self.data);
        let properties_handle = self.append_checksum(properties_start);

        // 目录：名字按字节序排（lsm.filter < lsm.properties）。
        let directory_entries = [
            NamedEntry::required(FILTER_ENTRY, encoded_handle(filter_handle)),
            NamedEntry::required(PROPERTIES_ENTRY, encoded_handle(properties_handle)),
        ];
        let directory_start = self.data.len();
        encode_named_entries(&directory_entries, &mut self.data);
        let directory_handle = self.append_checksum(directory_start);

        let footer = Footer {
            directory: directory_handle,
            index: index_handle,
        };
        footer.encode(&mut self.data);

        // 文件超过上限时，索引里块的起点已经被 `as u32` 截断了，写出去的文件打不开。
        // 在创建文件之前拒绝，目录里不会留下坏文件。
        check_sst_size(self.data.len())?;
        let file = FileObject::create(path, &self.data)?;

        let first_key = self.block_meta[0].first_key.clone();
        let last_key = self.block_meta[self.block_meta.len() - 1].last_key.clone();
        Ok(SsTable {
            id,
            file,
            block_meta: self.block_meta,
            block_meta_start,
            first_key,
            last_key,
            bloom,
            properties,
            block_cache,
            stats: None,
        })
    }
}

/// 一个位置编码成的 16 个字节，作为目录项的值。
fn encoded_handle(handle: BlockHandle) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(BlockHandle::ENCODED_SIZE);
    handle.encode(&mut bytes);
    bytes
}

/// 编码好的 SST 有 `size` 字节，能不能写成文件：超过 [`MAX_SST_SIZE`] 时返回
/// [`Error::InvalidArgument`]。
fn check_sst_size(size: usize) -> Result<()> {
    if size > MAX_SST_SIZE {
        return Err(Error::InvalidArgument(format!(
            "SST 有 {size} 字节，超过了上限 {MAX_SST_SIZE}：文件里的起点只有 4 字节"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::{Block, BlockIterator};
    use crate::error::Error;
    use crate::iterators::vec_iterator::collect_all;
    use crate::table::SST_FORMAT_VERSION;
    use crate::table::footer::FOOTER_SIZE;
    use crate::table::verify_checksum;
    use std::sync::Arc;
    use tempfile::TempDir;

    /// 用字符串写出记录，做成一个 SST 文件，返回这个 SST 和文件的全部字节。
    fn build_sst(dir: &TempDir, block_size: usize, pairs: &[(&str, &str)]) -> (SsTable, Vec<u8>) {
        let path = dir.path().join("1.sst");
        let mut builder = SsTableBuilder::new(block_size);
        for (key, value) in pairs {
            builder.add(key.as_bytes(), value.as_bytes());
        }
        let sst = builder.build(1, None, &path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        (sst, bytes)
    }

    /// 按索引把文件里的每个块切出来，核对校验和、解码，收集全部记录。
    fn records_in_file(sst: &SsTable, bytes: &[u8]) -> Vec<(String, String)> {
        let mut records = Vec::new();
        let block_meta = sst.block_meta();
        for (i, meta) in block_meta.iter().enumerate() {
            let block_end = match block_meta.get(i + 1) {
                Some(next) => next.offset,
                None => sst.block_meta_start(),
            };
            let encoded = verify_checksum(&bytes[meta.offset..block_end], "数据块").unwrap();
            let block = Block::decode(encoded).unwrap();
            let mut iter = BlockIterator::new(Arc::new(block));
            records.extend(collect_all(&mut iter));
        }
        records
    }

    /// 生成 `count` 条形如 ("key-0000", "value-0000") 的记录，已经按 key 排好。
    fn numbered_pairs(count: usize) -> Vec<(String, String)> {
        (0..count)
            .map(|i| (format!("key-{i:04}"), format!("value-{i:04}")))
            .collect()
    }

    // ---------- 第 2 步之一：add 与 finish_block ----------

    /// 按文档手工拼出"名字 → 值"的一项：名字长度、名字、标记、值的长度、值。
    fn named_entry_bytes(name: &str, flags: u8, value: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&(name.len() as u16).to_be_bytes());
        bytes.extend_from_slice(name.as_bytes());
        bytes.push(flags);
        bytes.extend_from_slice(&(value.len() as u32).to_be_bytes());
        bytes.extend_from_slice(value);
        bytes
    }

    /// 一个位置：起点与长度各 8 字节。
    fn handle_bytes(offset: u64, len: u64) -> Vec<u8> {
        let mut bytes = offset.to_be_bytes().to_vec();
        bytes.extend_from_slice(&len.to_be_bytes());
        bytes
    }

    // 文件的内容逐字节确定：两个数据块、索引、filter、属性块、目录块，每一段后面跟着只算
    // 这一段的校验和，最后是末尾的 44 个字节。filter 的内容由 bloom.rs 的测试管；属性块里的
    // 唯一 ID 与时间每次不同，取自返回的 SST，其余字节都按文档手工拼出。
    #[test]
    fn file_layout_is_exact() {
        let dir = tempfile::tempdir().unwrap();
        // 一条记录编码成块是 12 字节；目标大小 16 放不下第二条，所以每块一条。
        let (sst, bytes) = build_sst(&dir, 16, &[("a", "1"), ("b", "2")]);
        let properties = *sst.properties();

        // 两个 key 的 filter：64 位，即 8 个字节，加上 1 字节的 k，共 9 字节。
        let mut expected_bloom = Vec::new();
        Bloom::build(&[key_hash(b"a"), key_hash(b"b")], 10).encode(&mut expected_bloom);
        assert_eq!(expected_bloom.len(), 9);

        #[rustfmt::skip]
        let block_0: &[u8] = &[
            // 记录 "a" → "1"（共有前缀 0），偏移数组 [0]，条数 1
            0, 0, 0, 1, b'a', 0, 1, b'1',   0, 0,   0, 1,
        ];
        #[rustfmt::skip]
        let block_1: &[u8] = &[
            // 记录 "b" → "2"（块的第一条，共有前缀 0），偏移数组 [0]，条数 1
            0, 0, 0, 1, b'b', 0, 1, b'2',   0, 0,   0, 1,
        ];
        #[rustfmt::skip]
        let block_meta: &[u8] = &[
            // 块数 2
            0, 0, 0, 2,
            // 第 0 项：起点 0，首 key "a"，末 key "a"
            0, 0, 0, 0,   0, 1, b'a',   0, 1, b'a',
            // 第 1 项：起点 16，首 key "b"，末 key "b"
            0, 0, 0, 16,   0, 1, b'b',   0, 1, b'b',
        ];
        // 属性块：3 项，名字按字节序，全部标"必须认得"。
        let mut properties_block = vec![0, 0, 0, 3];
        for (name, value) in [
            (
                "lsm.created_at",
                properties.created_at_millis.to_be_bytes().to_vec(),
            ),
            ("lsm.file_number", 1u64.to_be_bytes().to_vec()),
            ("lsm.unique_id", properties.unique_id.to_be_bytes().to_vec()),
        ] {
            properties_block.extend_from_slice(&named_entry_bytes(name, 1, &value));
        }
        assert_eq!(properties_block.len(), 99);
        // 目录：filter 在 [60, 73)，属性块在 [73, 176)（各连同 4 字节的校验和）。
        let mut directory = vec![0, 0, 0, 2];
        directory.extend_from_slice(&named_entry_bytes("lsm.filter", 1, &handle_bytes(60, 13)));
        directory.extend_from_slice(&named_entry_bytes(
            "lsm.properties",
            1,
            &handle_bytes(73, 103),
        ));
        assert_eq!(directory.len(), 74);

        let mut expected = Vec::new();
        // 块 0 占 [0, 12)，校验和 [12, 16)；块 1 占 [16, 28)，校验和 [28, 32)；
        // 索引 [32, 56) 加校验和到 60；filter [60, 69) 加校验和到 73；
        // 属性块 [73, 172) 加校验和到 176；目录 [176, 250) 加校验和到 254。
        for section in [
            block_0,
            block_1,
            block_meta,
            &expected_bloom[..],
            &properties_block[..],
            &directory[..],
        ] {
            expected.extend_from_slice(section);
            expected.extend_from_slice(&crc32fast::hash(section).to_be_bytes());
        }
        assert_eq!(expected.len(), 254);
        // 末尾：目录 (176, 78)、索引 (32, 28)、前 32 字节的 crc32、版本号 3、魔数 "LSM1"。
        let mut handles = handle_bytes(176, 78);
        handles.extend_from_slice(&handle_bytes(32, 28));
        expected.extend_from_slice(&handles);
        expected.extend_from_slice(&crc32fast::hash(&handles).to_be_bytes());
        expected.extend_from_slice(&[0, 0, 0, 3]);
        expected.extend_from_slice(b"LSM1");

        assert_eq!(bytes, expected);
    }

    // 记录放得下时都进同一个块：索引只有一项，首末 key 是第一条和最后一条。
    #[test]
    fn small_input_makes_one_block() {
        let dir = tempfile::tempdir().unwrap();
        let (sst, _bytes) = build_sst(&dir, 4096, &[("a", "1"), ("b", "2"), ("c", "3")]);

        assert_eq!(sst.block_count(), 1);
        let meta = &sst.block_meta()[0];
        assert_eq!(meta.offset, 0);
        assert_eq!(&meta.first_key[..], b"a");
        assert_eq!(&meta.last_key[..], b"c");
    }

    // 块装满后换新块：每一项的首末 key 正是那个块里的第一条和最后一条。
    #[test]
    fn block_meta_records_first_and_last_key_of_each_block() {
        let dir = tempfile::tempdir().unwrap();
        // 每条记录在块里占 10 字节（含偏移），块本身 2 字节；目标 32 恰好放三条。
        let (sst, _bytes) = build_sst(
            &dir,
            32,
            &[
                ("a", "1"),
                ("b", "2"),
                ("c", "3"),
                ("d", "4"),
                ("e", "5"),
                ("f", "6"),
                ("g", "7"),
            ],
        );

        let ranges: Vec<(&[u8], &[u8])> = sst
            .block_meta()
            .iter()
            .map(|meta| (&meta.first_key[..], &meta.last_key[..]))
            .collect();
        assert_eq!(
            ranges,
            vec![
                (&b"a"[..], &b"c"[..]),
                (&b"d"[..], &b"f"[..]),
                (&b"g"[..], &b"g"[..]),
            ]
        );
    }

    // 每个块的起点是它前面所有块（连同校验和）的长度之和：第一个是 0，之后严格递增。
    #[test]
    fn block_offsets_follow_encoded_block_lengths() {
        let dir = tempfile::tempdir().unwrap();
        let (sst, _bytes) = build_sst(
            &dir,
            32,
            &[
                ("a", "1"),
                ("b", "2"),
                ("c", "3"),
                ("d", "4"),
                ("e", "5"),
                ("f", "6"),
                ("g", "7"),
            ],
        );

        // 三条记录的块是 32 字节，一条记录的块是 12 字节，每个块后面跟 4 字节的校验和。
        let offsets: Vec<usize> = sst.block_meta().iter().map(|meta| meta.offset).collect();
        assert_eq!(offsets, vec![0, 36, 72]);
        assert_eq!(sst.block_meta_start(), 88);
    }

    // 放不下而换块的那条记录没有丢：它是新块的第一条。
    #[test]
    fn record_that_does_not_fit_starts_the_next_block() {
        let dir = tempfile::tempdir().unwrap();
        let (sst, bytes) = build_sst(&dir, 16, &[("a", "1"), ("b", "2"), ("c", "3")]);

        assert_eq!(sst.block_count(), 3);
        let records = records_in_file(&sst, &bytes);
        let keys: Vec<&str> = records.iter().map(|(key, _value)| key.as_str()).collect();
        assert_eq!(keys, vec!["a", "b", "c"]);
    }

    // 很多条记录：按索引把每个块切出来解码，得到的记录与加入的完全相同、顺序不变。
    #[test]
    fn all_records_can_be_read_back_block_by_block() {
        let dir = tempfile::tempdir().unwrap();
        let pairs = numbered_pairs(1000);
        let borrowed: Vec<(&str, &str)> = pairs
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();

        let (sst, bytes) = build_sst(&dir, 256, &borrowed);

        assert!(
            sst.block_count() > 50,
            "一千条记录、256 字节的块，应当有很多块"
        );
        assert_eq!(records_in_file(&sst, &bytes), pairs);
    }

    // 墓碑（空 value）照常写进文件。
    #[test]
    fn tombstones_are_written() {
        let dir = tempfile::tempdir().unwrap();
        let (sst, bytes) = build_sst(&dir, 4096, &[("a", "1"), ("b", ""), ("c", "3")]);

        let records = records_in_file(&sst, &bytes);

        assert_eq!(records[1], ("b".to_string(), String::new()));
    }

    // 比目标大小还大的记录独占一个块，前后的记录各在别的块里。
    #[test]
    fn oversized_record_gets_its_own_block() {
        let dir = tempfile::tempdir().unwrap();
        let big_value = "v".repeat(1000);
        let (sst, bytes) = build_sst(
            &dir,
            64,
            &[("a", "1"), ("b", big_value.as_str()), ("c", "3")],
        );

        assert_eq!(sst.block_count(), 3);
        assert_eq!(&sst.block_meta()[1].first_key[..], b"b");
        assert_eq!(&sst.block_meta()[1].last_key[..], b"b");
        assert_eq!(records_in_file(&sst, &bytes).len(), 3);
    }

    // ---------- 第 2 步之二：build ----------

    // 文件的最后 44 字节是末尾：它指向的索引就是 SST 记下的索引起点，版本号是当前这一版。
    #[test]
    fn file_ends_with_footer() {
        let dir = tempfile::tempdir().unwrap();
        let pairs = numbered_pairs(100);
        let borrowed: Vec<(&str, &str)> = pairs
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        let (sst, bytes) = build_sst(&dir, 256, &borrowed);

        let len = bytes.len();
        let footer = Footer::decode(&bytes[len - FOOTER_SIZE..]).unwrap();
        assert_eq!(&bytes[len - 4..], b"LSM1");
        assert_eq!(&bytes[len - 8..len - 4], &SST_FORMAT_VERSION.to_be_bytes());
        assert_eq!(footer.index.offset as usize, sst.block_meta_start());
        // 目录块紧挨在末尾之前。
        assert_eq!(footer.directory.end().unwrap() as usize, len - FOOTER_SIZE);
        // 索引紧跟在数据块后面，开头是块数。
        let block_count = u32::from_be_bytes(
            bytes[sst.block_meta_start()..sst.block_meta_start() + 4]
                .try_into()
                .unwrap(),
        );
        assert_eq!(block_count as usize, sst.block_count());
    }

    // 每次写出的文件拿到不同的唯一 ID；编号记进属性块。
    #[test]
    fn each_built_file_gets_a_fresh_unique_id() {
        let dir = tempfile::tempdir().unwrap();
        let mut ids = Vec::new();
        for number in 1..=3 {
            let mut builder = SsTableBuilder::new(4096);
            builder.add(b"k", b"v");
            let path = dir.path().join(format!("{number}.sst"));
            let sst = builder.build(number, None, &path).unwrap();
            assert_eq!(sst.properties().file_number, number as u64);
            ids.push(sst.unique_id());
        }

        assert_ne!(ids[0], ids[1]);
        assert_ne!(ids[1], ids[2]);
        assert_ne!(ids[0], ids[2]);
    }

    // 加入的每个 key 都进了 filter，跨块的也一样。
    #[test]
    fn every_added_key_is_in_the_bloom_filter() {
        let dir = tempfile::tempdir().unwrap();
        let pairs = numbered_pairs(500);
        let borrowed: Vec<(&str, &str)> = pairs
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        let (sst, _bytes) = build_sst(&dir, 256, &borrowed);
        assert!(sst.block_count() > 1);

        for (key, _value) in &pairs {
            assert!(sst.bloom_may_contain(key_hash(key.as_bytes())), "{key}");
        }
    }

    // 新建的构建器是空的；加入一条之后不再是空的，哪怕这条还在没封口的块里。
    #[test]
    fn builder_is_empty_until_first_add() {
        let mut builder = SsTableBuilder::new(4096);
        assert!(builder.is_empty());

        builder.add(b"a", b"1");

        assert!(!builder.is_empty());
    }

    // 估算的大小随记录增加，等于封口的块加上正在装的块，各连同校验和；
    // 写出的文件只多出索引、filter 和末尾。
    #[test]
    fn estimated_size_counts_finished_and_open_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let mut builder = SsTableBuilder::new(32);
        // 空的块也有 2 字节的条数，加上 4 字节的校验和。
        assert_eq!(builder.estimated_size(), 2 + 4);

        // 每条记录连同偏移 10 字节，目标 32 放三条；第四条开新块。
        for (key, value) in [("a", "1"), ("b", "2"), ("c", "3"), ("d", "4")] {
            builder.add(key.as_bytes(), value.as_bytes());
        }
        // 封口的块 32 + 4 字节，正在装的块 2 + 10 字节再加 4 字节。
        assert_eq!(builder.estimated_size(), 36 + 16);

        let estimated = builder.estimated_size();
        let sst = builder.build(1, None, &dir.path().join("1.sst")).unwrap();
        assert_eq!(sst.block_meta_start(), estimated);
    }

    // 最后一个没装满的块也要封口写出去。
    #[test]
    fn last_partial_block_is_written() {
        let dir = tempfile::tempdir().unwrap();
        // 目标 32 放三条；四条记录，最后一条在第二个块里。
        let (sst, bytes) = build_sst(&dir, 32, &[("a", "1"), ("b", "2"), ("c", "3"), ("d", "4")]);

        assert_eq!(sst.block_count(), 2);
        assert_eq!(records_in_file(&sst, &bytes).len(), 4);
    }

    // 返回的 SST 记着整个文件的首末 key、文件的编号和长度。
    #[test]
    fn built_sst_knows_its_key_range_id_and_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("7.sst");
        let mut builder = SsTableBuilder::new(32);
        for key in ["a", "b", "c", "d", "e", "f", "g"] {
            builder.add(key.as_bytes(), b"1");
        }

        let sst = builder.build(7, None, &path).unwrap();

        assert_eq!(sst.id(), 7);
        assert_eq!(sst.first_key(), b"a");
        assert_eq!(sst.last_key(), b"g");
        assert_eq!(sst.file_size(), std::fs::metadata(&path).unwrap().len());
    }

    // 只有一条记录也能写成一个文件。
    #[test]
    fn single_record_sst() {
        let dir = tempfile::tempdir().unwrap();
        let (sst, bytes) = build_sst(&dir, 4096, &[("only", "one")]);

        assert_eq!(sst.block_count(), 1);
        assert_eq!(sst.first_key(), b"only");
        assert_eq!(sst.last_key(), b"only");
        assert_eq!(
            records_in_file(&sst, &bytes),
            vec![("only".to_string(), "one".to_string())]
        );
    }

    // 写文件失败（目录不存在）时返回读写错误，不 panic。
    #[test]
    fn build_reports_io_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("没有这个目录").join("1.sst");
        let mut builder = SsTableBuilder::new(4096);
        builder.add(b"a", b"1");

        let result = builder.build(1, None, &path);

        assert!(matches!(result, Err(Error::Io(_))));
    }

    // 一条记录都没有的构建器不能写成文件。
    #[test]
    #[should_panic(expected = "至少要有一条记录")]
    fn build_panics_without_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("1.sst");
        let builder = SsTableBuilder::new(4096);

        let _ = builder.build(1, None, &path);
    }

    // 文件正好到上限可以写，多 1 字节就返回 InvalidArgument（不真的写 4 GiB，只测判断大小的一步）。
    #[test]
    fn check_sst_size_rejects_files_over_the_limit() {
        assert!(check_sst_size(MAX_SST_SIZE).is_ok());

        let result = check_sst_size(MAX_SST_SIZE + 1);

        assert!(matches!(result, Err(Error::InvalidArgument(_))));
    }
}
