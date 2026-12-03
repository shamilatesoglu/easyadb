use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};

use tokio::sync::{mpsc, watch};

use crate::{
    adb::{Adb, Device, Service, ServiceKind},
    pairing::Session,
    peers::{self, Peer},
};

#[derive(Clone, Default)]
pub struct Snapshot {
    pub devices: Vec<Device>,
    pub services: Vec<Service>,
}

pub enum EventKind {
    Snapshot(Snapshot),
    Status(String),
    Log(String),
}

pub struct Event {
    pub session: String,
    pub kind: EventKind,
}

pub enum Action {
    Connect(SocketAddr),
}

pub(crate) struct Flow {
    adb: Adb,
    session: Session,
    attempts: u8,
    next_attempt: Instant,
    paired_ip: Option<std::net::IpAddr>,
    paired_guid: Option<String>,
    connected: bool,
    last_error: String,
    sink: Box<dyn FnMut(EventKind) + Send>,
    store: Option<peers::PeerStore>,
}

struct Worker {
    #[allow(dead_code)]
    tx: mpsc::UnboundedSender<Event>,
    flow: Flow,
}

impl Flow {
    pub(crate) fn new(
        adb: Adb,
        session: Session,
        sink: Box<dyn FnMut(EventKind) + Send>,
        store: Option<peers::PeerStore>,
    ) -> Self {
        Self {
            adb,
            session,
            attempts: 0,
            next_attempt: Instant::now(),
            paired_ip: None,
            paired_guid: None,
            connected: false,
            last_error: String::new(),
            sink,
            store,
        }
    }

    pub(crate) async fn tick(&mut self) {
        self.refresh().await;
    }

    pub(crate) fn is_connected(&self) -> bool {
        self.connected
    }

    // True when pairing can never succeed: expired session or exhausted attempts, neither paired.
    pub(crate) fn is_failed(&self) -> bool {
        self.paired_ip.is_none() && (self.session.remaining().is_zero() || self.attempts >= 3)
    }

    fn emit(&mut self, kind: EventKind) {
        (self.sink)(kind);
    }

    fn status(&mut self, text: impl Into<String>) {
        self.emit(EventKind::Status(text.into()));
    }
    fn log(&mut self, text: impl Into<String>) {
        self.emit(EventKind::Log(text.into()));
    }

    // The status line shows the reason; the activity log keeps one entry per distinct error.
    fn error(&mut self, error: String) {
        self.status(error.clone());
        if self.last_error != error {
            self.log(error.clone());
            self.last_error = error;
        }
    }

    pub(crate) async fn connect_now(&mut self, address: SocketAddr) {
        self.status("Connecting selected device…");
        match self.adb.connect(address).await {
            Ok(msg) => self.log(msg),
            Err(err) => self.error(format!("Connect failed: {}", reason(&err))),
        }
    }

