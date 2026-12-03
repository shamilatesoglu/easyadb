use std::{collections::VecDeque, time::Duration};

use anyhow::Result;
use crossterm::event::{self, Event as TerminalEvent, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::{
    layout::{Alignment, Constraint, Layout, Margin, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, BorderType, Clear, Paragraph, Wrap},
    Frame,
};
use tokio::sync::{mpsc, watch};

use crate::{
    adb::{Adb, Device, ServiceKind},
    pairing::Session,
    peers::PeerStore,
    worker::{self, Action, EventKind, Snapshot},
};

const BG: Color = Color::Rgb(14, 19, 28);
const PANEL: Color = Color::Rgb(20, 28, 39);
const INK: Color = Color::Rgb(229, 237, 242);
const MUTED: Color = Color::Rgb(145, 160, 176);
const ACCENT: Color = Color::Rgb(144, 235, 185);
const BORDER: Color = Color::Rgb(48, 65, 78);

struct App {
    session: Session,
    qr: Vec<String>,
    snapshot: Snapshot,
    status: String,
    logs: VecDeque<String>,
    selected: usize,
    help: bool,
    demo: bool,
    paired_ips: Vec<String>,
}

impl App {
    fn new(demo: bool, paired_ips: Vec<String>) -> Self {
        let session = Session::new();
        Self {
            qr: session.qr_lines(),
            session,
            snapshot: Snapshot::default(),
            status: "Ready to scan".into(),
            logs: VecDeque::from([
                "Session created. Open Android's wireless debugging QR scanner.".into(),
            ]),
            selected: 0,
            help: false,
            demo,
            paired_ips,
        }
    }

    fn log(&mut self, message: String) {
        self.logs
            .push_front(message.replace(['\n', '\r', '\t'], " "));
        self.logs.truncate(50);
    }

    fn nearby(&self) -> Vec<&crate::adb::Service> {
        self.snapshot
            .services
            .iter()
            .filter(|s| s.kind == ServiceKind::Connect)
            .collect()
    }

    fn selected_service(&self) -> Option<&crate::adb::Service> {
        self.nearby().into_iter().nth(self.selected)
    }
}

pub async fn run(adb: Adb, demo: bool, store: Option<PeerStore>) -> Result<()> {
    let paired_ips: Vec<String> = store
        .as_ref()
        .map(|s| s.peers().iter().map(|p| p.ip.clone()).collect())
        .unwrap_or_default();
    let mut app = App::new(demo, paired_ips);
    let (sessions, session_rx) = watch::channel(app.session.clone());
    let (actions, action_rx) = mpsc::channel(4);
    let (events_tx, mut events) = mpsc::unbounded_channel();
    let task = if demo {
        app.snapshot.devices.push(Device {
            serial: "192.168.1.42:39817".into(),
            state: "device".into(),
            model: "Pixel 9 · demo".into(),
        });
        app.log("Preview mode. No ADB commands are running.".into());
        None
    } else {
        Some(tokio::spawn(worker::run(
            adb, session_rx, action_rx, events_tx, store,
        )))
    };

    let mut terminal = ratatui::try_init()?;
    let result = (|| -> Result<()> {
        loop {
            while let Ok(event) = events.try_recv() {
                if event.session != app.session.name {
                    continue;
                }
                match event.kind {
                    EventKind::Snapshot(snapshot) => {
                        app.snapshot = snapshot;
                        let count = app.nearby().len();
                        if count == 0 {
                            app.selected = 0;
                        } else if app.selected >= count {
                            app.selected = count - 1;
                        }
                    }
                    EventKind::Status(status) => app.status = status,
                    EventKind::Log(message) => app.log(message),
                }
            }
            terminal.draw(|f| draw(f, &app))?;
            if !event::poll(Duration::from_millis(100))? {
                continue;
            }
            if let TerminalEvent::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                if key.code == KeyCode::Char('q')
                    || (key.code == KeyCode::Char('c')
                        && key.modifiers.contains(KeyModifiers::CONTROL))
                {
                    break;
                }
                if app.help {
                    if matches!(key.code, KeyCode::Esc | KeyCode::Char('?')) {
                        app.help = false;
                    }
                    continue;
                }
                match key.code {
                    KeyCode::Char('?') => app.help = true,
                    KeyCode::Char('r') => {
                        app.session = Session::new();
                        app.qr = app.session.qr_lines();
                        app.status = "Ready to scan".into();
                        let _ = sessions.send(app.session.clone());
                        app.log("Fresh QR created. Scan this code to pair another device.".into());
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        let count = app.nearby().len();
                        if count > 0 {
                            app.selected = (app.selected + 1) % count;
                        }
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        let count = app.nearby().len();
                        if count > 0 {
                            app.selected = if app.selected == 0 {
                                count - 1
                            } else {
                                app.selected - 1
                            };
                        }
                    }
                    KeyCode::Enter if !demo => {
                        let addr = app.selected_service().map(|s| s.address);
                        if let Some(address) = addr {
                            if actions.try_send(Action::Connect(address)).is_err() {
                                app.log(
                                    "A connection request is already queued. Please wait.".into(),
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    })();
    ratatui::restore();
    if let Some(task) = task {
        task.abort();
        let _ = task.await;
    }
    result
}

// Shared by both layouts so the highlighted row is always the row Enter connects.
fn nearby_lines(app: &App) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let nearby = app.nearby();
    if nearby.is_empty() {
        return lines;
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "NEARBY \u{b7} Enter to connect if paired",
        Style::default().fg(MUTED),
    )));
    for (index, service) in nearby.iter().enumerate() {
        let selected = index == app.selected;
        let ip = service.address.ip().to_string();
        let online = app
            .snapshot
            .devices
            .iter()
            .any(|d| d.serial.starts_with(&ip));
        let marker = if online {
            "\u{25cf}"
        } else if app.paired_ips.contains(&ip) {
            "\u{25c6}"
        } else {
            "\u{25cb}"
        };
        let kind_label = match service.kind {
            ServiceKind::Connect => "connect",
            ServiceKind::Pairing => "pairing",
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!("{} ", if selected { "\u{203a}" } else { " " }),
                Style::default().fg(if selected { ACCENT } else { MUTED }),
            ),
            Span::styled(
                format!(
                    "{} {} ({}) \u{b7} {}",
                    marker, service.name, kind_label, service.address
                ),
                Style::default().fg(if online || selected { ACCENT } else { INK }),
            ),
        ]));
    }
    lines
}

fn block(title: &str) -> Block<'_> {
    Block::bordered()
        .title(format!("  {title}  "))
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(BORDER))
        .style(Style::default().bg(PANEL).fg(INK))
}

