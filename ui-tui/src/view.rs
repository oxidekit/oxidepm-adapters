//! Drawing. Every size is computed with saturating arithmetic: a terminal can be any size, down
//! to nothing, and the dashboard must draw something (or nothing) rather than panic.
//!
//! The look: no boxes. A header line with the tabs, a thin rule, the content, a thin rule and a
//! line of keys. What matters (names, states) is bright, everything secondary is dim. The adapter
//! uses the terminal's default foreground and background, named ANSI colours and the bold, dim
//! and reverse attributes.

use oxidepm_core::{AppInfo, AppStatus};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Cell, Paragraph, Row, Table},
    Frame,
};

use crate::app::{clean, App, Note, Tab};

const NAME: &str = "OxidePM Monitor";

fn dim() -> Style {
    Style::default()
        .fg(Color::Reset)
        .add_modifier(Modifier::DIM)
}

fn bold() -> Style {
    Style::default()
        .fg(Color::Reset)
        .add_modifier(Modifier::BOLD)
}

fn width(text: &str) -> usize {
    Line::from(text).width()
}

/// `text` cut to `max` columns, ending in an ellipsis when something was cut.
fn fit(text: String, max: usize) -> String {
    if width(&text) <= max {
        return text;
    }
    let mut kept = String::new();
    for c in text.chars() {
        let mut longer = kept.clone();
        longer.push(c);
        if width(&longer) + 1 > max {
            break;
        }
        kept = longer;
    }
    if max > 0 {
        kept.push('…');
    }
    kept
}

pub fn ui(f: &mut Frame, app: &App) {
    let area = f.area();
    // a gutter on each side once there is room for one
    let side = u16::from(area.width >= 30);
    let area = Rect {
        x: area.x.saturating_add(side),
        width: area.width.saturating_sub(side * 2),
        ..area
    };
    // the rules are the first thing a short terminal gives up
    let rule = u16::from(area.height >= 8);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),    // the name and the tabs
            Constraint::Length(rule), // rule
            Constraint::Min(0),       // main content
            Constraint::Length(rule), // rule
            Constraint::Length(1),    // the question, the last result, or the keys
        ])
        .split(area);

    render_header(f, app, chunks[0]);
    render_rule(f, chunks[1]);
    match app.tab {
        Tab::Processes => render_processes(f, app, chunks[2]),
        Tab::Details => render_details(f, app, chunks[2]),
        Tab::Logs => render_logs(f, app, chunks[2]),
    }
    render_rule(f, chunks[3]);
    f.render_widget(Paragraph::new(footer(app, chunks[4].width)), chunks[4]);
}

fn render_rule(f: &mut Frame, area: Rect) {
    let line = "─".repeat(usize::from(area.width));
    f.render_widget(Paragraph::new(line).style(dim()), area);
}

fn tab_title(tab: Tab) -> &'static str {
    match tab {
        Tab::Processes => "Processes",
        Tab::Details => "Details",
        Tab::Logs => "Logs",
    }
}