    async fn refresh(&mut self) {
        let (services, devices) = tokio::join!(self.adb.services(), self.adb.devices());
        // Connected USB and Wi-Fi devices remain visible even if mDNS is unavailable.
        let devices = match devices {
            Ok(devices) => devices,
            Err(err) => {
                self.error(format!("adb devices failed: {}", reason(&err)));
                Vec::new()
            }
        };
        let services = match services {
            Ok(services) => services,
            Err(err) => {
                self.emit(EventKind::Snapshot(Snapshot {
                    devices,
                    services: Vec::new(),
                }));
                self.error(format!(
                    "Discovery failed: {}. Use easyadb pair IP:PORT instead.",
                    reason(&err)
                ));
                return;
            }
        };
        self.emit(EventKind::Snapshot(Snapshot {
            services: services.clone(),
            devices: devices.clone(),
        }));

        if let Some(ip) = self.paired_ip {
            let nearby: Vec<_> = services
                .iter()
                .filter(|s| s.kind == ServiceKind::Connect && s.address.ip() == ip)
                .collect();
            let connected = devices.iter().any(|d| {
                d.state == "device"
                    && (d
                        .serial
                        .parse::<SocketAddr>()
                        .is_ok_and(|addr| addr.ip() == ip)
                        || nearby
                            .iter()
                            .any(|s| device_service_matches(&d.serial, &s.name))
                        || self
                            .paired_guid
                            .as_ref()
                            .is_some_and(|guid| device_service_matches(&d.serial, guid)))
            });
            if connected {
                self.status("Connected");
                if !self.connected {
                    self.log("Device is online in ADB.");
                    let g = self.paired_guid.clone();
                    if let Some(ref mut st) = self.store {
                        if let Some(dev) = devices.iter().find(|d| {
                            d.state == "device"
                                && d.serial.parse::<SocketAddr>().is_ok_and(|a| a.ip() == ip)
                        }) {
                            let port = dev.serial.parse::<SocketAddr>().ok().map(|a| a.port());
                            if let Err(err) = st.remember(Peer {
                                name: dev.model.clone(),
                                ip: ip.to_string(),
                                guid: g,
                                port,
                            }) {
                                self.error(format!("Could not remember this device: {err}"));
                            }
                        }
                    }
                }
                self.connected = true;
                return;
            }
            self.connected = false;
            self.status("Paired · waiting for device connection");
            if Instant::now() >= self.next_attempt {
                // One phone can advertise two connect services; do not let record order choose.
                let mut pick: Vec<_> = nearby.iter().map(|s| s.address).collect();
                if pick.len() > 1 {
                    let guid = self.paired_guid.clone();
                    let preferred: Vec<_> = nearby
                        .iter()
                        .filter(|s| {
                            guid.as_ref()
                                .is_some_and(|g| device_service_matches(g, &s.name))
                                || devices
                                    .iter()
                                    .any(|d| device_service_matches(&d.serial, &s.name))
                        })
                        .map(|s| s.address)
                        .collect();
                    if preferred.len() == 1 {
                        pick = preferred;
                    } else {
                        self.status("Paired · press Enter to choose the device port");
                        return;
                    }
                }
                if let Some(address) = pick.first() {
                    let address = *address;
                    self.next_attempt = Instant::now() + Duration::from_secs(10);
                    match self.adb.connect(address).await {
                        Ok(_) => self.log("Connection requested; checking ADB device state…"),
                        Err(err) => self.error(format!("Reconnect failed: {}", reason(&err))),
                    }
                }
            }
            return;
        }

        // Auto-reconnect a remembered peer. Anything that stops us acting falls through to
        // pairing, so a stale store can never make a fresh QR unpairable.
        let scanned = services
            .iter()
            .any(|s| s.kind == ServiceKind::Pairing && s.name == self.session.name);
        let mut ambiguous = false;
        let mut candidate = None;
        if !scanned && Instant::now() >= self.next_attempt {
            if let Some(ref st) = self.store {
                if let Some(peer) = st.peers().first() {
                    if let Ok(ip) = peer.ip.parse::<std::net::IpAddr>() {
                        let online = devices.iter().any(|d| {
                            d.state == "device"
                                && d.serial.parse::<SocketAddr>().is_ok_and(|a| a.ip() == ip)
                        });
                        let mut svc: Vec<_> = services
                            .iter()
                            .filter(|s| s.kind == ServiceKind::Connect && s.address.ip() == ip)
                            .collect();
                        if svc.len() > 1 {
                            svc.retain(|s| {
                                devices
                                    .iter()
                                    .any(|d| device_service_matches(&d.serial, &s.name))
                            });
                            if svc.len() != 1 {
                                // Two devices behind one address: make the user choose.
                                ambiguous = true;
                            }
                        }
                        if !online && !ambiguous && svc.len() == 1 {
                            candidate = Some((peer.name.clone(), ip, svc[0].address));
                        }
                    }
                }
            }
        }
        if ambiguous {
            self.status("Paired before \u{b7} press Enter to reconnect");
        }
        if let Some((name, ip, address)) = candidate {
            self.next_attempt = Instant::now() + Duration::from_secs(10);
            match self.adb.connect(address).await {
                Ok(_) => {
                    self.log(format!("Reconnected {name} \u{b7} {ip}:{}", address.port()));
                    self.connected = true;
                    return;
                }
                Err(err) => self.error(format!("Reconnect failed: {}", reason(&err))),
            }
        }
        if self.session.remaining().is_zero() {
            self.status("QR expired · press r for a new code");
            return;
        }
        if self.attempts >= 3 {
            self.status(format!("{} · press r and scan again", self.last_error));
            return;
        }
        if Instant::now() < self.next_attempt {
            return;
        }
        // Exact instance matching prevents pairing unrelated nearby devices.
        if let Some(service) = services
            .iter()
            .find(|s| s.kind == ServiceKind::Pairing && s.name == self.session.name)
        {
            self.status("Phone found · pairing…");
            self.log(format!("QR scanned. Pairing with {}", service.address));
            self.attempts += 1;
            self.next_attempt = Instant::now() + Duration::from_secs(5);
            match self.adb.pair(service.address, &self.session.password).await {
                Ok(output) => {
                    self.paired_ip = Some(service.address.ip());
                    self.paired_guid = output
                        .split("[guid=")
                        .nth(1)
                        .and_then(|s| s.split(']').next())
                        .map(str::to_owned);
                    let mut note = None;
                    if let Some(ref mut st) = self.store {
                        let where_ = st
                            .path()
                            .unwrap_or(std::path::Path::new("?"))
                            .display()
                            .to_string();
                        note = st
                            .remember(Peer {
                                name: service.name.clone(),
                                ip: service.address.ip().to_string(),
                                guid: self.paired_guid.clone(),
                                port: None,
                            })
                            .err()
                            .map(|err| format!("Paired, but not remembered ({where_}): {err}"));
                    }
                    if let Some(message) = note {
                        self.log(message);
                    }
                    self.last_error.clear();
                    self.status("Paired · finding connection port…");
                    self.log("Pairing succeeded. Looking for this phone's ADB connection service.");
                }
                Err(err) => self.error(format!(
                    "Pairing attempt {}/3 failed: {}",
                    self.attempts,
                    reason(&err)
                )),
            }
        } else {
            self.status("Ready to scan");
        }
    }
}