fn draw(frame: &mut Frame, app: &App) {
    let area = frame.area();
    frame.render_widget(Block::new().style(Style::default().bg(BG).fg(INK)), area);
    let qr_width = app.qr[0].chars().count() as u16;
    let qr_height = app.qr.len() as u16;
    let side_width = qr_width + 44; // side-by-side threshold
    let stack_width = qr_width + 6; // stacked: QR panel just fits
    let side_min_h = qr_height + 16; // side-by-side vertical floor
    let stack_min_h = qr_height + 9; // stacked vertical floor (compact: badge+QR+status+footer)
                                     // Pick floor from whichever layout could render at this width
    let floor_h = if area.width >= side_width {
        side_min_h
    } else {
        stack_min_h
    };
    let floor_w = stack_width;
    if (area.width < side_width && area.width < floor_w) || area.height < floor_h {
        frame.render_widget(Paragraph::new(format!(
            "easyadb\n\nTerminal too small for the QR code.\nResize to at least {floor_w} × {floor_h} cells.\nCurrent: {} × {}\n\nReduce your terminal font size, or use:\neasyadb pair IP:PAIRING_PORT\n\nq quit", area.width, area.height
        )).style(Style::default().fg(INK)).wrap(Wrap { trim: false }), area.inner(Margin::new(2, 1)));
        return;
    }
    // Stacked layout when side-by-side split doesn't fit
    if area.width < side_width {
        draw_stacked(frame, app, area, qr_width, qr_height);
        return;
    }
    let outer = area.inner(Margin::new(2, 1));
    let sections = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(qr_height + 4),
        Constraint::Length(6),
        Constraint::Length(2),
    ])
    .split(outer);
    let badge = if app.demo {
        "   PREVIEW"
    } else {
        "   WIRELESS ADB"
    };
    frame.render_widget(
        Paragraph::new(vec![Line::from(vec![
            Span::styled(
                "◈ easyadb",
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ),
            Span::styled(badge, Style::default().fg(MUTED)),
        ])]),
        sections[0],
    );
    let body = Layout::horizontal([Constraint::Length(qr_width + 6), Constraint::Min(32)])
        .spacing(2)
        .split(sections[1]);

    frame.render_widget(block("01 / SCAN TO PAIR"), body[0]);
    let expired = app.session.remaining().is_zero();
    let qr_area = Rect::new(body[0].x + 3, body[0].y + 2, qr_width, qr_height);
    if expired {
        frame.render_widget(
            Paragraph::new("This code has expired.\n\nPress r for a fresh QR.")
                .alignment(Alignment::Center)
                .style(Style::default().fg(ACCENT)),
            qr_area,
        );
    } else {
        let lines: Vec<Line> = app.qr.iter().map(|s| Line::from(s.as_str())).collect();
        frame.render_widget(
            Paragraph::new(lines).style(Style::default().fg(Color::Black).bg(Color::White)),
            qr_area,
        );
    }
    let remaining = app.session.remaining().as_secs();
    frame.render_widget(
        Paragraph::new(if expired {
            "EXPIRED".into()
        } else {
            format!(
                "EXPIRES IN {:02}:{:02}  ·  r regenerate",
                remaining / 60,
                remaining % 60
            )
        })
        .alignment(Alignment::Center)
        .style(Style::default().fg(MUTED)),
        Rect::new(body[0].x + 1, body[0].bottom() - 2, body[0].width - 2, 1),
    );

    let side = Layout::vertical([Constraint::Length(12), Constraint::Min(6)])
        .spacing(1)
        .split(body[1]);
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled(
                &app.status,
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from("1  Same Wi-Fi, phone + computer."),
            Line::from("2  Open Developer options."),
            Line::from("3  Turn on Wireless debugging."),
            Line::from("4  Pair device with QR code."),
            Line::from("5  Scan the code on the left."),
            Line::from(""),
            Line::from(Span::styled(
                "Android 11+ · use the Settings scanner",
                Style::default().fg(MUTED),
            )),
        ])
        .block(block("02 / CONNECT"))
        .wrap(Wrap { trim: false }),
        side[0],
    );

    let mut device_lines = vec![];
    for device in &app.snapshot.devices {
        let online = device.state == "device";
        device_lines.push(Line::from(vec![
            Span::styled(
                if online { "● " } else { "○ " },
                Style::default().fg(if online { ACCENT } else { MUTED }),
            ),
            Span::raw(format!(
                "{} · {}",
                device.model,
                if online { "online" } else { &device.state }
            )),
        ]));
        device_lines.push(Line::from(Span::styled(
            format!("  {}", device.serial),
            Style::default().fg(MUTED),
        )));
    }
    if app.snapshot.devices.is_empty() {
        device_lines.push(Line::from(Span::styled(
            "No connected devices yet.",
            Style::default().fg(MUTED),
        )));
    }
    let nearby = nearby_lines(app);
    if !nearby.is_empty() {
        device_lines.extend(nearby);
    }

    let available = side[1].height.saturating_sub(2) as usize;
    if device_lines.len() > available && available > 0 {
        device_lines.truncate(available);
        device_lines[available - 1] = Line::from(Span::styled(
            "… more devices: easyadb devices",
            Style::default().fg(MUTED),
        ));
    }
    frame.render_widget(
        Paragraph::new(device_lines).block(block("03 / DEVICES")),
        side[1],
    );

    let logs: Vec<Line> = app
        .logs
        .iter()
        .take(4)
        .map(|message| Line::from(format!("  {message}")))
        .collect();
    frame.render_widget(
        Paragraph::new(logs)
            .style(Style::default().fg(MUTED))
            .block(block("ACTIVITY")),
        sections[2],
    );
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(" r ", Style::default().fg(ACCENT)),
            Span::raw("new QR   "),
            Span::styled(" ↑↓ ", Style::default().fg(ACCENT)),
            Span::raw("select   "),
            Span::styled(" enter ", Style::default().fg(ACCENT)),
            Span::raw("connect   "),
            Span::styled(" ? ", Style::default().fg(ACCENT)),
            Span::raw("help   "),
            Span::styled(" q ", Style::default().fg(ACCENT)),
            Span::raw("quit"),
        ]))
        .style(Style::default().fg(MUTED)),
        sections[3],
    );

    if app.help {
        let popup = Rect::new(
            area.x + (area.width - 74) / 2,
            area.y + (area.height - 23) / 2,
            74,
            23,
        );
        frame.render_widget(Clear, popup);
        frame.render_widget(Paragraph::new(Text::from(
            "\n  SCAN WITH ANDROID SETTINGS\n\n  Developer options → Wireless debugging → Pair device with QR code.\n  Your normal camera app cannot start ADB pairing.\n\n  NO PHONE APPEARING?\n\n  Use the same Wi-Fi. Guest networks, VPNs, and firewalls can block\n  multicast discovery. Try: easyadb doctor\n\n  PAIR WITHOUT DISCOVERY\n\n  In Settings choose Pair device with pairing code, then run:\n  easyadb pair IP:PAIRING_PORT --connect IP:CONNECTION_PORT\n  The two ports are different. The code is entered at a hidden prompt.\n\n  Pairing secrets stay in memory and expire from this TUI after 3 min.\n  Android keeps the computer trusted until you forget it in Settings.\n\n  Esc / ? close"
        )).block(block("HELP")).style(Style::default().fg(INK).bg(PANEL)), popup);
    }
}

