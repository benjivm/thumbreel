//! Per-part pipeline: hash -> decode -> pack -> atomic no-clobber write. The announcer takes it from there.

use crate::{bif, ffmpeg::Ffmpeg, hash, plex::Part, stop};
use anyhow::{anyhow, Context};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::time::Instant;

pub struct Env {
    pub ff: Ffmpeg,
    pub plex_data: PathBuf,
    /// --regenerate: decode even if a BIF exists, and replace it once the new one is complete
    pub regenerate: bool,
    /// (uid, gid) that new dirs and BIFs are given to: set only when we run as root and Plex's data is owned by
    /// someone else
    pub owner: Option<(u32, u32)>,
}

/// A part whose BIF is in place and needs Plex to analyze it.
pub enum Outcome {
    Generated {
        frames: usize,
        mode: String,
        secs: f64,
        replaced: bool,
    },
    /// the BIF was already there
    Existing,
}

#[derive(Debug)]
pub enum JobError {
    /// stopped by a signal; the part is redone next run
    Interrupted,
    /// not worth remembering as a failure (e.g. the share isn't mounted right now)
    Transient(String),
    /// Plex stopped honouring our BIFs: stop everything
    PlexIgnoredBif,
    /// goes on the failed-parts list
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for JobError {
    fn from(e: anyhow::Error) -> Self {
        if e.is::<stop::Interrupted>() {
            JobError::Interrupted
        } else {
            JobError::Failed(e)
        }
    }
}

impl From<std::io::Error> for JobError {
    fn from(e: std::io::Error) -> Self {
        JobError::Failed(e.into())
    }
}

impl std::fmt::Display for JobError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            JobError::Interrupted => f.write_str("interrupted"),
            JobError::Transient(m) => f.write_str(m),
            JobError::PlexIgnoredBif => f.write_str("Plex did not set indexes=sd after analyze"),
            JobError::Failed(e) => write!(f, "{e:#}"),
        }
    }
}

/// Where a part's BIF goes, from the source file's bundle hash.
pub struct Located {
    /// the source's metadata before any work, to notice it changing underneath us
    pub before: fs::Metadata,
    pub hash: String,
    pub target: PathBuf,
}

pub fn locate(plex_data: &Path, part: &Part) -> Result<Located, JobError> {
    let src = Path::new(&part.file);
    let before = fs::metadata(src).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => JobError::Transient(
            "source not found at this path (share not mounted, or does it need --path-map?)".into(),
        ),
        k => JobError::Transient(format!("source not readable: {k}")),
    })?;
    let hash = hash::bundle_hash_file(src, before.len())
        .map_err(|e| JobError::Transient(format!("hashing: {}", e.kind())))?;
    let target = hash::bif_path(plex_data, &hash);
    Ok(Located {
        before,
        hash,
        target,
    })
}

/// A BIF already at the target must be one Plex can read; anything else we leave alone.
pub fn check_existing(l: &Located) -> Result<(), JobError> {
    let ok = fs::read(&l.target)
        .map(|d| bif::is_valid(&d))
        .unwrap_or(false);
    if ok {
        Ok(())
    } else {
        Err(JobError::Failed(anyhow!(
            "a BIF exists at the bundle path but looks invalid; not touching it (hash {})",
            l.hash
        )))
    }
}

struct RmFile(PathBuf);
impl Drop for RmFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// One frame per `interval_ms` of runtime, if Plex knows the duration.
pub fn expected_frames(part: &Part, interval_ms: u32) -> Option<u64> {
    part.duration_ms.map(|d| d.div_ceil(interval_ms as u64))
}

fn stamp(m: &fs::Metadata) -> (u64, i64, i64) {
    (m.len(), m.mtime(), m.mtime_nsec())
}

