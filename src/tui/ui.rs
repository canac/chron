use super::app::{App, MESSAGE_DURATION, Pane, PaneAreas};
use super::logs::MAX_BYTES;
use super::source::{HISTORY_LEN, JobRow};
use crate::database::{JobStatus, Run, RunStatus};
use chrono::{DateTime, Duration, Local, NaiveDateTime, Utc};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Cell, Clear, Paragraph, Row, Scrollbar, ScrollbarOrientation, ScrollbarState,
    Table, TableState,
};

const JOBS_WIDTH: u16 = 46;
const ACCENT: Color = Color::Cyan;

/// Draw the dashboard and return where its panes were drawn
pub fn draw(frame: &mut Frame, app: &App) -> PaneAreas {
    let banners = banners(app);
    let [banner_area, main, footer] = Layout::vertical([
        Constraint::Length(u16::try_from(banners.len()).unwrap_or(0)),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(frame.area());
    frame.render_widget(Paragraph::new(banners), banner_area);

    let [left, right] =
        Layout::horizontal([Constraint::Length(JOBS_WIDTH), Constraint::Min(0)]).areas(main);
    let jobs_offset = draw_jobs(frame, app, left);

    let detail = detail_lines(app);
    let [detail_area, runs_area, logs_area] = Layout::vertical([
        Constraint::Length(u16::try_from(detail.len() + 2).unwrap_or(u16::MAX)),
        Constraint::Percentage(35),
        Constraint::Min(3),
    ])
    .areas(right);
    let title = app
        .selected_job
        .as_ref()
        .map_or_else(String::new, |name| format!(" {name} "));
    frame.render_widget(
        Paragraph::new(detail).block(Block::bordered().title(title.bold())),
        detail_area,
    );
    let runs_offset = draw_runs(frame, app, runs_area);
    draw_logs(frame, app, logs_area);
    draw_footer(frame, app, footer);
    if app.show_help {
        draw_help(frame);
    }
    PaneAreas {
        jobs: left,
        runs: runs_area,
        logs: logs_area,
        jobs_offset,
        runs_offset,
    }
}

fn banners(app: &App) -> Vec<Line<'static>> {
    let mut banners = Vec::new();
    if !app.source.is_connected() {
        banners.push(Line::from(
            " Not connected to chron. Connecting... ".white().on_red(),
        ));
    }
    if let Some(error) = app.source.chronfile_error() {
        let first_line = error.lines().next().unwrap_or_default();
        banners.push(Line::from(
            format!(" Chronfile failed to reload: {first_line} ")
                .black()
                .on_yellow(),
        ));
    }
    banners
}

fn border_style(app: &App, pane: Pane) -> Style {
    Style::new().fg(if app.focus == pane {
        ACCENT
    } else {
        Color::DarkGray
    })
}

fn pane_block(app: &App, pane: Pane) -> Block<'static> {
    Block::bordered().border_style(border_style(app, pane))
}

fn highlight(app: &App, pane: Pane) -> Style {
    let style = Style::new().bg(Color::DarkGray);
    if app.focus == pane {
        style.add_modifier(Modifier::BOLD)
    } else {
        style
    }
}

/// Draw the jobs pane and return the index of its first visible row
fn draw_jobs(frame: &mut Frame, app: &App, area: Rect) -> usize {
    let block = pane_block(app, Pane::Jobs).title(" jobs ");

    if app.source.jobs().is_empty() {
        frame.render_widget(Paragraph::new("No jobs".dim()).block(block), area);
        return 0;
    }

    let summaries: Vec<_> = app
        .source
        .jobs()
        .iter()
        .map(|row| job_summary(row, app.absolute_times))
        .collect();
    // The minimum fits relative times like "retry 59m" so the column doesn't jitter as they tick
    let status_width = summaries.iter().map(Span::width).max().unwrap_or(0).max(9);
    let rows = app
        .source
        .jobs()
        .iter()
        .zip(summaries)
        .map(|(row, summary)| {
            Row::new([
                Cell::from(row.job.name.clone()),
                Cell::from(summary),
                Cell::from(history_strip(&row.history)),
            ])
        });
    let table = Table::new(
        rows,
        [
            Constraint::Fill(1),
            Constraint::Length(u16::try_from(status_width).unwrap_or(u16::MAX)),
            Constraint::Length(u16::try_from(HISTORY_LEN).unwrap_or(10)),
        ],
    )
    .block(block)
    .row_highlight_style(highlight(app, Pane::Jobs));
    let mut state = TableState::default().with_selected(app.selected_job_index());
    frame.render_stateful_widget(table, area, &mut state);
    state.offset()
}

