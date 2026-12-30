//! BIF container, as Plex writes index-sd.bif.
//!
//! header (64 B): magic, u32 LE version 0, u32 image count, u32 interval ms, zero padding
//! index: per image (u32 index, u32 absolute offset), then (0xFFFFFFFF, u32 end offset)
//! body: the JPEGs back to back

use std::io::{self, Write};

pub const MAGIC: [u8; 8] = [0x89, 0x42, 0x49, 0x46, 0x0D, 0x0A, 0x1A, 0x0A];
pub const HEADER_LEN: usize = 64;

/// Writes a BIF and returns its total length.
pub fn pack<W: Write>(w: &mut W, images: &[Vec<u8>], interval_ms: u32) -> io::Result<u64> {
    let invalid = |m: &str| io::Error::new(io::ErrorKind::InvalidInput, m.to_string());
    if images.is_empty() {
        return Err(invalid("no images"));
    }
    let count = u32::try_from(images.len()).map_err(|_| invalid("too many images"))?;
    let body: u64 = images.iter().map(|i| i.len() as u64).sum();
    let total = HEADER_LEN as u64 + 8 * (count as u64 + 1) + body;
    if total > u32::MAX as u64 {
        return Err(invalid("BIF larger than 4 GiB"));
    }

    let mut head = Vec::with_capacity(HEADER_LEN + 8 * (images.len() + 1));
    head.extend_from_slice(&MAGIC);
    head.extend_from_slice(&0u32.to_le_bytes());
    head.extend_from_slice(&count.to_le_bytes());
    head.extend_from_slice(&interval_ms.to_le_bytes());
    head.resize(HEADER_LEN, 0);
    let mut off = (HEADER_LEN + 8 * (images.len() + 1)) as u32;
    for (i, img) in images.iter().enumerate() {
        head.extend_from_slice(&(i as u32).to_le_bytes());
        head.extend_from_slice(&off.to_le_bytes());
        off += img.len() as u32;
    }
    head.extend_from_slice(&u32::MAX.to_le_bytes());
    head.extend_from_slice(&off.to_le_bytes());
    w.write_all(&head)?;
    for img in images {
        w.write_all(img)?;
    }
    Ok(total)
}

fn u32_at(d: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(d.get(at..at + 4)?.try_into().ok()?))
}

/// Image count and timestamp multiplier (ms) from the 64-byte header. A multiplier of 0 means the BIF default,
/// 1000 ms. Index entries are timestamps in multiplier units: ours are 0,1,2… × 2000 ms, Plex's 0,2,4… × 1000 ms.
pub fn header(d: &[u8]) -> Option<(u32, u32)> {
    if d.get(..8)? != MAGIC {
        return None;
    }
    let mult = u32_at(d, 16)?;
    Some((u32_at(d, 12)?, if mult == 0 { 1000 } else { mult }))
}

/// Byte offset of image `i`'s index entry (u32 timestamp, u32 offset).
pub fn index_entry_at(i: u32) -> u64 {
    HEADER_LEN as u64 + 8 * i as u64
}

/// Structural check of an existing BIF: magic, non-zero count, increasing offsets, end offset == length.
pub fn is_valid(d: &[u8]) -> bool {
    if d.len() < HEADER_LEN || d[..8] != MAGIC {
        return false;
    }
    let Some(count) = u32_at(d, 12).filter(|&c| c > 0) else {
        return false;
    };
    let index_end = HEADER_LEN + 8 * (count as usize + 1);
    let mut prev = index_end as u32;
    for i in 0..=count as usize {
        let at = HEADER_LEN + 8 * i;
        let (Some(idx), Some(off)) = (u32_at(d, at), u32_at(d, at + 4)) else {
            return false;
        };
        let want_idx = if i == count as usize {
            u32::MAX
        } else {
            i as u32
        };
        if idx != want_idx || off < prev {
            return false;
        }
        prev = off;
    }
    prev as usize == d.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packed(images: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        let n = pack(&mut out, images, 2000).unwrap();
        assert_eq!(n as usize, out.len());
        out
    }

    #[test]
    fn exact_layout() {
        let out = packed(&[vec![0xAA, 0xBB, 0xCC], vec![0xDD, 0xEE]]);
        let mut want = MAGIC.to_vec();
        want.extend([0, 0, 0, 0]); // version
        want.extend([2, 0, 0, 0]); // count
        want.extend(2000u32.to_le_bytes()); // interval
        want.resize(64, 0);
        // index: data starts at 64 + 3*8 = 88
        want.extend([0, 0, 0, 0, 88, 0, 0, 0]);
        want.extend([1, 0, 0, 0, 91, 0, 0, 0]);
        want.extend([0xFF, 0xFF, 0xFF, 0xFF, 93, 0, 0, 0]);
        want.extend([0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
        assert_eq!(out, want);
    }

    #[test]
    fn offsets_point_at_images() {
        let imgs: Vec<Vec<u8>> = (0..50u8).map(|i| vec![i; 100 + i as usize * 7]).collect();
        let out = packed(&imgs);
        for (i, img) in imgs.iter().enumerate() {
            let at = HEADER_LEN + 8 * i;
            assert_eq!(u32_at(&out, at), Some(i as u32));
            let start = u32_at(&out, at + 4).unwrap() as usize;
            let end = u32_at(&out, at + 12).unwrap() as usize;
            assert_eq!(&out[start..end], &img[..]);
        }
        assert!(is_valid(&out));
    }

    #[test]
    fn rejects_empty() {
        assert!(pack(&mut Vec::new(), &[], 2000).is_err());
    }

    #[test]
    fn validation() {
        let good = packed(&[vec![1; 10], vec![2; 20]]);
        assert!(is_valid(&good));
        assert!(!is_valid(&good[..good.len() - 1])); // truncated
        let mut bad = good.clone();
        bad[0] = 0;
        assert!(!is_valid(&bad)); // magic
        let mut bad = good.clone();
        bad[12] = 0;
        assert!(!is_valid(&bad)); // zero count
        assert!(!is_valid(&[]));
    }
}