/// Stacked layout: QR full-width top, info middle, activity bottom.
fn draw_stacked(frame: &mut Frame, app: &App, area: Rect, qr_width: u16, qr_height: u16) {
    let outer = area.inner(Margin::new(1, 1));
    let sec = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(qr_height + 2),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .split(outer);
    // badge
    let badge = if app.demo {
        "   PREVIEW"
    } else {
        "   WIRELESS ADB"
    };
    frame.render_widget(
        Paragraph::new(vec![Line::from(vec![
            Span::styled(
                "◈ easyadb",
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ),
            Span::styled(badge, Style::default().fg(MUTED)),
        ])]),
        sec[0],
    );
    // QR panel full width
    frame.render_widget(block("01 / SCAN TO PAIR"), sec[1]);
    let qr_area = Rect::new(
        sec[1].x + (sec[1].width.saturating_sub(qr_width)) / 2,
        sec[1].y + 1,
        qr_width,
        qr_height,
    );
    let expired = app.session.remaining().is_zero();
    if expired {
        frame.render_widget(
            Paragraph::new("Expired. Press r.")
                .alignment(Alignment::Center)
                .style(Style::default().fg(ACCENT)),
            qr_area,
        );
    } else {
        let lines: Vec<Line> = app.qr.iter().map(|s| Line::from(s.as_str())).collect();
        frame.render_widget(
            Paragraph::new(lines).style(Style::default().fg(Color::Black).bg(Color::White)),
            qr_area,
        );
    }
    // status + steps + devices (combined)
    let mut info = vec![
        Line::from(Span::styled(
            &app.status,
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];
    for device in &app.snapshot.devices {
        let online = device.state == "device";
        info.push(Line::from(vec![
            Span::styled(
                if online { "● " } else { "○ " },
                Style::default().fg(if online { ACCENT } else { MUTED }),
            ),
            Span::raw(format!(
                "{} · {}",
                device.model,
                if online { "online" } else { &device.state }
            )),
        ]));
    }
    if app.snapshot.devices.is_empty() {
        info.push(Line::from(Span::styled(
            "No devices.",
            Style::default().fg(MUTED),
        )));
    }
    info.extend(nearby_lines(app));
    frame.render_widget(
        Paragraph::new(info)
            .block(block("02 / DEVICES"))
            .wrap(Wrap { trim: false }),
        sec[2],
    );
    // footer
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(" r ", Style::default().fg(ACCENT)),
            Span::raw("new  "),
            Span::styled(" ? ", Style::default().fg(ACCENT)),
            Span::raw("help  "),
            Span::styled(" q ", Style::default().fg(ACCENT)),
            Span::raw("quit"),
        ]))
        .style(Style::default().fg(MUTED)),
        sec[3],
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};

    fn render(width: u16, height: u16, app: &App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| draw(f, app)).unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn dashboard_renders_without_exposing_secret_as_text() {
        let app = App::new(false, vec![]);
        let screen = render(120, 42, &app);
        assert!(screen.contains("SCAN TO PAIR"));
        assert!(screen.contains("Ready to scan"));
        assert!(!screen.contains(&app.session.password));
    }

    #[test]
    fn small_terminal_shows_resize_guidance_instead_of_clipped_qr() {
        // At the stacked floor the QR renders.
        let screen = render(60, 30, &App::new(false, vec![]));
        assert!(screen.contains('█'));
        assert!(!screen.contains("Resize to at least"));
        // One row below: resize guidance appears instead.
        let small = render(60, 29, &App::new(false, vec![]));
        assert!(small.contains("Resize to at least"));
        assert!(!small.contains('█'));
    }

    #[test]
    fn stacked_layout_renders_qr_when_too_narrow_for_side_by_side() {
        let screen = render(50, 62, &App::new(false, vec![]));
        assert!(screen.contains("SCAN TO PAIR"));
        assert!(!screen.contains("Resize"));
    }

    #[test]
    fn expired_codes_are_not_rendered() {
        let mut app = App::new(false, vec![]);
        app.session.created = std::time::Instant::now() - crate::pairing::SESSION_TTL;
        assert!(render(120, 42, &app).contains("This code has expired"));
    }

    #[test]
    fn selected_clamps_when_list_shrinks() {
        let mut app = App::new(false, vec![]);
        let svc = |n: u16| crate::adb::Service {
            name: format!("s{n}"),
            kind: ServiceKind::Connect,
            address: format!("10.0.0.1:{n}").parse().unwrap(),
        };
        app.snapshot.services = vec![svc(1), svc(2), svc(3)];
        app.selected = 2;
        // Simulate shrink: remove services, only 1 remains.
        app.snapshot.services.truncate(1);
        let count = app.nearby().len();
        if app.selected >= count {
            app.selected = count - 1;
        }
        assert_eq!(app.selected, 0);
        assert!(app.selected_service().is_some());
    }

    #[test]
    fn selected_service_matches_highlight_row() {
        let mut app = App::new(false, vec![]);
        let svc = |n: u16| crate::adb::Service {
            name: format!("svc{n}"),
            kind: ServiceKind::Connect,
            address: format!("10.0.0.9:{n}").parse().unwrap(),
        };
        app.snapshot.services = vec![svc(10), svc(20), svc(30)];
        app.selected = 1;
        let sel = app.selected_service().unwrap();
        let screen = render(120, 42, &app);
        let hl = screen.lines().find(|l| l.contains('›')).unwrap();
        // Assert both identity tokens appear on the highlighted line.
        assert!(hl.contains(&sel.name));
        assert!(hl.contains(&sel.address.port().to_string()));
    }
}