/// Return a job's short status for the jobs list
fn job_summary(row: &JobRow, absolute: bool) -> Span<'static> {
    match row.job.status {
        JobStatus::Running { .. } => "running".fg(ACCENT),
        JobStatus::Waiting { next_run, retry } => {
            let when = if retry && !absolute {
                until(next_run)
            } else {
                next_run_time(next_run, absolute)
            };
            if retry {
                format!("retry {when}").yellow()
            } else {
                when.into()
            }
        }
        JobStatus::Completed if row.last_failed() => "failed".red(),
        JobStatus::Completed => "done".dim(),
    }
}

/// Draw the job's recent results, oldest to newest
fn history_strip(history: &[Run]) -> Line<'static> {
    let mut spans = vec![Span::from("·".repeat(HISTORY_LEN.saturating_sub(history.len()))).dim()];
    spans.extend(history.iter().rev().map(|run| status_mark(&run.status)));
    Line::from(spans)
}

/// Return the colored mark for a run's outcome
fn status_mark(status: &RunStatus) -> Span<'static> {
    match status {
        RunStatus::Running { .. } => "▶".fg(ACCENT),
        RunStatus::Completed { status_code: 0, .. } => "●".green(),
        RunStatus::Completed { .. } => "✗".red(),
        RunStatus::TimedOut { .. } => "◷".red(),
        RunStatus::Killed => "■".yellow(),
    }
}

fn detail_lines(app: &App) -> Vec<Line<'static>> {
    let Some(row) = app.selected_job_row() else {
        return vec![Line::from("No job selected".dim())];
    };
    let config = &row.job.config;
    let label = |text: &str| Span::from(format!("{text:<10}")).dim();

    let mut lines = vec![Line::from(vec![
        label("command"),
        config.command.clone().bold(),
    ])];
    lines.push(Line::from(vec![
        label("schedule"),
        config
            .schedule
            .clone()
            .unwrap_or_else(|| String::from("on startup"))
            .into(),
    ]));
    if let Some(working_dir) = &config.working_dir {
        lines.push(Line::from(vec![
            label("directory"),
            working_dir.display().to_string().into(),
        ]));
    }
    lines.push(Line::from(vec![
        label("status"),
        long_status(row, app.absolute_times),
    ]));
    lines.push(Line::from(vec![
        label("logs"),
        config.log_dir.display().to_string().into(),
    ]));
    lines
}

/// Return a job's one-line status for the detail pane
fn long_status(row: &JobRow, absolute: bool) -> Span<'static> {
    let latest = row.history.first();
    match row.job.status {
        JobStatus::Running { .. } => latest
            .and_then(Run::execution_time)
            .map_or_else(
                || String::from("running"),
                |time| format!("running {}", ticking(time, compact)),
            )
            .fg(ACCENT),
        JobStatus::Waiting {
            next_run,
            retry: true,
        } => {
            let attempt = latest.map_or_default(|run| {
                let next = run.attempt_number() + 1;
                run.total_attempts()
                    .map_or_else(|| format!(" {next}"), |total| format!(" {next}/{total}"))
            });
            format!("retry{attempt} {}", next_run_time(next_run, absolute)).yellow()
        }
        JobStatus::Waiting { next_run, .. } => {
            format!("next {}", next_run_time(next_run, absolute)).into()
        }
        JobStatus::Completed => "done".dim(),
    }
}

