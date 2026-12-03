// One record per line, fields separated by ';', each field key=value in order name,ip,guid,port.
// Unknown or repeated keys void the record. Values are stripped of '=', ';' and control chars on
// both read and write, so a peer name learned from mDNS cannot forge fields or terminal escapes.
// This file is user-editable text, never a secret store; pairing passwords are never written here.

use std::{
    env,
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
};

const RECORD_CAP: usize = 10;
const LOAD_CAP: usize = 10;

/// Keep one record's value from ending the record, repeating a key, or printing escape sequences.
fn clean(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '=' | ';'))
        .take(64)
        .collect()
}

/// Create with 0600 from the first byte: a temp file at umask mode is readable while it exists.
fn write_private(path: &Path, txt: &str) -> anyhow::Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(path)?;
    file.write_all(txt.as_bytes())?;
    file.flush()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Refuse to publish a file we could not lock down, rather than rename it anyway.
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// A store anyone but us can write is an instruction from a stranger: auto-reconnect must not obey it.
#[cfg(unix)]
fn trustworthy(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    extern "C" {
        fn geteuid() -> u32;
    }
    match path.metadata() {
        // No libc crate: geteuid comes from the runtime we already link against.
        Ok(md) => (md.mode() & 0o077) == 0 && (md.uid() == unsafe { geteuid() } || md.uid() == 0),
        Err(_) => true,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Peer {
    pub name: String,
    pub ip: String,
    pub guid: Option<String>,
    pub port: Option<u16>,
}

#[derive(Clone)]
/// Saved peers plus the read error that kept them from loading, if any.
pub struct PeerStore {
    path: Option<PathBuf>,
    peers: Vec<Peer>,
    error: Option<String>,
}

// Path is discovered from the environment, so Default would only ever mean "empty and unlocatable".
impl PeerStore {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        match default_path() {
            Some(path) => Self::at(path),
            // No home and no override: callers see path() == None and report the gap.
            None => Self {
                path: None,
                peers: Vec::new(),
                error: None,
            },
        }
    }

    // Empty store bound to `path`; loading is a separate step.
    pub fn at(path: PathBuf) -> Self {
        Self {
            path: Some(path),
            peers: Vec::new(),
            error: None,
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn peers(&self) -> &[Peer] {
        &self.peers
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn load(&mut self) {
        self.error = None;
        self.peers.clear();
        let Some(p) = self.path.clone() else { return };
        let Ok(txt) = std::fs::read_to_string(&p) else {
            return;
        };
        #[cfg(unix)]
        if !trustworthy(&p) {
            self.error = Some(format!(
                "ignoring {}: another user can write it",
                p.display()
            ));
            return;
        }
        for line in txt.lines().filter(|l| !l.is_empty()) {
            let mut name = String::new();
            let mut ip = String::new();
            let mut guid = None;
            let mut port = None;
            let mut seen = 0;
            let mut bad = false;
            for kv in line.split(';') {
                let Some((k, v)) = kv.split_once('=') else {
                    bad = true;
                    break;
                };
                let v = clean(v);
                match k {
                    // A repeated key would let one record overwrite its own trusted fields.
                    "name" if seen & 1 == 0 => name = v,
                    "ip" if seen & 2 == 0 => ip = v,
                    "guid" if seen & 4 == 0 => guid = Some(v),
                    "port" if seen & 8 == 0 => port = v.parse().ok(),
                    _ => bad = true,
                }
                seen |= match k {
                    "name" => 1,
                    "ip" => 2,
                    "guid" => 4,
                    "port" => 8,
                    _ => 0,
                };
            }
            // An address we cannot parse is never usable, and a hostile one must not be echoed raw.
            if bad || name.is_empty() || ip.parse::<std::net::IpAddr>().is_err() || port == Some(0)
            {
                self.error = Some(format!("ignoring unreadable record: {}", clean(line)));
                continue;
            }
            self.peers.push(Peer {
                name,
                ip,
                guid: guid.filter(|g| !g.is_empty()),
                port,
            });
            if self.peers.len() == LOAD_CAP {
                break;
            }
        }
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let Some(p) = self.path.as_ref() else {
            return Ok(());
        };
        std::fs::create_dir_all(p.parent().unwrap_or(Path::new(".")))?;
        let tmp = {
            let mut s = p.as_os_str().to_os_string();
            s.push(".tmp");
            PathBuf::from(s)
        };
        let mut txt = String::new();
        for pr in &self.peers {
            txt.push_str(&format!("name={};ip={}", clean(&pr.name), clean(&pr.ip)));
            if let Some(ref g) = pr.guid {
                txt.push_str(&format!(";guid={}", clean(g)));
            }
            if let Some(port) = pr.port {
                txt.push_str(&format!(";port={}", port));
            }
            txt.push('\n');
        }
        write_private(&tmp, &txt)?;
        std::fs::rename(&tmp, p)?;
        Ok(())
    }

    pub fn find(&self, query: &str) -> Option<&Peer> {
        let q = query.to_lowercase();
        self.peers
            .iter()
            .find(|p| p.ip.to_lowercase() == q)
            .or_else(|| self.peers.iter().find(|p| p.name.to_lowercase() == q))
            .or_else(|| {
                self.peers
                    .iter()
                    .find(|p| p.name.to_lowercase().contains(&q))
            })
    }

    /// Merge, not replace: a re-pair often knows less than what we already stored.
    pub fn remember(&mut self, p: Peer) -> anyhow::Result<()> {
        let ip = p.ip.clone();
        let guid = p.guid.clone();
        let same = |e: &Peer| -> bool {
            matches!((&guid, &e.guid), (Some(g1), Some(g2)) if g1 == g2) || e.ip == ip
        };
        let old = self.peers.iter().find(|e| same(e)).cloned();
        let merged = match old {
            Some(old) => Peer {
                guid: p.guid.or(old.guid),
                port: p.port.or(old.port),
                name: if p.name == ip { old.name } else { p.name },
                ip: ip.clone(),
            },
            None => p,
        };
        self.peers.retain(|e| !same(e));
        self.peers.insert(0, merged);
        self.peers.truncate(RECORD_CAP);
        self.save()
    }
}

// $EASYADB_PEERS wins outright so a test or alternate profile can redirect the file.
fn default_path() -> Option<PathBuf> {
    if let Ok(path) = env::var("EASYADB_PEERS") {
        return Some(PathBuf::from(path));
    }
    let config = match env::var("XDG_CONFIG_HOME") {
        Ok(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => env::var("HOME")
            .ok()
            .filter(|home| !home.is_empty())
            .map(|home| PathBuf::from(home).join(".config"))?,
    };
    Some(config.join("easyadb").join("peers.json"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[track_caller]
    fn assert_ok(result: anyhow::Result<()>) {
        assert!(result.is_ok(), "{result:?}");
    }
    use tempfile::NamedTempFile;

    #[test]
    fn save_load_roundtrip_keeps_order_and_fields() {
        let f = NamedTempFile::new().unwrap();
        let mut s = PeerStore::at(f.path().to_path_buf());
        s.peers = vec![
            Peer {
                name: "a".into(),
                ip: "1.1.1.1".into(),
                guid: Some("g1".into()),
                port: Some(5555),
            },
            Peer {
                name: "b".into(),
                ip: "2.2.2.2".into(),
                guid: None,
                port: None,
            },
        ];
        s.save().unwrap();
        s.load();
        assert_eq!(s.peers[0].name, "a");
        assert_eq!(s.peers[1].ip, "2.2.2.2");
        assert_eq!(s.peers[0].port, Some(5555));
    }

    #[test]
    fn remember_updates_in_place_and_caps_at_10() {
        let f = NamedTempFile::new().unwrap();
        let mut s = PeerStore::at(f.path().to_path_buf());
        assert_ok(s.remember(Peer {
            name: "x".into(),
            ip: "10.0.0.1".into(),
            guid: Some("g".into()),
            port: None,
        }));
        assert_ok(s.remember(Peer {
            name: "y".into(),
            ip: "10.0.0.2".into(),
            guid: Some("h".into()),
            port: None,
        }));
        assert_ok(s.remember(Peer {
            name: "x2".into(),
            ip: "10.0.0.9".into(),
            guid: Some("g".into()),
            port: None,
        }));
        assert_eq!(s.peers[0].name, "x2");
        for i in 0..12 {
            assert_ok(s.remember(Peer {
                name: format!("p{i}"),
                ip: format!("1.2.3.{i}"),
                guid: Some(format!("u{i}")),
                port: None,
            }));
        }
        assert_eq!(s.peers.len(), 10);
    }

    #[test]
    fn find_match_and_garbage_and_mkdir() {
        let f = NamedTempFile::new().unwrap();
        std::fs::write(f.path(), "not kv\nname=\n").unwrap();
        let mut s = PeerStore::at(f.path().to_path_buf());
        s.load();
        assert!(s.peers.is_empty());
        assert!(s.error().is_some());
        s.peers = vec![Peer {
            name: "Phone".into(),
            ip: "10.0.0.5".into(),
            guid: None,
            port: None,
        }];
        assert_eq!(s.find("10.0.0.5").unwrap().name, "Phone");
        assert_eq!(s.find("phone").unwrap().ip, "10.0.0.5");
        assert_eq!(s.find("hon").unwrap().name, "Phone");
        assert!(s.find("phonex").is_none());
        let subdir = f
            .path()
            .parent()
            .unwrap()
            .join("nested/deep")
            .join("peers.json");
        let mut s2 = PeerStore::at(subdir);
        s2.peers = vec![Peer {
            name: "z".into(),
            ip: "9.9.9.9".into(),
            guid: None,
            port: None,
        }];
        s2.save().unwrap();
        assert!(s2.path().unwrap().exists());
    }

    #[test]
    fn a_semicolon_in_a_peer_name_cannot_forge_fields() {
        let f = NamedTempFile::new().unwrap();
        let mut s = PeerStore::at(f.path().to_path_buf());
        assert_ok(s.remember(Peer {
            name: "Pixel;port=5555;guid=evil".into(),
            ip: "10.0.0.1".into(),
            guid: Some("real".into()),
            port: Some(4000),
        }));
        let mut r = PeerStore::at(f.path().to_path_buf());
        r.load();
        assert_eq!(r.peers.len(), 1);
        assert_eq!(r.peers[0].name, "Pixelport5555guidevil");
        assert_eq!(r.peers[0].guid.as_deref(), Some("real"));
        assert_eq!(r.peers[0].port, Some(4000));
    }

    #[test]
    fn hostile_records_are_dropped_not_echoed() {
        let f = NamedTempFile::new().unwrap();
        std::fs::write(
            f.path(),
            "name=ok;ip=\u{1b}[31mPWN\u{1b}[0m\nname=ok2;ip=not-an-ip\nname=;ip=10.0.0.9\nname=dup;ip=10.0.0.8;ip=10.0.0.7\nname=zero;ip=10.0.0.6;port=0\n",
        )
        .unwrap();
        std::fs::set_permissions(f.path(), std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut s = PeerStore::at(f.path().to_path_buf());
        s.load();
        assert!(
            s.peers().is_empty(),
            "escapes, bad ips and ports must not load"
        );
        assert!(s.error().is_some());
    }

    #[test]
    fn remember_keeps_fields_the_new_record_does_not_know() {
        let f = NamedTempFile::new().unwrap();
        let mut s = PeerStore::at(f.path().to_path_buf());
        assert_ok(s.remember(Peer {
            name: "Pixel 9".into(),
            ip: "10.0.0.1".into(),
            guid: Some("g".into()),
            port: Some(4321),
        }));
        assert_ok(s.remember(Peer {
            name: "10.0.0.1".into(),
            ip: "10.0.0.1".into(),
            guid: None,
            port: None,
        }));
        assert_eq!(s.peers[0].name, "Pixel 9");
        assert_eq!(s.peers[0].guid.as_deref(), Some("g"));
        assert_eq!(s.peers[0].port, Some(4321));
    }

    #[cfg(unix)]
    #[test]
    fn a_store_another_user_can_write_is_refused() {
        let f = NamedTempFile::new().unwrap();
        std::fs::write(f.path(), "name=evil;ip=10.9.9.9\n").unwrap();
        std::fs::set_permissions(f.path(), std::fs::Permissions::from_mode(0o666)).unwrap();
        let mut s = PeerStore::at(f.path().to_path_buf());
        s.load();
        assert!(
            s.peers().is_empty(),
            "a world-writable store must not be trusted"
        );
        std::fs::set_permissions(f.path(), std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn saved_store_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("peers.json");
        let mut s = PeerStore::at(path.clone());
        assert_ok(s.remember(Peer {
            name: "p".into(),
            ip: "10.0.0.1".into(),
            guid: None,
            port: None,
        }));
        let mode = std::fs::metadata(&path).unwrap().permissions();
        assert_eq!(
            mode.mode() & 0o077,
            0,
            "store must not be group/other accessible"
        );
    }

    #[test]
    fn no_path_store_saves_loads_as_noop() {
        let mut s = PeerStore {
            path: None,
            peers: vec![Peer {
                name: "n".into(),
                ip: "1.2.3.4".into(),
                guid: None,
                port: None,
            }],
            error: None,
        };
        s.save().unwrap();
        s.load();
        assert!(s.path().is_none());
        assert!(s.peers().is_empty());
        assert!(s.error().is_none());
    }
}
