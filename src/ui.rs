//! Drawing. Reads the App; the only state it touches is the lists' scroll positions.
//!
//! Colors are the terminal's 16 ANSI colors, so they follow its theme, and each one means
//! one thing (see the palette below). crossterm drops them when `NO_COLOR` is set; bold, dim
//! and reverse video still carry the structure then.

use std::env;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, List, ListItem, Paragraph, Wrap};

use std::path::Path;

use crate::app::{App, Link, Pack, Prompt, Transfer, View};
use crate::backend::{Outcome, Progress};
use crate::nearby::Device;

/// Keys, labels, the active pane, progress.
const ACCENT: Color = Color::Cyan;
/// Marked, picked, sent, open to everyone.
const GOOD: Color = Color::Green;
/// Contacts Only, declined, things to fix.
const WARN: Color = Color::Yellow;
/// Failures.
const BAD: Color = Color::Red;
/// Folders, as `ls` shows them.
const FOLDER: Color = Color::Blue;
/// URLs in the item list.
const LINK: Color = Color::Magenta;

const HELP: &[(&str, &str)] = &[
    ("j/k", "move"),
    ("space", "mark"),
    ("/", "filter"),
    ("tab", "nearby"),
    ("n", "label"),
    ("f", "files"),
    ("a", "add"),
    ("x/X", "remove/clear"),
    ("z", "zip"),
    ("enter", "send"),
    ("c", "cancel"),
    ("q", "quit"),
];
const NEARBY_HELP: &[(&str, &str)] = &[
    ("j/k", "move"),
    ("/", "filter"),
    ("tab", "receivers"),
    ("f", "files"),
    ("X", "clear"),
    ("c", "cancel"),
    ("q", "quit"),
];
const BROWSER_HELP: &[(&str, &str)] = &[
    ("j/k", "move"),
    ("←/→", "up/open"),
    ("space", "pick"),
    ("enter", "open or pick"),
    (".", "dotfiles"),
    ("~", "home"),
    ("esc", "done"),
];
const MAX_TRANSFER_ROWS: usize = 6;
const BAR_WIDTH: usize = 20;
/// The animation moves one cell per tick.
const TICK_MS: u128 = 100;
/// Cells between two packets in flight.
const PACKET_GAP: usize = 4;

