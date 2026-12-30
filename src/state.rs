//! What persists between runs, in the state dir: the run lock, `HALTED`, and the failed-parts list.

use crate::plex::Part;
use crate::say;
use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Held for the whole run: one thumbreel at a time per state dir.
pub fn lock(dir: &Path) -> Result<std::fs::File> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating state dir {} (or pass --state-dir)", dir.display()))?;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("lock"))
        .with_context(|| format!("opening the lock file in {}", dir.display()))?;
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        bail!("another thumbreel run is active");
    }
    Ok(f)
}

/// Written when Plex stops setting the preview flag; blocks runs until a person deletes it.
pub struct Halted(PathBuf);

impl Halted {
    pub fn new(state_dir: &Path) -> Self {
        Halted(state_dir.join("HALTED"))
    }

    pub fn check(&self) -> Result<()> {
        if self.0.exists() {
            bail!(
                "an earlier run stopped because Plex did not set the preview flag. Check one item by hand, \
                 then delete {} to resume",
                self.0.display()
            );
        }
        Ok(())
    }

    /// Ok(()) if the file was written.
    pub fn set(&self) -> std::io::Result<()> {
        std::fs::write(&self.0, "Plex did not set indexes=sd after analyze\n")
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

/// Parts that failed before, keyed by part id, with the file size at that time.
pub struct Failed {
    path: PathBuf,
    map: Mutex<HashMap<u64, u64>>,
}

impl Failed {
    pub fn load(path: PathBuf) -> Self {
        let map = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| {
                let (a, b) = l.split_once(' ')?;
                Some((a.parse().ok()?, b.parse().ok()?))
            })
            .collect();
        Failed {
            path,
            map: Mutex::new(map),
        }
    }

    pub fn contains(&self, p: &Part) -> bool {
        self.map.lock().unwrap().get(&p.part_id) == Some(&p.size)
    }

    pub fn add(&self, p: &Part) {
        let mut m = self.map.lock().unwrap();
        // re-read first, so ids removed from the file by hand during this run stay removed
        *m = Self::load(self.path.clone()).map.into_inner().unwrap();
        m.insert(p.part_id, p.size);
        let body: String = m.iter().map(|(k, v)| format!("{k} {v}\n")).collect();
        let tmp = self.path.with_extension("tmp");
        if std::fs::write(&tmp, body)
            .and_then(|_| std::fs::rename(&tmp, &self.path))
            .is_err()
        {
            say("warning: could not save the failed-parts list");
        }
    }
}
