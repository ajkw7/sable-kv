use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::codec::{Decoder, ValueType, encode_bytes};
use crate::crc32::crc32;
use crate::error::{Error, Result};

const RECORD_HEADER_LEN: usize = 8;

/// Durability mode for WAL writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyncMode {
    /// Flush and `sync_data` on every write batch.
    #[default]
    SyncOnWrite,
    /// Buffer writes in OS page cache; flush without fsync per write.
    Buffered,
}

/// Single operation within a WAL batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WalOp {
    Put { key: Vec<u8>, value: Vec<u8> },
    Delete { key: Vec<u8> },
}

/// Decoded WAL batch with its starting sequence number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalRecord {
    pub base_seq: u64,
    pub ops: Vec<WalOp>,
}

/// Append-only Write-Ahead Log with CRC32-protected records.
pub struct Wal {
    path: PathBuf,
    file: File,
    sync_mode: SyncMode,
    bytes_written: u64,
    /// Set while the file may hold bytes of a failed append past `bytes_written`.
    needs_rollback: bool,
    #[cfg(test)]
    fail_next_sync: bool,
}

impl Wal {
    /// Opens or creates a WAL file at `path` for appending.
    pub fn open(path: impl AsRef<Path>, sync_mode: SyncMode) -> Result<Self> {
        Self::open_with(path.as_ref(), sync_mode, false)
    }

    /// Creates an empty WAL file at `path`, discarding any leftover contents.
    pub fn create(path: impl AsRef<Path>, sync_mode: SyncMode) -> Result<Self> {
        Self::open_with(path.as_ref(), sync_mode, true)
    }

    fn open_with(path: &Path, sync_mode: SyncMode, truncate: bool) -> Result<Self> {
        // Not opened in append mode: Windows refuses `set_len` on append-only handles.
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(truncate)
            .write(true)
            .read(true)
            .open(path)?;
        let bytes_written = file.seek(SeekFrom::End(0))?;
        Ok(Self {
            path: path.to_path_buf(),
            file,
            sync_mode,
            bytes_written,
            needs_rollback: false,
            #[cfg(test)]
            fail_next_sync: false,
        })
    }

    /// Appends a batch of operations to the WAL and returns bytes written.
    ///
    /// A failed append is removed from the file again. If that also fails, later
    /// appends return an error until the removal succeeds.
    pub fn append(&mut self, base_seq: u64, ops: &[WalOp]) -> Result<u64> {
        let mut payload = Vec::with_capacity(64);
        payload.extend_from_slice(&base_seq.to_le_bytes());
        let count = u32::try_from(ops.len())
            .map_err(|_| Error::InvalidArgument("WAL batch exceeds u32::MAX ops".into()))?;
        payload.extend_from_slice(&count.to_le_bytes());

        for op in ops {
            match op {
                WalOp::Put { key, value } => {
                    payload.push(ValueType::Put as u8);
                    encode_bytes(&mut payload, key)?;
                    encode_bytes(&mut payload, value)?;
                }
                WalOp::Delete { key } => {
                    payload.push(ValueType::Delete as u8);
                    encode_bytes(&mut payload, key)?;
                }
            }
        }

        let len = u32::try_from(payload.len())
            .map_err(|_| Error::InvalidArgument("WAL record exceeds u32::MAX bytes".into()))?;
        let checksum = crc32(&payload);

        let mut record = Vec::with_capacity(RECORD_HEADER_LEN + payload.len());
        record.extend_from_slice(&checksum.to_le_bytes());
        record.extend_from_slice(&len.to_le_bytes());
        record.extend_from_slice(&payload);

        if self.needs_rollback {
            self.rollback()?;
        }
        if let Err(err) = self.write_record(&record) {
            self.needs_rollback = true;
            let _ = self.rollback();
            return Err(err);
        }

        let record_bytes = record.len() as u64;
        self.bytes_written += record_bytes;
        Ok(record_bytes)
    }

    fn write_record(&mut self, record: &[u8]) -> Result<()> {
        self.file.write_all(record)?;
        if self.sync_mode == SyncMode::SyncOnWrite {
            #[cfg(test)]
            if std::mem::take(&mut self.fail_next_sync) {
                return Err(Error::Io(std::io::Error::other("injected sync failure")));
            }
            self.file.sync_data()?;
        }
        Ok(())
    }

    /// Cuts the file back to the last successful append.
    fn rollback(&mut self) -> Result<()> {
        self.file.set_len(self.bytes_written)?;
        self.file.seek(SeekFrom::Start(self.bytes_written))?;
        if self.sync_mode == SyncMode::SyncOnWrite {
            self.file.sync_data()?;
        }
        self.needs_rollback = false;
        Ok(())
    }