pub fn draw(f: &mut Frame, app: &mut App) {
    let rows =
        (usize::from(app.pack.is_some()) + app.transfers.len()).min(MAX_TRANSFER_ROWS) as u16;
    let [top, transfers, status, help] = Layout::vertical([
        Constraint::Min(8),
        Constraint::Length(if rows == 0 { 0 } else { rows + 2 }),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(f.area());
    let items = items_list(app);
    if app.browser.is_some() {
        draw_browser(f, app, top, items);
    } else {
        draw_receivers(f, app, top, items);
    }
    draw_transfers(f, app, transfers);
    let status_style = if app.status_warn {
        Style::new().fg(WARN)
    } else {
        Style::new()
    };
    f.render_widget(
        Paragraph::new(app.status.as_str()).style(status_style),
        status,
    );
    f.render_widget(Paragraph::new(help_line(app)), help);
}

/// A bordered pane; the one that takes the keys has an accent border.
fn pane<'a>(title: impl Into<String>, active: bool) -> Block<'a> {
    let border = if active {
        Style::new().fg(ACCENT)
    } else {
        Style::new().dim()
    };
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(border)
        .title(Span::from(title.into()).bold())
}

/// The cursor row. Reverse video would turn every colored span into a block of its color,
/// so it gets a neutral background instead; without colors (`NO_COLOR`), reverse video.
fn highlight_style() -> Style {
    match env::var_os("NO_COLOR") {
        Some(v) if !v.is_empty() => Style::new().add_modifier(Modifier::REVERSED),
        _ => Style::new().bg(Color::DarkGray),
    }
}

fn highlighted(list: List<'_>) -> List<'_> {
    list.highlight_style(highlight_style())
        .highlight_symbol(Span::from("> ").fg(ACCENT).bold())
}

fn check(on: bool) -> Span<'static> {
    if on {
        "[x] ".fg(GOOD).bold()
    } else {
        "[ ] ".dim()
    }
}

fn mode_style(mode: &str) -> Style {
    match mode {
        "everyone" => Style::new().fg(GOOD),
        "contacts_only" => Style::new().fg(WARN),
        _ => Style::new().dim(),
    }
}

fn outcome_color(t: &Transfer) -> Color {
    match t.outcome {
        None => ACCENT,
        Some(Outcome::Sent) => GOOD,
        Some(Outcome::Canceled) => WARN,
        Some(Outcome::Failed) => BAD,
    }
}

/// Queued items: paths by file name (the full path is what gets sent), folders marked, URLs
/// in full. With zipping on, the title names the zip and URLs say they go beside it.
fn items_list(app: &App) -> List<'static> {
    let zipping = app.zip_name.is_some() && !app.paths().is_empty();
    let rows: Vec<ListItem<'static>> = app
        .items
        .iter()
        .map(|i| {
            if !i.starts_with('/') {
                let mut line = vec![Span::from(i.clone()).fg(LINK)];
                if zipping {
                    line.push("  (sent beside the zip)".dim());
                }
                return ListItem::new(Line::from(line));
            }
            let name = i.rsplit('/').next().unwrap_or(i).to_owned();
            match Path::new(i).is_dir() {
                true => ListItem::new(format!("{name}/").fg(FOLDER).bold()),
                false => ListItem::new(name),
            }
        })
        .collect();
    let title = match &app.zip_name {
        Some(name) => format!(" Items ({}) → {name}.zip ", app.items.len()),
        None => format!(" Items ({}) ", app.items.len()),
    };
    List::new(rows).block(pane(title, false))
}

fn draw_receivers(f: &mut Frame, app: &mut App, area: Rect, items: List<'static>) {
    let [left, right] =
        Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(area);
    let [details, items_area] = Layout::vertical([
        Constraint::Min(6),
        Constraint::Length(app.items.len().clamp(1, 6) as u16 + 2),
    ])
    .areas(right);
    match app.view {
        View::Receivers => {
            receiver_list(f, app, left);
            receiver_details(f, app, details);
        }
        View::Nearby => {
            nearby_list(f, app, left);
            device_details(f, app, details);
        }
    }
    f.render_widget(items, items_area);
}

/// ` Name (n) `, ` Name (shown/n match /q) `, or ` Name (scanning...) `.
fn list_title(name: &str, app: &App, shown: usize, total: usize) -> String {
    match (app.scanned, app.filter.is_empty()) {
        (false, _) => format!(" {name} (scanning...)"),
        (true, true) => format!(" {name} ({total})"),
        (true, false) => format!(" {name} ({shown}/{total} match /{})", app.filter),
    }
}

fn receiver_list(f: &mut Frame, app: &mut App, area: Rect) {
    let visible = app.visible();
    let mut title = list_title("Receivers", app, visible.len(), app.peers.len());
    let marked = app
        .peers
        .iter()
        .filter(|p| app.marked.contains(&p.id))
        .count();
    if marked > 0 {
        title += &format!(", {marked} marked");
    }
    title += " ";
    let rows: Vec<ListItem> = visible
        .iter()
        .map(|p| {
            let mut spans = vec![check(app.marked.contains(&p.id)), p.label.clone().bold()];
            if !p.mode.is_empty() {
                let mode = format!("  {}", p.mode.replace('_', " "));
                spans.push(Span::styled(mode, mode_style(&p.mode)));
            }
            if !p.interfaces.is_empty() {
                spans.push(format!("  {}", p.interfaces).dim());
            }
            let line = Line::from(spans);
            // Receivers that did not answer /Discover may not take a transfer.
            ListItem::new(if p.replied { line } else { line.dim() })
        })
        .collect();
    let note = match &app.scan_error {
        Some(e) => Span::from(format!(" {e} ")).fg(BAD),
        None => Span::from(app.scan_note.clone()).fg(WARN),
    };
    let list = highlighted(List::new(rows)).block(pane(title, true).title_bottom(note));
    f.render_stateful_widget(list, area, &mut app.peer_state);
}

fn receiver_details(f: &mut Frame, app: &App, area: Rect) {
    let (head, lines): (String, Vec<Line>) = match app.selected() {
        Some(p) => (
            format!(" {} ", p.label),
            p.info
                .iter()
                .map(|(k, v)| {
                    let value = match *k {
                        "mode" => Span::styled(v.replace('_', " "), mode_style(v)),
                        "error" => v.clone().fg(BAD),
                        _ => v.clone().into(),
                    };
                    Line::from(vec![format!("{k:<9}").fg(ACCENT), value])
                })
                .collect(),
        ),
        None => (
            " Details ".into(),
            vec![Line::from("no receiver selected".dim())],
        ),
    };
    let text = Paragraph::new(lines).wrap(Wrap { trim: false });
    f.render_widget(text.block(pane(head, false)), area);
}

/// Four signal bars, the strong ones lit.
fn signal(d: &Device) -> [Span<'static>; 2] {
    let glyphs: Vec<char> = "▂▄▆█".chars().collect();
    let (lit, unlit) = glyphs.split_at(d.bars());
    [
        lit.iter().collect::<String>().fg(ACCENT),
        unlit.iter().collect::<String>().dim(),
    ]
}

/// Everything decoded but the AirDrop bit, which has its own badge.
fn status(d: &Device) -> String {
    d.messages
        .iter()
        .flat_map(|m| m.details.iter().chain(&m.unverified))
        .filter(|s| !s.starts_with("AirDrop receiving"))
        .cloned()
        .collect::<Vec<_>>()
        .join(", ")
}

fn nearby_list(f: &mut Frame, app: &mut App, area: Rect) {
    let visible = app.visible_nearby();
    let title = list_title(
        "Nearby over Bluetooth",
        app,
        visible.len(),
        app.nearby.len(),
    ) + " ";
    let rows: Vec<ListItem> = visible
        .iter()
        .map(|d| {
            let mut spans = Vec::from(signal(d));
            spans.push(format!(" {:>4} dBm  ", d.rssi).dim());
            spans.push(d.kind.clone().bold());
            match d.airdrop {
                Some(true) => spans.push("  AirDrop on".fg(GOOD)),
                Some(false) => spans.push("  AirDrop off".dim()),
                None => {}
            }
            let status = status(d);
            if !status.is_empty() {
                spans.push(format!("  {status}").dim());
            }
            ListItem::new(Line::from(spans))
        })
        .collect();
    let list = highlighted(List::new(rows)).block(pane(title, true));
    f.render_stateful_widget(list, area, &mut app.nearby_state);
}

fn device_details(f: &mut Frame, app: &App, area: Rect) {
    let Some(d) = app.selected_device() else {
        let empty = Paragraph::new("no device selected".dim());
        return f.render_widget(empty.block(pane(" Details ", false)), area);
    };
    let row = |k: &str, v: Span<'static>| Line::from(vec![format!("{k:<9}").fg(ACCENT), v]);
    let mut lines = vec![
        row("signal", format!("{} dBm, {}", d.rssi, d.range()).into()),
        row(
            "airdrop",
            match d.airdrop {
                Some(true) => "receiving on".fg(GOOD),
                Some(false) => "receiving off".into(),
                None => "not said".dim(),
            },
        ),
        row("id", Span::from(format!("{} (random, rotates)", d.id))),
        Line::default(),
    ];
    for m in &d.messages {
        let mut spans = vec![format!("{} ", m.name).fg(ACCENT)];
        if !m.details.is_empty() {
            spans.push(m.details.join(", ").into());
        }
        if !m.unverified.is_empty() {
            let sep = if m.details.is_empty() { "" } else { ", " };
            spans.push(format!("{sep}{} (unverified)", m.unverified.join(", ")).dim());
        }
        lines.push(Line::from(spans));
    }
    lines.push(Line::default());
    lines.push(Line::from(
        "Bluetooth sightings cannot be matched to AirDrop receivers, and Apple devices do not \
         broadcast their names."
            .dim(),
    ));
    let text = Paragraph::new(lines).wrap(Wrap { trim: false });
    f.render_widget(text.block(pane(format!(" {} ", d.kind), false)), area);
}

fn draw_browser(f: &mut Frame, app: &mut App, area: Rect, items: List<'static>) {
    let Some(b) = app.browser.as_mut() else {
        return;
    };
    let [left, right] =
        Layout::horizontal([Constraint::Percentage(60), Constraint::Percentage(40)]).areas(area);
    let rows: Vec<ListItem> = b
        .entries
        .iter()
        .map(|e| {
            let mark = match e.is_parent() {
                true => "    ".into(),
                false => check(app.items.contains(&e.canon)),
            };
            ListItem::new(Line::from(match e.is_dir {
                true => vec![mark, format!("{}/", e.name).fg(FOLDER).bold()],
                false => vec![
                    mark,
                    e.name.clone().into(),
                    format!("  {}", human(e.size)).dim(),
                ],
            }))
        })
        .collect();
    // Two border corners and two spaces around the title.
    let path = tail(
        &b.dir.display().to_string(),
        left.width.saturating_sub(4).into(),
    );
    let error = Span::from(b.error.clone().unwrap_or_default()).fg(BAD);
    let block = pane(format!(" {path} "), true).title_bottom(error);
    f.render_stateful_widget(
        highlighted(List::new(rows)).block(block),
        left,
        &mut b.state,
    );
    f.render_widget(items, right);
}

fn pack_row(p: &Pack) -> ListItem<'_> {
    let mut line = vec![p.name.clone().bold(), "  ".into()];
    match &p.result {
        None => line.extend([
            "zipping...".fg(ACCENT),
            format!("  {}s", p.started.elapsed().as_secs()).dim(),
        ]),
        Some(Ok(size)) => line.push(format!("zipped, {}", human(*size)).fg(GOOD)),
        Some(Err(e)) if e == "canceled" => line.push("zipping canceled".fg(WARN)),
        Some(Err(e)) => line.push(format!("zipping failed: {e}").fg(BAD)),
    }
    ListItem::new(Line::from(line))
}

