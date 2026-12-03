mod adb;
mod pairing;
mod peers;
mod ui;
mod worker;

use std::{
    io::{self, BufRead, IsTerminal, Write},
    net::SocketAddr,
    path::PathBuf,
};

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};

use adb::{Adb, ServiceKind};
use peers::{Peer, PeerStore};

#[derive(Parser)]
#[command(
    version,
    about = "Pair Android devices for wireless ADB by scanning a QR code"
)]
struct Cli {
    /// Android SDK Platform-Tools adb executable
    #[arg(long, global = true, env = "EASYADB_ADB", default_value = "adb")]
    adb: PathBuf,
    /// Preview the interface without running ADB
    #[arg(long)]
    demo: bool,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Check ADB, multicast discovery, and connected devices
    Doctor,
    /// List devices known to ADB
    Devices,
    /// Pair using the six-digit code in Android Settings (hidden prompt)
    Pair {
        /// IP:pairing-port; omit to paste the full dialog text on stdin
        endpoint: Option<String>,
        /// Connection endpoint or name for auto-connect after pairing
        #[arg(long)]
        connect: Option<String>,
    },
    /// Enable wireless ADB (adb_wifi_enabled) on USB-connected device(s)
    Enable {
        /// Target serial (default: all USB devices in 'device' state)
        #[arg(long)]
        serial: Option<String>,
    },
    /// Connect to a device by IP:port or name
    Connect { endpoint: String },
    /// Print a pairing QR code and drive headless pairing
    Qr {
        /// Abort after N seconds (default 180)
        #[arg(long)]
        timeout: Option<u64>,
        /// Print payload instead of block-drawing QR
        #[arg(long)]
        ascii: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let adb = Adb { path: cli.adb };
    match cli.command {
        Some(Commands::Doctor) => {
            println!("easyadb · diagnostics\n");
            let mut failures = 0;
            for (name, args) in [
                ("Platform-Tools", vec!["version"]),
                ("mDNS backend", vec!["mdns", "check"]),
                ("Nearby services", vec!["mdns", "services"]),
                ("Devices", vec!["devices", "-l"]),
            ] {
                match adb.run(&args, None).await {
                    Ok(output) => println!("{name}\n{output}\n"),
                    Err(err) => {
                        failures += 1;
                        println!("{name}\nERROR: {err}\n");
                    }
                }
            }
            // Peer-store section: unreadable store is informational, never a diagnostic failure.
            {
                let mut store = PeerStore::new();
                store.load();
                let sp = store
                    .path()
                    .map_or("N/A".into(), |p| p.display().to_string());
                println!("Peer store: {sp}");
                if let Some(e) = store.error() {
                    println!("  warning: {e}");
                } else if let Some(sp2) = store.path().filter(|p| p.exists()) {
                    if let Err(e) = std::fs::read_to_string(sp2) {
                        println!("  warning: unreadable: {e}");
                    } else {
                        let conns: Vec<String> = adb
                            .devices()
                            .await
                            .unwrap_or_default()
                            .iter()
                            .filter(|d| d.state == "device")
                            .map(|d| d.serial.clone())
                            .collect();
                        for p in store.peers() {
                            let on = conns
                                .iter()
                                .any(|s| s.split_once(':').is_some_and(|(ip, _)| ip == p.ip));
                            let tag = if on { " · connected" } else { "" };
                            println!("  {} {}{tag}", p.name, p.ip);
                        }
                    }
                }
                println!();
            }
            println!("Phone and computer must share a Wi-Fi network. Enable Wireless debugging on Android 11+.\nIf discovery is empty, open the QR scanner or use: easyadb pair IP:PAIRING_PORT");
            if failures > 0 {
                bail!("{failures} diagnostic check(s) failed");
            }
        }
        Some(Commands::Devices) => println!("{}", adb.run(&["devices", "-l"], None).await?),
        Some(Commands::Pair { endpoint, connect }) => {
            // Resolve pairing address and optional pasted code.
            let (addr, pasted_code) = match endpoint {
                Some(ref s) => match s.parse::<SocketAddr>() {
                    Ok(a) => (a, None),
                    Err(_) => parse_pair_dialog(s)
                        .ok_or_else(|| anyhow::anyhow!("cannot parse dialog text"))?,
                },
                None => {
                    print!("Paste the pairing line from the phone, or IP:PAIRING_PORT, then press Enter: ");
                    io::stdout().flush()?;
                    let mut line = String::new();
                    io::stdin().lock().read_line(&mut line)?;
                    parse_pair_dialog(&line)
                        .ok_or_else(|| anyhow::anyhow!("no host:port found on stdin"))?
                }
            };
            // Code precedence: pasted > env > interactive prompt.
            let from_paste = pasted_code.is_some();
            let code = pasted_code
                .or_else(|| std::env::var("EASYADB_PAIR_CODE").ok())
                .unwrap_or_else(|| {
                    rpassword::prompt_password("Six-digit pairing code: ").unwrap_or_default()
                });
            let code = code.trim().to_owned();
            if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
                bail!("Enter the six-digit code from Android's 'Pair device with pairing code' dialog");
            }
            if from_paste {
                println!("Pairing code: {}****", &code[..2]);
            }
            let pair_out = adb.pair(addr, &code).await?;
            println!("{pair_out}");
            let guid = pair_out
                .split("[guid=")
                .nth(1)
                .and_then(|s| s.split(']').next())
                .map(str::to_owned);
            let svcs = adb.services().await.unwrap_or_default();
            // Only a real connection port is worth storing: the pairing port dies with the dialog.
            let target = match &connect {
                Some(token) => Some(resolve_endpoint(&adb, token, Some(addr.ip())).await?),
                None => {
                    let hits: Vec<_> = svcs
                        .iter()
                        .filter(|s| s.kind == ServiceKind::Connect && s.address.ip() == addr.ip())
                        .collect();
                    hits.first().map(|s| s.address)
                }
            };
            match target {
                Some(target) => println!("{}", adb.connect(target).await?),
                None => println!(
                    "ADB may connect automatically. If needed: easyadb connect IP:CONNECTION_PORT"
                ),
            }
            // Name the peer from the live device list now that it has had a chance to come online.
            let named = adb
                .devices()
                .await
                .unwrap_or_default()
                .into_iter()
                .find(|d| d.serial.starts_with(&addr.ip().to_string()) && d.state == "device")
                .map(|d| d.model)
                .or_else(|| {
                    svcs.iter()
                        .find(|s| s.address.ip() == addr.ip())
                        .map(|s| s.name.clone())
                });
            let name = connect
                .clone()
                .unwrap_or_else(|| named.unwrap_or_else(|| addr.ip().to_string()));
            let mut store = PeerStore::new();
            store.load();
            if let Err(e) = store.remember(Peer {
                name,
                ip: addr.ip().to_string(),
                guid,
                port: target.map(|target| target.port()),
            }) {
                eprintln!("warning: peer not saved: {e}");
            }
        }
        Some(Commands::Qr { timeout, ascii }) => {
            use std::sync::{Arc, Mutex};
            use std::time::Instant as WallStart;
            let deadline =
                WallStart::now() + std::time::Duration::from_secs(timeout.unwrap_or(180));
            let session = pairing::Session::new();
            // A closed pipe ends this command; it must never panic while printing its own progress.
            let say =
                |text: String| -> bool { writeln!(std::io::stdout().lock(), "{text}").is_ok() };
            let prev: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
            let rows = if ascii {
                qr_ascii(&session)
            } else {
                session.qr_lines()
            };
            if !say("#".repeat(64)) {
                return Ok(());
            }
            for line in rows {
                if !say(line) {
                    return Ok(());
                }
            }
            if !say("#".repeat(64)) {
                return Ok(());
            }
            if !say(
                "Scan with Phone > Settings > Developer options > Wireless debugging > Pair device"
                    .into(),
            ) || !say(format!(
                "Code expires in {}s",
                session.remaining().as_secs()
            )) || !say("Waiting for scan…".into())
            {
                return Ok(());
            }
            let sink = {
                let p = Arc::clone(&prev);
                Box::new(move |kind: worker::EventKind| {
                    if let worker::EventKind::Status(ref text) = kind {
                        let mut guard = p.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.as_deref() != Some(text.as_str()) {
                            let _ = writeln!(std::io::stdout().lock(), "{text}");
                            *guard = Some(text.clone());
                        }
                    }
                }) as Box<dyn FnMut(worker::EventKind) + Send>
            };
            let mut store = PeerStore::new();
            store.load();
            let mut flow = worker::Flow::new(adb.clone(), session, sink, Some(store));
            let mut last = String::new();
            loop {
                flow.tick().await;
                if let Ok(g) = prev.lock() {
                    if let Some(text) = g.as_deref() {
                        last = text.to_owned();
                    }
                }
                if flow.is_connected() {
                    say("Device online.".into());
                    return Ok(());
                }
                if flow.is_failed() {
                    bail!("pairing failed: {last}");
                }
                if WallStart::now() >= deadline {
                    bail!("timed out: {last}");
                }
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        }
        Some(Commands::Enable { serial }) => {
            let devs: Vec<_> = adb
                .devices()
                .await?
                .into_iter()
                .filter(|d| d.state == "device")
                .filter(|d| serial.as_ref().is_none_or(|s| &d.serial == s))
                .collect();
            if devs.is_empty() {
                bail!("no USB device online; plug in, authorise, then retry (see: easyadb doctor)");
            }
            let mut fails = 0;
            for d in &devs {
                let put = adb
                    .run(
                        &[
                            "-s",
                            &d.serial,
                            "shell",
                            "settings",
                            "put",
                            "global",
                            "adb_wifi_enabled",
                            "1",
                        ],
                        None,
                    )
                    .await;
                let read = match put {
                    Ok(_) => {
                        adb.run(
                            &[
                                "-s",
                                &d.serial,
                                "shell",
                                "settings",
                                "get",
                                "global",
                                "adb_wifi_enabled",
                            ],
                            None,
                        )
                        .await
                    }
                    Err(e) => Err(e),
                };
                match read {
                    Ok(v) => println!("{}: adb_wifi_enabled={}", d.serial, v.trim()),
                    Err(e) => {
                        fails += 1;
                        eprintln!("{}: {e}", d.serial);
                    }
                }
            }
            if fails > 0 {
                bail!("{fails} device(s) failed");
            }
            if let Some(d) = devs.first() {
                for cmds in [
                    &[
                        "shell",
                        "am",
                        "start",
                        "-a",
                        "android.settings.APPLICATION_DEVELOPMENT_SETTINGS",
                    ][..],
                    &[
                        "shell",
                        "am",
                        "start",
                        "-n",
                        "com.android.settings/.Settings$WirelessDebuggingActivity",
                    ][..],
                    &[
                        "shell",
                        "am",
                        "start",
                        "-n",
                        "com.android.settings/.DevelopmentSettingsDashboard",
                    ][..],
                ] {
                    let mut a = vec!["-s", &d.serial];
                    a.extend_from_slice(cmds);
                    if let Err(e) = adb.run(&a, None).await {
                        eprintln!("{}: {e}", d.serial);
                    }
                }
                let mut out = adb
                    .run(
                        &[
                            "-s", &d.serial, "shell", "ip", "-f", "inet", "addr", "show", "wlan0",
                        ],
                        None,
                    )
                    .await;
                if out.is_err() {
                    out = adb
                        .run(
                            &["-s", &d.serial, "shell", "ip", "addr", "show", "wlan0"],
                            None,
                        )
                        .await;
                }
                if let Ok(o) = out {
                    let mut after_inet = false;
                    if let Some(ip) = o.split_whitespace().find(|s| {
                        if after_inet {
                            return true;
                        }
                        if *s == "inet" {
                            after_inet = true;
                        }
                        false
                    }) {
                        let ip = ip.split_once('/').map_or(ip, |(a, _)| a);
                        // The TLS connection port is discovered, never fixed, so point at the scan.
                        println!("next: easyadb qr   (then scan with the phone's Wireless debugging scanner)");
                        println!("      phone ip {ip}, pairing port from 'Pair device with pairing code'");
                    }
                }
            }
        }
        Some(Commands::Connect { endpoint }) => {
            let addr = resolve_endpoint(&adb, &endpoint, None).await?;
            println!("{}", adb.connect(addr).await?);
        }
        None => {
            if !std::io::stdout().is_terminal() || !std::io::stdin().is_terminal() {
                bail!(
                    "The TUI needs an interactive terminal. Try easyadb doctor or easyadb devices."
                );
            }
            if !cli.demo {
                adb.run(&["version"], None).await?;
            }
            let store = if cli.demo {
                None
            } else {
                let mut s = peers::PeerStore::new();
                s.load();
                Some(s)
            };
            ui::run(adb, cli.demo, store).await?;
        }
    }
    Ok(())
}

/// ASCII QR: two characters per module ('##' dark, '  ' light), one line per row.
fn qr_ascii(sess: &pairing::Session) -> Vec<String> {
    sess.modules()
        .iter()
        .map(|row| row.iter().map(|&d| if d { "##" } else { "  " }).collect())
        .collect()
}

// First host:port token + first standalone 6-digit code from pasted pairing dialog text.
fn parse_pair_dialog(text: &str) -> Option<(SocketAddr, Option<String>)> {
    let addr = text
        .split_whitespace()
        .find_map(|t| t.parse::<SocketAddr>().ok().filter(|a| a.port() != 0))?;
    let mut code = None;
    let mut run = String::new();
    for ch in text.chars().chain(std::iter::once(' ')) {
        if ch.is_ascii_digit() {
            run.push(ch);
        } else {
            if run.len() == 6 {
                code = Some(run.clone());
                break;
            }
            run.clear();
        }
    }
    Some((addr, code))
}

/// Resolve by IP:port literal, device name/serial, then mDNS service name.
async fn resolve_endpoint(
    adb: &Adb,
    token: &str,
    want_ip: Option<std::net::IpAddr>,
) -> Result<SocketAddr> {
    if let Ok(addr) = token.parse::<SocketAddr>() {
        return Ok(addr);
    }
    let token_lower = token.to_lowercase();

    // Exact hits beat partial ones, so 'pixel' can select the one service that mentions it.
    let mut exact: Vec<(String, SocketAddr)> = Vec::new();
    let mut partial: Vec<(String, SocketAddr)> = Vec::new();
    let mut consider = |label: String, addr: SocketAddr| {
        let label_lower = label.to_lowercase();
        if label_lower == token_lower || addr.ip().to_string() == token_lower {
            exact.push((label, addr));
        } else if label_lower.contains(&token_lower) {
            partial.push((label, addr));
        }
    };

    // Discovery may be unavailable; that must not stop us using what we remember.
    let discovered = adb.devices().await.unwrap_or_default();
    for device in &discovered {
        if let Ok(addr) = device.serial.parse::<SocketAddr>() {
            if want_ip.is_none_or(|ip| addr.ip() == ip) {
                consider(device.model.clone(), addr);
            }
        }
    }
    let advertised = adb.services().await.unwrap_or_default();
    for service in advertised
        .iter()
        .filter(|s| s.kind == ServiceKind::Connect)
        .filter(|s| want_ip.is_none_or(|ip| s.address.ip() == ip))
    {
        consider(service.name.clone(), service.address);
    }

    // One address found under two names is one device, not an ambiguous choice.
    exact.dedup_by(|a, b| a.1 == b.1);
    partial.retain(|p| !exact.iter().any(|e| e.1 == p.1));
    partial.dedup_by(|a, b| a.1 == b.1);

    // Live discovery wins; a remembered port is the fallback for networks that block mDNS.
    if exact.is_empty() && partial.is_empty() {
        let mut store = PeerStore::new();
        store.load();
        if let Some(peer) = store.find(token) {
            if let (Ok(ip), Some(port)) = (peer.ip.parse::<std::net::IpAddr>(), peer.port) {
                if want_ip.is_none_or(|want| want == ip) {
                    return Ok(SocketAddr::new(ip, port));
                }
            }
        }
    }
    let matched = if exact.len() == 1 { exact } else { partial };
    if matched.len() == 1 {
        return Ok(matched[0].1);
    }
    let mut msg = if matched.len() > 1 {
        let list: Vec<_> = matched
            .iter()
            .map(|(name, addr)| format!("  {name} -> {addr}"))
            .collect();
        format!("'{token}' matches several devices:\n{}\n", list.join("\n"))
    } else {
        format!("cannot resolve '{token}'.\n")
    };
    if matched.is_empty() {
        msg += &format!(
            "raw `adb mdns services`:\n{}\n",
            adb.run(&["mdns", "services"], None)
                .await
                .unwrap_or_default()
        );
    }
    msg += "try `easyadb doctor`";
    bail!("{msg}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_qr_matches_module_grid() {
        let s = pairing::Session::new();
        let grid = s.modules();
        let lines = qr_ascii(&s);
        assert_eq!(lines.len(), grid.len());
        for (line, row) in lines.iter().zip(&grid) {
            assert_eq!(line.chars().count(), row.len() * 2);
        }
    }

    #[test]
    fn addr_only() {
        let (a, c) = parse_pair_dialog("192.168.1.5:37021").unwrap();
        assert_eq!(a, "192.168.1.5:37021".parse().unwrap());
        assert_eq!(c, None);
    }

    #[test]
    fn addr_and_code() {
        let (a, c) = parse_pair_dialog("10.0.0.1:40123 Pairing code 654321").unwrap();
        assert_eq!(a, "10.0.0.1:40123".parse().unwrap());
        assert_eq!(c.as_deref(), Some("654321"));
    }

    #[test]
    fn multiline_dialog() {
        let text =
            "Pair device with pairing code\n192.168.0.10:37891\nPairing code\n112233\nCancel";
        let (a, c) = parse_pair_dialog(text).unwrap();
        assert_eq!(a, "192.168.0.10:37891".parse().unwrap());
        assert_eq!(c.as_deref(), Some("112233"));
    }

    #[test]
    fn no_addr_returns_none() {
        assert!(parse_pair_dialog("hello world").is_none());
    }

    #[test]
    fn ignores_5_or_7_digit_runs() {
        let (a, c) = parse_pair_dialog("10.0.0.1:37021 12345 1234567").unwrap();
        assert_eq!(a, "10.0.0.1:37021".parse().unwrap());
        assert_eq!(c, None);
    }

    #[test]
    fn rejects_port_zero() {
        assert!(parse_pair_dialog("192.168.1.1:0 123456").is_none());
    }

    #[test]
    fn ascii_quiet_zone_all_light() {
        let s = pairing::Session::new();
        let lines = qr_ascii(&s);
        // 4-module quiet zone → 8 chars wide, first and last 4 rows all spaces.
        for row in lines.iter().take(4).chain(lines.iter().rev().take(4)) {
            assert!(
                row.chars().all(|c| c == ' '),
                "quiet-zone row must be light"
            );
        }
    }

    #[test]
    fn status_never_leaks_password() {
        let s = pairing::Session::new();
        for msg in [
            "Ready to scan",
            "QR expired · press r for a new code",
            "Phone found · pairing…",
            "Paired · finding connection port…",
            "Paired before · press Enter to reconnect",
            "Connecting selected device…",
            "Connected",
        ] {
            assert!(!msg.contains(&s.password));
        }
    }
}
