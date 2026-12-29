//! Drawing. Reads the App; the only state it touches is the lists' scroll positions.
//!
//! Colors are the terminal's 16 ANSI colors, so they follow its theme, and each one means
//! one thing (see the palette below); the cursor row's background is computed from the
//! theme's (`palette`). crossterm drops them when `NO_COLOR` is set; bold, dim and reverse
//! video still carry the structure then.

use std::env;
use std::sync::OnceLock;
use std::time::SystemTime;

use ratatui::Frame;
use ratatui::layout::{Constraint, Flex, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Clear, List, ListItem, ListState, Padding, Paragraph, Wrap,
};

use std::path::Path;

use crate::app::{App, Link, Pack, Prompt, START_HINT, Transfer, View};
use crate::backend::Outcome;
use crate::nearby::Device;

/// Labels, keys, progress: no hue, the terminal's own text color, set apart by bold.
const ACCENT: Color = Color::Reset;
/// Marked, picked, sent, open to everyone.
const GOOD: Color = Color::Green;
/// Contacts Only, declined, things to fix.
const WARN: Color = Color::Yellow;
/// Failures.
const BAD: Color = Color::Red;
/// Folders, as `ls` shows them.
const FOLDER: Color = Color::Blue;

// Each box lists the keys that act on it in its bottom border, in order of importance: a
// box too narrow for all of them shows the first ones. `c` is listed by the transfer window,
// the only place it does something.
const RECEIVERS_KEYS: &[(&str, &str)] = &[
    ("j/k", "move"),
    ("space", "mark"),
    ("/", "filter"),
    ("tab", "nearby"),
    ("n", "label"),
    ("q", "quit"),
];
const ITEMS_KEYS: &[(&str, &str)] = &[
    ("f", "files"),
    ("u", "url"),
    ("z", "zip"),
    ("enter", "send"),
    ("x/X", "remove/clear"),
];
const NEARBY_KEYS: &[(&str, &str)] = &[
    ("j/k", "move"),
    ("/", "filter"),
    ("tab", "receivers"),
    ("q", "quit"),
];
const NEARBY_ITEMS_KEYS: &[(&str, &str)] = &[("f", "files"), ("u", "url"), ("X", "clear")];
const DETAILS_KEYS: &[(&str, &str)] = &[("J/K", "scroll")];
const BROWSER_KEYS: &[(&str, &str)] = &[
    ("j/k", "move"),
    ("←/→", "up/open"),
    (".", "dotfiles"),
    ("t", "newest"),
    ("~", "home"),
];
const BROWSER_ITEMS_KEYS: &[(&str, &str)] = &[("space", "pick"), ("esc", "done")];
const FILTER_FIELD: &str = " filter: ";
const PROMPT_KEYS: &[(&str, &str)] = &[("enter", "ok"), ("esc", "cancel")];
const SENDING_KEYS: &[(&str, &str)] = &[("c", "cancel"), ("q", "quit")];
/// The longest a running transfer's text gets, after its channel; the window keeps room for it.
const WIDEST_STAGE: &str = "waiting for them to accept...  9999s  100%";
/// The same for the zip, after its name.
const WIDEST_ZIPPING: &str = "  zipping...  9999s";
const BAR_WIDTH: usize = 10;
/// The animation moves one cell per tick.
const TICK_MS: u128 = 100;

pub fn draw(f: &mut Frame, app: &mut App) {
    // No message, no row: the boxes reach the bottom of the terminal. A long one wraps, up to
    // three rows: a batch's verdict names every receiver.
    // ponytail: rows counted with our word wrap; ratatui's may take one more and clip the end.
    let width = usize::from(f.area().width).max(1);
    let status_rows: usize = wrap_words(app.shown_status(), width)
        .iter()
        .map(|l| Span::from(l.as_str()).width().div_ceil(width).max(1))
        .sum();
    let status_rows = status_rows.min(3) as u16;
    let [top, status] =
        Layout::vertical([Constraint::Min(8), Constraint::Length(status_rows)]).areas(f.area());
    draw_receivers(f, app, top, items_list(app));
    if app.browser.is_some() {
        // Floats over the receivers, which stay in sight around it, dimmed.
        f.buffer_mut()
            .set_style(top, Style::new().add_modifier(Modifier::DIM));
        let float = top.centered(Constraint::Percentage(80), Constraint::Percentage(80));
        f.render_widget(Clear, float);
        draw_browser(f, app, float, items_list(app));
    }
    if app.sending() {
        draw_sending(f, app, top);
    }
    let status_style = if app.status_warn {
        Style::new().fg(WARN)
    } else {
        Style::new()
    };
    f.render_widget(
        Paragraph::new(app.shown_status())
            .wrap(Wrap { trim: true })
            .style(status_style),
        status,
    );
    draw_naming(f, app, top.union(status));
}

/// The zip or label prompt, floating in the middle of `area`, which it dims.
fn draw_naming(f: &mut Frame, app: &App, area: Rect) {
    // What follows the text: the zip's extension, which the name gets anyway.
    let (title, field, text, after) = match app.prompt {
        Some(Prompt::Zip) => (
            " Send everything as one zip ",
            "zip name: ",
            &app.zip_buf,
            ".zip",
        ),
        Some(Prompt::Label) => (" Name this receiver ", "label: ", &app.label_buf, ""),
        Some(Prompt::Url) => (" Send a URL ", "url: ", &app.url_buf, ""),
        _ => return,
    };
    f.buffer_mut()
        .set_style(area, Style::new().add_modifier(Modifier::DIM));
    let float = area.centered(Constraint::Length(60), Constraint::Length(3));
    f.render_widget(Clear, float);
    // Borders, the field's name, the cursor and the extension; the end of a long text, where
    // the typing happens, stays in sight.
    let room = usize::from(float.width).saturating_sub(field.len() + after.len() + 3);
    let shown = tail(text, room);
    let line = Line::from(vec![
        field.fg(ACCENT).bold(),
        shown.clone().into(),
        after.dim(),
    ]);
    let block = pane(title).title_bottom(keys_line(PROMPT_KEYS, usize::MAX).right_aligned());
    f.render_widget(Paragraph::new(line).block(block), float);
    // The terminal's own cursor, not a drawn `_`: a `_` typed in the text must show as one.
    let x = float.x + 1 + (field.len() + Span::from(shown).width()) as u16;
    f.set_cursor_position((x, float.y + 1));
}