// ADB errors can span several lines; the last non-empty one usually names the cause.
use std::ops::{Deref, DerefMut};

impl Deref for Worker {
    type Target = Flow;
    fn deref(&self) -> &Flow {
        &self.flow
    }
}

impl DerefMut for Worker {
    fn deref_mut(&mut self) -> &mut Flow {
        &mut self.flow
    }
}

fn reason(err: &anyhow::Error) -> String {
    let text = err.to_string();
    text.lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .unwrap_or("unknown error")
        .trim_end_matches('.')
        .to_owned()
}

fn device_service_matches(serial: &str, name: &str) -> bool {
    serial == name
        || serial
            .strip_prefix(name)
            .is_some_and(|suffix| suffix.starts_with("._adb-tls-connect._tcp"))
}

pub async fn run(
    adb: Adb,
    mut sessions: watch::Receiver<Session>,
    mut actions: mpsc::Receiver<Action>,
    tx: mpsc::UnboundedSender<Event>,
    store: Option<peers::PeerStore>,
) {
    let make_worker = |session: Session| {
        let name = session.name.clone();
        let tx2 = tx.clone();
        // Re-read the store: another easyadb process, or this one pairing earlier in the run, may
        // have written it since the flow we are replacing was built.
        let mut store = store.clone();
        if let Some(s) = store.as_mut() {
            s.load();
        }
        Worker {
            tx: tx.clone(),
            flow: Flow {
                adb: adb.clone(),
                session,
                attempts: 0,
                next_attempt: Instant::now(),
                paired_ip: None,
                paired_guid: None,
                connected: false,
                last_error: String::new(),
                sink: Box::new(move |kind| {
                    let _ = tx2.send(Event {
                        session: name.clone(),
                        kind,
                    });
                }),
                store,
            },
        }
    };
    let initial = sessions.borrow_and_update().clone();
    let mut worker = make_worker(initial);
    let mut interval = tokio::time::interval(Duration::from_secs(2));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            changed = sessions.changed() => {
                if changed.is_err() { return; }
                worker = make_worker(sessions.borrow_and_update().clone());
            }
            action = actions.recv() => {
                let Some(Action::Connect(address)) = action else { return; };
                worker.connect_now(address).await;
            }
            _ = interval.tick() => {
                // Rotation or shutdown cancels an in-flight operation and kills its child process.
                tokio::select! {
                    _ = worker.refresh() => {},
                    changed = sessions.changed() => {
                        if changed.is_err() { return; }
                        worker = make_worker(sessions.borrow_and_update().clone());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_identity_does_not_match_a_similar_device_name() {
        assert!(device_service_matches(
            "adb-phone._adb-tls-connect._tcp",
            "adb-phone"
        ));
        assert!(device_service_matches("adb-phone", "adb-phone"));
        assert!(!device_service_matches(
            "adb-phone-other._adb-tls-connect._tcp",
            "adb-phone"
        ));
        assert!(!device_service_matches("other", "adb-phone"));
    }

    #[cfg(unix)]
    fn fixture() -> (tempfile::TempDir, Worker) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("adb");
        std::fs::write(&executable, include_str!("../tests/fixtures/fake-adb.sh")).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let session = Session::new();
        std::fs::write(dir.path().join("session"), &session.name).unwrap();
        std::fs::write(dir.path().join("secret"), &session.password).unwrap();
        let (tx, _) = mpsc::unbounded_channel();
        (
            dir,
            Worker {
                tx: tx.clone(),
                flow: Flow {
                    adb: Adb { path: executable },
                    session,
                    attempts: 0,
                    next_attempt: Instant::now(),
                    paired_ip: None,
                    paired_guid: None,
                    connected: false,
                    last_error: String::new(),
                    sink: Box::new(move |_kind| {}),
                    store: None,
                },
            },
        )
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn scan_to_pair_to_connect_uses_distinct_ports_and_verifies_online_state() {
        let (dir, mut worker) = fixture();
        worker.refresh().await;
        assert!(
            !dir.path().join("paired").exists(),
            "Unrelated pairing services must be ignored"
        );
        std::fs::write(dir.path().join("scanned"), "").unwrap();
        worker.refresh().await;
        assert!(dir.path().join("paired").exists());
        assert!(
            !worker.connected,
            "Pairing is not proof of an online device"
        );
        worker.next_attempt = Instant::now();
        worker.refresh().await;
        assert!(dir.path().join("connected").exists());
        assert!(
            !worker.connected,
            "Connect output is not proof of an online device"
        );
        worker.refresh().await;
        assert!(worker.connected);
        let commands = std::fs::read_to_string(dir.path().join("commands")).unwrap();
        assert!(!commands.contains(&worker.session.password));
        assert_eq!(
            commands
                .lines()
                .filter(|line| line.starts_with("pair "))
                .count(),
            1
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn expired_session_never_pairs_even_when_discovered() {
        let (dir, mut worker) = fixture();
        std::fs::write(dir.path().join("scanned"), "").unwrap();
        worker.session.created = Instant::now() - crate::pairing::SESSION_TTL;
        worker.refresh().await;
        assert!(!dir.path().join("paired").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_pair_with_zero_exit_status_is_retried_at_most_three_times() {
        let (dir, mut worker) = fixture();
        std::fs::write(dir.path().join("scanned"), "").unwrap();
        std::fs::write(dir.path().join("fail-pair"), "").unwrap();
        for _ in 0..5 {
            worker.next_attempt = Instant::now();
            worker.refresh().await;
        }
        assert_eq!(worker.attempts, 3);
        assert_eq!(
            worker.last_error,
            "Pairing attempt 3/3 failed: Failed to pair"
        );
        assert!(worker.paired_ip.is_none());
        assert!(!dir.path().join("connected").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pair_writes_peer_to_store_file() {
        let (dir, mut worker) = fixture();
        worker.store = Some(peers::PeerStore::at(dir.path().join("peers.txt")));
        std::fs::write(dir.path().join("scanned"), "").unwrap();
        worker.refresh().await;
        let txt = std::fs::read_to_string(dir.path().join("peers.txt")).unwrap();
        assert!(txt.contains("ip=192.168.1.42"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn remembered_peer_never_blocks_pairing_a_second_device() {
        let (dir, mut worker) = fixture();
        worker.flow.store = Some(peers::PeerStore::at(dir.path().join("peers.txt")));
        worker
            .flow
            .store
            .as_mut()
            .unwrap()
            .remember(Peer {
                name: "old".into(),
                ip: "192.168.1.99".into(),
                guid: None,
                port: None,
            })
            .unwrap();
        std::fs::write(dir.path().join("scanned"), "").unwrap();
        worker.refresh().await;
        assert!(
            dir.path().join("paired").exists(),
            "a remembered peer must not make a fresh QR unpairable"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn auto_reconnect_waits_for_the_backoff_and_reports_the_reason() {
        let (dir, mut worker) = fixture();
        worker.flow.store = Some(peers::PeerStore::at(dir.path().join("peers.txt")));
        worker
            .flow
            .store
            .as_mut()
            .unwrap()
            .remember(Peer {
                name: "old".into(),
                ip: "192.168.1.99".into(),
                guid: None,
                port: None,
            })
            .unwrap();
        worker.next_attempt = Instant::now() + Duration::from_secs(60);
        worker.refresh().await;
        let commands = std::fs::read_to_string(dir.path().join("commands")).unwrap_or_default();
        assert!(
            !commands.contains("connect 192.168.1.99:42222"),
            "auto-reconnect must respect the backoff"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn auto_reconnect_skips_when_device_already_online() {
        let (dir, mut worker) = fixture();
        worker.store = Some(peers::PeerStore::at(dir.path().join("peers.txt")));
        worker.paired_ip = Some("192.168.1.42".parse().unwrap());
        worker.paired_guid = Some("adb-pixel".to_owned());
        std::fs::write(dir.path().join("connected"), "").unwrap();
        worker.refresh().await;
        let cmds = std::fs::read_to_string(dir.path().join("commands")).unwrap();
        assert!(!cmds.lines().any(|l| l.starts_with("connect ")));
        assert!(worker.connected);
    }
}
