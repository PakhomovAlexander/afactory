//! Validate framing before SQLite recovery, which treats an invalid header or
//! frame as the end of a recoverable log. The page contents still go through
//! SQLite's normal recovery and database validation.
use super::{Error, Result};
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::time::Instant;

pub(super) const MAX_DATABASE_BYTES: i64 = 1024 * 1024 * 1024;
const MAX_WAL_BYTES: i64 = 256 * 1024 * 1024;
const HEADER_BYTES: usize = 32;
const FRAME_HEADER_BYTES: usize = 24;
const WAL_MAGIC: u32 = 0x377f0682;
const WAL_VERSION: u32 = 3_007_000;

pub(super) fn validate(wal: &File, len: i64, page_size: u32, deadline: Instant) -> Result<()> {
    if len == 0 {
        return Ok(());
    }
    if !(1..=MAX_WAL_BYTES).contains(&len)
        || !(512..=65536).contains(&page_size)
        || !page_size.is_power_of_two()
    {
        return Err(Error::Unrecognized);
    }
    let mut wal = BufReader::with_capacity(64 * 1024, wal.take(len as u64));
    let mut header = [0; HEADER_BYTES];
    let header_len = (len as usize).min(HEADER_BYTES);
    wal.read_exact(&mut header[..header_len])?;

    // A crash can leave an incomplete initial header. Accept only a prefix
    // of the declared framing, including any checksum bytes that were written.
    let mut expected = [0; HEADER_BYTES];
    let magic = WAL_MAGIC | u32::from(header[3] & 1);
    expected[..4].copy_from_slice(&magic.to_be_bytes());
    expected[4..8].copy_from_slice(&WAL_VERSION.to_be_bytes());
    expected[8..12].copy_from_slice(&page_size.to_be_bytes());
    if header[..header_len.min(12)] != expected[..header_len.min(12)] {
        return Err(Error::Unrecognized);
    }
    let big_endian = magic & 1 != 0;
    let mut sum = checksum([0, 0], &header[..24], big_endian);
    expected[24..28].copy_from_slice(&sum[0].to_be_bytes());
    expected[28..32].copy_from_slice(&sum[1].to_be_bytes());
    if header_len > 24 && header[24..header_len] != expected[24..header_len] {
        return Err(Error::Unrecognized);
    }
    if header_len < HEADER_BYTES {
        return Ok(());
    }

    let generation = be_word(&header[12..16]);
    let salt = &header[16..24];
    let salt1 = be_word(&salt[..4]);
    let mut frame = vec![0; FRAME_HEADER_BYTES + page_size as usize];
    let frame_count = (len as usize - HEADER_BYTES) / frame.len();
    let mut ended = false;
    for _ in 0..frame_count {
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "Store WAL admission").into());
        }
        wal.read_exact(&mut frame)?;
        let page = be_word(&frame[..4]);
        let db_pages = be_word(&frame[4..8]);
        if &frame[8..16] != salt {
            // SQLite can reuse the WAL without truncating old frames.
            // The first salt increments with each checkpoint generation.
            let age = salt1.wrapping_sub(be_word(&frame[8..12]));
            if age == 0 || age > generation {
                return Err(Error::Unrecognized);
            }
            ended = true;
            continue;
        }
        if !ended {
            let next = checksum(sum, &frame[..8], big_endian);
            sum = checksum(next, &frame[FRAME_HEADER_BYTES..], big_endian);
            ended =
                page == 0 || sum[0] != be_word(&frame[16..20]) || sum[1] != be_word(&frame[20..24]);
        }
        // Uncommitted frames may have been spilled, rolled back, or torn.
        // Refuse a full current-generation commit behind a broken chain.
        if db_pages != 0
            && (ended || i64::from(db_pages) * i64::from(page_size) > MAX_DATABASE_BYTES)
        {
            return Err(Error::Unrecognized);
        }
    }
    Ok(())
}

fn be_word(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes.try_into().expect("four-byte WAL word"))
}

fn checksum(mut sum: [u32; 2], bytes: &[u8], big_endian: bool) -> [u32; 2] {
    let word = if big_endian {
        u32::from_be_bytes
    } else {
        u32::from_le_bytes
    };
    for pair in bytes.chunks_exact(8) {
        let left = word(pair[..4].try_into().expect("four-byte WAL word"));
        let right = word(pair[4..].try_into().expect("four-byte WAL word"));
        sum[0] = sum[0].wrapping_add(left).wrapping_add(sum[1]);
        sum[1] = sum[1].wrapping_add(right).wrapping_add(sum[0]);
    }
    sum
}