/// Draw the runs pane and return the index of its first visible row
fn draw_runs(frame: &mut Frame, app: &App, area: Rect) -> usize {
    let block = pane_block(app, Pane::Runs).title(format!(" runs ({}) ", app.source.runs().len()));
    let show_attempt = app
        .source
        .runs()
        .iter()
        .any(|run| run.total_attempts() != Some(1));

    let mut header = vec!["started", "took", "late"];
    let mut widths = vec![
        Constraint::Length(16),
        Constraint::Length(8),
        Constraint::Length(8),
    ];
    if show_attempt {
        header.push("attempt");
        widths.push(Constraint::Length(8));
    }
    header.push("status");
    widths.push(Constraint::Fill(1));

    let rows = app.source.runs().iter().map(|run| {
        let mut cells = vec![
            Cell::from(run_time(app, run.started_at())),
            Cell::from(run.execution_time().map_or_default(|time| {
                if matches!(run.status, RunStatus::Running { .. }) {
                    ticking(time, compact)
                } else {
                    compact(&time)
                }
            })),
            Cell::from(run.late().map_or_default(|late| compact(&late))),
        ];
        if show_attempt {
            let attempt = run.attempt_number();
            cells.push(Cell::from(run.total_attempts().map_or_else(
                || attempt.to_string(),
                |total| format!("{attempt}/{total}"),
            )));
        }
        cells.push(Cell::from(run_status(run)));
        Row::new(cells)
    });
    let table = Table::new(rows, widths)
        .header(Row::new(header).bold())
        .block(block)
        .row_highlight_style(highlight(app, Pane::Runs));
    let mut state = TableState::default().with_selected(app.selected_run_index());
    frame.render_stateful_widget(table, area, &mut state);
    state.offset()
}

fn run_status(run: &Run) -> Span<'static> {
    let text = match run.status {
        RunStatus::Running { pid } => format!("pid {pid}"),
        RunStatus::Completed { status_code: 0, .. } => String::from("ok"),
        RunStatus::Completed { status_code, .. } => format!("exit {status_code}"),
        RunStatus::TimedOut { .. } => String::from("timed out"),
        RunStatus::Killed => String::from("killed"),
    };
    Span::styled(text, status_mark(&run.status).style)
}

fn draw_logs(frame: &mut Frame, app: &App, area: Rect) {
    let running = app
        .selected_run_index()
        .is_some_and(|index| matches!(app.source.runs()[index].status, RunStatus::Running { .. }));
    let border = border_style(app, Pane::Logs);
    let block = pane_block(app, Pane::Logs);
    let Some(logs) = &app.logs else {
        frame.render_widget(
            Paragraph::new("No runs yet".dim()).block(block.title(" logs ")),
            area,
        );
        return;
    };

    let height = usize::from(area.height.saturating_sub(2));
    let scroll = logs.scroll(height);
    let mut title = vec![String::from("logs")];
    if logs.trimmed {
        title.push(format!("last {} MB", MAX_BYTES >> 20));
    }
    if running && logs.follow {
        title.push(String::from("following"));
    }
    if logs.unread() {
        title.push(String::from("new output below"));
    }
    let title = format!(" {} ", title.join(" · "));
    let block = block.title(title).title_bottom(
        Line::from(format!(" {} ", logs.path.display()))
            .dim()
            .right_aligned(),
    );

    if logs.missing {
        let text = "Log expired or deleted".dim();
        frame.render_widget(Paragraph::new(text).block(block), area);
        return;
    }
    if logs.line_count() == 0 {
        frame.render_widget(Paragraph::new("(no output yet)".dim()).block(block), area);
        return;
    }

    let lines = logs
        .text
        .lines
        .iter()
        .skip(scroll)
        .take(height)
        .cloned()
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines).block(block), area);

    let max_scroll = logs.max_scroll(height);
    if max_scroll > 0 {
        let mut state = ScrollbarState::new(max_scroll + 1)
            .position(scroll)
            .viewport_content_length(height);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(Some("│"))
            .track_style(border)
            .thumb_style(border);
        frame.render_stateful_widget(scrollbar, area.inner(Margin::new(0, 1)), &mut state);
    }
}