/// `frames` counts decoded frames as they arrive, for the progress line.
pub fn process(
    env: &Env,
    worker: usize,
    part: &Part,
    frames: &AtomicUsize,
    log: &dyn Fn(String),
) -> Result<Outcome, JobError> {
    let src = Path::new(&part.file);
    let located = locate(&env.plex_data, part)?;
    let Located {
        ref before,
        ref target,
        ..
    } = located;

    if target.exists() && !env.regenerate {
        check_existing(&located)?;
        log("BIF already present; asking Plex to analyze".into());
        return Ok(Outcome::Existing);
    }

    // decode
    let t0 = Instant::now();
    let ex = env.ff.extract(
        src,
        frames,
        expected_frames(part, env.ff.interval_ms),
        part.hdr,
        log,
    )?;
    let secs = t0.elapsed().as_secs_f64();
    let images = ex.images;

    // pack to a temp file beside the target
    let dir = target.parent().ok_or_else(|| anyhow!("bad target path"))?;
    match env.owner {
        None => fs::create_dir_all(dir).context("creating bundle Indexes dir")?,
        Some((uid, gid)) => {
            let chown = |p: &Path| std::os::unix::fs::chown(p, Some(uid), Some(gid));
            make_dirs(dir, &chown).context("creating bundle Indexes dir")?;
            let uid_of = |p: &Path| fs::metadata(p).ok().map(|m| m.uid());
            let healed = heal(&env.plex_data.join("Media/localhost"), dir, &uid_of, &chown)
                .context("giving root-owned bundle dirs back to Plex's user")?;
            if healed > 0 {
                log(format!(
                    "gave {healed} root-owned dir(s) on this bundle's path to {uid}:{gid}"
                ));
            }
        }
    }
    remove_stale_temps(dir);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let tmp = dir.join(format!(
        "index-sd.bif.{}-{worker}-{nonce:08x}.tmp",
        std::process::id()
    ));
    let tmp_guard = RmFile(tmp.clone());
    {
        let f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&tmp)
            .context("creating temp BIF")?;
        if let Some((uid, gid)) = env.owner {
            // before the link or rename, so the BIF is never visible as root's
            std::os::unix::fs::fchown(&f, Some(uid), Some(gid)).context("chown temp BIF")?;
        }
        let mut w = BufWriter::new(f);
        bif::pack(&mut w, &images, env.ff.interval_ms).context("writing BIF")?;
        w.flush()?;
        w.get_ref().sync_all().context("fsync BIF")?;
    }

    // the source must not have changed while we worked
    let after = fs::metadata(src)
        .map_err(|e| JobError::Transient(format!("source vanished: {}", e.kind())))?;
    if stamp(before) != stamp(&after) {
        return Err(JobError::Transient(
            "source file changed during the run; will retry next time".into(),
        ));
    }

    let replaced = if env.regenerate {
        // rename = atomic replace: Plex sees the old BIF or the new one, never a partial file
        let existed = target.exists();
        fs::rename(&tmp, target).context("replacing BIF")?;
        existed
    } else {
        // hard link = atomic and never replaces an existing file
        match fs::hard_link(&tmp, target) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                log("a BIF appeared while we worked (Plex?); keeping it".into());
            }
            Err(e) => {
                return Err(anyhow::Error::from(e)
                    .context("linking BIF into place")
                    .into())
            }
        }
        false
    };
    drop(tmp_guard);
    File::open(dir)
        .and_then(|d| d.sync_all())
        .context("fsync Indexes dir")?;

    Ok(Outcome::Generated {
        frames: images.len(),
        mode: ex.mode,
        secs,
        replaced,
    })
}

