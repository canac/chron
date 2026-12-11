use super::logs::LogView;
use super::source::{JobRow, Outcome, Source};
use super::ui;
use crate::database::{KillResult, TriggerResult};
use anyhow::Result;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::layout::{Position, Rect};
use std::io::{self, stdout};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::time::{Duration, Instant};

const REFRESH_INTERVAL: Duration = Duration::from_millis(500);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
pub const MESSAGE_DURATION: Duration = Duration::from_secs(5);
const WHEEL_LOG_LINES: isize = 3;
const DEFAULT_PAGER: &str = if cfg!(windows) { "more" } else { "less -R" };
const DEFAULT_EDITOR: &str = if cfg!(windows) { "notepad" } else { "vi" };

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Pane {
    Jobs,
    Runs,
    Logs,
}

/// Where the panes were last drawn, for mapping mouse events to panes and rows
#[derive(Default)]
pub struct PaneAreas {
    pub jobs: Rect,
    pub runs: Rect,
    pub logs: Rect,
    /// The index of the first visible row in each table
    pub jobs_offset: usize,
    pub runs_offset: usize,
}

pub struct Message {
    pub text: String,
    pub error: bool,
    pub at: Instant,
}

pub struct App {
    pub source: Source,
    last_refresh: Option<Instant>,
    startup_job: Option<String>,
    quit: bool,

    pub selected_job: Option<String>,
    /// The run to show, or None to track the newest run
    pub pinned_run: Option<u32>,
    pub focus: Pane,
    /// The help dialog takes over the keyboard and mouse until it closes
    pub show_help: bool,
    pub absolute_times: bool,
    pub logs: Option<LogView>,
    pub message: Option<Message>,
    areas: PaneAreas,
}

impl App {
    /// Create a dashboard that opens on `job`'s runs, or on the jobs list if `job` is None
    pub fn new(data_dir: PathBuf, job: Option<String>) -> Self {
        let focus = if job.is_some() {
            Pane::Runs
        } else {
            Pane::Jobs
        };
        Self {
            source: Source::new(data_dir),
            last_refresh: None,
            startup_job: job.clone(),
            quit: false,
            selected_job: job,
            pinned_run: None,
            focus,
            show_help: false,
            absolute_times: false,
            logs: None,
            message: None,
            areas: PaneAreas::default(),
        }
    }