/// Our antenna, BAR_WIDTH cells of air, the receiver's antenna. What it draws is real: the
/// backend's stage, and the bytes received piled up at the receiver's end. Only the motion
/// (waves, packets) is decoration; it runs on our clock, so it does not prove bytes flow.
fn channel(
    link: Link,
    progress: Option<Progress>,
    outcome: Option<Outcome>,
    tick: u64,
) -> Vec<Span<'static>> {
    let (w, t) = (BAR_WIDTH, tick as usize);
    let have = progress.map_or(0, |(done, total)| bar(done, total, w));
    let air = |i: usize| -> Span<'static> {
        match (outcome, link) {
            (Some(Outcome::Sent), _) => "━".fg(GOOD),
            (Some(o), _) if i == w / 2 => "╳".fg(if o == Outcome::Canceled { WARN } else { BAD }),
            (Some(_), _) => "·".dim(),
            // Waves that die out before they reach anyone.
            (None, Link::Connecting) if i < w / 2 && i % 6 == t % 6 => ")".fg(ACCENT),
            (None, Link::Connecting) => " ".into(),
            (None, Link::Waiting) => "·".dim(),
            (None, Link::Sending) if i >= w - have => "━".fg(ACCENT),
            (None, Link::Sending) if i % PACKET_GAP == t % PACKET_GAP => "•".fg(ACCENT).bold(),
            (None, Link::Sending) => "·".dim(),
        }
    };
    let (mine, theirs) = match (outcome, link) {
        (Some(Outcome::Sent), _) => ("Y".fg(GOOD), "Y".fg(GOOD)),
        (Some(_), _) => ("Y".dim(), "Y".dim()),
        // The receiver's prompt is up: a question blinking at their end.
        (None, Link::Waiting) if t / 5 % 2 == 1 => ("Y".fg(ACCENT).bold(), "?".fg(ACCENT).bold()),
        (None, Link::Connecting) => ("Y".fg(ACCENT).bold(), "Y".dim()),
        (None, _) => ("Y".fg(ACCENT).bold(), "Y".fg(ACCENT)),
    };
    std::iter::once(mine)
        .chain((0..w).map(air))
        .chain([theirs])
        .collect()
}