/// `create_dir_all` that calls `chown` on each directory it creates, top-down, so that a directory is never
/// visible with the wrong owner once its child exists. A directory another worker creates at the same moment is
/// left to that worker.
pub fn make_dirs(dir: &Path, chown: &dyn Fn(&Path) -> io::Result<()>) -> io::Result<()> {
    let mut missing = Vec::new();
    let mut d = dir;
    while !d.as_os_str().is_empty() && !d.exists() {
        missing.push(d);
        match d.parent() {
            Some(p) => d = p,
            None => break,
        }
    }
    for d in missing.into_iter().rev() {
        match fs::create_dir(d) {
            Ok(()) => chown(d)?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && d.is_dir() => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Directories strictly below `root` on the way down to `dir` (inclusive) that are owned by uid 0 get `chown`ed,
/// top-down. Only called when Plex's owner isn't root, so a root-owned dir there can only be from an earlier
/// thumbreel run as root. Returns how many were fixed.
pub fn heal(
    root: &Path,
    dir: &Path,
    uid_of: &dyn Fn(&Path) -> Option<u32>,
    chown: &dyn Fn(&Path) -> io::Result<()>,
) -> io::Result<usize> {
    let mut chain: Vec<&Path> = dir
        .ancestors()
        .take_while(|a| *a != root && a.starts_with(root))
        .collect();
    chain.reverse();
    let mut n = 0;
    for d in chain {
        if uid_of(d) == Some(0) {
            chown(d)?;
            n += 1;
        }
    }
    Ok(n)
}

/// Temp BIFs left by a killed run (we hold the run lock, and Plex never uses this name).
/// Our own pid's temps belong to live workers: two parts can share one file (multi-episode files), so another
/// worker may be writing into this same bundle right now.
fn remove_stale_temps(dir: &Path) {
    let ours = format!("index-sd.bif.{}-", std::process::id());
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("index-sd.bif.") && name.ends_with(".tmp") && !name.starts_with(&ours) {
            let _ = fs::remove_file(e.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_map_to_job_errors() {
        assert!(matches!(
            JobError::from(anyhow::Error::from(stop::Interrupted)),
            JobError::Interrupted
        ));
        let e = JobError::from(anyhow!("inner").context("outer"));
        assert!(matches!(e, JobError::Failed(_)));
        assert_eq!(e.to_string(), "outer: inner");
    }

    #[test]
    fn locate_and_check_existing() {
        let dir = std::env::temp_dir().join(format!("thumbreel-locate-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("movie.mkv");
        fs::write(&src, vec![7u8; 300_000]).unwrap();
        let mut part = crate::plex::parts_of(&serde_json::json!({
            "ratingKey": "1", "Media": [{"Part": [{"id": 5, "file": src.to_string_lossy()}]}]
        }))
        .remove(0);
        let data = dir.join("plex");

        let l = locate(&data, &part).unwrap();
        assert!(l.target.starts_with(&data) && !l.target.exists());
        fs::create_dir_all(l.target.parent().unwrap()).unwrap();
        fs::write(&l.target, b"not a bif").unwrap();
        assert!(matches!(check_existing(&l), Err(JobError::Failed(_))));
        let mut good = Vec::new();
        bif::pack(&mut good, &[vec![0xff, 0xd8, 0xff, 0xd9]], 2000).unwrap();
        fs::write(&l.target, good).unwrap();
        assert!(check_existing(&l).is_ok());

        part.file = dir.join("gone.mkv").to_string_lossy().into_owned();
        assert!(
            matches!(locate(&data, &part), Err(JobError::Transient(m)) if m.contains("not found"))
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    type Calls = std::rc::Rc<std::cell::RefCell<Vec<PathBuf>>>;

    /// A chown stand-in that records the paths it was called with.
    fn recorder() -> (Calls, impl Fn(&Path) -> io::Result<()>) {
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let c = calls.clone();
        (calls, move |p: &Path| {
            c.borrow_mut().push(p.to_path_buf());
            Ok(())
        })
    }

    #[test]
    fn make_dirs_chowns_only_what_it_creates_top_down() {
        let base = std::env::temp_dir().join(format!("thumbreel-mkdirs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let leaf = base.join("a/b/c");

        // full chain below base
        let (calls, chown) = recorder();
        make_dirs(&leaf, &chown).unwrap();
        assert!(leaf.is_dir());
        assert_eq!(
            *calls.borrow(),
            vec![base.join("a"), base.join("a/b"), base.join("a/b/c")]
        );

        // nothing new
        let (calls, chown) = recorder();
        make_dirs(&leaf, &chown).unwrap();
        assert!(calls.borrow().is_empty());

        // partial chain
        let (calls, chown) = recorder();
        make_dirs(&base.join("a/x/y"), &chown).unwrap();
        assert_eq!(*calls.borrow(), vec![base.join("a/x"), base.join("a/x/y")]);

        // a chown failure is an error
        let err = make_dirs(&base.join("z"), &|_| Err(io::Error::other("nope")));
        assert!(err.is_err());

        // a file in the way is an error, not "already exists"
        fs::write(base.join("f"), b"x").unwrap();
        assert!(make_dirs(&base.join("f/g"), &|_| Ok(())).is_err());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn heal_picks_only_root_owned_dirs_below_root() {
        let root = Path::new("/pd/Media/localhost");
        let dir = root.join("a/bcd.bundle/Contents/Indexes");
        let uid_of = |p: &Path| -> Option<u32> {
            match p.to_str().unwrap() {
                "/pd/Media/localhost/a" => Some(0),
                "/pd/Media/localhost/a/bcd.bundle" => Some(999),
                "/pd/Media/localhost/a/bcd.bundle/Contents" => Some(0),
                "/pd/Media/localhost/a/bcd.bundle/Contents/Indexes" => Some(0),
                _ => Some(0), // root and above must never be touched
            }
        };
        let (calls, chown) = recorder();
        assert_eq!(heal(root, &dir, &uid_of, &chown).unwrap(), 3);
        assert_eq!(
            *calls.borrow(),
            vec![
                root.join("a"),
                root.join("a/bcd.bundle/Contents"),
                root.join("a/bcd.bundle/Contents/Indexes"),
            ]
        );

        // all Plex's already: nothing to do; a dir outside root: nothing either
        let (calls, chown) = recorder();
        assert_eq!(heal(root, &dir, &|_| Some(999), &chown).unwrap(), 0);
        assert_eq!(
            heal(root, Path::new("/elsewhere/x"), &|_| Some(0), &chown).unwrap(),
            0
        );
        assert!(calls.borrow().is_empty());
    }

    #[test]
    fn expected_frames_follow_the_interval() {
        let mut part = crate::plex::parts_of(&serde_json::json!({
            "ratingKey": "1", "Media": [{"Part": [{"id": 5, "file": "f", "duration": 7_201_000}]}]
        }))
        .remove(0);
        assert_eq!(expected_frames(&part, 2000), Some(3601));
        assert_eq!(expected_frames(&part, 5000), Some(1441));
        part.duration_ms = None;
        assert_eq!(expected_frames(&part, 2000), None);
    }

    /// A second worker on the same file (multi-episode file, same bundle) must not delete the first worker's temp.
    #[test]
    fn stale_temp_cleanup_spares_this_runs_temps() {
        let dir = std::env::temp_dir().join(format!("thumbreel-stale-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let live = dir.join(format!(
            "index-sd.bif.{}-1-0000abcd.tmp",
            std::process::id()
        ));
        let stale = dir.join("index-sd.bif.1-2-0000abcd.tmp");
        let other = dir.join("index-sd.bif");
        for f in [&live, &stale, &other] {
            fs::write(f, b"x").unwrap();
        }
        remove_stale_temps(&dir);
        assert!(live.exists() && other.exists() && !stale.exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
