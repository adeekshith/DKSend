// A store-only ZIP of a collection, built while it is sent. Each entry's size
// and CRC-32 are known before its first byte goes out (the CRC is taken at
// upload), so every local header states them: no data descriptors, which
// streaming unzippers cannot read for stored entries, and the archive's exact
// length is known up front for Content-Length. Memory holds the headers and
// one chunk of one file, whatever the files add up to.

use axum::body::Bytes;
use chrono::{DateTime, Datelike, Timelike, Utc};
use futures_util::{Stream, StreamExt, stream};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::{self, SeekFrom};
use std::ops::Range;
use std::path::PathBuf;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use unicode_normalization::UnicodeNormalization;

pub(crate) struct Entry {
    pub(crate) name: String,
    pub(crate) path: PathBuf,
    pub(crate) size: u64,
    pub(crate) crc32: u32,
    pub(crate) modified: DateTime<Utc>,
}

enum Part {
    Bytes(Vec<u8>),
    File { path: PathBuf, size: u64 },
}

impl Part {
    fn len(&self) -> u64 {
        match self {
            Part::Bytes(bytes) => bytes.len() as u64,
            Part::File { size, .. } => *size,
        }
    }
}

pub(crate) struct Archive {
    parts: Vec<Part>,
    len: u64,
}

// A size or offset this large no longer fits its 32-bit field, which then
// holds this value and points to the ZIP64 extra field or end record
const ZIP64_THRESHOLD: u64 = 0xFFFF_FFFF;
const MAX_ENTRIES_FIELD: u64 = 0xFFFF;
const VERSION_DEFAULT: u16 = 20;
const VERSION_ZIP64: u16 = 45;
// Unix host, so the mode below applies on unpacking
const MADE_BY: u16 = (3 << 8) | VERSION_ZIP64;
const UNIX_FILE_MODE: u32 = 0o100644 << 16;
const UTF8_NAMES: u16 = 1 << 11;
const ZIP64_EXTRA: u16 = 0x0001;
const EXTENDED_TIMESTAMP: u16 = 0x5455;
const CHUNK: u64 = 64 * 1024;

impl Archive {
    pub(crate) fn new(entries: Vec<Entry>) -> Archive {
        let count = entries.len() as u64;
        let mut parts = Vec::with_capacity(entries.len() * 2 + 1);
        let mut central = Vec::new();
        let mut offset = 0;
        for entry in entries {
            let local = local_header(&entry);
            central.extend(central_header(&entry, offset));
            offset += local.len() as u64 + entry.size;
            parts.push(Part::Bytes(local));
            parts.push(Part::File {
                path: entry.path,
                size: entry.size,
            });
        }
        let central_len = central.len() as u64;
        central.extend(end_records(count, offset, central_len));
        let len = offset + central.len() as u64;
        parts.push(Part::Bytes(central));
        Archive { parts, len }
    }

    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    // A strong validator, for If-Range: a digest of the headers, which name
    // every entry and give its size, CRC-32 and time
    pub(crate) fn etag(&self) -> String {
        let mut hasher = Sha256::new();
        for part in &self.parts {
            if let Part::Bytes(bytes) = part {
                hasher.update(bytes);
            }
        }
        let mut etag = String::from("\"");
        for byte in hasher.finalize().iter().take(16) {
            let _ = write!(etag, "{byte:02x}");
        }
        etag.push('"');
        etag
    }

    // The archive's bytes in `range`, which lies within it: all of them, or
    // the rest of an interrupted download
    pub(crate) fn into_stream(
        self,
        range: Range<u64>,
    ) -> impl Stream<Item = io::Result<Bytes>> + Send + 'static {
        let mut start = 0;
        let pieces: Vec<(Part, u64, u64)> = self
            .parts
            .into_iter()
            .filter_map(|part| {
                let end = start + part.len();
                let (from, to) = (range.start.max(start), range.end.min(end));
                let piece = (from < to).then(|| (from - start, to - from));
                start = end;
                piece.map(|(skip, take)| (part, skip, take))
            })
            .collect();
        stream::iter(pieces).flat_map(|(part, skip, take)| match part {
            Part::Bytes(bytes) => {
                let piece = Bytes::from(bytes).slice(skip as usize..(skip + take) as usize);
                stream::once(async { Ok(piece) }).left_stream()
            }
            Part::File { path, .. } => file_chunks(path, skip, take).right_stream(),
        })
    }
}