/// The name of the program, the tabs with the open one set off, and how many apps there are.
fn render_header(f: &mut Frame, app: &App, area: Rect) {
    let room = usize::from(area.width);
    let mut tabs: Vec<Span> = Vec::new();
    for tab in Tab::ALL {
        let title = format!(" {} ", tab_title(tab));
        if tab == app.tab {
            tabs.push(Span::styled(title, bold().add_modifier(Modifier::REVERSED)));
        } else {
            tabs.push(Span::styled(title, dim()));
        }
    }
    let tabs_width: usize = tabs.iter().map(Span::width).sum();
    let mut spans = Vec::new();
    // the name gives way to the tabs on a narrow terminal
    let named = width(NAME) + 2 + tabs_width <= room;
    if named {
        spans.push(Span::styled(NAME, bold()));
        spans.push(Span::raw("  "));
    }
    spans.extend(tabs);
    let used: usize = spans.iter().map(Span::width).sum();
    let running = app
        .processes
        .iter()
        .filter(|a| a.state.status == AppStatus::Running)
        .count();
    let summary = format!("{} apps  {} running", app.processes.len(), running);
    if used + 2 + width(&summary) <= room {
        spans.push(Span::raw(" ".repeat(room - used - width(&summary))));
        spans.push(Span::styled(summary, dim()));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// What the bottom line says: the question being asked, else the result of the last action, else
/// the last problem talking to the daemon, else the keys.
pub fn bottom_line(app: &App) -> (String, Style) {
    if let Some(confirm) = &app.confirm {
        let text = format!("{} '{}'? y/n", capitalised(confirm.action), confirm.name);
        return (text, bold().fg(Color::Yellow));
    }
    match &app.note {
        Some(Note::Info(text)) => return (text.clone(), bold().fg(Color::Green)),
        Some(Note::Error(text)) => return (text.clone(), bold().fg(Color::Red)),
        None => {}
    }
    if let Some(error) = &app.link_error {
        return (error.clone(), bold().fg(Color::Red));
    }
    let help = keys(app.tab)
        .iter()
        .map(|(key, action, _)| format!("{key} {action}"))
        .collect::<Vec<_>>()
        .join("   ");
    (help, dim())
}

/// The keys of a tab: the key, what it does, and how soon a narrow terminal leaves it out (the
/// highest number goes first; how to quit always stays).
fn keys(tab: Tab) -> &'static [(&'static str, &'static str, u8)] {
    match tab {
        Tab::Processes => &[
            ("↑↓", "select", 2),
            ("s", "stop", 1),
            ("r", "restart", 1),
            ("l", "logs", 4),
            ("tab", "switch", 3),
            ("q", "quit", 0),
        ],
        Tab::Details => &[
            ("↑↓", "select", 2),
            ("s", "stop", 1),
            ("r", "restart", 1),
            ("tab", "switch", 3),
            ("q", "quit", 0),
        ],
        Tab::Logs => &[
            ("↑↓ PgUp PgDn", "scroll", 2),
            ("End", "latest", 4),
            ("tab", "switch", 3),
            ("q", "quit", 0),
        ],
    }
}

/// The bottom line as it is drawn, `room` columns wide. Questions get a reminder, errors get a
/// mark, and the help text is dimmed.
fn footer(app: &App, room: u16) -> Line<'static> {
    let room = usize::from(room);
    let (text, style) = bottom_line(app);
    if app.confirm.is_some() {
        let mut spans = vec![Span::styled(text, style)];
        let reminder = "   y confirms, any other key cancels";
        if spans[0].width() + width(reminder) <= room {
            spans.push(Span::styled(reminder, dim()));
        }
        return Line::from(spans);
    }
    if matches!(app.note, Some(Note::Error(_))) || (app.note.is_none() && app.link_error.is_some())
    {
        return Line::from(vec![Span::styled("✗ ", style), Span::styled(text, style)]);
    }
    if app.note.is_some() {
        return Line::from(Span::styled(text, style));
    }
    let mut shown: Vec<&(&str, &str, u8)> = keys(app.tab).iter().collect();
    let fits = |shown: &[&(&str, &str, u8)]| {
        let text: usize = shown.iter().map(|(k, a, _)| width(k) + 1 + width(a)).sum();
        text + 3 * shown.len().saturating_sub(1) <= room
    };
    while !fits(&shown) {
        let Some(out) = (0..shown.len())
            .filter(|&i| shown[i].2 > 0)
            .max_by_key(|&i| shown[i].2)
        else {
            break;
        };
        shown.remove(out);
    }
    let mut spans = Vec::new();
    for (i, (key, action, _)) in shown.into_iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw("   "));
        }
        spans.push(Span::styled(format!("{key} {action}"), dim()));
    }
    Line::from(spans)
}

fn capitalised(action: crate::app::Action) -> &'static str {
    match action {
        crate::app::Action::Stop => "Stop",
        crate::app::Action::Restart => "Restart",
    }
}

/// A state as a badge with a mark, the word and its colour.
fn badge(status: AppStatus) -> (String, Style) {
    let (mark, color) = match status {
        AppStatus::Running => ("●", Color::Green),
        AppStatus::Stopped => ("○", Color::Red),
        AppStatus::Errored => ("✗", Color::Red),
        AppStatus::Starting | AppStatus::Stopping | AppStatus::Building | AppStatus::Waiting => {
            ("◌", Color::Yellow)
        }
        AppStatus::Backoff => ("↻", Color::Yellow),
        AppStatus::Unhealthy => ("▲", Color::Red),
    };
    (format!("{mark} {}", status.as_str()), bold().fg(color))
}