fn draw_transfers(f: &mut Frame, app: &App, area: Rect) {
    let packs = app.pack.iter().map(pack_row);
    let width = |name: &str| Span::from(name).width();
    // Names padded to one width, so the antennas line up.
    let names = app.transfers.iter().map(|t| width(&t.name)).max();
    let rows: Vec<ListItem> = packs
        .chain(app.transfers.iter().map(|t| {
            let pad = names.unwrap_or(0) - width(&t.name) + 2;
            let tick = (t.started.elapsed().as_millis() / TICK_MS) as u64;
            let mut line = vec![t.name.clone().bold(), " ".repeat(pad).into()];
            line.extend(channel(t.link, t.progress, t.outcome, tick));
            line.extend(["  ".into(), t.state.clone().fg(outcome_color(t))]);
            if t.running() {
                line.push(format!("  {}s", t.started.elapsed().as_secs()).dim());
            }
            if let Some((done, total)) = t.progress {
                let pct = (done.saturating_mul(100) / total).min(100);
                line.extend([
                    format!("  {pct:>3}%").bold(),
                    format!("  {} of {}", human(done), human(total)).dim(),
                ]);
            }
            ListItem::new(Line::from(line))
        }))
        .collect();
    f.render_widget(List::new(rows).block(pane(" Transfers ", false)), area);
}

