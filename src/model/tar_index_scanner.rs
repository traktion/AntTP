use std::ops::Range;

pub const ARCHIVE_TAR_IDX_NAME: &[u8] = b"archive.tar.idx";
const BLOCK_SIZE: u64 = 512;
/// Smallest tarchive: index header, then two end-of-archive blocks.
const MIN_TAR_SIZE: u64 = 3 * BLOCK_SIZE;
/// Trailing zero padding to allow for (GNU tar pads to its record size, 10 KiB by default).
const MAX_TRAILING_ZERO_BYTES: u64 = 1024 * 1024;
/// Largest index to scan back through (about 9,000 entries with ML-DSA-65 signatures).
pub const MAX_INDEX_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, PartialEq)]
pub enum ScanResult {
    /// Absolute byte range of the index data in the tar.
    Found(Range<u64>),
    /// More bytes before `buf_start()` are needed to continue scanning.
    NeedMore,
    NotArchive(String),
}

enum Phase {
    TrailingZeros { zero_blocks: u64 },
    Entries { data_end: u64 },
}

/// Scans a tar backwards from its end to find the latest `archive.tar.idx` entry.
///
/// The index must be the last entry, followed only by zero blocks (end-of-archive blocks and any
/// padding to the record size). Bytes are added from the end backwards with `push_front`. Only
/// 512-byte blocks at tar block offsets are checked, and a match must be a valid tar header
/// (checksum, regular file, exact name) whose data ends where the tar data ends, so the header name
/// appearing in file content cannot cause a false match. Earlier `archive.tar.idx` entries (left by
/// appending to a tar) are never reached, as the scan stops at the last entry's header.
pub struct TarIndexScanner {
    buf_start: u64,
    buf: Vec<u8>,
    /// Start of the next block to check.
    pos: u64,
    phase: Phase,
}

impl TarIndexScanner {
    pub fn new(file_size: u64) -> Result<Self, String> {
        if file_size < MIN_TAR_SIZE || !file_size.is_multiple_of(BLOCK_SIZE) {
            return Err(format!("size [{}] is not a valid tar size", file_size));
        }
        Ok(Self {
            buf_start: file_size,
            buf: Vec::new(),
            pos: file_size - BLOCK_SIZE,
            phase: Phase::TrailingZeros { zero_blocks: 0 },
        })
    }

    /// Absolute offset of the first byte held. Bytes before this are needed for `NeedMore`.
    pub fn buf_start(&self) -> u64 {
        self.buf_start
    }

    /// Adds the bytes that come immediately before `buf_start()`.
    pub fn push_front(&mut self, bytes: &[u8]) {
        let mut buf = Vec::with_capacity(bytes.len() + self.buf.len());
        buf.extend_from_slice(bytes);
        buf.extend_from_slice(&self.buf);
        self.buf = buf;
        self.buf_start -= bytes.len() as u64;
    }

    /// Returns the bytes held for an absolute range (e.g. from `ScanResult::Found`).
    pub fn slice(&self, range: Range<u64>) -> &[u8] {
        &self.buf[(range.start - self.buf_start) as usize..(range.end - self.buf_start) as usize]
    }

    pub fn scan(&mut self) -> ScanResult {
        while self.pos >= self.buf_start {
            let start = (self.pos - self.buf_start) as usize;
            let block = &self.buf[start..start + BLOCK_SIZE as usize];
            match self.phase {
                Phase::TrailingZeros { zero_blocks } => {
                    if block.iter().all(|b| *b == 0) {
                        if (zero_blocks + 1) * BLOCK_SIZE > MAX_TRAILING_ZERO_BYTES {
                            return ScanResult::NotArchive("too many trailing zero blocks".to_string());
                        }
                        self.phase = Phase::TrailingZeros { zero_blocks: zero_blocks + 1 };
                    } else if zero_blocks < 2 {
                        return ScanResult::NotArchive("missing tar end-of-archive blocks".to_string());
                    } else {
                        self.phase = Phase::Entries { data_end: self.pos + BLOCK_SIZE };
                        continue; // check this block as an entry block
                    }
                }
                Phase::Entries { data_end } => {
                    if let Some(header) = Self::valid_header(block) {
                        return Self::check_index_header(&header, self.pos, data_end);
                    }
                    if data_end - self.pos > MAX_INDEX_BYTES {
                        return ScanResult::NotArchive(format!("no archive.tar.idx header within [{}] bytes of the end", MAX_INDEX_BYTES));
                    }
                    if !Self::is_index_text(block, self.pos + BLOCK_SIZE == data_end) {
                        return ScanResult::NotArchive("last tar entry is not an archive.tar.idx".to_string());
                    }
                }
            }
            if self.pos == 0 {
                return ScanResult::NotArchive("no archive.tar.idx header found".to_string());
            }
            self.pos -= BLOCK_SIZE;
        }
        ScanResult::NeedMore
    }

