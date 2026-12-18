use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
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
    writer: BufWriter<File>,
    sync_mode: SyncMode,
    bytes_written: u64,
}

impl Wal {
    /// Opens or creates a WAL file at `path` for appending.
    pub fn open(path: impl AsRef<Path>, sync_mode: SyncMode) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&path)?;
        let bytes_written = file.metadata()?.len();
        Ok(Self {
            path,
            writer: BufWriter::new(file),
            sync_mode,
            bytes_written,
        })
    }

    /// Appends a batch of operations to the WAL and returns bytes written.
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

        self.writer.write_all(&checksum.to_le_bytes())?;
        self.writer.write_all(&len.to_le_bytes())?;
        self.writer.write_all(&payload)?;
        self.writer.flush()?;

        if self.sync_mode == SyncMode::SyncOnWrite {
            self.writer.get_ref().sync_data()?;
        }

        let record_bytes = (RECORD_HEADER_LEN + payload.len()) as u64;
        self.bytes_written += record_bytes;
        Ok(record_bytes)
    }

    /// Flushes and syncs the WAL file to disk.
    pub fn sync(&mut self) -> Result<()> {
        self.writer.flush()?;
        self.writer.get_ref().sync_data()?;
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
    /// If an incomplete record (torn tail) is found at EOF, the file is truncated
    /// back to the end of the last valid record. Any CRC mismatch on a complete
    /// record returns `Error::Corruption`.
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
                truncated_tail = true;
                break;
            }

            let payload_len_usize = usize::try_from(payload_len)
                .map_err(|_| Error::Corruption("WAL payload length overflow".into()))?;
            let mut payload = vec![0u8; payload_len_usize];
            file.read_exact(&mut payload)?;

            let actual_crc = crc32(&payload);
            if actual_crc != expected_crc {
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
}