fn draw_footer(frame: &mut Frame, app: &App, area: Rect) {
    let message = message_line(app);
    let message_width = message.as_ref().map_or(0, Line::width);
    let [left, right] = Layout::horizontal([
        Constraint::Min(0),
        Constraint::Length(u16::try_from(message_width + 1).unwrap_or(u16::MAX)),
    ])
    .areas(area);
    let keys = [
        ("t", "trigger"),
        ("x", "kill"),
        ("o", "open logs"),
        ("e", "edit Chronfile"),
        ("?", "help"),
        ("q", "quit"),
    ];
    let hints = keys
        .iter()
        .flat_map(|(key, action)| key_hint(key, action))
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(Line::from(hints)), left);
    if let Some(message) = message {
        frame.render_widget(Paragraph::new(message.right_aligned()), right);
    }
}

fn message_line(app: &App) -> Option<Line<'static>> {
    let message = app
        .message
        .as_ref()
        .filter(|message| message.at.elapsed() < MESSAGE_DURATION)?;
    let text = message.text.clone();
    Some(Line::from(if message.error {
        text.red()
    } else {
        text.green()
    }))
}

fn key_hint(key: &str, action: &str) -> [Span<'static>; 2] {
    [
        Span::from(format!(" {key} ")).fg(ACCENT).bold(),
        Span::from(format!("{action} ")).dim(),
    ]
}