    fn check_index_header(header: &tar::Header, pos: u64, data_end: u64) -> ScanResult {
        if header.path_bytes().as_ref() != ARCHIVE_TAR_IDX_NAME || !header.entry_type().is_file() {
            return ScanResult::NotArchive("last tar entry is not an archive.tar.idx".to_string());
        }
        let size = match header.entry_size() {
            Ok(size) => size,
            Err(e) => return ScanResult::NotArchive(format!("invalid archive.tar.idx size: {}", e)),
        };
        let index_start = pos + BLOCK_SIZE;
        if index_start + size.div_ceil(BLOCK_SIZE) * BLOCK_SIZE != data_end {
            return ScanResult::NotArchive(format!("archive.tar.idx size [{}] does not end at the end of the tar data", size));
        }
        ScanResult::Found(index_start..index_start + size)
    }

    /// Returns the header if the block has a valid tar header checksum.
    fn valid_header(block: &[u8]) -> Option<tar::Header> {
        let mut header = tar::Header::new_old();
        header.as_mut_bytes().copy_from_slice(block);
        let stored = header.cksum().ok()?;
        let computed = block.iter().enumerate()
            .map(|(i, b)| if (148..156).contains(&i) { b' ' as u32 } else { *b as u32 })
            .sum::<u32>();
        (stored == computed).then_some(header)
    }

    /// Index data is text: no control characters other than tab, newline and carriage return.
    /// The last data block may be padded with trailing zeros.
    fn is_index_text(block: &[u8], is_last_data_block: bool) -> bool {
        let text_len = if is_last_data_block {
            block.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1)
        } else {
            block.len()
        };
        block[..text_len].iter().all(|b| matches!(b, b'\t' | b'\n' | b'\r') || (*b >= 0x20 && *b != 0x7f))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tar::{Builder, Header};