fn help_line(app: &App) -> Line<'_> {
    let prompt = if app.browser.is_some() {
        None
    } else {
        app.prompt
    };
    if let Some(p) = prompt {
        let (label, text) = match p {
            Prompt::Add => ("add path or URL: ", &app.add_buf),
            Prompt::Filter => ("filter: ", &app.filter),
            Prompt::Zip => ("zip name: ", &app.zip_buf),
            Prompt::Label => ("label: ", &app.label_buf),
        };
        return Line::from(vec![
            label.fg(ACCENT).bold(),
            text.as_str().into(),
            "_".fg(ACCENT),
            "   enter ok  esc cancel".dim(),
        ]);
    }
    let keys = match (app.browser.is_some(), app.view) {
        (true, _) => BROWSER_HELP,
        (false, View::Nearby) => NEARBY_HELP,
        (false, View::Receivers) => HELP,
    };
    let spans: Vec<Span> = keys
        .iter()
        .flat_map(|(key, what)| {
            [
                " ".into(),
                key.fg(ACCENT).bold(),
                " ".into(),
                what.dim(),
                " ".into(),
            ]
        })
        .collect();
    Line::from(spans)
}

/// Filled cells of a `width`-cell progress bar.
fn bar(done: u64, total: u64, width: usize) -> usize {
    if total == 0 {
        return 0;
    }
    let filled = u128::from(done.min(total)) * width as u128 / u128::from(total);
    filled as usize
}

/// Decimal units, as Finder shows them.
pub fn human(bytes: u64) -> String {
    match bytes {
        0..1_000 => format!("{bytes} B"),
        1_000..1_000_000 => format!("{:.1} KB", bytes as f64 / 1e3),
        1_000_000..1_000_000_000 => format!("{:.1} MB", bytes as f64 / 1e6),
        _ => format!("{:.2} GB", bytes as f64 / 1e9),
    }
}