/// A bordered pane.
fn pane<'a>(title: impl Into<String>) -> Block<'a> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .title(Span::from(title.into()).bold())
}

/// ` key what ` for each of `keys` that fits in `room` cells, in order: the first that does
/// not fit ends the list, so the most important keys stay.
fn keys_line(keys: &[(&'static str, &'static str)], room: usize) -> Line<'static> {
    let mut line = Line::default();
    for (key, what) in keys {
        let entry: [Span; 5] = [
            " ".into(),
            key.fg(ACCENT).bold(),
            " ".into(),
            what.dim(),
            " ".into(),
        ];
        if line.width() + entry.iter().map(Span::width).sum::<usize>() > room {
            break;
        }
        line.spans.extend(entry);
    }
    line
}

/// Writes `keys` into the bottom border of the box drawn on `area`, from its left corner,
/// leaving `reserve` cells for what the box says at the right of that border.
fn border_keys(f: &mut Frame, area: Rect, keys: &[(&'static str, &'static str)], reserve: usize) {
    let room = usize::from(area.width.saturating_sub(2)).saturating_sub(reserve);
    border_line(f, area, keys_line(keys, room));
}

fn border_line(f: &mut Frame, area: Rect, line: Line<'static>) {
    let row = Rect::new(
        area.x + 1,
        area.bottom().saturating_sub(1),
        area.width.saturating_sub(2),
        1,
    );
    f.render_widget(Paragraph::new(line), row);
}

/// The cursor row, as lazygit draws it on light themes: bold, on the background tinted blue
/// (`palette`), or on index 8 where the terminal did not tell its background. Reverse video
/// would turn every colored span into a block of its color; without colors (`NO_COLOR`),
/// reverse video.
fn highlight_style() -> Style {
    match env::var_os("NO_COLOR") {
        Some(v) if !v.is_empty() => Style::new().add_modifier(Modifier::REVERSED),
        _ => Style::new()
            .bg(SELECTION.get().copied().unwrap_or(Color::DarkGray))
            .add_modifier(Modifier::BOLD),
    }
}

static SELECTION: OnceLock<Color> = OnceLock::new();

/// Sets the cursor row's background for the run (`palette::selection`).
pub fn set_selection((r, g, b): (u8, u8, u8)) {
    let _ = SELECTION.set(Color::Rgb(r, g, b));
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
                let mut line = vec![Span::from(i.clone()).underlined()];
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
    let title = match (&app.zip_name, zipping) {
        (Some(name), true) => format!(" Items to send ({}) → {name}.zip ", app.items.len()),
        _ => format!(" Items to send ({}) ", app.items.len()),
    };
    List::new(rows).block(pane(title))
}

fn draw_receivers(f: &mut Frame, app: &mut App, area: Rect, items: List<'static>) {
    let [left, right] =
        Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(area);
    // A third for the queue, which can be long; Details has a handful of lines. Fixed, so
    // adding an item does not move the boxes.
    let [details, items_area] =
        Layout::vertical([Constraint::Ratio(2, 3), Constraint::Ratio(1, 3)]).areas(right);
    let items_keys = match app.view {
        View::Receivers => {
            receiver_list(f, app, left);
            receiver_details(f, app, details);
            ITEMS_KEYS
        }
        View::Nearby => {
            nearby_list(f, app, left);
            device_details(f, app, details);
            NEARBY_ITEMS_KEYS
        }
    };
    // Under the floating browser, which says it in its own items pane.
    let how = match app.browser {
        Some(_) => None,
        None => Some("f for files, u for a URL, or drop them here"),
    };
    draw_items(f, app, items_area, items, how);
    border_keys(f, items_area, items_keys, 0);
}

/// The items pane; empty, it says how to fill it from where it is drawn, centered.
fn draw_items(f: &mut Frame, app: &mut App, area: Rect, items: List<'static>, how: Option<&str>) {
    // Scrolled to the end of a queue longer than the box: the newest items, the one `x`
    // removes among them. Selected without a highlight, only to scroll.
    let mut end = ListState::default().with_selected(app.items.len().checked_sub(1));
    f.render_stateful_widget(items, area, &mut end);
    if let Some(how) = how.filter(|_| app.items.is_empty()) {
        hint(f, area, how);
    }
}

/// What an empty pane says, centered in dim italics.
fn hint(f: &mut Frame, area: Rect, text: impl Into<String>) {
    let [middle] = Layout::vertical([Constraint::Length(1)])
        .flex(Flex::Center)
        .areas(area.inner(Margin::new(1, 1)));
    f.render_widget(
        Paragraph::new(text.into().dim().italic()).centered(),
        middle,
    );
}

/// What an empty list of `what` says: still looking, nothing matches the filter, or none.
fn empty_list_hint(app: &App, looking: &str, none: &str, total: usize) -> String {
    match (app.scanned, total, app.filter.is_empty()) {
        (false, ..) => looking.into(),
        (true, 0, _) | (true, _, true) => none.into(),
        (true, _, false) => format!("nothing matches /{}, esc clears", app.filter),
    }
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
    let marked = app.peers.iter().filter(|p| app.is_marked(p)).count();
    if marked > 0 {
        title += &format!(", {marked} marked");
    }
    title += " ";
    let rows: Vec<ListItem> = visible
        .iter()
        .map(|p| {
            let mut spans = vec![check(app.is_marked(p)), p.label.clone().bold()];
            if p.remembered {
                // Its own color, so a broadcast name cannot pass for a remembered one.
                spans.push("  remembered, unverified".fg(WARN));
            }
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
    let reserve = note.width();
    let empty = rows.is_empty();
    let block = pane(title).title_bottom(Line::from(note).right_aligned());
    let inner = block.inner(area);
    let shown = rows.len();
    f.render_widget(block, area);
    f.render_stateful_widget(highlighted(List::new(rows)), inner, &mut app.peer_state);
    list_keys(f, app, area, RECEIVERS_KEYS, reserve);
    // Centered like every hint: why the list is empty, then what it takes to show up here.
    // It answers "why is my phone not here?", so it stays under a short list, and yields to
    // one that reaches it.
    let mut lines: Vec<Line> = Vec::new();
    if empty {
        let looking = "looking for AirDrop receivers...";
        let why = empty_list_hint(app, looking, "no receiver in reach yet", app.peers.len());
        lines.extend([Line::from(why), Line::default()]);
    }
    lines.extend(
        wrap_balanced(START_HINT, inner.width.saturating_sub(2).into())
            .into_iter()
            .map(Line::from),
    );
    let [middle] = Layout::vertical([Constraint::Length(lines.len() as u16)])
        .flex(Flex::Center)
        .areas(inner);
    // One empty row at least between the last receiver and the hint.
    if shown < usize::from(middle.y - inner.y) {
        let text = Paragraph::new(lines).centered().dim().italic();
        f.render_widget(text, middle);
    }
}

/// `text` in as few lines as fit in `width` columns, made as even as possible: a greedy wrap
/// leaves a word or two alone on the last line.
fn wrap_balanced(text: &str, width: usize) -> Vec<String> {
    let rows = wrap_words(text, width).len();
    (text.chars().count() / rows.max(1)..width)
        .map(|w| wrap_words(text, w))
        .find(|lines| lines.len() <= rows)
        .unwrap_or_else(|| wrap_words(text, width))
}

/// `text` in lines of at most `width` columns, broken between words.
fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        match lines.last_mut() {
            Some(line) if line.chars().count() + 1 + word.chars().count() <= width => {
                line.push(' ');
                line.push_str(word);
            }
            _ => lines.push(word.to_owned()),
        }
    }
    lines
}

