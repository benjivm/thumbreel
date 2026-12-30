//! Minimal Plex API client: JSON over http or https, one kept-alive connection.

use crate::color::Paint;
use crate::say;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::net::{SocketAddr, ToSocketAddrs};
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub struct Plex {
    agent: ureq::Agent,
    /// `http[s]://HOST:PORT`
    base: String,
    token: String,
    plaintext_off_host: bool,
}

/// `$PLEX_TOKEN` if set, else `PlexOnlineToken` from Preferences.xml.
pub fn token(plex_data: &Path) -> Result<String> {
    match std::env::var("PLEX_TOKEN") {
        Ok(t) if !t.trim().is_empty() => Ok(t.trim().to_string()),
        _ => read_token(plex_data).context("no $PLEX_TOKEN set"),
    }
}

fn read_token(plex_data: &Path) -> Result<String> {
    let prefs = std::fs::read_to_string(plex_data.join("Preferences.xml"))
        .context("reading Preferences.xml")?;
    xml_attr(&prefs, "PlexOnlineToken")
        .ok_or_else(|| anyhow!("no PlexOnlineToken in Preferences.xml"))
}

/// An attribute of Preferences.xml's one element (Plex writes every setting that isn't at its default there).
pub fn xml_attr(xml: &str, key: &str) -> Option<String> {
    let pat = format!(" {key}=\"");
    let start = xml.find(&pat)? + pat.len();
    let len = xml[start..].find('"')?;
    Some(xml[start..start + len].to_string())
}

/// Server settings by id, values as strings, from `/:/prefs`.
pub fn prefs_of(v: &Value) -> HashMap<String, String> {
    v["MediaContainer"]["Setting"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| {
            let value = match &s["value"] {
                Value::Bool(b) => b.to_string(),
                v => as_string(v)?,
            };
            Some((s["id"].as_str()?.to_string(), value))
        })
        .collect()
}

/// One part (file) of a movie or episode.
#[derive(Clone, Debug)]
pub struct Part {
    pub rating_key: String,
    pub part_id: u64,
    pub file: String,
    pub size: u64,
    pub duration_ms: Option<u64>,
    pub codec: String,
    pub resolution: String,
    pub has_sd: bool,
    pub hdr: bool,
}

impl Part {
    /// How the output names a part: ids and media facts, never titles or paths.
    pub fn describe(&self) -> String {
        let gib = self.size as f64 / (1u64 << 30) as f64;
        let min = self
            .duration_ms
            .map(|d| format!("{:.0}min", d as f64 / 60000.0))
            .unwrap_or_else(|| "?min".into());
        format!(
            "rk={} part={} {} {} {gib:.1}GiB {min}{}",
            self.rating_key,
            self.part_id,
            self.codec,
            self.resolution,
            if self.hdr { " hdr" } else { "" }
        )
    }
}

/// What [`Plex::scan`] reports.
pub enum Scanned<'a> {
    /// one item's parts as the listing shows them, before any detail fetch
    Listed(&'a [Part]),
    /// a part, at most once per part id; from the item's own record when `needs_detail` asked for it
    Part(Part),
}