    pub async fn run(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        while !self.quit {
            if self
                .last_refresh
                .is_none_or(|at| at.elapsed() >= REFRESH_INTERVAL)
            {
                self.refresh().await;
            }
            let mut areas = PaneAreas::default();
            terminal.draw(|frame| areas = ui::draw(frame, self))?;
            self.areas = areas;
            // Blocking polls instead of an EventStream so nothing reads stdin while a pager runs
            if event::poll(POLL_INTERVAL)? {
                match event::read()? {
                    Event::Key(key) if key.kind == KeyEventKind::Press => {
                        self.handle_key(key, terminal).await?;
                    }
                    Event::Mouse(mouse) => self.handle_mouse(mouse),
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn notify(&mut self, text: impl Into<String>) {
        self.show_message(text.into(), false);
    }

    fn notify_error(&mut self, text: impl Into<String>) {
        self.show_message(text.into(), true);
    }

    fn show_message(&mut self, text: String, error: bool) {
        self.message = Some(Message {
            text,
            error,
            at: Instant::now(),
        });
    }

    /// Reload from the database on the next loop instead of waiting for the refresh interval
    fn refresh_soon(&mut self) {
        self.last_refresh = None;
    }

    async fn refresh(&mut self) {
        self.last_refresh = Some(Instant::now());
        match self.source.refresh(self.selected_job.as_deref()).await {
            Outcome::Offline | Outcome::Reloading => {}
            Outcome::Error(err) => self.notify_error(format!("{err:#}")),
            Outcome::Loaded => {
                if let Some(name) = self.startup_job.take()
                    && !self.source.jobs().iter().any(|row| row.job.name == name)
                {
                    self.notify_error(format!("Job {name} is not running"));
                    self.focus = Pane::Jobs;
                }
                self.ensure_selection();
                self.sync_logs();
            }
        }
    }

    pub fn selected_job_index(&self) -> Option<usize> {
        let name = self.selected_job.as_ref()?;
        self.source
            .jobs()
            .iter()
            .position(|row| &row.job.name == name)
    }

    pub fn selected_job_row(&self) -> Option<&JobRow> {
        let name = self.selected_job.as_ref()?;
        self.source.jobs().iter().find(|row| &row.job.name == name)
    }

    pub fn selected_run_index(&self) -> Option<usize> {
        let runs = self.source.runs();
        if runs.is_empty() {
            return None;
        }
        Some(
            self.pinned_run
                .and_then(|id| runs.iter().position(|run| run.id == id))
                .unwrap_or(0),
        )
    }

    /// Select the first job if the selected job is gone
    fn ensure_selection(&mut self) {
        if self.selected_job_index().is_none() {
            self.selected_job = self.source.jobs().first().map(|row| row.job.name.clone());
            self.pinned_run = None;
            self.source.clear_runs();
            self.refresh_soon();
        }
    }

    /// Point the logs pane at the selected run, keeping its scroll position if it hasn't changed
    fn sync_logs(&mut self) {
        let path = self.selected_job_row().and_then(|row| {
            let run_id = self.source.runs().get(self.selected_run_index()?)?.id;
            Some(row.job.config.log_path(run_id))
        });
        match path {
            Some(path) => {
                if self.logs.as_ref().is_none_or(|logs| logs.path != path) {
                    self.logs = Some(LogView::new(path));
                }
            }
            None => self.logs = None,
        }
        if let Some(logs) = &mut self.logs {
            logs.poll();
        }
    }

    async fn handle_key(&mut self, key: KeyEvent, terminal: &mut DefaultTerminal) -> Result<()> {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.quit = true;
            return Ok(());
        }
        if self.show_help {
            if matches!(key.code, KeyCode::Esc | KeyCode::Char('?' | 'q')) {
                self.show_help = false;
            }
            return Ok(());
        }

        let page = isize::try_from(self.visible_rows(self.focus).max(1)).unwrap_or(1);
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('?') => self.show_help = true,
            KeyCode::Tab | KeyCode::Enter => self.focus_next(),
            KeyCode::BackTab | KeyCode::Esc => self.focus_previous(),
            KeyCode::Char('f') => self.absolute_times = !self.absolute_times,
            KeyCode::Char('t') => self.trigger().await,
            KeyCode::Char('x') => self.kill().await,
            KeyCode::Char('o') => self.open_pager(terminal)?,
            KeyCode::Char('e') => self.open_editor(terminal)?,
            KeyCode::Up | KeyCode::Char('k') => self.move_selection(self.focus, -1),
            KeyCode::Down | KeyCode::Char('j') => self.move_selection(self.focus, 1),
            KeyCode::PageUp | KeyCode::Char('b') => self.move_selection(self.focus, -page),
            KeyCode::PageDown | KeyCode::Char(' ') => self.move_selection(self.focus, page),
            KeyCode::Home | KeyCode::Char('g') => self.move_selection(self.focus, isize::MIN),
            KeyCode::End | KeyCode::Char('G') => self.move_selection(self.focus, isize::MAX),
            _ => {}
        }
        Ok(())
    }

    fn handle_mouse(&mut self, mouse: MouseEvent) {
        if self.show_help {
            return;
        }
        let Some(pane) = self.pane_at(Position::new(mouse.column, mouse.row)) else {
            return;
        };
        let step = if pane == Pane::Logs {
            WHEEL_LOG_LINES
        } else {
            1
        };
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.focus = pane;
                self.click_row(pane, mouse.row);
            }
            MouseEventKind::ScrollUp => self.move_selection(pane, -step),
            MouseEventKind::ScrollDown => self.move_selection(pane, step),
            _ => {}
        }
    }

    fn pane_at(&self, position: Position) -> Option<Pane> {
        [
            (self.areas.jobs, Pane::Jobs),
            (self.areas.runs, Pane::Runs),
            (self.areas.logs, Pane::Logs),
        ]
        .into_iter()
        .find_map(|(area, pane)| area.contains(position).then_some(pane))
    }