/// A column of the process list.
struct Column {
    title: &'static str,
    right: bool,
    /// When the pane is too narrow: 0 always stays, and the highest number goes first.
    drop: u8,
    /// The text and the style of this column for an app.
    cell: fn(&AppInfo) -> (String, Style),
}

fn dash_or(value: Option<String>) -> (String, Style) {
    match value {
        Some(value) => (value, Style::default()),
        None => ("-".to_string(), dim()),
    }
}

/// The numbers of an app without a process are stale values: a dash stands for them.
fn live(info: &AppInfo, value: String) -> (String, Style) {
    dash_or(info.state.status.has_child().then_some(value))
}

const COLUMNS: [Column; 10] = [
    Column {
        title: "ID",
        right: true,
        drop: 5,
        cell: |info| (info.spec.id.to_string(), dim()),
    },
    Column {
        title: "NAME",
        right: false,
        drop: 0,
        cell: |info| (clean(&info.spec.name), bold().fg(Color::Cyan)),
    },
    Column {
        title: "STATUS",
        right: false,
        drop: 0,
        cell: |info| badge(info.state.status),
    },
    Column {
        title: "↺",
        right: true,
        drop: 3,
        cell: |info| {
            let restarts = info.state.restarts;
            let style = if restarts == 0 {
                dim()
            } else {
                bold().fg(Color::Yellow)
            };
            (restarts.to_string(), style)
        },
    },
    Column {
        title: "CPU",
        right: true,
        drop: 1,
        cell: |info| live(info, format!("{:.1}%", info.state.cpu_percent)),
    },
    Column {
        title: "MEM",
        right: true,
        drop: 2,
        cell: |info| live(info, format_bytes(info.state.memory_bytes)),
    },
    Column {
        title: "UPTIME",
        right: true,
        drop: 4,
        cell: |info| live(info, format_duration(info.state.uptime_secs)),
    },
    Column {
        title: "PID",
        right: true,
        drop: 6,
        cell: |info| {
            let (text, _) = dash_or(info.state.pid.map(|p| p.to_string()));
            (text, dim())
        },
    },
    Column {
        title: "PORT",
        right: true,
        drop: 7,
        cell: |info| dash_or(info.state.port.map(|p| p.to_string())),
    },
    Column {
        title: "RUNTIME",
        right: false,
        drop: 8,
        cell: |info| (clean(&info.spec.mode.to_string()), dim()),
    },
];

/// The space between two columns, and the width of the selection bar's own column.
const GAP: u16 = 2;
const BAR: u16 = 1;
/// A name may be cut down to this before a column is left out.
const NAME_MIN: usize = 16;

fn render_processes(f: &mut Frame, app: &App, area: Rect) {
    if app.processes.is_empty() {
        let lines = vec![
            Line::from(""),
            Line::from(Span::styled("  No processes", bold())),
            Line::from(Span::styled(
                "  Start one with: oxidepm start <target>",
                dim(),
            )),
        ];
        f.render_widget(Paragraph::new(lines), area);
        return;
    }

    let cells: Vec<Vec<(String, Style)>> = app
        .processes
        .iter()
        .map(|info| COLUMNS.iter().map(|column| (column.cell)(info)).collect())
        .collect();
    let mut widths: Vec<usize> = COLUMNS
        .iter()
        .enumerate()
        .map(|(i, column)| {
            cells
                .iter()
                .map(|row| width(&row[i].0))
                .chain([width(column.title)])
                .max()
                .unwrap_or(0)
        })
        .collect();

    // leave columns out, least important first, until the rest fits; the name gives way before
    // any column does
    let room = usize::from(area.width);
    let mut shown: Vec<usize> = (0..COLUMNS.len()).collect();
    let needed = |shown: &[usize], widths: &[usize]| {
        let gaps = usize::from(GAP) * shown.len();
        usize::from(BAR) + gaps + shown.iter().map(|&i| widths[i]).sum::<usize>()
    };
    loop {
        let over = needed(&shown, &widths).saturating_sub(room);
        if over == 0 {
            break;
        }
        let floor = NAME_MIN.min(widths[1]);
        if widths[1] - floor >= over {
            widths[1] -= over;
            break;
        }
        let Some(out) = (0..shown.len())
            .filter(|&at| COLUMNS[shown[at]].drop > 0)
            .max_by_key(|&at| COLUMNS[shown[at]].drop)
        else {
            widths[1] = floor;
            break;
        };
        shown.remove(out);
    }

    let aligned = |text: String, column: &Column| {
        if column.right {
            Line::from(text).right_aligned()
        } else {
            Line::from(text)
        }
    };
    let header = Row::new(
        std::iter::once(Cell::from("")).chain(
            shown
                .iter()
                .map(|&i| Cell::from(aligned(COLUMNS[i].title.to_string(), &COLUMNS[i]))),
        ),
    )
    .style(dim());

    let rows: Vec<Row> = cells
        .into_iter()
        .enumerate()
        .map(|(n, mut row)| {
            let selected = n == app.selected;
            let bar = Cell::from(if selected { "▌" } else { "" });
            let rest = shown.iter().map(|&i| {
                let (text, mut style) = std::mem::take(&mut row[i]);
                let text = fit(text, widths[i]);
                if selected {
                    // Use full intensity on the reversed row.
                    style = style.remove_modifier(Modifier::DIM);
                }
                Cell::from(aligned(text, &COLUMNS[i])).style(style)
            });
            let cells: Vec<Cell> = std::iter::once(bar).chain(rest).collect();
            let style = if selected {
                bold().add_modifier(Modifier::REVERSED)
            } else {
                Style::default()
            };
            Row::new(cells).style(style)
        })
        .collect();

    let constraints = std::iter::once(Constraint::Length(BAR)).chain(
        shown
            .iter()
            .map(|&i| Constraint::Length(u16::try_from(widths[i]).unwrap_or(u16::MAX))),
    );
    let table = Table::new(rows, constraints)
        .header(header)
        .column_spacing(GAP);
    f.render_widget(table, area);
}