/// The list's keys in its bottom border, or the filter being typed.
fn list_keys(
    f: &mut Frame,
    app: &App,
    area: Rect,
    keys: &[(&'static str, &'static str)],
    reserve: usize,
) {
    match app.prompt == Some(Prompt::Filter) {
        true => {
            border_line(f, area, filter_line(app));
            // A pasted filter can be any length: the cursor stops at the border.
            let typed = FILTER_FIELD.len() + Span::from(app.filter.as_str()).width();
            let x = area
                .x
                .saturating_add(u16::try_from(1 + typed).unwrap_or(u16::MAX))
                .min(area.right().saturating_sub(1));
            f.set_cursor_position((x, area.bottom().saturating_sub(1)));
        }
        false => border_keys(f, area, keys, reserve),
    }
}

fn receiver_details(f: &mut Frame, app: &mut App, area: Rect) {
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
        None => {
            let block = pane(" Details ");
            f.render_widget(block, area);
            return hint(f, area, "no receiver selected");
        }
    };
    // Its keys only when there is more than fits, or to scroll back.
    // ponytail: rows counted as if wrapped at any character; a word wrap can take one more, so
    // the keys may stay hidden while the last row is cut. Paragraph::line_count is exact but
    // behind ratatui's unstable-rendered-line-info feature.
    let width = usize::from(area.width.saturating_sub(2)).max(1);
    let rows: usize = lines.iter().map(|l| l.width().div_ceil(width).max(1)).sum();
    // `J` stops at the last row: a long field from a nearby device wraps over many.
    let last = u16::try_from(rows.saturating_sub(1)).unwrap_or(u16::MAX);
    app.details_scroll = app.details_scroll.min(last);
    let more = rows > usize::from(area.height.saturating_sub(2)) || app.details_scroll > 0;
    let text = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .scroll((app.details_scroll, 0));
    f.render_widget(text.block(pane(head)), area);
    if more {
        border_keys(f, area, DETAILS_KEYS, 0);
    }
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
    // A dead discovery first: the list above is then only its last word.
    let note = Span::from(
        app.scan_error
            .as_ref()
            .or(app.ble_error.as_ref())
            .map(|e| format!(" {e} "))
            .unwrap_or_default(),
    )
    .fg(BAD);
    let reserve = note.width();
    let block = pane(title).title_bottom(Line::from(note).right_aligned());
    let empty = rows.is_empty();
    let list = highlighted(List::new(rows)).block(block);
    f.render_stateful_widget(list, area, &mut app.nearby_state);
    list_keys(f, app, area, NEARBY_KEYS, reserve);
    if empty {
        let looking = "listening over Bluetooth...";
        hint(
            f,
            area,
            empty_list_hint(app, looking, "no Apple device heard yet", app.nearby.len()),
        );
    }
}