    /// Select the table row drawn at screen row `y`
    fn click_row(&mut self, pane: Pane, y: u16) {
        let (area, offset) = match pane {
            Pane::Jobs => (self.areas.jobs, self.areas.jobs_offset),
            Pane::Runs => (self.areas.runs, self.areas.runs_offset),
            Pane::Logs => return,
        };
        // Skip the top border and header, and ignore clicks on the bottom border
        let Some(row) = y.checked_sub(area.y + 1 + header_rows(pane)) else {
            return;
        };
        let row = usize::from(row);
        if row >= self.visible_rows(pane) {
            return;
        }
        let index = offset + row;
        match pane {
            Pane::Jobs => self.select_job(index),
            Pane::Runs => self.select_run(index),
            Pane::Logs => {}
        }
    }

    /// Return how many rows of content the pane had room for when it was last drawn
    fn visible_rows(&self, pane: Pane) -> usize {
        let area = match pane {
            Pane::Jobs => self.areas.jobs,
            Pane::Runs => self.areas.runs,
            Pane::Logs => self.areas.logs,
        };
        usize::from(area.height.saturating_sub(2 + header_rows(pane)))
    }

    fn focus_next(&mut self) {
        self.focus = match self.focus {
            Pane::Jobs => Pane::Runs,
            Pane::Runs | Pane::Logs => Pane::Logs,
        };
    }

    fn focus_previous(&mut self) {
        self.focus = match self.focus {
            Pane::Jobs | Pane::Runs => Pane::Jobs,
            Pane::Logs => Pane::Runs,
        };
    }

    fn move_selection(&mut self, pane: Pane, delta: isize) {
        match pane {
            Pane::Jobs => {
                let Some(index) = self.selected_job_index() else {
                    return;
                };
                self.select_job(step(index, delta, self.source.jobs().len()));
            }
            Pane::Runs => {
                let Some(index) = self.selected_run_index() else {
                    return;
                };
                self.select_run(step(index, delta, self.source.runs().len()));
            }
            Pane::Logs => {
                let height = self.visible_rows(Pane::Logs);
                if let Some(logs) = &mut self.logs {
                    match delta {
                        isize::MIN => logs.scroll_to(0, height),
                        isize::MAX => logs.scroll_to(usize::MAX, height),
                        delta => logs.scroll_by(delta, height),
                    }
                }
            }
        }
    }

    /// Select the job at `index`, if there is one
    fn select_job(&mut self, index: usize) {
        let Some(name) = self
            .source
            .jobs()
            .get(index)
            .map(|row| row.job.name.clone())
        else {
            return;
        };
        if self.selected_job.as_ref() != Some(&name) {
            self.selected_job = Some(name);
            self.pinned_run = None;
            self.source.clear_runs();
            self.sync_logs();
            self.refresh_soon();
        }
    }

    /// Select the run at `index`, if there is one
    fn select_run(&mut self, index: usize) {
        let Some(run) = self.source.runs().get(index) else {
            return;
        };
        self.pinned_run = (index > 0).then_some(run.id);
        self.sync_logs();
    }

    async fn trigger(&mut self) {
        let Some(name) = self.selected_job.clone() else {
            return;
        };
        let Some(result) = self.source.trigger(&name).await else {
            self.notify_error("Not connected to chron");
            return;
        };
        match result {
            Ok(TriggerResult::Started { .. }) => {
                self.pinned_run = None;
                self.refresh_soon();
                self.notify(format!("Triggered {name}"));
            }
            Ok(TriggerResult::Running { pid }) => {
                self.notify_error(format!("{name} is already running (pid {pid})"));
            }
            Ok(TriggerResult::NotFound) => self.notify_error(format!("Job {name} not found")),
            Err(err) => self.notify_error(format!("Failed to trigger {name}: {err:#}")),
        }
    }