fn as_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}
fn as_u64(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

pub fn parts_of(meta: &Value) -> Vec<Part> {
    let rating_key = as_string(&meta["ratingKey"]).unwrap_or_default();
    let mut out = Vec::new();
    for media in meta["Media"].as_array().into_iter().flatten() {
        for part in media["Part"].as_array().into_iter().flatten() {
            let Some(part_id) = as_u64(&part["id"]) else {
                continue;
            };
            let hdr = part["Stream"].as_array().into_iter().flatten().any(|s| {
                as_u64(&s["streamType"]) == Some(1)
                    && matches!(s["colorTrc"].as_str(), Some("smpte2084" | "arib-std-b67"))
            });
            out.push(Part {
                rating_key: rating_key.clone(),
                part_id,
                file: part["file"].as_str().unwrap_or_default().to_string(),
                size: as_u64(&part["size"]).unwrap_or(0),
                duration_ms: as_u64(&part["duration"]).or_else(|| as_u64(&media["duration"])),
                codec: as_string(&media["videoCodec"]).unwrap_or_else(|| "?".into()),
                resolution: as_string(&media["videoResolution"]).unwrap_or_else(|| "?".into()),
                has_sd: part["indexes"]
                    .as_str()
                    .is_some_and(|s| s.split(',').any(|x| x == "sd")),
                hdr,
            });
        }
    }
    out
}

impl Plex {
    pub fn new(url: &str, token: String) -> Result<Self> {
        let base = base_url(url)?;
        let (scheme, host) = base.split_once("://").unwrap_or_default();
        let addrs: Vec<SocketAddr> = host
            .to_socket_addrs()
            .with_context(|| format!("resolving {host}"))?
            .collect();
        if addrs.is_empty() {
            bail!("{host}: no address");
        }
        // ring rather than aws-lc-rs, which needs cmake and a C toolchain for the target. rustls deprecates
        // ring's provider for lacking post-quantum key exchange, which a LAN Plex connection can do without.
        #[allow(deprecated)]
        let crypto = Arc::new(rustls::crypto::ring::default_provider());
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::Rustls)
            .unversioned_rustls_crypto_provider(crypto)
            .build();
        let agent = ureq::Agent::config_builder()
            .tls_config(tls)
            // the token goes straight to Plex, never through a proxy from the environment
            .proxy(None)
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(300)))
            .user_agent("thumbreel")
            .build()
            .new_agent();
        Ok(Plex {
            agent,
            plaintext_off_host: scheme == "http" && !addrs.iter().all(|a| a.ip().is_loopback()),
            base,
            token,
        })
    }

    /// The token would cross the network unencrypted: http to anything but this host.
    pub fn plaintext_off_host(&self) -> bool {
        self.plaintext_off_host
    }

    fn request(&self, method: &str, path: &str) -> Result<Vec<u8>> {
        let what = || format!("{method} {}", path.split('?').next().unwrap_or(path));
        let url = format!("{}{path}", self.base);
        let headers = [
            ("Accept", "application/json"),
            ("X-Plex-Token", self.token.as_str()),
            ("X-Plex-Client-Identifier", "thumbreel"),
            ("X-Plex-Product", "thumbreel"),
        ];
        let res = if method == "PUT" {
            let mut r = self.agent.put(&url);
            for (k, v) in headers {
                r = r.header(k, v);
            }
            r.send_empty()
        } else {
            let mut r = self.agent.get(&url);
            for (k, v) in headers {
                r = r.header(k, v);
            }
            r.call()
        };
        let resp = res.with_context(what)?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            bail!("{}: HTTP {status}", what());
        }
        resp.into_body()
            .with_config()
            .limit(1 << 30)
            .read_to_vec()
            .with_context(|| format!("{}: read", what()))
    }

    pub fn get(&self, path: &str) -> Result<Value> {
        let body = self.request("GET", path)?;
        serde_json::from_slice(&body)
            .with_context(|| format!("GET {}: bad JSON", path.split('?').next().unwrap_or(path)))
    }

    pub fn prefs(&self) -> Result<HashMap<String, String>> {
        Ok(prefs_of(&self.get("/:/prefs")?))
    }

    /// (section key, Plex metadata type to list: 1 = movie, 4 = episode)
    pub fn sections(&self) -> Result<Vec<(String, u8)>> {
        let v = self.get("/library/sections")?;
        Ok(v["MediaContainer"]["Directory"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|d| {
                let t = match d["type"].as_str()? {
                    "movie" => 1,
                    "show" => 4,
                    _ => return None,
                };
                Some((as_string(&d["key"])?, t))
            })
            .collect())
    }

    /// One page of a section listing: (items, total size).
    pub fn list(&self, section: &str, typ: u8, start: u64, size: u64) -> Result<(Vec<Value>, u64)> {
        let mut v = self.get(&format!(
            "/library/sections/{section}/all?type={typ}&X-Plex-Container-Start={start}&X-Plex-Container-Size={size}"
        ))?;
        let mc = v["MediaContainer"].take();
        let total = as_u64(&mc["totalSize"])
            .or_else(|| as_u64(&mc["size"]))
            .unwrap_or(0);
        let items = match mc.get("Metadata") {
            Some(Value::Array(a)) => a.clone(),
            _ => Vec::new(),
        };
        Ok((items, total))
    }

    /// Every part in `sections` (all movie and show sections if empty), a page at a time. The listing can
    /// leave things out (the preview flag, streams, file paths), so items `needs_detail` picks are re-read
    /// from their own record, and skipped with a warning if that fails. `visit` returns Break to stop early;
    /// a stop request (signal) ends the scan the same way.
    pub fn scan(
        &self,
        sections: &[String],
        needs_detail: &dyn Fn(&[Part]) -> bool,
        visit: &mut dyn FnMut(Scanned) -> ControlFlow<()>,
    ) -> Result<()> {
        let mut seen = HashSet::new();
        for (key, typ) in &self.sections()? {
            if !sections.is_empty() && !sections.contains(key) {
                continue;
            }
            let mut start = 0u64;
            loop {
                let (items, total) = self.list(key, *typ, start, 200)?;
                for it in &items {
                    // the caller sees the stop and reports it
                    if crate::stop::requested() {
                        return Ok(());
                    }
                    let mut ps = parts_of(it);
                    if visit(Scanned::Listed(&ps)).is_break() {
                        return Ok(());
                    }
                    if needs_detail(&ps) {
                        let rk = as_string(&it["ratingKey"]).unwrap_or_default();
                        match self.item(&rk) {
                            Ok(meta) => ps = parts_of(&meta),
                            Err(e) => {
                                say(format!(
                                    "rk={rk}: {} detail fetch failed: {e:#}",
                                    Paint::auto().yellow("skipping,")
                                ));
                                continue;
                            }
                        }
                    }
                    for p in ps {
                        if seen.insert(p.part_id) && visit(Scanned::Part(p)).is_break() {
                            return Ok(());
                        }
                    }
                }
                start += items.len() as u64;
                if items.is_empty() || start >= total {
                    break;
                }
            }
        }
        Ok(())
    }

    pub fn item(&self, rating_key: &str) -> Result<Value> {
        let mut v = self.get(&format!("/library/metadata/{rating_key}"))?;
        let m = v["MediaContainer"]["Metadata"][0].take();
        if m.is_null() {
            bail!("item {rating_key} not found");
        }
        Ok(m)
    }

    pub fn analyze(&self, rating_key: &str) -> Result<()> {
        self.request("PUT", &format!("/library/metadata/{rating_key}/analyze"))
            .map(drop)
    }
}