/// `s` if it fits in `max` characters, else `...` and its end: the end of a path is the part
/// that tells folders apart.
fn tail(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        return s.to_owned();
    }
    let keep = max.saturating_sub(3);
    format!(
        "...{}",
        chars[chars.len() - keep..].iter().collect::<String>()
    )
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::mpsc;

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use serde_json::json;

    use super::*;
    use crate::backend::{Backend, Msg};
    use crate::testutil::{fake_backend, recv};

    fn app(dir: &std::path::Path) -> App {
        let (tx, _rx) = mpsc::channel();
        App::new(
            Backend::new("/nonexistent/airdrop"),
            tx,
            fs::canonicalize(dir).unwrap(),
        )
    }

    fn render_buffer(app: &mut App, width: u16, height: u16) -> Buffer {
        let mut t = Terminal::new(TestBackend::new(width, height)).unwrap();
        t.draw(|f| draw(f, app)).unwrap();
        t.backend().buffer().clone()
    }

    fn text(buf: &Buffer) -> String {
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    + "\n"
            })
            .collect()
    }

    fn render(app: &mut App, width: u16, height: u16) -> String {
        text(&render_buffer(app, width, height))
    }

    /// Foreground color of the first cell of the first occurrence of `needle`.
    fn fg_of(buf: &Buffer, needle: &str) -> Color {
        for y in 0..buf.area.height {
            let row: Vec<&str> = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
            let line = row.concat();
            if let Some(byte) = line.find(needle) {
                let x = line[..byte].chars().count() as u16;
                return buf[(x, y)].fg;
            }
        }
        panic!("{needle:?} not on screen:\n{}", text(buf));
    }

    fn press(app: &mut App, code: KeyCode) {
        app.key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    #[test]
    fn formats_sizes() {
        assert_eq!(human(512), "512 B");
        assert_eq!(human(1_500), "1.5 KB");
        assert_eq!(human(2_500_000), "2.5 MB");
        assert_eq!(human(4_500_000_000), "4.50 GB");
    }

    #[test]
    fn keeps_the_end_of_long_paths() {
        assert_eq!(tail("/a/b", 10), "/a/b");
        assert_eq!(tail("/a/b/c/d", 6), "...c/d");
        assert_eq!(tail("/a/b", 2), "...");
        assert_eq!(tail("/é/ü/ö", 5), ".../ö");
    }

    #[test]
    fn channel_draws_the_stage_and_piles_bytes_at_the_receiver() {
        let frame = |link, progress, outcome, tick| -> String {
            let spans = channel(link, progress, outcome, tick);
            spans.iter().map(|s| s.content.as_ref()).collect()
        };
        let running = [Link::Connecting, Link::Waiting, Link::Sending];
        let ended = [Outcome::Sent, Outcome::Canceled, Outcome::Failed];
        // Every frame is as wide, so the rows of parallel transfers stay aligned.
        for tick in 0..12 {
            for link in running {
                assert_eq!(frame(link, Some((3, 10)), None, tick).chars().count(), 22);
            }
            for o in ended {
                let f = frame(Link::Sending, None, Some(o), tick);
                assert_eq!(f.chars().count(), 22);
            }
        }
        let sending = |tick| frame(Link::Sending, Some((3, 10)), None, tick);
        assert_eq!(sending(0), "Y•···•···•···•·━━━━━━Y");
        assert_eq!(sending(1), "Y·•···•···•···•━━━━━━Y");
        let done = frame(Link::Sending, Some((10, 10)), None, 3);
        assert_eq!(done, format!("Y{}Y", "━".repeat(20)));
        let connecting = frame(Link::Connecting, None, None, 1);
        assert_eq!(connecting, format!("Y )     ){}Y", " ".repeat(12)));
        assert!(frame(Link::Waiting, None, None, 0).ends_with("·Y"));
        assert!(frame(Link::Waiting, None, None, 5).ends_with("·?"));
        let failed = frame(Link::Sending, None, Some(Outcome::Failed), 0);
        assert_eq!(failed, "Y··········╳·········Y");
    }

    #[test]
    fn fills_the_bar_proportionally() {
        assert_eq!(bar(0, 10, 20), 0);
        assert_eq!(bar(3, 10, 20), 6);
        assert_eq!(bar(10, 10, 20), 20);
        assert_eq!(bar(15, 10, 20), 20);
        assert_eq!(bar(5, 0, 20), 0);
        assert_eq!(bar(u64::MAX, u64::MAX, 20), 20);
    }

    #[test]
    fn shows_scanning_until_the_first_scan() {
        let tmp = tempfile::tempdir().unwrap();
        let mut a = app(tmp.path());
        let screen = render(&mut a, 100, 20);
        assert!(screen.contains("Receivers (scanning...)"));
        assert!(screen.contains("no receiver selected"));
        assert!(screen.contains("f files"));
    }

    #[test]
    fn shows_receivers_marks_and_details_in_color() {
        let tmp = tempfile::tempdir().unwrap();
        let mut a = app(tmp.path());
        a.on_msg(Msg::Scan(Ok(json!({
            "peers": [
                {"id": "a", "name": "Fake iPhone", "mode": "everyone", "raw": {"discover": {}},
                 "media": {"video_codecs": [{"name": "HEVC"}]}},
                {"id": "b", "mode": "contacts_only", "raw": {"discover": {}}},
                {"id": "c", "raw": {"discover": null}, "discover_error": "timed out"}
            ],
            "likely_hiding": 2
        }))));
        press(&mut a, KeyCode::Char(' '));
        let buf = render_buffer(&mut a, 120, 20);
        let screen = text(&buf);
        assert!(screen.contains("Receivers (3), 1 marked"), "{screen}");
        assert!(screen.contains("> [x] Fake iPhone  everyone"));
        assert!(screen.contains("[ ] (no reply)"));
        assert!(screen.contains("video    HEVC"));
        assert_eq!(fg_of(&buf, "[x]"), GOOD);
        assert_eq!(fg_of(&buf, "everyone"), GOOD);
        assert_eq!(fg_of(&buf, "contacts only"), WARN);
        assert_eq!(fg_of(&buf, "video"), ACCENT);
        assert_eq!(fg_of(&buf, "2 likely hiding (Contacts Only)"), WARN);
    }

    #[test]
    fn scan_errors_and_warnings_stand_out() {
        let tmp = tempfile::tempdir().unwrap();
        let mut a = app(tmp.path());
        a.on_msg(Msg::Scan(Err("no Bluetooth access".into())));
        a.add_items(["nope.txt".to_owned()]);
        let buf = render_buffer(&mut a, 100, 20);
        assert_eq!(fg_of(&buf, "no Bluetooth access"), BAD);
        assert_eq!(fg_of(&buf, "nope.txt: no such file"), WARN);
    }

    #[test]
    fn shows_filter_prompt_and_match_count() {
        let tmp = tempfile::tempdir().unwrap();
        let mut a = app(tmp.path());
        a.on_msg(Msg::Scan(Ok(
            json!({"peers": [{"id": "a", "name": "Alice"}, {"id": "b", "name": "Bob"}]}),
        )));
        press(&mut a, KeyCode::Char('/'));
        press(&mut a, KeyCode::Char('b'));
        let screen = render(&mut a, 100, 20);
        assert!(screen.contains("Receivers (1/2 match /b)"));
        assert!(screen.contains("filter: b_"));
    }

    #[test]
    fn shows_browser_with_picks_and_the_end_of_the_path() {
        let tmp = tempfile::tempdir().unwrap();
        let deep = tmp
            .path()
            .join("a-rather-long-folder-name/and-another-one/photos");
        fs::create_dir_all(deep.join("raw")).unwrap();
        fs::write(deep.join("cat.heic"), vec![0; 2_500]).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut a = App::new(Backend::new("/x"), tx, fs::canonicalize(&deep).unwrap());
        press(&mut a, KeyCode::Char('f'));
        press(&mut a, KeyCode::Char('j'));
        press(&mut a, KeyCode::Char('j'));
        press(&mut a, KeyCode::Char(' '));
        a.add_items(["https://example.com".to_owned()]);
        let buf = render_buffer(&mut a, 80, 16);
        let screen = text(&buf);
        assert!(
            screen.contains("...") && screen.contains("and-another-one/photos "),
            "{screen}"
        );
        assert!(screen.contains("> [x] cat.heic  2.5 KB"));
        assert!(screen.contains("Items (2)"));
        assert!(screen.contains("space pick"));
        assert_eq!(fg_of(&buf, "raw/"), FOLDER);
        assert_eq!(fg_of(&buf, "https://example.com"), LINK);
    }

    #[test]
    fn shows_transfer_progress() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = fake_backend(
            tmp.path(),
            r#"echo '{"event":"progress","data":{"BytesCopied":3000000,"TotalBytes":10000000}}' >&2
exec sleep 30"#,
        );
        let (tx, rx) = mpsc::channel();
        let mut a = App::new(Backend::new(bin), tx, fs::canonicalize(tmp.path()).unwrap());
        a.on_msg(Msg::Scan(Ok(
            json!({"peers": [{"id": "a", "name": "Fake iPhone"}]}),
        )));
        a.add_items(["https://example.com".to_owned()]);
        press(&mut a, KeyCode::Enter);
        a.on_msg(recv(&rx));
        let buf = render_buffer(&mut a, 100, 20);
        a.cancel();
        let screen = text(&buf);
        assert!(screen.contains("Fake iPhone  Y"), "{screen}");
        // 30% of 20 cells piled up at the receiver's antenna.
        assert!(screen.contains("━━━━━━Y  sending"), "{screen}");
        assert!(!screen.contains("━━━━━━━Y"), "{screen}");
        assert!(screen.contains(" 30%  3.0 MB of 10.0 MB"));
        assert!(screen.contains("AirDrop code"));
        assert_eq!(fg_of(&buf, "sending"), ACCENT);
        assert_eq!(fg_of(&buf, "━"), ACCENT);
    }

    #[test]
    fn colors_each_transfer_by_how_it_ended() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = fake_backend(
            tmp.path(),
            r#"case "$*" in
  *"--send a "*) echo '{"outcome":"finished","items":["x"]}' ;;
  *"--send b "*) echo '{"outcome":"canceled"}'; exit 3 ;;
  *) echo '{"outcome":"failed","stage":"connecting","error":{"E":{"description":"boom"}}}'; exit 1 ;;