fn device_details(f: &mut Frame, app: &App, area: Rect) {
    let Some(d) = app.selected_device() else {
        f.render_widget(pane(" Details "), area);
        return hint(f, area, "no device selected");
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
    f.render_widget(text.block(pane(format!(" {} ", d.kind))), area);
}

fn draw_browser(f: &mut Frame, app: &mut App, area: Rect, items: List<'static>) {
    let Some(b) = app.browser.as_mut() else {
        return;
    };
    let [left, right] =
        Layout::horizontal([Constraint::Percentage(60), Constraint::Percentage(40)]).areas(area);
    let newest = b.newest;
    let rows: Vec<ListItem> = b
        .entries
        .iter()
        .map(|e| {
            let mark = match e.is_parent() {
                true => "    ".into(),
                false => check(app.items.contains(&e.canon)),
            };
            // Newest first, the age says why a row sits where it does.
            let age = match newest && !e.is_parent() {
                true => format!("  {}", ago(e.time)),
                false => String::new(),
            };
            ListItem::new(Line::from(match e.is_dir {
                true => vec![mark, format!("{}/", e.name).fg(FOLDER).bold(), age.dim()],
                false => vec![
                    mark,
                    e.name.clone().into(),
                    format!("  {}{age}", human(e.size)).dim(),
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
    let reserve = error.width();
    let block = pane(format!(" {path} ")).title_bottom(Line::from(error).right_aligned());
    let empty = match b.entries.iter().all(|e| e.is_parent()) {
        false => None,
        true if b.hidden => Some("empty folder"),
        true => Some("empty folder, or only dotfiles (. shows them)"),
    };
    f.render_stateful_widget(
        highlighted(List::new(rows)).block(block),
        left,
        &mut b.state,
    );
    if let Some(text) = empty {
        hint(f, left, text);
    }
    border_keys(f, left, BROWSER_KEYS, reserve);
    draw_items(f, app, right, items, Some("space picks a file or a folder"));
    border_keys(f, right, BROWSER_ITEMS_KEYS, 0);
}

fn pack_row(p: &Pack) -> Line<'_> {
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
    Line::from(line)
}

/// Our antenna `>` and the receiver's `<`, a Y turned on its side at each end, joined by a
/// solid signal line of BAR_WIDTH `~`: the two vertices and the photon line of a Feynman
/// diagram. While the transfer runs, one bright packet travels the line; when it ends, the
/// whole line takes the outcome's color. The stage is real, the packet is decoration on our
/// clock (progress is the percentage beside it).
fn channel(link: Link, outcome: Option<Outcome>, tick: u64) -> Vec<Span<'static>> {
    let (w, t) = (BAR_WIDTH, tick as usize);
    let line = |i: usize| -> Span<'static> {
        match outcome {
            Some(Outcome::Sent) => "~".fg(GOOD),
            Some(Outcome::Canceled) => "~".fg(WARN),
            Some(Outcome::Failed) => "~".fg(BAD),
            None if i == t % w => "~".fg(ACCENT).bold(),
            None => "~".dim(),
        }
    };
    let (mine, theirs) = match (outcome, link) {
        (Some(o), _) => {
            let c = match o {
                Outcome::Sent => GOOD,
                Outcome::Canceled => WARN,
                Outcome::Failed => BAD,
            };
            (">".fg(c), "<".fg(c))
        }
        // The receiver's prompt is up: a question blinking at their end.
        (None, Link::Waiting) if t / 5 % 2 == 1 => (">".fg(ACCENT).bold(), "?".fg(ACCENT).bold()),
        (None, Link::Connecting) => (">".fg(ACCENT).bold(), "<".dim()),
        (None, _) => (">".fg(ACCENT).bold(), "<".fg(ACCENT)),
    };
    std::iter::once(mine)
        .chain((0..w).map(line))
        .chain([theirs])
        .collect()
}

/// The batch's window, floating over the dimmed screen: the zip, then one channel per
/// receiver. The status line stays undimmed, for macOS's AirDrop code hint.
///
/// Sized once per batch, from what does not change while it runs (title, receivers, zip
/// name) and room for the widest running text: stages and timers come and go without the
/// window moving. An end summary longer than that is clipped; the status line has them all,
/// failures first, on up to three rows.
fn draw_sending(f: &mut Frame, app: &App, area: Rect) {
    let width = |s: &str| Span::from(s).width();
    // Names padded to one width, so the antennas line up.
    let names = app.receivers.iter().map(|n| width(n)).max().unwrap_or(0);
    let rows: Vec<Line> = app
        .pack
        .iter()
        .map(pack_row)
        .chain(app.transfers.iter().map(|t| {
            let pad = names.saturating_sub(width(&t.name)) + 2;
            let tick = (t.started.elapsed().as_millis() / TICK_MS) as u64;
            let mut line = vec![t.name.clone().bold(), " ".repeat(pad).into()];
            line.extend(channel(t.link, t.outcome, tick));
            line.extend(["  ".into(), t.state.clone().fg(outcome_color(t))]);
            if t.running() {
                line.push(format!("  {}s", t.started.elapsed().as_secs()).dim());
            }
            if let Some((done, total)) = t.progress {
                let pct = (done.saturating_mul(100) / total).min(100);
                line.push(format!("  {pct:>3}%").bold());
            }
            Line::from(line)
        }))
        .collect();
    let cancel = keys_line(SENDING_KEYS, usize::MAX);
    let channels = match app.receivers.is_empty() {
        true => 0,
        false => names + 2 + BAR_WIDTH + 2 + 2 + width(WIDEST_STAGE),
    };
    let pack = app
        .pack
        .as_ref()
        .map_or(0, |p| width(&p.name) + width(WIDEST_ZIPPING));
    let inner = [width(&app.batch), cancel.width(), channels, pack]
        .into_iter()
        .max()
        .unwrap_or(0);
    let lines = usize::from(app.pack.is_some()) + app.receivers.len();
    // Borders, two columns of padding each side, a blank row above and below.
    // A pasted URL in the title can be any length.
    let float = area.centered(
        Constraint::Length(u16::try_from(inner + 6).unwrap_or(u16::MAX)),
        Constraint::Length(u16::try_from(lines + 4).unwrap_or(u16::MAX)),
    );
    f.buffer_mut()
        .set_style(area, Style::new().add_modifier(Modifier::DIM));
    f.render_widget(Clear, float);
    let mut block = pane(app.batch.clone()).padding(Padding::new(2, 2, 1, 1));
    if app.busy() {
        block = block.title_bottom(cancel.right_aligned());
    }
    f.render_widget(Paragraph::new(rows).block(block), float);
}

/// The filter being typed, in place of the list's keys.
fn filter_line(app: &App) -> Line<'static> {
    Line::from(vec![
        FILTER_FIELD.fg(ACCENT).bold(),
        app.filter.clone().into(),
        "   enter ok  esc cancel ".dim(),
    ])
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

/// How long ago, in its largest whole unit; a time ahead (the clock was set back) is now.
fn ago(t: SystemTime) -> String {
    let s = SystemTime::now()
        .duration_since(t)
        .unwrap_or_default()
        .as_secs();
    match s {
        0..60 => "just now".into(),
        60..3_600 => format!("{} min ago", s / 60),
        3_600..86_400 => format!("{} h ago", s / 3_600),
        86_400..172_800 => "yesterday".into(),
        _ => format!("{} days ago", s / 86_400),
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
            Backend::new("/nonexistent/green"),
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
        cell_of(buf, needle).fg
    }

    /// The cell where `needle` starts on screen.
    fn cell_of<'b>(buf: &'b Buffer, needle: &str) -> &'b ratatui::buffer::Cell {
        for y in 0..buf.area.height {
            let row: Vec<&str> = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
            let line = row.concat();
            if let Some(byte) = line.find(needle) {
                let x = line[..byte].chars().count() as u16;
                return &buf[(x, y)];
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
    fn channel_is_one_solid_line_with_one_packet() {
        // The packet shows as `^`: in the terminal it is the same `~`, only bright.
        let frame = |link, outcome, tick| -> String {
            let spans = channel(link, outcome, tick);
            let bright =
                |s: &Span| s.content == "~" && s.style.add_modifier.contains(Modifier::BOLD);
            spans
                .iter()
                .map(|s| if bright(s) { "^" } else { s.content.as_ref() })
                .collect()
        };
        let line = |packet: usize| -> String {
            (0..BAR_WIDTH)
                .map(|i| if i == packet { '^' } else { '~' })
                .collect()
        };
        for link in [Link::Connecting, Link::Waiting, Link::Sending] {
            assert_eq!(frame(link, None, 0), format!(">{}<", line(0)));
            assert_eq!(frame(link, None, 3).len(), BAR_WIDTH + 2);
        }
        // It travels one cell per tick and starts over at our end.
        assert_eq!(frame(Link::Sending, None, 7), format!(">{}<", line(7)));
        assert_eq!(
            frame(Link::Sending, None, BAR_WIDTH as u64 + 1),
            format!(">{}<", line(1))
        );
        assert!(frame(Link::Waiting, None, 5).ends_with("~?"));
        // Ended: fully connected, no packet, the whole line in the outcome's color.
        for (o, color) in [
            (Outcome::Sent, GOOD),
            (Outcome::Canceled, WARN),
            (Outcome::Failed, BAD),
        ] {
            let spans = channel(Link::Sending, Some(o), 4);
            assert_eq!(
                frame(Link::Sending, Some(o), 4),
                format!(">{}<", "~".repeat(BAR_WIDTH))
            );
            assert!(spans.iter().all(|s| s.style.fg == Some(color)), "{o:?}");
        }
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
                {"id": "a", "name": "Fake iPhone", "mode": "everyone", "replied": true,
                 "media": {"video_codecs": [{"name": "HEVC"}]}},
                {"id": "b", "mode": "contacts_only", "replied": true},
                {"id": "c", "replied": false, "discover_error": "timed out"}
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
        assert!(screen.contains("filter: b   enter ok"), "{screen}");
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
        // Newest first, the cursor starts on cat.heic, written after raw/.
        press(&mut a, KeyCode::Char('f'));
        press(&mut a, KeyCode::Char(' '));
        a.add_items(["https://example.com".to_owned()]);
        let buf = render_buffer(&mut a, 80, 16);
        let screen = text(&buf);
        assert!(
            screen.contains("...") && screen.contains("and-another-one/photos "),
            "{screen}"
        );
        assert!(screen.contains("> [x] cat.heic  2.5 KB"));
        assert!(screen.contains("Items to send (2)"));
        assert!(screen.contains("space pick"));
        assert_eq!(fg_of(&buf, "raw/"), FOLDER);
        assert!(
            cell_of(&buf, "https://example.com")
                .modifier
                .contains(Modifier::UNDERLINED)
        );
    }

    #[test]
    fn the_browser_floats_over_the_receivers() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("report.pdf"), "x").unwrap();
        let mut a = app(tmp.path());
        a.on_msg(Msg::Scan(Ok(
            json!({"peers": [{"id": "a", "name": "Alice"}]}),
        )));
        press(&mut a, KeyCode::Char('f'));
        // Tall, so the items pane behind shows below it.
        let buf = render_buffer(&mut a, 100, 60);
        // The screen it came from stays in sight around it, dimmed; the browser is not.
        let dim = |s: &str| cell_of(&buf, s).modifier.contains(Modifier::DIM);
        assert!(dim("Receivers (1)"), "{}", text(&buf));
        assert!(!dim("report.pdf"), "{}", text(&buf));
        // Only it says how to pick: no hint on the screen behind.
        let screen = text(&buf);
        assert_eq!(screen.matches("space picks").count(), 1, "{screen}");
        assert!(!screen.contains("press f to pick"), "{screen}");
    }

    #[test]
    fn each_box_lists_its_keys_in_its_bottom_border() {
        let tmp = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut a = App::new(Backend::new("/nonexistent"), tx, tmp.path().into());
        // What it takes to show up, in the receivers box, before and after anyone does.
        for scan in [None, Some(json!({"peers": [{"id": "a", "name": "Alice"}]}))] {
            if let Some(scan) = scan {
                a.on_msg(Msg::Scan(Ok(scan)));
            }
            let buf = render_buffer(&mut a, 110, 24);
            let screen = text(&buf);
            let hint = cell_of(&buf, "receivers must be awake").modifier;
            assert!(hint.contains(Modifier::ITALIC | Modifier::DIM), "{screen}");
            assert_eq!(screen.matches("receivers must be awake").count(), 1);
            let hint_x = screen
                .lines()
                .find_map(|l| l.find("receivers must"))
                .unwrap();
            assert!(hint_x < 55, "in the receivers box:\n{screen}");
        }
        assert!(render(&mut a, 110, 24).contains("[ ] Alice"));

        // Which box, by where its bottom border is: the two lists end on the last row of
        // boxes. Wide like a full-screen terminal, where every key fits.
        let receivers = [
            ("j/k move", "list"),
            ("space mark", "list"),
            ("/ filter", "list"),
            ("tab nearby", "list"),
            ("n label", "list"),
            ("q quit", "list"),
            ("f files", "items"),
            ("z zip", "items"),
            ("enter send", "items"),
            ("x/X remove/clear", "items"),
        ];
        let nearby = [
            ("j/k move", "list"),
            ("/ filter", "list"),
            ("tab receivers", "list"),
            ("q quit", "list"),
            ("f files", "items"),
            ("X clear", "items"),
        ];
        for (tab, expected) in [(false, &receivers[..]), (true, &nearby[..])] {
            if tab {
                press(&mut a, KeyCode::Tab);
            }
            let screen = render(&mut a, 160, 24);
            assert!(!screen.contains("focus"), "no focus to move:\n{screen}");
            let rows: Vec<Vec<char>> = screen.lines().map(|l| l.chars().collect()).collect();
            let last = rows.iter().rposition(|r| r[0] == '╰').unwrap();
            assert_eq!(
                last, 23,
                "no message, the boxes reach the bottom:\n{screen}"
            );
            // The receivers box's right edge.
            let split = rows[0].iter().position(|c| *c == '╮').unwrap();
            for (entry, want) in expected {
                let wanted: Vec<char> = entry.chars().collect();
                let (row, col) = rows
                    .iter()
                    .enumerate()
                    .find_map(|(y, r)| {
                        let x = r.windows(wanted.len()).position(|w| w == wanted)?;
                        Some((y, x))
                    })
                    .unwrap_or_else(|| panic!("{entry:?} not shown:\n{screen}"));
                let got = match (row, col < split) {
                    (r, true) if r == last => "list",
                    (r, false) if r == last => "items",
                    _ => "elsewhere",
                };
                assert_eq!(got, *want, "{entry}:\n{screen}");
            }
        }
        // A message takes the last row, under the boxes.
        press(&mut a, KeyCode::Enter);
        let screen = render(&mut a, 160, 24);
        let rows: Vec<&str> = screen.lines().collect();
        assert!(
            rows[22].starts_with('╰') && !rows[23].trim().is_empty(),
            "{screen}"
        );
    }

    #[test]
    fn a_send_floats_in_a_window_that_holds_still() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = fake_backend(tmp.path(), "read _");
        let (tx, rx) = mpsc::channel();
        let mut a = App::new(Backend::new(bin), tx, fs::canonicalize(tmp.path()).unwrap());
        a.on_msg(Msg::Scan(Ok(
            json!({"peers": [{"id": "a", "name": "Fake iPhone"}]}),
        )));
        a.add_items(["https://example.com".to_owned()]);
        press(&mut a, KeyCode::Char(' '));
        press(&mut a, KeyCode::Enter);
        // The window's corners: top-left, bottom-right.
        let frame = |a: &mut App| -> ((usize, usize), (usize, usize), String) {
            // Tall, so the receivers pane behind shows outside the window.
            let buf = render_buffer(a, 100, 40);
            let screen = text(&buf);
            let rows: Vec<&str> = screen.lines().collect();
            let at = |row: usize, c: char| rows[row].chars().position(|x| x == c).unwrap();
            let top = rows.iter().position(|l| l.contains("Sending")).unwrap();
            let bottom = top + rows[top..].iter().position(|l| l.contains("╯")).unwrap();
            let x = at(top, '╭');
            let right = rows[bottom].chars().count()
                - 1
                - rows[bottom].chars().rev().position(|c| c == '╯').unwrap();
            ((x, top), (right, bottom), screen)
        };
        let (start, end, screen) = frame(&mut a);
        assert!(screen.contains("Sending https://example.com to Fake iPhone"));
        assert!(screen.contains("Fake iPhone  >~"), "{screen}");
        assert!(screen.contains("~<  starting...  0s"), "{screen}");
        assert!(screen.contains("c cancel  q quit ╯"), "{screen}");

        let stage = |stage: &str, progress| Msg::Stage {
            index: 0,
            stage: stage.into(),
            progress,
        };
        a.on_msg(stage("waiting_for_answer", None));
        let (s2, e2, screen) = frame(&mut a);
        assert!(
            screen.contains("waiting for them to accept...  0s"),
            "{screen}"
        );
        assert_eq!((s2, e2), (start, end), "the longest stage moved the window");
        a.on_msg(stage("progress", Some((3_000_000, 10_000_000))));
        let (s3, e3, screen) = frame(&mut a);
        assert!(screen.contains("~<  sending  0s   30%"), "{screen}");
        assert_eq!((s3, e3), (start, end), "the percentage moved the window");

        let buf = render_buffer(&mut a, 100, 40);
        // The screen behind is dimmed; the AirDrop code hint in the status line is not.
        let dim = |s: &str| cell_of(&buf, s).modifier.contains(Modifier::DIM);
        assert!(dim("Receivers (1)"));
        assert!(!dim("sending") && !dim("AirDrop code"));
        a.cancel();
        while !matches!(recv(&rx), Msg::Done { .. }) {}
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
        // Nothing left to cancel: the window's bottom border loses its key.
        assert!(!text(&buf).contains("c cancel"), "{}", text(&buf));

        // The window goes once its hold is over; the status line keeps every outcome.
        a.ended = a.ended.map(|t| t - crate::app::HOLD);
        let screen = render(&mut a, 200, 24);
        assert!(!screen.contains(">~"), "{screen}");
        assert!(
            screen.contains(
                "1 of 3 sent: Bob: declined or canceled by them; Carol: failed at connecting: boom; Alice: sent 1 item(s)"
            ),
            "{screen}"
        );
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
        press(&mut a, KeyCode::Char(' '));
        a.add_items([docs.display().to_string(), "https://example.com".into()]);
        let buf = render_buffer(&mut a, 100, 20);
        assert!(text(&buf).contains("Items to send (2) "));
        assert_eq!(fg_of(&buf, "Docs/"), FOLDER);

        press(&mut a, KeyCode::Char('z'));
        let screen = render(&mut a, 100, 20);
        assert!(screen.contains("zip name: Docs.zip"), "{screen}");
        a.zip_buf = "Trip".into();
        press(&mut a, KeyCode::Enter);
        a.set_tools(slow);
        press(&mut a, KeyCode::Enter);
        let buf = render_buffer(&mut a, 100, 20);
        a.cancel();
        let screen = text(&buf);
        assert!(screen.contains("Items to send (2) → Trip.zip"), "{screen}");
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
    fn an_empty_items_pane_says_how_to_fill_it() {
        let tmp = tempfile::tempdir().unwrap();
        let mut a = app(tmp.path());
        let hint = "f for files, u for a URL, or drop them here";
        let buf = render_buffer(&mut a, 100, 20);
        let style = cell_of(&buf, hint).modifier;
        assert!(
            style.contains(Modifier::ITALIC | Modifier::DIM),
            "{style:?}"
        );
        a.add_items([tmp.path().display().to_string()]);
        assert!(!render(&mut a, 100, 20).contains(hint));
    }

    #[test]
    fn every_empty_pane_says_why_in_italics() {
        let tmp = tempfile::tempdir().unwrap();
        let mut a = app(tmp.path());
        let italic = |buf: &Buffer, s: &str| cell_of(buf, s).modifier.contains(Modifier::ITALIC);
        let buf = render_buffer(&mut a, 120, 20);
        assert!(italic(&buf, "looking for AirDrop receivers..."));
        assert!(italic(&buf, "no receiver selected"));
        a.on_msg(Msg::Scan(Ok(
            json!({"peers": [{"id": "a", "name": "Alice"}]}),
        )));
        a.filter = "zz".into();
        let buf = render_buffer(&mut a, 120, 20);
        assert!(italic(&buf, "nothing matches /zz, esc clears"));
        a.filter.clear();
        press(&mut a, KeyCode::Tab);
        let buf = render_buffer(&mut a, 120, 20);
        assert!(italic(&buf, "no Apple device heard yet"));
        assert!(italic(&buf, "no device selected"));
        fs::create_dir(tmp.path().join("void")).unwrap();
        a.browser = Some(crate::browser::Browser::open(
            tmp.path().join("void"),
            false,
        ));
        let buf = render_buffer(&mut a, 120, 20);
        assert!(italic(
            &buf,
            "empty folder, or only dotfiles (. shows them)"
        ));
        assert!(italic(&buf, "space picks a file or a folder"));
    }

    #[test]
    fn a_long_queue_shows_its_end_where_x_acts() {
        let tmp = tempfile::tempdir().unwrap();
        let mut a = app(tmp.path());
        let files = (0..20).map(|i| {
            let f = tmp.path().join(format!("file{i}.txt"));
            fs::write(&f, "x").unwrap();
            f.display().to_string()
        });
        a.add_items(files.collect::<Vec<_>>());
        let screen = render(&mut a, 100, 24);
        assert!(screen.contains("Items to send (20)"), "{screen}");
        assert!(
            screen.contains("file19.txt") && !screen.contains("file0.txt"),
            "{screen}"
        );
        press(&mut a, KeyCode::Char('x'));
        let screen = render(&mut a, 100, 24);
        assert!(
            screen.contains("file18.txt") && !screen.contains("file19.txt"),
            "{screen}"
        );
        assert!(!screen.contains("> file"), "nothing highlighted:\n{screen}");
    }

    #[test]
    fn a_remembered_name_is_marked_unverified() {
        let tmp = tempfile::tempdir().unwrap();
        let mut a = app(tmp.path());
        a.on_msg(Msg::Scan(Ok(json!({"peers": [
            {"id": "h", "replied": true, "known": {"name": "Mum", "matched_by": "address"}}
        ]}))));
        let buf = render_buffer(&mut a, 120, 20);
        assert!(text(&buf).contains("Mum  remembered, unverified"));
        assert_eq!(fg_of(&buf, "remembered, unverified"), WARN);
    }

    #[test]
    fn a_bluetooth_error_is_shown_under_nearby() {
        let tmp = tempfile::tempdir().unwrap();
        let mut a = app(tmp.path());
        a.on_msg(Msg::Scan(Ok(
            json!({"peers": [], "ble": [], "ble_error": "Bluetooth is off"}),
        )));
        press(&mut a, KeyCode::Tab);
        let buf = render_buffer(&mut a, 100, 20);
        assert_eq!(fg_of(&buf, "Bluetooth is off"), BAD);
    }

    #[test]
    fn text_fields_show_what_is_typed_and_the_real_cursor_after_it() {
        let tmp = tempfile::tempdir().unwrap();
        let mut a = app(tmp.path());
        let draw = |a: &mut App| {
            let mut t = Terminal::new(TestBackend::new(100, 20)).unwrap();
            t.draw(|f| draw(f, a)).unwrap();
            let b = t.backend();
            (text(b.buffer()), b.cursor_visible(), b.cursor_position())
        };
        let (_, visible, _) = draw(&mut a);
        assert!(!visible, "no field, no cursor");
        a.add_items([tmp.path().display().to_string()]);
        // Each field with a `_` typed at its end: it shows, and the cursor sits right after.
        for (key, field, after) in [
            ('u', "url: ", ""),
            ('z', "zip name: ", ".zip"),
            ('/', " filter: ", ""),
        ] {
            press(&mut a, KeyCode::Char(key));
            if key == 'z' {
                a.zip_buf.clear();
            }
            let typed = match key {
                'u' => "https://example.com/a_",
                'z' => "my_trip_",
                _ => "b_",
            };
            a.paste(typed);
            let (screen, visible, at) = draw(&mut a);
            let shown = format!("{field}{typed}{after}");
            let row = screen.lines().position(|l| l.contains(&shown));
            let row = row.unwrap_or_else(|| panic!("{shown:?} not shown:\n{screen}"));
            let line = screen.lines().nth(row).unwrap();
            let x = line[..line.find(&shown).unwrap()].chars().count() + field.len() + typed.len();
            assert!(visible, "{field}");
            assert_ne!(line.chars().nth(x), Some('_'), "a drawn cursor:\n{screen}");
            assert_eq!(
                (at.x as usize, at.y as usize),
                (x, row),
                "{field}:\n{screen}"
            );
            press(&mut a, KeyCode::Esc);
        }
    }

    #[test]
    fn the_receivers_hint_is_centered_and_yields_to_a_long_list() {
        let tmp = tempfile::tempdir().unwrap();
        let mut a = app(tmp.path());
        let scan = |n: usize| {
            let peers: Vec<_> = (0..n)
                .map(|i| json!({"id": format!("p{i}"), "name": format!("Peer {i}")}))
                .collect();
            Msg::Scan(Ok(json!({ "peers": peers })))
        };
        // The box spans rows 0 to 22 of 24: its middle is row 11.
        a.on_msg(scan(3));
        let screen = render(&mut a, 110, 24);
        let row = screen
            .lines()
            .position(|l| l.contains("receivers must be awake"));
        assert!(matches!(row, Some(10..=12)), "{screen}");
        a.on_msg(scan(30));
        let screen = render(&mut a, 110, 24);
        assert!(screen.contains("Peer 20"));
        assert!(!screen.contains("receivers must be awake"), "{screen}");
    }

    #[test]
    fn long_details_scroll_with_shift_j_k() {
        let tmp = tempfile::tempdir().unwrap();
        let mut a = app(tmp.path());
        a.on_msg(Msg::Scan(Ok(
            json!({"peers": [{"id": "a", "name": "Alice"}, {"id": "b", "name": "Bob"}]}),
        )));
        assert!(
            !render(&mut a, 100, 24).contains("J/K scroll"),
            "it all fits"
        );
        a.peers[0].info = (0..30).map(|i| ("model", format!("row{i:02}"))).collect();
        a.peers[1].info = (0..30).map(|i| ("model", format!("bob{i:02}"))).collect();
        let screen = render(&mut a, 100, 24);
        assert!(screen.contains("row00") && !screen.contains("row29"));
        assert!(screen.contains("J/K scroll"), "{screen}");
        for _ in 0..40 {
            press(&mut a, KeyCode::Char('J'));
        }
        let screen = render(&mut a, 100, 24);
        assert!(
            !screen.contains("row00") && screen.contains("row29"),
            "{screen}"
        );
        press(&mut a, KeyCode::Char('K'));
        assert!(render(&mut a, 100, 24).contains("row28"));
        // Another receiver starts at its top.
        press(&mut a, KeyCode::Char('J'));
        press(&mut a, KeyCode::Char('j'));
        assert!(render(&mut a, 100, 24).contains("bob00"));
        press(&mut a, KeyCode::Char('J'));
        press(&mut a, KeyCode::Char('k'));
        assert!(render(&mut a, 100, 24).contains("row00"));
    }

    #[test]
    fn rows_after_a_long_field_can_be_scrolled_to() {
        // A nearby device picks its model string: a long one wraps over many rows, and the
        // rows under it must stay reachable.
        let tmp = tempfile::tempdir().unwrap();
        let mut a = app(tmp.path());
        a.on_msg(Msg::Scan(Ok(json!({"peers": [{
            "id": "a", "name": "A", "model": "M".repeat(5000), "mode": "everyone",
            "replied": true, "network": {"interfaces": ["awdl0"]}
        }]}))));
        for _ in 0..200 {
            press(&mut a, KeyCode::Char('J'));
            render(&mut a, 120, 24);
        }
        // The details row, not the list's: its key is in front.
        let screen = render(&mut a, 120, 24);
        assert!(screen.contains("network  awdl0"), "{screen}");
        press(&mut a, KeyCode::Char('K'));
        assert!(
            render(&mut a, 120, 24).contains("network  awdl0"),
            "K right after the end scrolls back one row, not through invisible ones"
        );
    }

    #[test]
    fn the_nearby_view_says_when_discovery_died() {
        let tmp = tempfile::tempdir().unwrap();
        let mut a = app(tmp.path());
        a.on_msg(Msg::Scan(Ok(json!({"peers": [],
            "ble": [{"id": "x", "kind": "iPhone", "rssi": -50}]}))));
        press(&mut a, KeyCode::Tab);
        a.on_msg(Msg::Scan(Err("discovery stopped: boom".into())));
        let screen = render(&mut a, 120, 24);
        assert!(screen.contains("discovery stopped: boom"), "{screen}");
    }

    #[test]
    fn huge_pasted_text_draws_without_overflow() {
        // Pasted, not typed: a filter or a URL can be any length.
        let tmp = tempfile::tempdir().unwrap();
        let mut a = app(tmp.path());
        press(&mut a, KeyCode::Char('/'));
        a.paste(&"a".repeat(65_526));
        render(&mut a, 100, 24);

        let bin = fake_backend(tmp.path(), "read _");
        let (tx, rx) = mpsc::channel();
        let mut a = App::new(Backend::new(bin), tx, fs::canonicalize(tmp.path()).unwrap());
        a.on_msg(Msg::Scan(Ok(json!({"peers": [{"id": "a", "name": "A"}]}))));
        press(&mut a, KeyCode::Char(' '));
        // " Sending <url> to A " is the window's widest line: + 6 overflows a u16.
        a.add_items([format!("https://{}", "a".repeat(65_509))]);
        press(&mut a, KeyCode::Enter);
        let drawn =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| render(&mut a, 100, 24)));
        a.cancel();
        while !matches!(recv(&rx), Msg::Done { .. }) {}
        assert!(drawn.is_ok());
    }

    #[test]
    fn a_long_verdict_keeps_every_receiver_on_screen() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = fake_backend(
            tmp.path(),
            r#"echo '{"outcome":"failed","stage":"waiting_for_answer","error":{"E":{"description":"The operation could not be completed. (SFOperationErrorDomain error -1, the receiver went away)"}}}'; exit 1"#,
        );
        let (tx, rx) = mpsc::channel();
        let mut a = App::new(Backend::new(bin), tx, fs::canonicalize(tmp.path()).unwrap());
        a.on_msg(Msg::Scan(Ok(json!({"peers": [
            {"id": "a", "name": "Alice's MacBook Pro"}, {"id": "b", "name": "Bob's iPhone"}
        ]}))));
        a.add_items(["https://example.com".to_owned()]);
        press(&mut a, KeyCode::Char(' '));
        press(&mut a, KeyCode::Char('j'));
        press(&mut a, KeyCode::Char(' '));
        press(&mut a, KeyCode::Enter);
        let mut done = 0;
        while done < 2 {
            let m = recv(&rx);
            done += matches!(m, Msg::Done { .. }) as usize;
            a.on_msg(m);
        }
        a.ended = a.ended.map(|t| t - crate::app::HOLD);
        let screen = render(&mut a, 100, 24);
        // The wrapped rows under the boxes, read back as one line.
        let status = screen
            .lines()
            .skip_while(|l| !l.starts_with('╰'))
            .skip(1)
            .map(str::trim)
            .collect::<Vec<_>>()
            .join(" ");
        for name in [
            "0 of 2 sent",
            "Alice's MacBook Pro: failed",
            "Bob's iPhone: failed",
        ] {
            assert!(status.contains(name), "{name}:\n{screen}");
        }
    }

    #[test]
    fn a_zip_is_named_only_when_there_is_something_to_zip() {
        let tmp = tempfile::tempdir().unwrap();
        let mut a = app(tmp.path());
        a.add_items(["https://example.com".to_owned()]);
        press(&mut a, KeyCode::Char('z'));
        press(&mut a, KeyCode::Enter);
        let screen = render(&mut a, 100, 20);
        assert!(!screen.contains("→ Archive.zip"), "{screen}");
        fs::write(tmp.path().join("note.txt"), "x").unwrap();
        a.add_items([tmp.path().join("note.txt").display().to_string()]);
        assert!(render(&mut a, 100, 20).contains("→ Archive.zip"));
    }

    #[test]
    fn the_label_prompt_is_shown() {
        let tmp = tempfile::tempdir().unwrap();
        let mut a = app(tmp.path());
        a.on_msg(Msg::Scan(Ok(
            json!({"peers": [{"id": "h", "replied": true}]}),
        )));
        press(&mut a, KeyCode::Char('n'));
        a.label_buf = "Mum".into();
        assert!(render(&mut a, 100, 20).contains("label: Mum "));
    }

    #[test]
    fn naming_a_receiver_or_the_zip_floats_in_the_middle() {
        let tmp = tempfile::tempdir().unwrap();
        let mut a = app(tmp.path());
        a.on_msg(Msg::Scan(Ok(
            json!({"peers": [{"id": "h", "replied": true}]}),
        )));
        a.add_items([tmp.path().display().to_string()]);
        for (key, field) in [('n', "label: "), ('z', "zip name: ")] {
            press(&mut a, KeyCode::Char(key));
            let buf = render_buffer(&mut a, 100, 20);
            let screen = text(&buf);
            let row = screen.lines().position(|l| l.contains(field));
            assert!(matches!(row, Some(8..=11)), "{screen}");
            assert!(!cell_of(&buf, field).modifier.contains(Modifier::DIM));
            assert!(
                cell_of(&buf, "Receivers (1)")
                    .modifier
                    .contains(Modifier::DIM)
            );
            press(&mut a, KeyCode::Esc);
        }
    }
}