/// Build one column of the help panel, padding each key to `key_width` columns
fn help_section(
    title: &str,
    key_width: usize,
    entries: &[(Span<'static>, &str)],
) -> Vec<Line<'static>> {
    let mut lines = vec![Line::from(title.to_owned().bold())];
    for (key, description) in entries {
        let pad = " ".repeat(key_width.saturating_sub(key.width()));
        lines.push(Line::from(vec![
            key.clone(),
            pad.into(),
            (*description).to_owned().into(),
        ]));
    }
    lines
}

fn help_columns() -> [Vec<Line<'static>>; 3] {
    let key = |text: &'static str| Span::from(text);
    let mut general = help_section(
        "General",
        11,
        &[
            (key("?"), "Show this help"),
            (key("q"), "Quit"),
            (key("Tab/Enter"), "Next pane"),
            (key("Shift+Tab"), "Previous pane"),
            (key("Esc"), "Previous pane"),
            (key("f"), "Toggle time format"),
            (key("e"), "Edit Chronfile"),
        ],
    );
    general.push(Line::default());
    general.extend(help_section(
        "Selected job",
        11,
        &[
            (key("t"), "Trigger now"),
            (key("x"), "Kill run"),
            (key("o"), "Open logs"),
        ],
    ));

    let navigation = help_section(
        "Navigation",
        10,
        &[
            (key("j/↓"), "Down"),
            (key("k/↑"), "Up"),
            (key("PgDn/␣"), "Page down"),
            (key("b/PgUp"), "Page up"),
            (key("g/Home"), "Top"),
            (key("G/End"), "Bottom"),
            (key("Click"), "Select"),
            (key("Wheel"), "Scroll"),
        ],
    );

    let legend = help_section(
        "Run marks",
        2,
        &[
            (status_mark(&RunStatus::Running { pid: 0 }), "Running"),
            (
                status_mark(&RunStatus::Completed {
                    status_code: 0,
                    ended_at: NaiveDateTime::default(),
                }),
                "Passed",
            ),
            (
                status_mark(&RunStatus::Completed {
                    status_code: 1,
                    ended_at: NaiveDateTime::default(),
                }),
                "Failed",
            ),
            (
                status_mark(&RunStatus::TimedOut {
                    ended_at: NaiveDateTime::default(),
                }),
                "Timed out",
            ),
            (status_mark(&RunStatus::Killed), "Killed"),
            ("·".dim(), "No run yet"),
        ],
    );

    [general, navigation, legend]
}

fn draw_help(frame: &mut Frame) {
    // General, Navigation, and Run marks, each including a one-cell margin on both sides
    let widths = [32u16, 22, 16];
    let columns = help_columns();
    let col_height = columns.iter().map(Vec::len).max().unwrap_or(0);
    let height = u16::try_from(col_height)
        .unwrap_or(u16::MAX)
        .saturating_add(2);
    // 3 columns + 2 separators + 2 borders
    let area = frame.area().centered(
        Constraint::Length(widths.iter().sum::<u16>() + 4),
        Constraint::Length(height),
    );
    frame.render_widget(Clear, area);
    let block = Block::bordered()
        .border_style(Style::new().fg(ACCENT))
        .title(" Keyboard Shortcuts ")
        .title_bottom(Line::from(" Press Esc to close ").dim().right_aligned());
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let [first, sep1, second, sep2, third] = Layout::horizontal([
        Constraint::Length(widths[0]),
        Constraint::Length(1),
        Constraint::Length(widths[1]),
        Constraint::Length(1),
        Constraint::Length(widths[2]),
    ])
    .areas(inner);
    let margin = Margin::new(1, 0);
    let separator = Block::default()
        .borders(Borders::RIGHT)
        .border_style(Style::new().fg(Color::DarkGray));
    let [general, navigation, legend] = columns;
    frame.render_widget(Paragraph::new(general), first.inner(margin));
    frame.render_widget(separator.clone(), sep1);
    frame.render_widget(Paragraph::new(navigation), second.inner(margin));
    frame.render_widget(separator, sep2);
    frame.render_widget(Paragraph::new(legend), third.inner(margin));
}

/// Format when a job runs next, like "in 5s", "at 10:17", or "on Dec 12"
fn next_run_time(time: DateTime<Utc>, absolute: bool) -> String {
    if absolute {
        short_timestamp(time.with_timezone(&Local))
    } else {
        format!("in {}", until(time))
    }
}

/// Format a run's start time compactly, relative or absolute
fn run_time(app: &App, time: DateTime<Local>) -> String {
    if app.absolute_times {
        time.format("%b %e %H:%M:%S").to_string()
    } else {
        format!("{} ago", ticking(Local::now() - time, compact))
    }
}

fn short_timestamp(time: DateTime<Local>) -> String {
    if time.date_naive() == Local::now().date_naive() {
        time.format("at %H:%M").to_string()
    } else {
        time.format("on %b %-d").to_string()
    }
}

fn until(time: DateTime<Utc>) -> String {
    ticking(time - Utc::now(), compact)
}

/// Format a duration that changes on every redraw, hiding milliseconds that would flicker
fn ticking(duration: Duration, format: impl Fn(&Duration) -> String) -> String {
    if duration < Duration::seconds(1) {
        String::from("<1s")
    } else {
        format(&duration)
    }
}

/// Format a duration in its largest whole unit, like "40m" or "850ms"
fn compact(duration: &Duration) -> String {
    let millis = duration.num_milliseconds().max(0);
    match millis {
        n if n < 1000 => format!("{n}ms"),
        n if n < 60_000 => format!("{}s", n / 1000),
        n if n < 3_600_000 => format!("{}m", n / 60_000),
        n if n < 86_400_000 => format!("{}h", n / 3_600_000),
        n => format!("{}d", n / 86_400_000),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compact() {
        assert_eq!(compact(&Duration::milliseconds(-5)), "0ms");
        assert_eq!(compact(&Duration::milliseconds(850)), "850ms");
        assert_eq!(compact(&Duration::seconds(59)), "59s");
        assert_eq!(compact(&Duration::minutes(40)), "40m");
        assert_eq!(compact(&Duration::hours(3)), "3h");
        assert_eq!(compact(&Duration::days(2)), "2d");
    }

    #[test]
    fn test_ticking_hides_milliseconds() {
        assert_eq!(ticking(Duration::milliseconds(-5), compact), "<1s");
        assert_eq!(ticking(Duration::milliseconds(999), compact), "<1s");
        assert_eq!(ticking(Duration::seconds(1), compact), "1s");
    }
}