/// `http[s]://HOST[:PORT][/]` -> `http[s]://HOST:PORT` (default port 32400). No path, no credentials.
fn base_url(url: &str) -> Result<String> {
    let (scheme, rest) = url
        .split_once("://")
        .filter(|(s, _)| matches!(*s, "http" | "https"))
        .ok_or_else(|| anyhow!("--url must start with http:// or https://"))?;
    let rest = rest.trim_end_matches('/');
    if rest.is_empty() || rest.contains('/') || rest.contains('@') {
        bail!("--url must be {scheme}://HOST[:PORT]");
    }
    // a port is present if there's a ':' after any IPv6 brackets
    let has_port = rest
        .rsplit_once(']')
        .map_or(rest, |(_, tail)| tail)
        .contains(':');
    Ok(if has_port {
        format!("{scheme}://{rest}")
    } else {
        format!("{scheme}://{rest}:32400")
    })
}

/// A Plex stand-in for tests.
#[cfg(test)]
pub mod fake {
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// Serves on a local port until the test exits: `handler(method, path, query)` returns the 200 body, or
    /// None for a 404. Returns the server's URL.
    pub fn serve(
        handler: impl Fn(&str, &str, &str) -> Option<String> + Send + Sync + 'static,
    ) -> String {
        serve_counted(handler).0
    }

