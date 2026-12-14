//! Just enough MP4/MOV reading to file a video by when and where it was recorded.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use chrono::{DateTime, FixedOffset, Local, NaiveDate};

use crate::meta::PhotoMeta;

/// Seconds between the QuickTime epoch (1904) and the Unix epoch (1970).
const QUICKTIME_EPOCH: i64 = 2_082_844_800;
/// A `moov` box larger than this is not something we want in memory.
const MAX_MOOV: u64 = 64 * 1024 * 1024;

pub fn is_video(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| ["mp4", "mov", "m4v"].iter().any(|v| e.eq_ignore_ascii_case(v)))
}

pub fn read_meta(path: &Path) -> PhotoMeta {
    let mut meta = PhotoMeta::default();
    let Some(moov) = read_moov(path) else { return meta };

    // iPhones record the local wall-clock time with its UTC offset; prefer that to the plain
    // UTC header time, which every other device also writes.
    if let Some((taken, offset)) = find_apple_date(&moov) {
        meta.taken = Some(taken);
        meta.offset = Some(offset);
    } else if let Some(utc) = mvhd_creation(&moov) {
        meta.taken = Some(utc.with_timezone(&Local).naive_local());
    }
    meta.gps = find_iso6709(&moov);
    meta.resolve_place();
    meta
}

/// The contents of the top-level `moov` box, wherever it sits in the file.
fn read_moov(path: &Path) -> Option<Vec<u8>> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let mut pos = 0u64;
    while pos + 8 <= len {
        file.seek(SeekFrom::Start(pos)).ok()?;
        let mut header = [0u8; 16];
        file.read_exact(&mut header[..8]).ok()?;
        let mut size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as u64;
        let mut header_len = 8;
        if size == 1 {
            file.read_exact(&mut header[8..]).ok()?;
            size = u64::from_be_bytes(header[8..16].try_into().ok()?);
            header_len = 16;
        } else if size == 0 {
            size = len - pos;
        }
        if size < header_len || pos + size > len {
            return None;
        }
        if &header[4..8] == b"moov" {
            let body = size - header_len;
            if body > MAX_MOOV {
                return None;
            }
            let mut moov = vec![0u8; body as usize];
            file.read_exact(&mut moov).ok()?;
            return Some(moov);
        }
        pos += size;
    }
    None
}

/// Creation time from the movie header, which is the first thing inside `moov` in practice.
fn mvhd_creation(moov: &[u8]) -> Option<DateTime<chrono::Utc>> {
    let mut pos = 0;
    while pos + 8 <= moov.len() {
        let size = u32::from_be_bytes(moov[pos..pos + 4].try_into().ok()?) as usize;
        if size < 8 || pos + size > moov.len() {
            return None;
        }
        if &moov[pos + 4..pos + 8] == b"mvhd" {
            let body = &moov[pos + 8..pos + size];
            let seconds = match *body.first()? {
                0 => u32::from_be_bytes(body.get(4..8)?.try_into().ok()?) as i64,
                _ => i64::try_from(u64::from_be_bytes(body.get(4..12)?.try_into().ok()?)).ok()?,
            };
            let utc = DateTime::from_timestamp(seconds - QUICKTIME_EPOCH, 0)?;
            // Unset (1904) or nonsense values are common in files that were re-encoded for sharing.
            return (utc.timestamp() > 946_684_800).then_some(utc);
        }
        pos += size;
    }
    None
}

fn digits(b: &[u8], at: usize, n: usize) -> Option<u32> {
    let s = b.get(at..at + n)?;
    s.iter().all(u8::is_ascii_digit).then(|| s.iter().fold(0, |acc, d| acc * 10 + (d - b'0') as u32))
}

/// "2024-06-15T14:30:22+0200", as written under `com.apple.quicktime.creationdate`.
fn find_apple_date(moov: &[u8]) -> Option<(chrono::NaiveDateTime, FixedOffset)> {
    let key = b"com.apple.quicktime.creationdate";
    moov.windows(key.len()).position(|w| w == key)?;
    (0..moov.len().saturating_sub(24)).find_map(|i| {
        let b = &moov[i..i + 24];
        if !(b[4] == b'-' && b[7] == b'-' && b[10] == b'T' && b[13] == b':' && b[16] == b':' && (b[19] == b'+' || b[19] == b'-')) {
            return None;
        }
        let date = NaiveDate::from_ymd_opt(digits(b, 0, 4)? as i32, digits(b, 5, 2)?, digits(b, 8, 2)?)?;
        let time = date.and_hms_opt(digits(b, 11, 2)?, digits(b, 14, 2)?, digits(b, 17, 2)?)?;
        let seconds = (digits(b, 20, 2)? * 3600 + digits(b, 22, 2)? * 60) as i32;
        let offset = FixedOffset::east_opt(if b[19] == b'-' { -seconds } else { seconds })?;
        Some((time, offset))
    })
}

/// A location string such as "+37.7749-122.4194+010.000/" (ISO 6709), which is how both
/// iPhones and Android phones store where a video was recorded.
fn find_iso6709(moov: &[u8]) -> Option<(f64, f64)> {
    fn number(b: &[u8], at: usize, whole: usize) -> Option<(f64, usize)> {
        if !matches!(b.get(at)?, b'+' | b'-') || b.get(at + 1 + whole) != Some(&b'.') {
            return None;
        }
        digits(b, at + 1, whole)?;
        let mut end = at + 2 + whole;
        while b.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
        if end == at + 2 + whole {
            return None;
        }
        Some((std::str::from_utf8(&b[at..end]).ok()?.parse().ok()?, end))
    }
    (0..moov.len()).find_map(|i| {
        let (lat, next) = number(moov, i, 2)?;
        let (lon, _) = number(moov, next, 3)?;
        (lat.abs() <= 90.0 && lon.abs() <= 180.0 && (lat, lon) != (0.0, 0.0)).then_some((lat, lon))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn location_strings() {
        assert_eq!(find_iso6709(b"\0\0junk+37.7749-122.4194+010.000/"), Some((37.7749, -122.4194)));
        assert_eq!(find_iso6709(b"xx-33.8688+151.2093/"), Some((-33.8688, 151.2093)));
        assert_eq!(find_iso6709(b"version 1.2+3.4 and +00.0000+000.0000/"), None);
    }

    #[test]
    fn apple_dates() {
        let (taken, offset) = find_apple_date(b"..com.apple.quicktime.creationdate....2024-06-15T14:30:22+0200..").unwrap();
        assert_eq!(taken.to_string(), "2024-06-15 14:30:22");
        assert_eq!(offset.local_minus_utc(), 7200);
        assert!(find_apple_date(b"2024-06-15T14:30:22+0200").is_none(), "needs the Apple key");
    }

    #[test]
    fn movie_header_time() {
        // mvhd, version 0, created 2024-01-01 00:00:00 UTC.
        let seconds = (1_704_067_200i64 + QUICKTIME_EPOCH) as u32;
        let mut moov = vec![0, 0, 0, 20, b'm', b'v', b'h', b'd', 0, 0, 0, 0];
        moov.extend_from_slice(&seconds.to_be_bytes());
        moov.extend_from_slice(&[0; 4]);
        assert_eq!(mvhd_creation(&moov).unwrap().timestamp(), 1_704_067_200);
        // An unset time is not a date.
        moov[12..16].fill(0);
        assert!(mvhd_creation(&moov).is_none());
    }
}