    /// Syncs the WAL file to disk.
    pub fn sync(&mut self) -> Result<()> {
        self.file.sync_data()?;
        Ok(())
    }

    /// Makes the log complete and durable before a newer WAL takes over.
    ///
    /// Recovery replays the newer log after this one, so nothing of a failed append may
    /// be left in it and no confirmed record may be lost from it.
    pub(crate) fn seal(&mut self) -> Result<()> {
        if self.needs_rollback {
            self.rollback()?;
        }
        if self.sync_mode == SyncMode::Buffered {
            self.file.sync_data()?;
        }
        Ok(())
    }

    /// Returns total bytes currently in this WAL file.
    #[must_use]
    pub const fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    /// Returns the filesystem path of this WAL file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Recovers all valid records from `path`.
    ///
    /// If the final record is incomplete or fails its CRC (torn tail), the file is
    /// truncated back to the end of the last valid record. A bad record with more
    /// log data after it returns `Error::Corruption`.
    pub fn recover(path: impl AsRef<Path>) -> Result<(Vec<WalRecord>, u64)> {
        let path = path.as_ref();
        if !path.exists() {
            return Ok((Vec::new(), 0));
        }

        let mut file = OpenOptions::new().read(true).write(true).open(path)?;
        let file_len = file.metadata()?.len();
        let mut records = Vec::new();
        let mut offset = 0u64;
        let mut truncated_tail = false;

        loop {
            if offset == file_len {
                break;
            }
            let remaining = file_len - offset;
            if remaining < RECORD_HEADER_LEN as u64 {
                truncated_tail = true;
                break;
            }

            file.seek(SeekFrom::Start(offset))?;
            let mut hdr = [0u8; RECORD_HEADER_LEN];
            file.read_exact(&mut hdr)?;

            let mut hdr_dec = Decoder::new(&hdr);
            let expected_crc = hdr_dec.read_u32()?;
            let payload_len = u64::from(hdr_dec.read_u32()?);

            if remaining - (RECORD_HEADER_LEN as u64) < payload_len {
                // A torn append, unless a damaged length field hides later records.
                let min_seq = records.last().map_or(0, |r: &WalRecord| r.base_seq + 1);
                if contains_valid_record(&read_from(&mut file, offset + 1)?, min_seq) {
                    return Err(Error::Corruption(format!(
                        "WAL record length at offset {offset} runs past later valid records"
                    )));
                }
                truncated_tail = true;
                break;
            }

            let payload_len_usize = usize::try_from(payload_len)
                .map_err(|_| Error::Corruption("WAL payload length overflow".into()))?;
            let mut payload = vec![0u8; payload_len_usize];
            file.read_exact(&mut payload)?;

            let actual_crc = crc32(&payload);
            if actual_crc != expected_crc || payload.is_empty() {
                let is_last = remaining == RECORD_HEADER_LEN as u64 + payload_len;
                // File systems can also leave a zero-filled tail after power loss.
                if is_last || read_from(&mut file, offset)?.iter().all(|&b| b == 0) {
                    truncated_tail = true;
                    break;
                }
                return Err(Error::Corruption(format!(
                    "WAL CRC mismatch at offset {offset}: expected {expected_crc:#010x}, got {actual_crc:#010x}"
                )));
            }

            let rec = decode_wal_payload(&payload)?;
            records.push(rec);
            offset += (RECORD_HEADER_LEN as u64) + payload_len;
        }

        if truncated_tail {
            file.set_len(offset)?;
            file.sync_data()?;
        }

        Ok((records, offset))
    }
}

fn read_from(file: &mut File, offset: u64) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    file.seek(SeekFrom::Start(offset))?;
    file.read_to_end(&mut buf)?;
    Ok(buf)
}

/// Returns `true` if a complete, checksummed record with `base_seq >= min_seq` starts
/// anywhere in `buf`.
fn contains_valid_record(buf: &[u8], min_seq: u64) -> bool {
    (0..buf.len()).any(|start| {
        let mut dec = Decoder::new(buf.get(start..).unwrap_or_default());
        let (Ok(crc), Ok(len)) = (dec.read_u32(), dec.read_u32()) else {
            return false;
        };
        let Ok(payload) = dec.read_fixed(len as usize) else {
            return false;
        };
        // Decode first: it rejects almost every false start without hashing the payload.
        decode_wal_payload(payload).is_ok_and(|r| !r.ops.is_empty() && r.base_seq >= min_seq)
            && crc32(payload) == crc
    })
}