/// A one-line meter: the label, a bar `ratio` full, and the value.
fn meter(label: &str, ratio: f64, value: String, fill: Style, room: usize) -> Line<'static> {
    let label = format!("  {label:<11}");
    let cells = room
        .saturating_sub(width(&label) + width(&value) + 2)
        .min(30);
    let ratio = if ratio.is_finite() {
        ratio.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let full = ((cells as f64) * ratio).round() as usize;
    Line::from(vec![
        Span::styled(label, dim()),
        Span::styled("━".repeat(full), fill),
        Span::styled("─".repeat(cells.saturating_sub(full)), dim()),
        Span::raw("  "),
        Span::raw(value),
    ])
}

fn render_details(f: &mut Frame, app: &App, area: Rect) {
    let Some(info) = app.selected_app() else {
        let lines = vec![
            Line::from(""),
            Line::from(Span::styled("  No processes", bold())),
        ];
        f.render_widget(Paragraph::new(lines), area);
        return;
    };

    let field = |label: &str, value: Vec<Span<'static>>| {
        let mut spans = vec![Span::styled(format!("  {label:<11}"), dim())];
        spans.extend(value);
        Line::from(spans)
    };
    let plain = |text: String| vec![Span::raw(text)];
    let (state, state_style) = badge(info.state.status);
    let room = usize::from(area.width);
    let cpu = info.state.cpu_percent;
    // how it is first, then what it is
    let mut lines = vec![
        field(
            "Name:",
            vec![Span::styled(clean(&info.spec.name), bold().fg(Color::Cyan))],
        ),
        field("Status:", vec![Span::styled(state, state_style)]),
        meter(
            "CPU:",
            f64::from(cpu) / 100.0,
            format!("{cpu:.1}%"),
            bold().fg(Color::Green),
            room,
        ),
        // against one gibibyte, as a rough scale
        meter(
            "Memory:",
            info.state.memory_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
            format_bytes(info.state.memory_bytes),
            Style::default().fg(Color::Blue),
            room,
        ),
        field(
            "PID:",
            plain(
                info.state
                    .pid
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "-".to_string()),
            ),
        ),
        field("Restarts:", plain(info.state.restarts.to_string())),
        Line::from(""),
        field("ID:", plain(info.spec.id.to_string())),
        field("Runtime:", plain(clean(&info.spec.mode.to_string()))),
        field("Command:", plain(clean(&info.spec.command))),
        field("CWD:", plain(clean(&info.spec.cwd.display().to_string()))),
        field("Instances:", plain(info.spec.instances.to_string())),
    ];

    // the daemon shows environment values as a marker; the names are what is useful here
    let mut env: Vec<(&String, &String)> = info.spec.env.iter().collect();
    env.sort();
    if !env.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled("  Environment", bold())));
        for (k, v) in env.into_iter().take(10) {
            lines.push(Line::from(vec![
                Span::raw(format!("  {}", clean(k))),
                Span::styled(format!("={}", clean(v)), dim()),
            ]));
        }
    }
    f.render_widget(Paragraph::new(lines), area);
}