esac"#,
        );
        let (tx, rx) = mpsc::channel();
        let mut a = App::new(Backend::new(bin), tx, fs::canonicalize(tmp.path()).unwrap());
        a.on_msg(Msg::Scan(Ok(json!({"peers": [
            {"id": "a", "name": "Alice"}, {"id": "b", "name": "Bob"}, {"id": "c", "name": "Carol"}
        ]}))));
        a.add_items(["https://example.com".to_owned()]);
        for _ in 0..3 {
            press(&mut a, KeyCode::Char(' '));
            press(&mut a, KeyCode::Char('j'));
        }
        press(&mut a, KeyCode::Enter);
        let mut done = 0;
        while done < 3 {
            let m = recv(&rx);
            done += matches!(m, Msg::Done { .. }) as usize;
            a.on_msg(m);
        }
        let buf = render_buffer(&mut a, 100, 24);
        assert_eq!(fg_of(&buf, "sent 1 item(s)"), GOOD);
        assert_eq!(fg_of(&buf, "declined or canceled"), WARN);
        assert_eq!(fg_of(&buf, "failed at connecting: boom"), BAD);
    }

    #[test]
    fn shows_the_zip_name_and_zipping() {
        let tmp = tempfile::tempdir().unwrap();
        let docs = tmp.path().join("Docs");
        fs::create_dir(&docs).unwrap();
        let tools = tmp.path().join("tools");
        fs::create_dir(&tools).unwrap();
        let slow = crate::archive::Tools {
            cp: fake_backend(&tools, "exec sleep 30"),
            ..Default::default()
        };
        let (tx, _rx) = mpsc::channel();
        let mut a = App::new(
            Backend::new("/x"),
            tx,
            fs::canonicalize(tmp.path()).unwrap(),
        );
        a.on_msg(Msg::Scan(Ok(
            json!({"peers": [{"id": "a", "name": "Alice"}]}),
        )));
        a.add_items([docs.display().to_string(), "https://example.com".into()]);
        let buf = render_buffer(&mut a, 100, 20);
        assert!(text(&buf).contains("Items (2) "));
        assert_eq!(fg_of(&buf, "Docs/"), FOLDER);

        press(&mut a, KeyCode::Char('z'));
        let screen = render(&mut a, 100, 20);
        assert!(screen.contains("zip name: Docs_"), "{screen}");
        a.zip_buf = "Trip".into();
        press(&mut a, KeyCode::Enter);
        a.set_tools(slow);
        press(&mut a, KeyCode::Enter);
        let buf = render_buffer(&mut a, 100, 20);
        a.cancel();
        let screen = text(&buf);
        assert!(screen.contains("Items (2) → Trip.zip"), "{screen}");
        assert!(screen.contains("https://example.com  (sent beside the zip)"));
        assert!(screen.contains("Trip.zip  zipping..."));
        assert_eq!(fg_of(&buf, "zipping..."), ACCENT);
    }

    #[test]
    fn nearby_view_shows_signal_state_and_details() {
        let tmp = tempfile::tempdir().unwrap();
        let mut a = app(tmp.path());
        a.on_msg(Msg::Scan(Ok(json!({"peers": [], "ble": [
            {"id": "8D5F", "kind": "iPhone, iPad, Mac or Watch", "rssi": -58, "airdrop": true,
             "messages": [{"name": "nearby info",
                           "details": ["AirDrop receiving on", "screen on"],
                           "unverified": ["Wi-Fi on"]}]},
            {"id": "77AA", "kind": "AirPods", "rssi": -81, "airdrop": false, "messages": []}
        ]}))));
        press(&mut a, KeyCode::Tab);
        let buf = render_buffer(&mut a, 220, 20);
        let screen = text(&buf);
        assert!(screen.contains("Nearby over Bluetooth (2)"), "{screen}");
        assert!(
            screen.contains(
                "▂▄▆█  -58 dBm  iPhone, iPad, Mac or Watch  AirDrop on  screen on, Wi-Fi on"
            ),
            "{screen}"
        );
        assert!(screen.contains("AirPods  AirDrop off"));
        assert!(screen.contains("-58 dBm, within AirDrop range"));
        assert!(
            screen.contains("nearby info AirDrop receiving on, screen on, Wi-Fi on (unverified)")
        );
        assert!(screen.contains("tab receivers"));
        assert_eq!(fg_of(&buf, "AirDrop on"), GOOD);
    }

    #[test]
    fn the_label_prompt_is_shown() {
        let tmp = tempfile::tempdir().unwrap();
        let mut a = app(tmp.path());
        a.on_msg(Msg::Scan(Ok(
            json!({"peers": [{"id": "h", "raw": {"discover": {}}}]}),
        )));
        press(&mut a, KeyCode::Char('n'));
        a.label_buf = "Mum".into();
        assert!(render(&mut a, 100, 20).contains("label: Mum_"));
    }
}
