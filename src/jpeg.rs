//! Split a stream of concatenated baseline JPEGs (ffmpeg's `image2pipe`) into frames.
//!
//! Walks the segments rather than searching for `FFD9`: a COM segment may legally contain those bytes.
//! Inside entropy-coded data, `FF00` is a stuffed byte and `FFD0`-`FFD7` are restart markers; any other
//! marker ends the scan (`EOI` ends the frame, anything else is another segment, as in progressive JPEGs).

use std::io::{self, BufReader, ErrorKind, Read};

const SOI: u8 = 0xD8;
const EOI: u8 = 0xD9;
const SOS: u8 = 0xDA;

struct Bytes<R: Read> {
    r: BufReader<R>,
}

impl<R: Read> Bytes<R> {
    /// The next byte, or None at a clean EOF.
    fn next(&mut self) -> io::Result<Option<u8>> {
        let mut b = [0u8; 1];
        loop {
            return match self.r.read(&mut b) {
                Ok(0) => Ok(None),
                Ok(_) => Ok(Some(b[0])),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => Err(e),
            };
        }
    }

    /// The next byte, where EOF means a truncated frame.
    fn must(&mut self) -> io::Result<u8> {
        self.next()?
            .ok_or_else(|| io::Error::new(ErrorKind::UnexpectedEof, "truncated JPEG"))
    }
}

fn bad(what: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, what.to_string())
}

/// Every frame in `r`, in order. `on_frame` is called with the running count as each frame completes.
pub fn split(r: impl Read, on_frame: &dyn Fn(usize)) -> io::Result<Vec<Vec<u8>>> {
    let mut b = Bytes {
        r: BufReader::with_capacity(64 << 10, r),
    };
    let mut frames = Vec::new();
    while let Some(first) = b.next()? {
        let mut f = vec![first];
        if first != 0xFF || b.must()? != SOI {
            return Err(bad("expected a JPEG start (FFD8)"));
        }
        f.push(SOI);
        frame(&mut b, &mut f)?;
        frames.push(f);
        on_frame(frames.len());
    }
    Ok(frames)
}

/// The rest of one frame after its SOI, up to and including EOI.
fn frame<R: Read>(b: &mut Bytes<R>, f: &mut Vec<u8>) -> io::Result<()> {
    if b.must()? != 0xFF {
        return Err(bad("expected a JPEG marker"));
    }
    let mut marker = b.must()?;
    loop {
        // fill bytes before a marker (kept, so frames are byte-for-byte what ffmpeg wrote)
        while marker == 0xFF {
            f.push(0xFF);
            marker = b.must()?;
        }
        f.extend([0xFF, marker]);
        match marker {
            EOI => return Ok(()),
            // standalone markers: no length
            0x01 | 0xD0..=0xD7 => {}
            0x00 | SOI => return Err(bad("unexpected JPEG marker")),
            _ => {
                let (hi, lo) = (b.must()?, b.must()?);
                f.extend([hi, lo]);
                let len = u16::from_be_bytes([hi, lo]) as usize;
                if len < 2 {
                    return Err(bad("JPEG segment length < 2"));
                }
                for _ in 0..len - 2 {
                    f.push(b.must()?);
                }
            }
        }
        // after SOS, entropy-coded data runs until a real marker; elsewhere a marker follows directly
        if marker == SOS {
            marker = scan(b, f)?;
        } else {
            if b.must()? != 0xFF {
                return Err(bad("expected a JPEG marker"));
            }
            marker = b.must()?;
        }
    }
}

/// Copy entropy-coded data into `f`; returns the marker that ends it (its `FF` and the marker byte are
/// consumed, not copied).
fn scan<R: Read>(b: &mut Bytes<R>, f: &mut Vec<u8>) -> io::Result<u8> {
    loop {
        let x = b.must()?;
        if x != 0xFF {
            f.push(x);
            continue;
        }
        let mut y = b.must()?;
        while y == 0xFF {
            f.push(0xFF);
            y = b.must()?;
        }
        match y {
            0x00 | 0xD0..=0xD7 => f.extend([0xFF, y]),
            m => return Ok(m),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// SOI, a COM segment, SOS with `data` as the scan, EOI.
    fn jpeg(com: &[u8], data: &[u8]) -> Vec<u8> {
        let mut v = vec![0xFF, SOI, 0xFF, 0xFE];
        v.extend(((com.len() + 2) as u16).to_be_bytes());
        v.extend(com);
        v.extend([0xFF, 0xDB, 0x00, 0x04, 1, 2]); // DQT-shaped
        v.extend([0xFF, SOS, 0x00, 0x03, 7]);
        v.extend(data);
        v.extend([0xFF, EOI]);
        v
    }

    fn split_all(d: &[u8]) -> io::Result<Vec<Vec<u8>>> {
        split(d, &|_| {})
    }

    #[test]
    fn concatenated_frames() {
        let frames = [
            jpeg(b"a", b"xyz"),
            jpeg(b"", b"1"),
            jpeg(b"long comment", b""),
        ];
        let n = Cell::new(0);
        let got = split(&frames.concat()[..], &|i| n.set(i)).unwrap();
        assert_eq!(got, frames);
        assert_eq!(n.get(), 3);
    }

    #[test]
    fn stuffed_bytes_and_restart_markers_stay_in_the_scan() {
        let mut data = vec![1, 0xFF, 0x00, 2];
        for rst in 0xD0..=0xD7 {
            data.extend([0xFF, rst, 3]);
        }
        data.extend([0xFF, 0xFF, 0x00]); // fill byte, then a stuffed FF
        let frames = [jpeg(b"", &data), jpeg(b"", b"z")];
        assert_eq!(split_all(&frames.concat()).unwrap(), frames);
    }

    #[test]
    fn eoi_bytes_in_a_comment_are_not_the_end() {
        let frames = [jpeg(&[0xFF, EOI, 0xFF, SOI], b"q"), jpeg(b"", b"r")];
        assert_eq!(split_all(&frames.concat()).unwrap(), frames);
    }

    /// Progressive JPEGs: a DHT and a second SOS after the first scan.
    #[test]
    fn segments_after_a_scan() {
        let mut f = jpeg(b"", b"ab");
        let eoi = f.split_off(f.len() - 2);
        f.extend([0xFF, 0xC4, 0x00, 0x03, 9, 0xFF, SOS, 0x00, 0x02, 5, 6]);
        f.extend(eoi);
        assert_eq!(split_all(&f).unwrap(), [f]);
    }

    #[test]
    fn truncated_last_frame_is_an_error() {
        let mut d = jpeg(b"", b"abc");
        let whole = d.clone();
        d.extend(&whole[..whole.len() - 3]);
        let e = split_all(&d).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::UnexpectedEof);
        let e = split_all(&[0xFF]).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::UnexpectedEof);
    }

    #[test]
    fn garbage_is_an_error() {
        assert_eq!(
            split_all(b"not a jpeg").unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }

    #[test]
    fn empty_input() {
        assert!(split_all(&[]).unwrap().is_empty());
    }
}