// `take` bytes of the file from `skip` on, a chunk at a time. A file shorter
// than its recorded size fails the stream instead of shifting every later offset.
fn file_chunks(
    path: PathBuf,
    skip: u64,
    take: u64,
) -> impl Stream<Item = io::Result<Bytes>> + Send {
    stream::try_unfold(
        (path, None::<File>, take),
        move |(path, file, left)| async move {
            if left == 0 {
                return Ok(None);
            }
            let mut file = match file {
                Some(file) => file,
                None => {
                    let mut file = File::open(&path).await?;
                    file.seek(SeekFrom::Start(skip)).await?;
                    file
                }
            };
            let mut chunk = vec![0; left.min(CHUNK) as usize];
            let read = file.read(&mut chunk).await?;
            if read == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            chunk.truncate(read);
            Ok(Some((
                Bytes::from(chunk),
                (path, Some(file), left - read as u64),
            )))
        },
    )
}

// Names as they unpack, on any system (see safe_name). A name already taken,
// compared in NFC and ignoring case as macOS and Windows do, gets " (2)",
// " (3)", … before its extension.
pub(crate) fn entry_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut taken = HashSet::new();
    names
        .into_iter()
        .map(|name| {
            let safe = safe_name(name);
            let mut candidate = safe.clone();
            let mut copy = 1;
            while !taken.insert(candidate.to_lowercase()) {
                copy += 1;
                candidate = numbered(&safe, copy);
            }
            candidate
        })
        .collect()
}

// The name in NFC, so a name typed on macOS and one typed elsewhere compare
// equal. Path separators become "_" so no entry lands outside the folder it
// is unpacked into, and so do the other characters Windows refuses, ":" among
// them since it names a drive or an NTFS stream there. Windows also drops
// trailing dots and spaces, and saves no file under a device name such as CON
// or COM1, so those are trimmed and prefixed.
fn safe_name(name: &str) -> String {
    let flat: String = name
        .nfc()
        .map(|ch| {
            if matches!(ch, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                ch
            }
        })
        .collect();
    match flat.trim_end_matches(['.', ' ']) {
        "" => "file".to_string(),
        name if is_device_name(name) => format!("_{name}"),
        name => name.to_string(),
    }
}