    /// [`serve`], also counting the connections opened to it. Connections are kept alive like Plex's.
    pub fn serve_counted(
        handler: impl Fn(&str, &str, &str) -> Option<String> + Send + Sync + 'static,
    ) -> (String, Arc<AtomicUsize>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let handler = Arc::new(handler);
        let count = Arc::new(AtomicUsize::new(0));
        let counter = count.clone();
        std::thread::spawn(move || {
            for mut c in l.incoming().flatten() {
                counter.fetch_add(1, Ordering::SeqCst);
                let handler = handler.clone();
                std::thread::spawn(move || {
                    // requests carry no body, so each one ends at its blank line
                    let mut buf = Vec::new();
                    let mut b = [0u8; 1024];
                    loop {
                        let end = loop {
                            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break i + 4;
                            }
                            match c.read(&mut b) {
                                Ok(0) | Err(_) => return,
                                Ok(n) => buf.extend_from_slice(&b[..n]),
                            }
                        };
                        let req: Vec<u8> = buf.drain(..end).collect();
                        let line = String::from_utf8_lossy(&req)
                            .lines()
                            .next()
                            .unwrap_or("")
                            .to_string();
                        let mut words = line.split(' ');
                        let method = words.next().unwrap_or("");
                        let target = words.next().unwrap_or("");
                        let (path, query) = target.split_once('?').unwrap_or((target, ""));
                        let resp = match handler(method, path, query) {
                            Some(b) => {
                                format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{b}", b.len())
                            }
                            None => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".into(),
                        };
                        if c.write_all(resp.as_bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (url, count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Plex on a local port: answers GET `path` (query ignored, except listings return nothing past start 0)
    /// with the JSON in `routes`, else 404. Returns its URL and the paths it was asked for.
    fn fake_plex(
        routes: Vec<(&'static str, &'static str)>,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = asked.clone();
        let url = fake::serve(move |_, path, query| {
            log.lock().unwrap().push(path.to_string());
            let later_page = query.contains("Start=") && !query.contains("Start=0&");
            routes.iter().find(|(p, _)| *p == path).map(|(_, b)| {
                if later_page {
                    r#"{"MediaContainer":{"totalSize":0}}"#.to_string()
                } else {
                    b.to_string()
                }
            })
        });
        (url, asked)
    }

    #[test]
    fn scan_fetches_details_dedupes_and_stops() {
        let (url, asked) = fake_plex(vec![
            (
                "/library/sections",
                r#"{"MediaContainer":{"Directory":[{"key":"1","type":"movie"},{"key":"2","type":"show"},
                    {"key":"3","type":"artist"}]}}"#,
            ),
            // 10 flagged in the listing; 11's listing omits the flag; 12's detail fetch fails
            (
                "/library/sections/1/all",
                r#"{"MediaContainer":{"totalSize":3,"Metadata":[
                    {"ratingKey":"10","Media":[{"Part":[{"id":100,"file":"/a","indexes":"sd"}]}]},
                    {"ratingKey":"11","Media":[{"Part":[{"id":101}]}]},
                    {"ratingKey":"12","Media":[{"Part":[{"id":102}]}]}]}}"#,
            ),
            // 11 again (an item in two sections), and 13
            (
                "/library/sections/2/all",
                r#"{"MediaContainer":{"totalSize":2,"Metadata":[
                    {"ratingKey":"13","Media":[{"Part":[{"id":103}]}]},
                    {"ratingKey":"11","Media":[{"Part":[{"id":101}]}]}]}}"#,
            ),
            (
                "/library/metadata/11",
                r#"{"MediaContainer":{"Metadata":[{"ratingKey":"11","Media":[{"Part":[{"id":101,"file":"/b","indexes":"sd"}]}]}]}}"#,
            ),
            (
                "/library/metadata/13",
                r#"{"MediaContainer":{"Metadata":[{"ratingKey":"13","Media":[{"Part":[{"id":103,"file":"/d"}]}]}]}}"#,
            ),
        ]);
        let plex = Plex::new(&url, "t".into()).unwrap();
        let needs_detail = |ps: &[Part]| ps.iter().any(|p| !p.has_sd);
        let collect = |sections: &[String], stop_after: usize| {
            let (mut listed, mut parts) = (0, Vec::new());
            plex.scan(sections, &needs_detail, &mut |s| {
                match s {
                    Scanned::Listed(ps) => listed += ps.len(),
                    Scanned::Part(p) => {
                        parts.push((p.part_id, p.file, p.has_sd));
                        if parts.len() >= stop_after {
                            return ControlFlow::Break(());
                        }
                    }
                }
                ControlFlow::Continue(())
            })
            .unwrap();
            (listed, parts)
        };

