use ansi_to_tui::IntoText;
use ratatui::text::Text;
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::PathBuf;

/// The most of a log's end that the dashboard keeps and parses
pub const MAX_BYTES: usize = 1 << 20;

/// The end of one run's log file, read incrementally as the run writes to it
pub struct LogView {
    pub path: PathBuf,
    pub text: Text<'static>,
    pub missing: bool,
    pub follow: bool,
    /// True if output before the last `MAX_BYTES` was dropped
    pub trimmed: bool,
    raw: Vec<u8>,
    /// The file offset just past the last byte read
    offset: u64,
    /// The file's length at the last poll
    file_len: u64,
    scroll: usize,
}

impl LogView {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            text: Text::default(),
            missing: false,
            follow: true,
            trimmed: false,
            raw: Vec::new(),
            offset: 0,
            file_len: 0,
            scroll: 0,
        }
    }

    /// Read any bytes appended to the log file since the last poll, unless scrolled up
    /// Reading waits until the view follows again, so the lines being read are never dropped.
    pub fn poll(&mut self) {
        let mut file = match File::open(&self.path) {
            Ok(file) => file,
            Err(err) => {
                self.missing = err.kind() == ErrorKind::NotFound;
                return;
            }
        };
        self.missing = false;
        let Ok(len) = file.metadata().map(|metadata| metadata.len()) else {
            return;
        };
        self.file_len = len;
        if !self.follow {
            return;
        }

        let max_bytes = MAX_BYTES as u64;
        let start = self.offset.max(len.saturating_sub(max_bytes));
        let skipped = start > self.offset;
        // After a skip, read the byte before `start` too, so a line that starts exactly at `start` survives
        let read_from = if skipped { start - 1 } else { start };
        let mut appended = Vec::new();
        let read = file
            .seek(SeekFrom::Start(read_from))
            .and_then(|_| file.take(max_bytes + 1).read_to_end(&mut appended));
        if read.is_err() || appended.is_empty() {
            return;
        }
        self.offset = read_from + appended.len() as u64;
        if skipped {
            let partial_line = appended
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(1, |newline| newline + 1);
            appended.drain(..partial_line);
            self.raw.clear();
            self.trimmed = true;
        }
        self.raw.extend(appended);
        self.trim();
        self.rebuild();
    }

    /// Drop whole lines from the front until at most `MAX_BYTES` remain, cutting into the last line
    /// only if it alone is longer
    fn trim(&mut self) {
        let excess = self.raw.len().saturating_sub(MAX_BYTES);
        if excess == 0 {
            return;
        }
        let cut = self.raw[excess - 1..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(excess, |newline| excess + newline);
        self.raw.drain(..cut);
        self.trimmed = true;
    }

    fn rebuild(&mut self) {
        // Reparse everything because an escape sequence may straddle two reads
        self.text = self
            .raw
            .into_text()
            .unwrap_or_else(|_| Text::raw(String::from_utf8_lossy(&self.raw).into_owned()));
    }

    /// Return true if the file has output that wasn't read because the view is scrolled up
    pub const fn unread(&self) -> bool {
        !self.follow && self.file_len > self.offset
    }

    pub fn line_count(&self) -> usize {
        self.text.lines.len()
    }

    /// Return the highest first visible line in a viewport `height` lines tall
    pub fn max_scroll(&self, height: usize) -> usize {
        self.line_count().saturating_sub(height)
    }

    /// Return the index of the first visible line in a viewport `height` lines tall
    pub fn scroll(&self, height: usize) -> usize {
        if self.follow {
            self.max_scroll(height)
        } else {
            self.scroll.min(self.max_scroll(height))
        }
    }

    pub fn scroll_by(&mut self, delta: isize, height: usize) {
        self.scroll_to(self.scroll(height).saturating_add_signed(delta), height);
    }

    /// Scroll so `line` is at the top, following new output if that reaches the bottom
    pub fn scroll_to(&mut self, line: usize, height: usize) {
        self.scroll = line.min(self.max_scroll(height));
        self.follow = self.scroll == self.max_scroll(height);
        if self.follow && self.file_len > self.offset {
            self.poll();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Color;
    use std::io::Write;

    const HEIGHT: usize = 2;

    fn view(content: &str) -> LogView {
        let mut view = LogView::new(PathBuf::new());
        view.raw = content.as_bytes().to_vec();
        view.rebuild();
        view
    }

    #[test]
    fn test_follow_pins_to_bottom() {
        let view = view("1\n2\n3\n4\n5");
        assert_eq!(view.scroll(HEIGHT), 3);
    }

    #[test]
    fn test_scroll_clamps() {
        let mut view = view("1\n2\n3\n4\n5");
        view.scroll_by(-10, HEIGHT);
        assert_eq!(view.scroll(HEIGHT), 0);
        assert!(!view.follow);
        view.scroll_by(10, HEIGHT);
        assert_eq!(view.scroll(HEIGHT), 3);
        assert!(view.follow);
    }

    #[test]
    fn test_follow_resumes_at_bottom() {
        let mut view = view("1\n2\n3\n4\n5");
        view.scroll_by(-1, HEIGHT);
        view.raw.extend(b"\n6");
        view.rebuild();
        assert_eq!(view.scroll(HEIGHT), 2);
        view.scroll_to(usize::MAX, HEIGHT);
        assert_eq!(view.scroll(HEIGHT), 4);
    }

    /// A log file in the temp directory, removed when dropped
    struct TempLog(PathBuf);

    impl TempLog {
        fn new(name: &str) -> Self {
            let file = format!("chron-logs-{}-{name}.log", std::process::id());
            let log = Self(std::env::temp_dir().join(file));
            let _ = std::fs::remove_file(&log.0);
            log
        }

        fn append(&self, bytes: &[u8]) {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.0)
                .unwrap();
            file.write_all(bytes).unwrap();
        }

        fn view(&self) -> LogView {
            LogView::new(self.0.clone())
        }
    }

    impl Drop for TempLog {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn lines(view: &LogView) -> Vec<String> {
        view.text.lines.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn test_poll_reads_appended_output() {
        let log = TempLog::new("appended");
        let mut view = log.view();
        view.poll();
        assert!(view.missing);

        log.append(b"1\n2\n");
        view.poll();
        assert!(!view.missing);
        assert_eq!(lines(&view), ["1", "2"]);

        log.append(b"3\n");
        view.poll();
        assert_eq!(lines(&view), ["1", "2", "3"]);
        assert!(!view.trimmed);
    }

    #[test]
    fn test_poll_joins_split_escape() {
        let log = TempLog::new("escape");
        let mut view = log.view();
        log.append(b"\x1b[3");
        view.poll();
        log.append(b"1mred\n");
        view.poll();
        assert_eq!(lines(&view), ["red"]);
        assert_eq!(view.text.lines[0].spans[0].style.fg, Some(Color::Red));
    }

    #[test]
    fn test_poll_starts_at_tail() {
        let log = TempLog::new("tail");
        let kept = "3".repeat(MAX_BYTES - 3);
        // Exactly `MAX_BYTES` follow "12\n", so the tail starts on a line boundary
        log.append(format!("12\n{kept}\n4\n").as_bytes());
        let mut view = log.view();
        view.poll();
        assert_eq!(lines(&view), [kept.as_str(), "4"]);
        assert!(view.trimmed);
    }

    #[test]
    fn test_poll_starts_inside_long_line() {
        let log = TempLog::new("long_line");
        let tail = "x".repeat(MAX_BYTES);
        log.append(format!("abcd{tail}").as_bytes());
        let mut view = log.view();
        view.poll();
        assert_eq!(lines(&view), [tail]);
    }

    #[test]
    fn test_poll_pauses_while_scrolled_up() {
        let log = TempLog::new("paused");
        log.append(b"1\n2\n3\n");
        let mut view = log.view();
        view.poll();
        view.scroll_to(1, 1);

        let kept = "5".repeat(MAX_BYTES - 3);
        // Exactly `MAX_BYTES` follow "4\n", so resuming drops it and the earlier lines
        log.append(format!("4\n{kept}\n7\n").as_bytes());
        view.poll();
        assert_eq!(lines(&view), ["1", "2", "3"]);
        assert_eq!(view.scroll(1), 1);
        assert!(view.unread());

        view.scroll_to(usize::MAX, 1);
        assert_eq!(lines(&view), [kept.as_str(), "7"]);
        assert!(view.trimmed);
        assert!(view.follow);
        assert!(!view.unread());
    }
}