/// The lines of `logs` that fit in `height` rows when the view is `scroll` lines above the newest.
pub fn log_window(logs: &[String], height: usize, scroll: usize) -> &[String] {
    let scroll = scroll.min(logs.len().saturating_sub(height));
    let end = logs.len().saturating_sub(scroll);
    let start = end.saturating_sub(height);
    &logs[start..end]
}

/// A log line with its timestamp (the daemon's `[date time]` at the start) set back, so the
/// message is what the eye lands on. Where there is no room for both (`narrow`), the message
/// is what is shown.
fn log_line(line: &str, narrow: bool) -> Line<'_> {
    match line.find(']') {
        Some(end) if line.starts_with('[') && end <= 32 => {
            let message = &line[end + 1..];
            if narrow {
                Line::from(message.strip_prefix(' ').unwrap_or(message))
            } else {
                Line::from(vec![Span::styled(&line[..=end], dim()), Span::raw(message)])
            }
        }
        _ => Line::from(line),
    }
}

fn render_logs(f: &mut Frame, app: &App, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0)])
        .split(area);

    let mut title = vec![Span::styled(" Logs", bold())];
    if let Some(info) = app.selected_app() {
        title.push(Span::styled(
            format!(" - {}", clean(&info.spec.name)),
            bold().fg(Color::Cyan),
        ));
    }
    if app.log_scroll > 0 {
        title.push(Span::styled(
            "  (scrolled; End shows the latest)",
            bold().fg(Color::Yellow),
        ));
    }
    f.render_widget(Paragraph::new(Line::from(title)), chunks[0]);

    let rows = usize::from(chunks[1].height);
    let lines: Vec<Line> = log_window(&app.logs, rows, app.log_scroll)
        .iter()
        .map(|line| {
            let mut line = log_line(line, area.width < 50);
            line.spans.insert(0, Span::raw(" "));
            line
        })
        .collect();
    f.render_widget(Paragraph::new(lines), chunks[1]);
}