// Windows reserves these with any extension: "con.txt" is the console too
fn is_device_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let numbered_port = ["COM", "LPT"].iter().any(|port| {
        stem.strip_prefix(port).is_some_and(|number| {
            matches!(
                number,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    });
    numbered_port || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
}

fn numbered(name: &str, copy: usize) -> String {
    match name.rfind('.') {
        Some(dot) if dot > 0 => format!("{} ({copy}){}", &name[..dot], &name[dot..]),
        _ => format!("{name} ({copy})"),
    }
}

fn local_header(entry: &Entry) -> Vec<u8> {
    let zip64 = entry.size >= ZIP64_THRESHOLD;
    let mut extra = Vec::new();
    if zip64 {
        // In a local header the field carries both sizes, whichever overflowed
        put16(&mut extra, ZIP64_EXTRA);
        put16(&mut extra, 16);
        put64(&mut extra, entry.size);
        put64(&mut extra, entry.size);
    }
    extra.extend(extended_timestamp(entry));
    let (date, time) = dos_datetime(entry.modified);
    let mut header = Vec::with_capacity(30 + entry.name.len() + extra.len());
    put32(&mut header, 0x0403_4b50);
    put16(
        &mut header,
        if zip64 {
            VERSION_ZIP64
        } else {
            VERSION_DEFAULT
        },
    );
    put16(&mut header, UTF8_NAMES);
    put16(&mut header, 0); // stored
    put16(&mut header, time);
    put16(&mut header, date);
    put32(&mut header, entry.crc32);
    put32(&mut header, field32(entry.size));
    put32(&mut header, field32(entry.size));
    put16(&mut header, entry.name.len() as u16);
    put16(&mut header, extra.len() as u16);
    header.extend(entry.name.as_bytes());
    header.extend(extra);
    header
}

fn central_header(entry: &Entry, offset: u64) -> Vec<u8> {
    // Here the field carries only the values that overflowed, in this order
    let overflowed: Vec<u64> = [entry.size, entry.size, offset]
        .into_iter()
        .filter(|value| *value >= ZIP64_THRESHOLD)
        .collect();
    let mut extra = Vec::new();
    if !overflowed.is_empty() {
        put16(&mut extra, ZIP64_EXTRA);
        put16(&mut extra, (overflowed.len() * 8) as u16);
        for value in &overflowed {
            put64(&mut extra, *value);
        }
    }
    extra.extend(extended_timestamp(entry));
    let (date, time) = dos_datetime(entry.modified);
    let mut header = Vec::with_capacity(46 + entry.name.len() + extra.len());
    put32(&mut header, 0x0201_4b50);
    put16(&mut header, MADE_BY);
    put16(
        &mut header,
        if overflowed.is_empty() {
            VERSION_DEFAULT
        } else {
            VERSION_ZIP64
        },
    );
    put16(&mut header, UTF8_NAMES);
    put16(&mut header, 0); // stored
    put16(&mut header, time);
    put16(&mut header, date);
    put32(&mut header, entry.crc32);
    put32(&mut header, field32(entry.size));
    put32(&mut header, field32(entry.size));
    put16(&mut header, entry.name.len() as u16);
    put16(&mut header, extra.len() as u16);
    put16(&mut header, 0); // comment
    put16(&mut header, 0); // disk
    put16(&mut header, 0); // internal attributes
    put32(&mut header, UNIX_FILE_MODE);
    put32(&mut header, field32(offset));
    header.extend(entry.name.as_bytes());
    header.extend(extra);
    header
}

// The end of central directory record, preceded by its ZIP64 record and
// locator when the count, size or offset overflows its field
fn end_records(count: u64, central_offset: u64, central_len: u64) -> Vec<u8> {
    let mut end = Vec::new();
    if count >= MAX_ENTRIES_FIELD
        || central_offset >= ZIP64_THRESHOLD
        || central_len >= ZIP64_THRESHOLD
    {
        let zip64_end_offset = central_offset + central_len;
        put32(&mut end, 0x0606_4b50);
        put64(&mut end, 44); // the rest of this record
        put16(&mut end, MADE_BY);
        put16(&mut end, VERSION_ZIP64);
        put32(&mut end, 0); // disk
        put32(&mut end, 0); // disk with the central directory
        put64(&mut end, count);
        put64(&mut end, count);
        put64(&mut end, central_len);
        put64(&mut end, central_offset);

        put32(&mut end, 0x0706_4b50);
        put32(&mut end, 0); // disk with the ZIP64 end record
        put64(&mut end, zip64_end_offset);
        put32(&mut end, 1); // disks
    }
    let count16 = count.min(MAX_ENTRIES_FIELD) as u16;
    put32(&mut end, 0x0605_4b50);
    put16(&mut end, 0); // disk
    put16(&mut end, 0); // disk with the central directory
    put16(&mut end, count16);
    put16(&mut end, count16);
    put32(&mut end, field32(central_len));
    put32(&mut end, field32(central_offset));
    put16(&mut end, 0); // comment
    end
}

fn field32(value: u64) -> u32 {
    value.min(ZIP64_THRESHOLD) as u32
}

// The modification time as Unix time, which unzippers show in the reader's
// time zone. The DOS time beside it has no zone, so it can only say UTC.
fn extended_timestamp(entry: &Entry) -> Vec<u8> {
    let mut extra = Vec::with_capacity(9);
    put16(&mut extra, EXTENDED_TIMESTAMP);
    put16(&mut extra, 5);
    extra.push(1); // flags: the modification time follows
    put32(
        &mut extra,
        entry.modified.timestamp().clamp(0, u32::MAX.into()) as u32,
    );
    extra
}

// MS-DOS date and time, which count from 1980 and in two-second steps
fn dos_datetime(time: DateTime<Utc>) -> (u16, u16) {
    let year = time.year().clamp(1980, 2107) as u16;
    let date = ((year - 1980) << 9) | ((time.month() as u16) << 5) | time.day() as u16;
    let clock =
        ((time.hour() as u16) << 11) | ((time.minute() as u16) << 5) | (time.second() as u16 / 2);
    (date, clock)
}

fn put16(buf: &mut Vec<u8>, value: u16) {
    buf.extend(value.to_le_bytes());
}

fn put32(buf: &mut Vec<u8>, value: u32) {
    buf.extend(value.to_le_bytes());
}

fn put64(buf: &mut Vec<u8>, value: u64) {
    buf.extend(value.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::io::{Cursor, Read, Seek, SeekFrom};

    const GIB: u64 = 1024 * 1024 * 1024;

    fn entry(name: &str, size: u64) -> Entry {
        Entry {
            name: name.to_string(),
            path: PathBuf::from("/nonexistent"),
            size,
            crc32: 0x1234_5678,
            modified: Utc.with_ymd_and_hms(2026, 12, 29, 5, 2, 31).unwrap(),
        }
    }

    // The archive as a reader whose file contents are zeros, so the zip crate,
    // which seeks rather than reading every byte, can parse an archive far
    // larger than memory
    struct Virtual {
        parts: Vec<(u64, Option<Vec<u8>>, u64)>,
        len: u64,
        position: u64,
    }

    impl Virtual {
        fn new(archive: Archive) -> Virtual {
            let mut start = 0;
            let mut parts = Vec::new();
            for part in archive.parts {
                let (bytes, len) = match part {
                    Part::Bytes(bytes) => {
                        let len = bytes.len() as u64;
                        (Some(bytes), len)
                    }
                    Part::File { size, .. } => (None, size),
                };
                parts.push((start, bytes, len));
                start += len;
            }
            assert_eq!(start, archive.len, "the parts add up to the stated length");
            Virtual {
                parts,
                len: start,
                position: 0,
            }
        }
    }

    impl Read for Virtual {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let after = self
                .parts
                .partition_point(|(start, _, _)| *start <= self.position);
            let Some((start, bytes, len)) = after.checked_sub(1).map(|index| &self.parts[index])
            else {
                return Ok(0);
            };
            if self.position >= start + len {
                return Ok(0);
            }
            let skip = self.position - start;
            let count = buf.len().min((len - skip) as usize);
            match bytes {
                Some(bytes) => {
                    buf[..count].copy_from_slice(&bytes[skip as usize..skip as usize + count])
                }
                None => buf[..count].fill(0),
            }
            self.position += count as u64;
            Ok(count)
        }
    }

    impl Seek for Virtual {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.position = match to {
                SeekFrom::Start(offset) => offset,
                SeekFrom::End(delta) => self.len.checked_add_signed(delta).unwrap(),
                SeekFrom::Current(delta) => self.position.checked_add_signed(delta).unwrap(),
            };
            Ok(self.position)
        }
    }

    fn header_offsets(archive: &Archive) -> Vec<u64> {
        let mut offsets = Vec::new();
        let mut at = 0;
        for part in &archive.parts {
            match part {
                Part::Bytes(bytes) => {
                    offsets.push(at);
                    at += bytes.len() as u64;
                }
                Part::File { size, .. } => at += size,
            }
        }
        offsets
    }

    fn le32(bytes: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
    }

    #[test]
    fn sizes_and_offsets_past_4_gib_move_into_zip64_fields() {
        let sizes = [5 * GIB, 3, ZIP64_THRESHOLD, 2 * GIB];
        let entries = sizes
            .iter()
            .enumerate()
            .map(|(index, size)| entry(&format!("f{index}"), *size))
            .collect();
        let archive = Archive::new(entries);
        let offsets = header_offsets(&archive);

        let mut zip =
            ::zip::ZipArchive::new(Virtual::new(archive)).expect("the zip crate reads it");
        assert_eq!(zip.len(), sizes.len());
        for (index, size) in sizes.iter().enumerate() {
            let file = zip.by_index_raw(index).unwrap();
            assert_eq!(file.name().unwrap(), format!("f{index}"));
            assert_eq!(file.size(), *size, "f{index}");
            assert_eq!(file.compressed_size(), *size, "f{index}");
            assert_eq!(file.compression(), ::zip::CompressionMethod::Stored);
            assert_eq!(file.crc32(), 0x1234_5678);
            assert_eq!(file.header_start(), offsets[index], "f{index}");
        }
        // The second entry starts past 4 GiB, so only its offset overflowed
        assert!(offsets[1] > ZIP64_THRESHOLD);
    }

    #[test]
    fn the_32_bit_fields_hold_the_marker_only_where_a_value_overflowed() {
        let archive = Archive::new(vec![entry("big", 5 * GIB), entry("small", 3)]);
        let Part::Bytes(big_local) = &archive.parts[0] else {
            panic!()
        };
        assert_eq!(le32(big_local, 18), u32::MAX, "compressed size");
        assert_eq!(le32(big_local, 22), u32::MAX, "uncompressed size");
        assert_eq!(
            &big_local[33..37],
            [0x01, 0x00, 16, 0],
            "ZIP64 extra with both sizes"
        );

        let Part::Bytes(small_local) = &archive.parts[2] else {
            panic!()
        };
        assert_eq!(le32(small_local, 18), 3);
        assert_eq!(
            small_local.len(),
            30 + "small".len() + 9,
            "only the timestamp field"
        );

        let Part::Bytes(central) = &archive.parts[4] else {
            panic!()
        };
        let small = 46 + "big".len() + 4 + 16 + 9;
        assert_eq!(le32(central, small + 20), 3, "small: size");
        assert_eq!(
            le32(central, small + 42),
            u32::MAX,
            "small: offset past 4 GiB"
        );
        assert_eq!(
            &central[small + 46 + 5..small + 46 + 5 + 4],
            [0x01, 0x00, 8, 0],
            "offset only"
        );
    }

    #[test]
    fn more_than_65534_entries_take_a_zip64_end_record() {
        let count = 70_000;
        let entries = (0..count)
            .map(|index| entry(&format!("{index}"), 0))
            .collect();
        let mut zip = ::zip::ZipArchive::new(Virtual::new(Archive::new(entries))).unwrap();
        assert_eq!(zip.len(), count);
        assert_eq!(
            zip.by_index_raw(count - 1).unwrap().name().unwrap(),
            format!("{}", count - 1)
        );
    }

    #[test]
    fn a_small_archive_has_no_zip64_records() {
        let archive = Archive::new(vec![entry("a.txt", 3)]);
        let Part::Bytes(central) = archive.parts.last().unwrap() else {
            panic!()
        };
        let end = central.len() - 22;
        assert_eq!(
            le32(central, end),
            0x0605_4b50,
            "ends with the classic record"
        );
        assert!(
            !central
                .windows(4)
                .any(|window| window == 0x0606_4b50u32.to_le_bytes())
        );
        assert_eq!(central.len(), 46 + "a.txt".len() + 9 + 22);
    }

    #[test]
    fn an_empty_archive_is_one_end_record() {
        let archive = Archive::new(Vec::new());
        assert_eq!(archive.len(), 22);
        assert_eq!(
            ::zip::ZipArchive::new(Virtual::new(archive)).unwrap().len(),
            0
        );
    }

    #[test]
    fn dos_time_counts_from_1980_in_two_second_steps() {
        let time = Utc.with_ymd_and_hms(2026, 12, 29, 5, 2, 31).unwrap();
        assert_eq!(
            dos_datetime(time),
            ((46 << 9) | (12 << 5) | 29, (5 << 11) | (2 << 5) | 15)
        );
        let early = Utc.with_ymd_and_hms(1970, 1, 1, 0, 0, 0).unwrap();
        assert_eq!(dos_datetime(early).0 >> 9, 0, "clamped to 1980");
    }

    #[test]
    fn names_lose_their_separators_and_duplicates_are_numbered() {
        let names = entry_names([
            "a.jpg",
            "a.jpg",
            "A.JPG",
            "a (2).jpg",
            "dir/b.txt",
            "..\\..\\evil.sh",
            "C:boot.ini",
            "..",
            ".bashrc",
            ".bashrc",
            "README",
            "readme",
        ]);
        assert_eq!(
            names,
            [
                "a.jpg",
                "a (2).jpg",
                "A (3).JPG",
                "a (2) (2).jpg",
                "dir_b.txt",
                ".._.._evil.sh",
                "C_boot.ini",
                "file",
                ".bashrc",
                ".bashrc (2)",
                "README",
                "readme (2)",
            ]
        );
    }

    #[test]
    fn names_unpack_on_windows_and_compare_in_nfc() {
        let cafe_composed = "caf\u{e9}.txt";
        let cafe_decomposed = "cafe\u{301}.txt";
        let names = entry_names([
            cafe_composed,
            cafe_decomposed,
            r#"a<b>c:"d|e?f*.txt"#,
            "notes.txt. . ",
            "trailing ",
            "CON",
            "con.txt",
            "Com1.log",
            "lpt9",
            "COM\u{b9}",
            "NUL .txt",
            "CONSOLE.txt",
            "COM10",
            "aux",
            "AUX",
        ]);
        assert_eq!(
            names,
            [
                cafe_composed,
                "caf\u{e9} (2).txt",
                "a_b_c__d_e_f_.txt",
                "notes.txt",
                "trailing",
                "_CON",
                "_con.txt",
                "_Com1.log",
                "_lpt9",
                "_COM\u{b9}",
                "_NUL .txt",
                "CONSOLE.txt",
                "COM10",
                "_aux",
                "_AUX (2)",
            ]
        );
    }

    #[test]
    fn entries_carry_their_time_as_utc_unix_time() {
        let modified = Utc.with_ymd_and_hms(2026, 12, 29, 5, 2, 31).unwrap();
        let mut zip =
            ::zip::ZipArchive::new(Virtual::new(Archive::new(vec![entry("a.txt", 3)]))).unwrap();
        let file = zip.by_index_raw(0).unwrap();
        let stamps: Vec<Option<u32>> = file
            .extra_data_fields()
            .filter_map(|field| match field {
                ::zip::extra_fields::ExtraField::ExtendedTimestamp(stamp) => Some(stamp.mod_time()),
                _ => None,
            })
            .collect();
        assert_eq!(stamps, [Some(modified.timestamp() as u32)]);
    }

    #[test]
    fn the_etag_follows_the_entries() {
        let etag = |entries: Vec<Entry>| Archive::new(entries).etag();
        let same = etag(vec![entry("a.txt", 3), entry("b.txt", 4)]);
        assert_eq!(same, etag(vec![entry("a.txt", 3), entry("b.txt", 4)]));
        assert!(
            same.starts_with('"') && same.ends_with('"') && same.len() == 34,
            "{same}"
        );
        for changed in [
            vec![entry("a.txt", 3)],
            vec![entry("a.txt", 3), entry("c.txt", 4)],
            vec![entry("a.txt", 3), entry("b.txt", 5)],
            vec![
                entry("a.txt", 3),
                Entry {
                    crc32: 1,
                    ..entry("b.txt", 4)
                },
            ],
        ] {
            assert_ne!(etag(changed), same);
        }
    }

    #[tokio::test]
    async fn a_range_streams_just_its_bytes_from_any_offset() {
        let tmp = tempfile::tempdir().unwrap();
        let mut entries = Vec::new();
        for (name, size) in [("one.bin", 5), ("two.bin", 200_000), ("three.bin", 1)] {
            let body: Vec<u8> = (0..size).map(|index| (index * 31 % 251) as u8).collect();
            let path = tmp.path().join(name);
            std::fs::write(&path, &body).unwrap();
            entries.push(Entry {
                name: name.to_string(),
                path,
                size: size as u64,
                crc32: crc32fast::hash(&body),
                modified: Utc::now(),
            });
        }
        let build = || {
            Archive::new(
                entries
                    .iter()
                    .map(|entry| Entry {
                        name: entry.name.clone(),
                        path: entry.path.clone(),
                        ..*entry
                    })
                    .collect(),
            )
        };
        let len = build().len();
        let whole: Vec<u8> = build()
            .into_stream(0..len)
            .map(Result::unwrap)
            .collect::<Vec<_>>()
            .await
            .concat();
        assert_eq!(whole.len() as u64, len);
        // Inside a header, across a header into a file, inside a file, into the
        // central directory, and the last byte alone
        for range in [3..20, 40..100, 1_000..150_000, 150_000..len, len - 1..len] {
            let piece: Vec<u8> = build()
                .into_stream(range.clone())
                .map(Result::unwrap)
                .collect::<Vec<_>>()
                .await
                .concat();
            assert_eq!(
                piece,
                whole[range.start as usize..range.end as usize],
                "{range:?}"
            );
        }
    }

    #[tokio::test]
    async fn the_stream_carries_each_file_between_its_headers() {
        let tmp = tempfile::tempdir().unwrap();
        let mut entries = Vec::new();
        for (name, body) in [
            ("one.txt", b"first".as_slice()),
            ("two.bin", &[7u8; 200_000]),
        ] {
            let path = tmp.path().join(name);
            std::fs::write(&path, body).unwrap();
            entries.push(Entry {
                name: name.to_string(),
                path,
                size: body.len() as u64,
                crc32: crc32fast::hash(body),
                modified: Utc::now(),
            });
        }
        let archive = Archive::new(entries);
        let len = archive.len();
        let chunks: Vec<Bytes> = archive
            .into_stream(0..len)
            .map(Result::unwrap)
            .collect()
            .await;
        assert!(
            chunks.iter().all(|chunk| chunk.len() as u64 <= CHUNK),
            "no more than a chunk at a time"
        );
        let bytes: Vec<u8> = chunks.concat();
        assert_eq!(bytes.len() as u64, len);

        let mut zip = ::zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut contents = String::new();
        zip.by_name("one.txt")
            .unwrap()
            .read_to_string(&mut contents)
            .unwrap();
        assert_eq!(contents, "first");
        let mut big = Vec::new();
        zip.by_name("two.bin")
            .unwrap()
            .read_to_end(&mut big)
            .expect("the CRC checks out");
        assert_eq!(big, [7u8; 200_000]);
    }

    #[tokio::test]
    async fn a_file_shorter_than_its_record_fails_the_stream() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("short");
        std::fs::write(&path, b"abc").unwrap();
        let archive = Archive::new(vec![Entry {
            path,
            ..entry("short", 10)
        }]);
        let len = archive.len();
        let results: Vec<io::Result<Bytes>> = archive.into_stream(0..len).collect().await;
        assert!(results.iter().any(|result| result.is_err()));
    }
}
