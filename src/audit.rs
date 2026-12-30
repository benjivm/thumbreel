//! `--audit`: read-only check of the previews that already exist (Plex's or ours).
//!
//! A preview with far fewer frames than the part's duration means the video stream ends early: Plex's generator
//! and ours both stop where the data stops, so a short BIF points at a truncated or damaged file. Reads only the
//! 2 × 64 KiB needed for the bundle hash and the BIF header; decodes nothing, writes nothing.

use crate::color::Paint;
use crate::pathmap::PathMap;
use crate::plex::{Part, Plex, Scanned};
use crate::{bif, hash, say, stop};
use anyhow::Result;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::ops::ControlFlow;
use std::path::Path;

/// Same rule as the decode fallback: under 80% of the expected coverage is short.
const SHORT: f64 = 0.8;

#[derive(Debug, PartialEq)]
pub enum Verdict {
    Ok,
    /// covered seconds, duration seconds, frame count
    Short(f64, f64, u32),
    NoBif,
    BadBif,
    /// io error kind
    Unreadable(String),
}

pub fn check(plex_data: &Path, part: &Part) -> Verdict {
    let src = Path::new(&part.file);
    let size = match std::fs::metadata(src) {
        Ok(m) => m.len(),
        Err(e) => return Verdict::Unreadable(e.kind().to_string()),
    };
    let h = match hash::bundle_hash_file(src, size) {
        Ok(h) => h,
        Err(e) => return Verdict::Unreadable(e.kind().to_string()),
    };
    let Ok(mut f) = File::open(hash::bif_path(plex_data, &h)) else {
        return Verdict::NoBif;
    };
    match last_timestamp(&mut f) {
        Some((count, last_ms)) => judge(count, last_ms, part.duration_ms),
        None => Verdict::BadBif,
    }
}

/// (image count, timestamp of the last image in ms), from the header and the last index entry.
fn last_timestamp<R: Read + Seek>(r: &mut R) -> Option<(u32, u64)> {
    let mut head = [0u8; bif::HEADER_LEN];
    r.read_exact(&mut head).ok()?;
    let (count, mult) = bif::header(&head).filter(|&(c, _)| c > 0)?;
    r.seek(SeekFrom::Start(bif::index_entry_at(count - 1)))
        .ok()?;
    let mut ts = [0u8; 4];
    r.read_exact(&mut ts).ok()?;
    Some((count, u32::from_le_bytes(ts) as u64 * mult as u64))
}

/// Short if the last frame sits before 80% of the duration (frames are a few seconds apart, so the last one is
/// always a little before the end).
fn judge(count: u32, last_ms: u64, duration_ms: Option<u64>) -> Verdict {
    let Some(dur) = duration_ms.filter(|&d| d >= 10_000) else {
        return Verdict::Ok;
    };
    let covered = last_ms as f64 / 1000.0;
    let dur = dur as f64 / 1000.0;
    if covered < dur * SHORT {
        Verdict::Short(covered, dur, count)
    } else {
        Verdict::Ok
    }
}

pub fn run(plex: &Plex, plex_data: &Path, sections: &[String], path_map: &PathMap) -> Result<i32> {
    let (mut checked, mut short, mut no_bif, mut bad, mut unreadable, mut unflagged) =
        (0, 0, 0, 0, 0, 0);
    // the listing can leave out file paths; the item's own record has them
    let needs_detail = |ps: &[Part]| ps.iter().any(|p| p.file.is_empty());
    plex.scan(sections, &needs_detail, &mut |s| {
        let Scanned::Part(mut p) = s else {
            return ControlFlow::Continue(());
        };
        if !p.has_sd {
            unflagged += 1;
            return ControlFlow::Continue(());
        }
        if p.file.is_empty() {
            unreadable += 1;
            return ControlFlow::Continue(());
        }
        checked += 1;
        p.file = path_map.apply(&p.file);
        match check(plex_data, &p) {
            Verdict::Ok => {}
            Verdict::Short(cov, dur, n) => {
                short += 1;
                say(format!(
                    "{}: {} preview covers {:.0} of {:.0} min ({n} frames, {:.0}%)",
                    p.describe(),
                    Paint::auto().yellow("SHORT"),
                    cov / 60.0,
                    dur / 60.0,
                    100.0 * cov / dur
                ));
            }
            Verdict::NoBif => {
                no_bif += 1;
                say(format!(
                    "{}: {}",
                    p.describe(),
                    Paint::auto().yellow("flagged but no index-sd.bif at the bundle path")
                ));
            }
            Verdict::BadBif => {
                bad += 1;
                say(format!(
                    "{}: {}",
                    p.describe(),
                    Paint::auto().red("index-sd.bif header unreadable")
                ));
            }
            Verdict::Unreadable(k) => {
                unreadable += 1;
                say(format!(
                    "{}: {} {k}",
                    p.describe(),
                    Paint::auto().yellow("source not readable:")
                ));
            }
        }
        ControlFlow::Continue(())
    })?;
    say(format!(
        "{} {checked} previews checked, {short} short, {no_bif} missing, {bad} unreadable BIF, \
         {unreadable} unreadable source, {unflagged} parts without a preview (not checked)",
        Paint::auto().bold("audit:")
    ));
    if stop::requested() {
        say(Paint::auto().yellow("stopped by signal; the audit is incomplete"));
        return Ok(130);
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn judges_coverage() {
        // last frame at 4028 s of a 92-minute part (a truncated file)
        assert!(matches!(
            judge(2015, 4_028_000, Some(5_532_820)),
            Verdict::Short(..)
        ));
        assert_eq!(judge(2767, 5_532_000, Some(5_532_820)), Verdict::Ok);
        // unknown or tiny duration: nothing to compare
        assert_eq!(judge(1, 0, None), Verdict::Ok);
        assert_eq!(judge(1, 0, Some(5_000)), Verdict::Ok);
    }

    fn bif_with(mult: u32, stamps: &[u32]) -> Vec<u8> {
        let mut d = vec![0u8; bif::HEADER_LEN];
        d[..8].copy_from_slice(&bif::MAGIC);
        d[12..16].copy_from_slice(&(stamps.len() as u32).to_le_bytes());
        d[16..20].copy_from_slice(&mult.to_le_bytes());
        for (i, t) in stamps.iter().enumerate() {
            d.extend(t.to_le_bytes());
            d.extend((1000 + i as u32).to_le_bytes());
        }
        d.extend(u32::MAX.to_le_bytes());
        d.extend(2000u32.to_le_bytes());
        d
    }

    /// Both layouts describe frames every 2 s: ours (0,1,2 × 2000 ms) and Plex's (0,2,4 × 1000 ms).
    #[test]
    fn reads_last_timestamp_in_both_layouts() {
        use std::io::Cursor;
        assert_eq!(
            last_timestamp(&mut Cursor::new(bif_with(2000, &[0, 1, 2]))),
            Some((3, 4000))
        );
        assert_eq!(
            last_timestamp(&mut Cursor::new(bif_with(1000, &[0, 2, 4]))),
            Some((3, 4000))
        );
        assert_eq!(
            last_timestamp(&mut Cursor::new(bif_with(0, &[0, 2, 4]))),
            Some((3, 4000))
        );
        assert_eq!(last_timestamp(&mut Cursor::new(bif_with(2000, &[]))), None);
    }
}