pub fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_073_741_824 {
        format!("{:.1}G", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1_048_576 {
        format!("{:.1}M", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.0}K", bytes as f64 / 1024.0)
    } else {
        format!("{bytes}B")
    }
}

pub fn format_duration(secs: u64) -> String {
    if secs >= 86400 {
        format!("{}d", secs / 86400)
    } else if secs >= 3600 {
        format!("{}h", secs / 3600)
    } else if secs >= 60 {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Action, Confirm};
    use crate::testkit::*;
    use ratatui::{backend::TestBackend, buffer::Buffer, Terminal};

    fn draw_buffer(app: &App, width: u16, height: u16) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| ui(f, app)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn draw(app: &App, width: u16, height: u16) -> String {
        let buffer = draw_buffer(app, width, height);
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn busy_app(tab: Tab) -> App {
        let mut app = App::new();
        app.processes = vec![app_info(7, "web"), app_info(8, "api")];
        app.logs = (0..50).map(|i| format!("line {i}")).collect();
        app.tab = tab;
        app
    }

    fn app_info(id: u32, name: &str) -> oxidepm_core::AppInfo {
        let mut info = app(id, name);
        info.spec
            .env
            .insert("TOKEN".to_string(), "<redacted>".to_string());
        info
    }

    #[test]
    fn the_process_table_keeps_its_layout_and_colours_after_resize() {
        let app = busy_app(Tab::Processes);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| ui(frame, &app)).unwrap();
        terminal.backend_mut().resize(40, 14);
        terminal.draw(|frame| ui(frame, &app)).unwrap();

        let buffer = terminal.backend().buffer();
        let (rows, remainder) = buffer.content().as_chunks::<40>();
        assert!(remainder.is_empty());
        let rows: Vec<String> = rows
            .iter()
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect();
        // no boxes: the tabs, a rule, the list, a rule, the keys. At 40 columns the name of the
        // program and the less important columns and keys have given way
        assert_eq!(
            rows.iter().map(|row| row.trim_end()).collect::<Vec<_>>(),
            [
                "  Processes  Details  Logs",
                " ──────────────────────────────────────",
                "    NAME  STATUS     ↺   CPU  MEM",
                " ▌  web   ● running  0  0.0%   0B",
                "    api   ● running  0  0.0%   0B",
                "",
                "",
                "",
                "",
                "",
                "",
                "",
                " ──────────────────────────────────────",
                " s stop   r restart   q quit",
            ]
        );
        // the open tab reverses the terminal defaults, the others are dim
        assert_eq!(buffer[(2, 0)].fg, Color::Reset);
        assert_eq!(buffer[(2, 0)].modifier, Modifier::BOLD | Modifier::REVERSED);
        assert_eq!(buffer[(13, 0)].modifier, Modifier::DIM);
        // rules and column titles are dim
        assert_eq!(buffer[(1, 1)].modifier, Modifier::DIM);
        assert_eq!(buffer[(4, 2)].modifier, Modifier::DIM);
        // the selected row keeps the bar and reverses both the name and the state
        assert_eq!(buffer[(1, 3)].symbol(), "▌");
        assert_eq!(buffer[(1, 3)].fg, Color::Reset);
        assert_eq!(buffer[(4, 3)].bg, Color::Reset);
        assert_eq!(buffer[(4, 3)].fg, Color::Cyan);
        assert_eq!(buffer[(4, 3)].modifier, Modifier::BOLD | Modifier::REVERSED);
        assert_eq!(buffer[(10, 3)].fg, Color::Green);
        assert_eq!(buffer[(10, 3)].bg, Color::Reset);
        assert_eq!(
            buffer[(10, 3)].modifier,
            Modifier::BOLD | Modifier::REVERSED
        );
        // the row below it: no selection, the state still green, the quiet numbers dim
        assert_eq!(buffer[(4, 4)].bg, Color::Reset);
        assert_eq!(buffer[(10, 4)].fg, Color::Green);
        assert_eq!(buffer[(21, 4)].modifier, Modifier::DIM);
        // the key and its description both use the dimmed terminal foreground
        assert_eq!(buffer[(1, 13)].fg, Color::Reset);
        assert_eq!(buffer[(1, 13)].modifier, Modifier::DIM);
        assert_eq!(buffer[(3, 13)].modifier, Modifier::DIM);
    }

    #[test]
    fn selected_row_is_marked_without_a_background_colour() {
        let mut app = busy_app(Tab::Processes);
        app.selected = 1;
        let buffer = draw_buffer(&app, 80, 12);
        for x in 1..79 {
            assert_eq!(buffer[(x, 4)].bg, Color::Reset, "column {x}");
            assert!(
                buffer[(x, 4)].modifier.contains(Modifier::REVERSED),
                "column {x}"
            );
            assert!(
                !buffer[(x, 3)].modifier.contains(Modifier::REVERSED),
                "column {x}"
            );
        }
        assert_eq!(buffer[(1, 4)].symbol(), "▌");
    }

    #[test]
    fn help_line_is_dimmed_not_grey() {
        for tab in Tab::ALL {
            let buffer = draw_buffer(&busy_app(tab), 80, 12);
            assert!(buffer[(1, 11)].modifier.contains(Modifier::DIM), "{tab:?}");
            for cell in &buffer.content()[80 * 11..] {
                if cell.symbol() != " " {
                    assert_eq!(cell.fg, Color::Reset, "{tab:?}: {cell:?}");
                    assert_eq!(cell.modifier, Modifier::DIM, "{tab:?}: {cell:?}");
                }
            }
        }
    }

    #[test]
    fn view_uses_only_named_ansi_colors_and_modifiers() {
        use AppStatus::*;
        let check = |app: &App| {
            let buffer = draw_buffer(app, 100, 30);
            for cell in buffer.content() {
                for color in [cell.fg, cell.bg] {
                    assert!(
                        !matches!(color, Color::Rgb(..) | Color::Indexed(_)),
                        "{cell:?}"
                    );
                }
            }
        };

        for tab in Tab::ALL {
            check(&App { tab, ..App::new() });
            let mut app = busy_app(tab);
            app.processes[0].state.cpu_percent = 95.0;
            app.processes[0].state.memory_bytes = 512 * 1024 * 1024;
            app.processes[0].state.restarts = 1;
            app.logs[0] = "[2026-01-01 00:00:00] started".into();
            for status in [
                Running, Stopped, Errored, Starting, Stopping, Building, Waiting, Backoff,
                Unhealthy,
            ] {
                app.processes[0].state.status = status;
                check(&app);
            }
            app.log_scroll = 30;
            app.link_error = Some("daemon disconnected".into());
            check(&app);
            app.note = Some(Note::Info("restarted 'web'".into()));
            check(&app);
            app.note = Some(Note::Error("could not restart 'web'".into()));
            check(&app);
            app.confirm = Some(Confirm {
                action: Action::Restart,
                id: 7,
                name: "web".into(),
            });
            check(&app);
        }
    }

    #[test]
    fn a_wide_terminal_shows_every_column_and_a_summary() {
        let mut app = busy_app(Tab::Processes);
        app.processes[1].state.status = oxidepm_core::AppStatus::Errored;
        app.processes[1].state.pid = None;
        app.processes[1].state.restarts = 15;
        let screen = draw(&app, 100, 10);
        let rows: Vec<&str> = screen.lines().map(str::trim_end).collect();
        assert_eq!(
            &rows[..5],
            [
                " OxidePM Monitor   Processes  Details  Logs                                       2 apps  1 running",
                " ──────────────────────────────────────────────────────────────────────────────────────────────────",
                "    ID  NAME  STATUS      ↺   CPU  MEM  UPTIME   PID  PORT  RUNTIME",
                " ▌   7  web   ● running   0  0.0%   0B      0s  1007     -  cmd",
                "     8  api   ✗ errored  15     -    -       -     -     -  cmd",
            ]
        );
        assert_eq!(
            rows[9],
            " ↑↓ select   s stop   r restart   l logs   tab switch   q quit"
        );
    }

    #[test]
    fn a_long_name_is_cut_with_an_ellipsis_before_a_column_goes() {
        let mut app = busy_app(Tab::Processes);
        app.processes[1].spec.name = "report-worker-with-a-long-name".to_string();
        let screen = draw(&app, 50, 8);
        assert!(screen.contains("report-worker-with-…"), "{screen}");
        assert!(screen.contains("NAME") && screen.contains("STATUS") && screen.contains("CPU"));
    }

    #[test]
    fn every_state_has_a_mark_a_word_and_a_colour() {
        use AppStatus::*;
        for (status, text, color) in [
            (Running, "● running", Color::Green),
            (Stopped, "○ stopped", Color::Red),
            (Errored, "✗ errored", Color::Red),
            (Starting, "◌ starting", Color::Yellow),
            (Stopping, "◌ stopping", Color::Yellow),
            (Building, "◌ building", Color::Yellow),
            (Waiting, "◌ waiting", Color::Yellow),
            (Backoff, "↻ backoff", Color::Yellow),
            (Unhealthy, "▲ unhealthy", Color::Red),
        ] {
            let (badge, style) = badge(status);
            assert_eq!(badge, text);
            assert_eq!(style.fg, Some(color), "{text}");
            assert_eq!(style.add_modifier, Modifier::BOLD, "{text}");
        }
    }

    #[test]
    fn details_show_the_name_and_meter_values_with_their_colours() {
        let mut app = busy_app(Tab::Details);
        app.processes[0].state.cpu_percent = 95.0;
        app.processes[0].state.memory_bytes = 512 * 1024 * 1024;
        let buffer = draw_buffer(&app, 80, 24);
        assert_eq!(buffer[(14, 2)].fg, Color::Cyan);
        assert_eq!(buffer[(14, 2)].modifier, Modifier::BOLD);
        assert_eq!(buffer[(14, 4)].symbol(), "━");
        assert_eq!(buffer[(14, 4)].fg, Color::Green);
        assert_eq!(buffer[(14, 4)].modifier, Modifier::BOLD);
        assert_eq!(buffer[(14, 5)].symbol(), "━");
        assert_eq!(buffer[(14, 5)].fg, Color::Blue);
        let screen = draw(&app, 80, 24);
        assert!(screen.contains("95.0%"), "{screen}");
        assert!(screen.contains("512.0M"), "{screen}");
    }

    #[test]
    fn the_logs_tab_draws_in_panes_of_every_small_height_without_panicking() {
        for height in 0..=12u16 {
            for width in [0u16, 1, 2, 5, 20, 80] {
                let app = busy_app(Tab::Logs);
                let _ = draw(&app, width, height);
            }
        }
    }

    #[test]
    fn every_tab_draws_at_every_small_size_without_panicking() {
        for tab in Tab::ALL {
            for height in 0..=14u16 {
                for width in [0u16, 1, 3, 10, 40, 120] {
                    let mut app = busy_app(tab);
                    let _ = draw(&app, width, height);
                    app.processes.clear();
                    app.logs.clear();
                    let _ = draw(&app, width, height);
                }
            }
        }
    }

    #[test]
    fn the_newest_lines_show_and_scrolling_moves_the_window_back() {
        let logs: Vec<String> = (0..10).map(|i| i.to_string()).collect();
        assert_eq!(log_window(&logs, 3, 0), ["7", "8", "9"]);
        assert_eq!(log_window(&logs, 3, 2), ["5", "6", "7"]);
        assert_eq!(
            log_window(&logs, 3, 100),
            ["0", "1", "2"],
            "never past the oldest"
        );
        assert_eq!(
            log_window(&logs, 20, 5),
            logs.as_slice(),
            "all of it when it fits"
        );
        assert!(log_window(&logs, 0, 0).is_empty());
        assert!(log_window(&[], 5, 3).is_empty());
    }

    #[test]
    fn the_logs_tab_shows_the_newest_lines_and_the_scrolled_ones_on_request() {
        let mut app = busy_app(Tab::Logs);
        let screen = draw(&app, 60, 14);
        assert!(
            screen.contains("line 49") && !screen.contains("line 0 "),
            "{screen}"
        );
        assert!(screen.contains("Logs - web"));
        app.log_scroll = 40;
        let screen = draw(&app, 60, 14);
        assert!(
            screen.contains("line 9") && !screen.contains("line 49"),
            "{screen}"
        );
        assert!(screen.contains("scrolled"));
    }

    #[test]
    fn the_question_and_the_errors_take_the_bottom_line() {
        let mut app = busy_app(Tab::Processes);
        assert!(bottom_line(&app).0.contains("s stop"));
        app.link_error = Some("daemon: the daemon is gone".to_string());
        assert_eq!(bottom_line(&app).0, "daemon: the daemon is gone");
        app.note = Some(Note::Info("stopped 'web'".to_string()));
        assert_eq!(
            bottom_line(&app).0,
            "stopped 'web'",
            "the last action comes before an old problem"
        );
        app.confirm = Some(Confirm {
            action: Action::Restart,
            id: 7,
            name: "web".to_string(),
        });
        assert_eq!(bottom_line(&app).0, "Restart 'web'? y/n");
        let screen = draw(&app, 80, 20);
        assert!(screen.contains("Restart 'web'? y/n"), "{screen}");
        assert!(
            screen.contains("y confirms, any other key cancels"),
            "the question says what answers it: {screen}"
        );
        // a narrow terminal keeps the question whole and leaves the reminder out
        let screen = draw(&app, 30, 20);
        assert!(screen.contains("Restart 'web'? y/n"), "{screen}");
        assert!(!screen.contains("confirms"), "{screen}");
        app.confirm = None;
        app.note = Some(Note::Error(
            "stop 'web': E_POLICY_DENIED: protected".to_string(),
        ));
        let screen = draw(&app, 80, 20);
        assert!(
            screen.contains("✗ stop 'web': E_POLICY_DENIED: protected"),
            "{screen}"
        );
    }

    #[test]
    fn the_details_show_environment_names_with_the_daemons_marker_and_never_a_value() {
        let app = busy_app(Tab::Details);
        let screen = draw(&app, 80, 30);
        assert!(screen.contains("TOKEN=<redacted>"), "{screen}");
        assert!(screen.contains("Runtime:"));
    }

    #[test]
    fn sizes_and_times_read_as_before() {
        assert_eq!(format_bytes(500), "500B");
        assert_eq!(format_bytes(2048), "2K");
        assert_eq!(format_bytes(1_500_000), "1.4M");
        assert_eq!(format_bytes(2_000_000_000), "1.9G");
        assert_eq!(format_duration(30), "30s");
        assert_eq!(format_duration(90), "1m");
        assert_eq!(format_duration(3700), "1h");
        assert_eq!(format_duration(90000), "1d");
    }
}
