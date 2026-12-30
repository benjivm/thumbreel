//! `--path-map FROM=TO`: rewrite Plex's file paths to where this host sees the same files.
//! Applies to local reads only (hashing, decoding, the source-changed check). The bundle hash is content-based.

use anyhow::{bail, Result};

#[derive(Default, Debug)]
pub struct PathMap(Vec<(String, String)>);

impl PathMap {
    pub fn add(&mut self, spec: &str) -> Result<()> {
        let Some((from, to)) = spec.split_once('=') else {
            bail!("--path-map wants FROM=TO, got {spec:?}")
        };
        let (from, to) = (from.trim_end_matches('/'), to.trim_end_matches('/'));
        if !from.starts_with('/') || !to.starts_with('/') {
            bail!("--path-map: both sides must be absolute paths, got {spec:?}");
        }
        self.0.push((from.to_string(), to.to_string()));
        Ok(())
    }

    /// Longest matching prefix wins; matches whole path components only.
    pub fn apply(&self, path: &str) -> String {
        self.0
            .iter()
            .filter(|(from, _)| {
                path.strip_prefix(from.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            })
            .max_by_key(|(from, _)| from.len())
            .map(|(from, to)| format!("{to}{}", &path[from.len()..]))
            .unwrap_or_else(|| path.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn longest_prefix_on_component_boundaries() {
        let mut m = PathMap::default();
        m.add("/data=/mnt/nas").unwrap();
        m.add("/data/tv/=/mnt/tv").unwrap();
        assert_eq!(m.apply("/data/movies/a.mkv"), "/mnt/nas/movies/a.mkv");
        assert_eq!(m.apply("/data/tv/s01/e1.mkv"), "/mnt/tv/s01/e1.mkv");
        assert_eq!(m.apply("/database/x.mkv"), "/database/x.mkv");
        assert_eq!(m.apply("/other/x.mkv"), "/other/x.mkv");
        assert_eq!(PathMap::default().apply("/data/x"), "/data/x");
    }

    #[test]
    fn rejects_bad_specs() {
        let mut m = PathMap::default();
        for bad in ["/a", "a=/b", "/a=b", ""] {
            assert!(m.add(bad).is_err(), "{bad:?}");
        }
    }
}