fn decode_wal_payload(payload: &[u8]) -> Result<WalRecord> {
    let mut dec = Decoder::new(payload);
    let base_seq = dec.read_u64()?;
    let count = dec.read_u32()? as usize;
    let mut ops = Vec::with_capacity(count.min(4096));

    for _ in 0..count {
        let vtype = ValueType::from_u8(dec.read_u8()?)?;
        let key = dec.read_bytes()?.to_vec();
        match vtype {
            ValueType::Put => {
                let value = dec.read_bytes()?.to_vec();
                ops.push(WalOp::Put { key, value });
            }
            ValueType::Delete => {
                ops.push(WalOp::Delete { key });
            }
        }
    }

    if dec.remaining() != 0 {
        return Err(Error::Corruption("trailing bytes in WAL record".into()));
    }

    Ok(WalRecord { base_seq, ops })
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_wal_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("sable_wal_{name}_{nanos}.wal"))
    }

    #[test]
    fn append_and_recover() {
        let path = temp_wal_path("basic");
        {
            let mut wal = Wal::open(&path, SyncMode::Buffered).unwrap();
            wal.append(
                1,
                &[WalOp::Put {
                    key: b"k1".to_vec(),
                    value: b"v1".to_vec(),
                }],
            )
            .unwrap();
            wal.append(
                2,
                &[WalOp::Delete {
                    key: b"k1".to_vec(),
                }],
            )
            .unwrap();
            wal.sync().unwrap();
        }
        let (recs, _) = Wal::recover(&path).unwrap();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].base_seq, 1);
        assert_eq!(recs[1].base_seq, 2);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn torn_tail_is_truncated() {
        let path = temp_wal_path("torn");
        {
            let mut wal = Wal::open(&path, SyncMode::Buffered).unwrap();
            wal.append(
                1,
                &[WalOp::Put {
                    key: b"alpha".to_vec(),
                    value: b"beta".to_vec(),
                }],
            )
            .unwrap();
            wal.sync().unwrap();
        }
        let valid_len = std::fs::metadata(&path).unwrap().len();
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(&[0xDE, 0xAD, 0xBE, 0xEF, 0x10]).unwrap();
        }
        let (recs, recovered_len) = Wal::recover(&path).unwrap();
        assert_eq!(recs.len(), 1);
        assert_eq!(recovered_len, valid_len);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), valid_len);
        let _ = std::fs::remove_file(path);
    }
    fn put(key: &str) -> [WalOp; 1] {
        [WalOp::Put {
            key: key.as_bytes().to_vec(),
            value: b"value".to_vec(),
        }]
    }

    #[test]
    fn failed_append_is_rolled_back() {
        let path = temp_wal_path("rollback");
        let mut wal = Wal::open(&path, SyncMode::SyncOnWrite).unwrap();
        wal.append(1, &put("a")).unwrap();
        let valid_len = std::fs::metadata(&path).unwrap().len();

        wal.fail_next_sync = true;
        assert!(wal.append(2, &put("failed")).is_err());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), valid_len);

        wal.append(2, &put("b")).unwrap();
        drop(wal);
        let (recs, _) = Wal::recover(&path).unwrap();
        let keys: Vec<_> = recs.iter().map(|r| r.ops[0].clone()).collect();
        assert_eq!(keys, vec![put("a")[0].clone(), put("b")[0].clone()]);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn bad_final_record_is_torn_but_earlier_corruption_is_an_error() {
        let path = temp_wal_path("bad_final");
        let mut ends = Vec::new();
        {
            let mut wal = Wal::open(&path, SyncMode::Buffered).unwrap();
            for (i, key) in ["a", "b", "c"].into_iter().enumerate() {
                wal.append(1 + i as u64, &put(key)).unwrap();
                ends.push(wal.bytes_written() as usize);
            }
        }
        let good = std::fs::read(&path).unwrap();
        let recover = |bytes: &[u8]| {
            std::fs::write(&path, bytes).unwrap();
            Wal::recover(&path).map(|(recs, len)| (recs.len(), len as usize))
        };

        // Payload of the final record only partly reached the disk.
        let mut bad = good.clone();
        *bad.last_mut().unwrap() ^= 0xFF;
        assert_eq!(recover(&bad).unwrap(), (2, ends[1]));
        assert_eq!(std::fs::metadata(&path).unwrap().len() as usize, ends[1]);

        // Zero-filled tail.
        let mut bad = good.clone();
        bad.extend_from_slice(&[0; 64]);
        assert_eq!(recover(&bad).unwrap(), (3, ends[2]));

        // A damaged payload, and a damaged length, before the final record.
        for idx in [ends[0] + RECORD_HEADER_LEN + 1, ends[0] + 6] {
            let mut bad = good.clone();
            bad[idx] ^= 0xFF;
            assert!(matches!(recover(&bad), Err(Error::Corruption(_))));
            assert_eq!(std::fs::read(&path).unwrap(), bad);
        }
        let _ = std::fs::remove_file(path);
    }
}