    async fn kill(&mut self) {
        let Some(name) = self.selected_job.clone() else {
            return;
        };
        let Some(result) = self.source.kill(&name).await else {
            self.notify_error("Not connected to chron");
            return;
        };
        match result {
            Ok(KillResult::Killed { pid }) => {
                self.refresh_soon();
                self.notify(format!("Killed {name} (pid {pid})"));
            }
            Ok(KillResult::NotRunning) => self.notify_error(format!("{name} is not running")),
            Ok(KillResult::NotFound) => self.notify_error(format!("Job {name} not found")),
            Err(err) => self.notify_error(format!("Failed to kill {name}: {err:#}")),
        }
    }

    /// Suspend the dashboard and open the current log file in `$PAGER`
    fn open_pager(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        let Some(path) = self.logs.as_ref().map(|logs| logs.path.clone()) else {
            self.notify_error("No log file to open");
            return Ok(());
        };
        let pager = env_command(&["PAGER"], DEFAULT_PAGER);
        let status = run_suspended(terminal, &pager, &path)?;
        self.report_exit("pager", status);
        Ok(())
    }

    /// Suspend the dashboard and open the chronfile in `$VISUAL` or `$EDITOR`
    fn open_editor(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        let Some(path) = self.source.chronfile_path().map(Path::to_path_buf) else {
            self.notify_error("Not connected to chron");
            return Ok(());
        };
        let editor = env_command(&["VISUAL", "EDITOR"], DEFAULT_EDITOR);
        let status = run_suspended(terminal, &editor, &path)?;
        self.report_exit("editor", status);
        Ok(())
    }

    fn report_exit(&mut self, program: &str, status: io::Result<ExitStatus>) {
        match status {
            Ok(status) if status.success() => {}
            Ok(status) => self.notify_error(format!("{program} exited with {status}")),
            Err(err) => self.notify_error(format!("Failed to start {program}: {err}")),
        }
    }
}

/// Return the first of the environment variables `vars` set to a non-blank command, or `default`
fn env_command(vars: &[&str], default: &str) -> String {
    vars.iter()
        .filter_map(|var| std::env::var(var).ok())
        .find(|command| !command.trim().is_empty())
        .unwrap_or_else(|| default.to_owned())
}

/// Leave the dashboard, run `command` with `path` as its last argument, and restore the dashboard
fn run_suspended(
    terminal: &mut DefaultTerminal,
    command: &str,
    path: &Path,
) -> Result<io::Result<ExitStatus>> {
    disable_raw_mode()?;
    execute!(stdout(), DisableMouseCapture, LeaveAlternateScreen)?;
    let status = suspended_command(command, path).status();
    enable_raw_mode()?;
    execute!(stdout(), EnterAlternateScreen, EnableMouseCapture)?;
    terminal.clear()?;
    Ok(status)
}

/// Build a shell command that runs `command` with `path` as its last argument
#[cfg(not(windows))]
fn suspended_command(command: &str, path: &Path) -> Command {
    let mut cmd = Command::new("sh");
    // Pass the path as $1 so the shell never parses it
    cmd.arg("-c")
        .arg(format!("{command} \"$1\""))
        .arg("sh")
        .arg(path);
    cmd
}

/// Build a shell command that runs `command` with `path` as its last argument
#[cfg(windows)]
fn suspended_command(command: &str, path: &Path) -> Command {
    use std::os::windows::process::CommandExt;
    let mut cmd = Command::new("cmd");
    // cmd parses its own command line, and Windows paths cannot contain quotes
    cmd.raw_arg(format!("/d /s /c \"{command} \"{}\"\"", path.display()));
    cmd
}

/// Return how many header rows the pane draws below its top border
const fn header_rows(pane: Pane) -> u16 {
    match pane {
        Pane::Runs => 1,
        Pane::Jobs | Pane::Logs => 0,
    }
}

/// Move `index` by `delta` within `0..len`, saturating at the ends
fn step(index: usize, delta: isize, len: usize) -> usize {
    index
        .saturating_add_signed(delta)
        .min(len.saturating_sub(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_step_saturates() {
        assert_eq!(step(0, -1, 3), 0);
        assert_eq!(step(1, 1, 3), 2);
        assert_eq!(step(2, 5, 3), 2);
        assert_eq!(step(2, isize::MIN, 3), 0);
        assert_eq!(step(0, isize::MAX, 3), 2);
        assert_eq!(step(0, 1, 0), 0);
    }
}