    fn append(builder: &mut Builder<&mut Vec<u8>>, name: &str, data: &[u8]) {
        let mut header = Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, name, data).unwrap();
    }

    fn index_text(entries: usize) -> String {
        // same shape as real index lines: path offset size xorname ML-DSA-65 signature (hex)
        (0..entries).map(|i| format!("dir/file{}.txt {} {} {} {}\n", i, i * 1024, 100, "ab".repeat(32), "cd".repeat(3309))).collect()
    }

    fn build_tar(files: &[(&str, Vec<u8>)], index: Option<&str>) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut builder = Builder::new(&mut buf);
            for (name, data) in files {
                append(&mut builder, name, data);
            }
            if let Some(index) = index {
                append(&mut builder, "archive.tar.idx", index.as_bytes());
            }
            builder.finish().unwrap();
        }
        buf
    }

    /// Pads to the GNU tar default record size (10240 bytes).
    fn pad_to_record(mut tar: Vec<u8>) -> Vec<u8> {
        tar.resize(tar.len().div_ceil(10240) * 10240, 0);
        tar
    }

    /// Scans with reads of `read_size` bytes, returning the index and the number of reads.
    fn scan(tar: &[u8], read_size: usize) -> (Result<Vec<u8>, String>, usize) {
        let mut scanner = match TarIndexScanner::new(tar.len() as u64) {
            Ok(scanner) => scanner,
            Err(e) => return (Err(e), 0),
        };
        let mut reads = 0;
        loop {
            match scanner.scan() {
                ScanResult::Found(range) => return (Ok(scanner.slice(range).to_vec()), reads),
                ScanResult::NotArchive(reason) => return (Err(reason), reads),
                ScanResult::NeedMore => {
                    let end = scanner.buf_start() as usize;
                    let start = end.saturating_sub(read_size);
                    scanner.push_front(&tar[start..end]);
                    reads += 1;
                }
            }
        }
    }

    #[test]
    fn test_finds_small_index() {
        let tar = build_tar(&[("a.txt", b"hello".to_vec())], Some("a.txt 512 5\n"));
        assert_eq!(scan(&tar, 1 << 20), (Ok(b"a.txt 512 5\n".to_vec()), 1));
    }

    #[test]
    fn test_finds_large_indexes() {
        for entries in [10, 100, 1000] {
            let index = index_text(entries);
            let tar = build_tar(&[("a.txt", b"hello".to_vec())], Some(&index));
            assert!(index.len() > 20480);
            let (result, _) = scan(&tar, 4 * 1024 * 1024);
            assert_eq!(result, Ok(index.into_bytes()), "entries: {}", entries);
        }
    }

    #[test]
    fn test_finds_latest_index_in_gnu_appended_tar() {
        // GNU tar: a.txt, then `tar -rf` of archive.tar.idx, b.txt and an updated archive.tar.idx,
        // padded to the 10240 byte record size
        let tar = include_bytes!("test_data/gnu_appended.tar");
        assert_eq!(scan(tar, 1 << 20).0, Ok(b"a.txt 512 5\nb.txt 2560 5\n".to_vec()));
        assert_eq!(&tar[2560..2565], b"world");
    }

    #[test]
    fn test_finds_index_after_aligned_file_in_gnu_tar() {
        // GNU tar: a 1024 byte file directly before archive.tar.idx, so the byte before the
        // index header is file data, not a NUL
        let tar = include_bytes!("test_data/gnu_aligned.tar");
        assert_eq!(scan(tar, 1 << 20).0, Ok(b"aligned.bin 512 1024\n".to_vec()));
    }

    #[test]
    fn test_finds_index_across_many_reads() {
        let index = index_text(100);
        let tar = build_tar(&[("a.txt", b"hello".to_vec())], Some(&index));
        let (result, reads) = scan(&tar, 4096);
        assert_eq!(result, Ok(index.clone().into_bytes()));
        assert!(reads > 100);
        // unaligned reads
        assert_eq!(scan(&tar, 1000).0, Ok(index.into_bytes()));
    }

    #[test]
    fn test_finds_index_after_aligned_file() {
        // the byte before the index header is file content, not a NUL
        let tar = build_tar(&[("aligned.bin", vec![0xba; 1024])], Some("aligned.bin 512 1024\n"));
        assert_eq!(scan(&tar, 1 << 20).0, Ok(b"aligned.bin 512 1024\n".to_vec()));
    }

    #[test]
    fn test_finds_index_padded_to_record_size() {
        let tar = pad_to_record(build_tar(&[("a.txt", b"hello".to_vec())], Some("a.txt 512 5\n")));
        assert_eq!(tar.len(), 10240);
        assert_eq!(scan(&tar, 1 << 20).0, Ok(b"a.txt 512 5\n".to_vec()));
    }

    #[test]
    fn test_finds_latest_of_multiple_indexes() {
        // as left by appending files then a new index with GNU tar -rf
        let tar = build_tar(&[
            ("a.txt", b"hello".to_vec()),
            ("archive.tar.idx", b"a.txt 512 5\n".to_vec()),
            ("b.txt", b"world".to_vec()),
        ], Some("a.txt 512 5\nb.txt 2048 5\n"));
        assert_eq!(scan(&tar, 1 << 20).0, Ok(b"a.txt 512 5\nb.txt 2048 5\n".to_vec()));
    }

    #[test]
    fn test_finds_empty_index() {
        let tar = build_tar(&[("a.txt", b"hello".to_vec())], Some(""));
        assert_eq!(scan(&tar, 1 << 20).0, Ok(vec![]));
    }

    #[test]
    fn test_finds_index_with_exact_block_size() {
        let index = format!("{}\n", "x".repeat(511));
        let tar = build_tar(&[("a.txt", b"hello".to_vec())], Some(&index));
        assert_eq!(scan(&tar, 1 << 20).0, Ok(index.into_bytes()));
    }

    #[test]
    fn test_ignores_index_name_in_file_content() {
        let content = b"\0archive.tar.idx\0 some text".repeat(40);
        let tar = build_tar(&[("a.txt", content)], None);
        assert!(scan(&tar, 1 << 20).0.is_err());
    }

    #[test]
    fn test_ignores_index_that_is_not_last_entry() {
        let tar = build_tar(&[
            ("archive.tar.idx", b"a.txt 512 5\n".to_vec()),
            ("b.txt", b"world".to_vec()),
        ], None);
        assert_eq!(scan(&tar, 1 << 20).0, Err("last tar entry is not an archive.tar.idx".to_string()));
    }

    #[test]
    fn test_rejects_tar_without_index_with_one_read() {
        let tar = build_tar(&[("a.bin", (0..=255u8).cycle().take(100_000).collect())], None);
        let (result, reads) = scan(&tar, 64 * 1024);
        assert!(result.is_err());
        assert_eq!(reads, 1);
    }

    #[test]
    fn test_rejects_non_tar() {
        assert!(TarIndexScanner::new(1000).is_err()); // not a multiple of 512
        assert!(TarIndexScanner::new(512).is_err()); // too small
        let not_tar = vec![0x41u8; 4096];
        assert_eq!(scan(&not_tar, 1 << 20).0, Err("missing tar end-of-archive blocks".to_string()));
        let mut one_zero_block = vec![0x41u8; 4096];
        one_zero_block[3584..].fill(0);
        assert_eq!(scan(&one_zero_block, 1 << 20).0, Err("missing tar end-of-archive blocks".to_string()));
    }

    #[test]
    fn test_rejects_all_zeros() {
        let zeros = vec![0u8; 4096];
        assert_eq!(scan(&zeros, 1 << 20).0, Err("no archive.tar.idx header found".to_string()));
    }

    #[test]
    fn test_rejects_wrong_index_size() {
        let mut tar = build_tar(&[("a.txt", b"hello".to_vec())], Some("a.txt 512 5\n"));
        // index header is at 1024: set its size to span an extra block, then fix the checksum
        let mut header = Header::new_old();
        header.as_mut_bytes().copy_from_slice(&tar[1024..1536]);
        header.set_size(600);
        header.set_cksum();
        tar[1024..1536].copy_from_slice(header.as_bytes());
        assert!(scan(&tar, 1 << 20).0.is_err());
    }
}
