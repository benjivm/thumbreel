//! Plex media bundle hash: decides where Plex looks for a part's index-sd.bif.
//!
//! size >= 64 KiB: sha1( decimal(size) + hex(sha1(first 64 KiB)) + hex(sha1(last 64 KiB)) )
//! size <  64 KiB: decimal(size) + hex(sha1(whole file))   (no outer hash)

use sha1::{Digest, Sha1};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub const CHUNK: u64 = 64 * 1024;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha1_hex(data: &[u8]) -> String {
    hex(&Sha1::digest(data))
}

pub fn bundle_hash<R: Read + Seek>(r: &mut R, size: u64) -> io::Result<String> {
    r.seek(SeekFrom::Start(0))?;
    if size < CHUNK {
        let mut buf = vec![0u8; size as usize];
        r.read_exact(&mut buf)?;
        return Ok(format!("{size}{}", sha1_hex(&buf)));
    }
    let mut buf = vec![0u8; CHUNK as usize];
    r.read_exact(&mut buf)?;
    let first = sha1_hex(&buf);
    r.seek(SeekFrom::Start(size - CHUNK))?;
    r.read_exact(&mut buf)?;
    let last = sha1_hex(&buf);
    Ok(sha1_hex(format!("{size}{first}{last}").as_bytes()))
}

pub fn bundle_hash_file(path: &Path, size: u64) -> io::Result<String> {
    bundle_hash(&mut File::open(path)?, size)
}

/// `<PlexData>/Media/localhost/<h[0]>/<h[1:]>.bundle/Contents/Indexes/index-sd.bif`
pub fn bif_path(plex_data: &Path, h: &str) -> PathBuf {
    plex_data
        .join("Media/localhost")
        .join(&h[..1])
        .join(format!("{}.bundle", &h[1..]))
        .join("Contents/Indexes/index-sd.bif")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    // Expected values come from bif-spike.sh's Python, which matched Plex's /tree hash on the real server.
    fn pattern(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i % 251) as u8).collect()
    }
    fn h(data: &[u8]) -> String {
        bundle_hash(&mut Cursor::new(data), data.len() as u64).unwrap()
    }

    #[test]
    fn small_file_rule() {
        assert_eq!(h(b"hello"), "5aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d");
        assert_eq!(h(b""), "0da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(
            h(&pattern(65535)),
            "65535fcdcbc0a3c69abbb021afa4a13ec39c4ad11cdb8"
        );
    }

    #[test]
    fn large_file_rule() {
        assert_eq!(
            h(&pattern(200_000)),
            "a30e80faa0bca7900b6b99f9818f663a05487a9c"
        );
    }

    #[test]
    fn exactly_64k_uses_large_rule() {
        assert_eq!(
            h(&pattern(65536)),
            "aff6a157e5ff3ee638798b72b13c1d906a99566c"
        );
    }

    #[test]
    fn short_read_is_an_error() {
        let data = pattern(100);
        assert!(bundle_hash(&mut Cursor::new(&data), 200).is_err());
        assert!(bundle_hash(&mut Cursor::new(&data), 70_000).is_err());
    }

    #[test]
    fn path_layout() {
        let p = bif_path(Path::new("/pd"), "a30e80faa0bca7900b6b99f9818f663a05487a9c");
        assert_eq!(
            p,
            Path::new("/pd/Media/localhost/a/30e80faa0bca7900b6b99f9818f663a05487a9c.bundle/Contents/Indexes/index-sd.bif")
        );
    }
}