        let (listed, parts) = collect(&[], usize::MAX);
        assert_eq!(listed, 5);
        assert_eq!(
            parts,
            [
                (100, "/a".into(), true),
                (101, "/b".into(), true),
                (103, "/d".into(), false)
            ]
        );
        let details: Vec<_> = asked
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.starts_with("/library/metadata/"))
            .cloned()
            .collect();
        assert_eq!(
            details,
            [
                "/library/metadata/11",
                "/library/metadata/12",
                "/library/metadata/13",
                "/library/metadata/11"
            ]
        );
        assert!(!asked
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("sections/3/")));

        // one section only, and stopping at the first part
        let (listed, parts) = collect(&["2".into()], 1);
        assert_eq!((listed, parts), (1, vec![(103, "/d".into(), false)]));
    }

    #[test]
    fn prefs_from_api_and_xml() {
        let (url, _) = fake_plex(vec![(
            "/:/prefs",
            r#"{"MediaContainer":{"size":3,"Setting":[
                {"id":"GenerateBIFBehavior","value":"never","default":"scheduled","hidden":false},
                {"id":"GenerateBIFFrameInterval","value":5,"default":2,"hidden":true},
                {"id":"GenerateBIFKeyframesOnly","value":true,"default":true},
                {"value":"no id"}]}}"#,
        )]);
        let p = Plex::new(&url, "t".into()).unwrap().prefs().unwrap();
        assert_eq!(p.len(), 3);
        assert_eq!(p["GenerateBIFBehavior"], "never");
        assert_eq!(p["GenerateBIFFrameInterval"], "5");
        assert_eq!(p["GenerateBIFKeyframesOnly"], "true");

        let xml = r#"<?xml version="1.0"?>
<Preferences XGenerateBIFFrameInterval="9" GenerateBIFFrameInterval="3" PlexOnlineToken="abc"/>"#;
        assert_eq!(
            xml_attr(xml, "GenerateBIFFrameInterval").as_deref(),
            Some("3")
        );
        assert_eq!(xml_attr(xml, "PlexOnlineToken").as_deref(), Some("abc"));
        assert_eq!(xml_attr(xml, "GenerateBIFBehavior"), None);
    }

    #[test]
    fn part_extraction() {
        let m: Value = serde_json::from_str(
            r#"{"ratingKey":"42","Media":[{"videoCodec":"hevc","videoResolution":"4k","duration":7200000,
                "Part":[{"id":7,"file":"/x","size":123,"indexes":"sd",
                         "Stream":[{"streamType":1,"colorTrc":"smpte2084"}]},
                        {"id":8,"file":"/y","size":"456"}]}]}"#,
        )
        .unwrap();
        let p = parts_of(&m);
        assert_eq!(p.len(), 2);
        assert!(p[0].has_sd && p[0].hdr && p[0].rating_key == "42");
        assert!(
            !p[1].has_sd && !p[1].hdr && p[1].size == 456 && p[1].duration_ms == Some(7_200_000)
        );
    }

    #[test]
    fn urls() {
        assert_eq!(
            base_url("http://127.0.0.1:32400").unwrap(),
            "http://127.0.0.1:32400"
        );
        assert_eq!(
            base_url("http://plex.lan/").unwrap(),
            "http://plex.lan:32400"
        );
        assert_eq!(base_url("http://[::1]").unwrap(), "http://[::1]:32400");
        assert_eq!(base_url("http://[::1]:8080").unwrap(), "http://[::1]:8080");
        assert_eq!(
            base_url("https://1-2-3-4.abc.plex.direct:32400/").unwrap(),
            "https://1-2-3-4.abc.plex.direct:32400"
        );
        for bad in [
            "ftp://127.0.0.1:32400",
            "127.0.0.1:32400",
            "http://",
            "http://h/web",
            "http://u:p@h",
        ] {
            assert!(base_url(bad).is_err(), "{bad:?}");
        }
        // requests share one kept-alive connection, and errors name the request
        let (url, conns) = fake::serve_counted(|_, path, _| {
            (path == "/library/metadata/1")
                .then(|| r#"{"MediaContainer":{"Metadata":[{"ratingKey":"1"}]}}"#.to_string())
        });
        let plex = Plex::new(&url, "t".into()).unwrap();
        for _ in 0..3 {
            plex.item("1").unwrap();
        }
        plex.analyze("1").unwrap_err();
        assert_eq!(conns.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            format!("{:#}", plex.item("2").unwrap_err()),
            "GET /library/metadata/2: HTTP 404"
        );
        assert!(format!(
            "{:#}",
            Plex::new("http://127.0.0.1:1", "t".into())
                .unwrap()
                .sections()
                .unwrap_err()
        )
        .starts_with("GET /library/sections: "));
        let plaintext = |u: &str| Plex::new(u, "t".into()).unwrap().plaintext_off_host();
        assert!(!plaintext("http://localhost:32400/"));
        assert!(plaintext("http://10.0.0.5:32400"));
        assert!(!plaintext("https://10.0.0.5:32400"));
    }
}
