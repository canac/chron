use crate::database::ClientDatabase;
use anyhow::Result;
use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::style::{Attribute, Print, SetAttribute};
use crossterm::terminal::{
    self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
    enable_raw_mode,
};
use crossterm::{execute, queue};
use futures_util::StreamExt;
use std::future::Future;
use std::io::{IsTerminal, Write, stdout};
use std::time::Duration;
use tokio::time::{Instant, MissedTickBehavior, interval};

const REFRESH_INTERVAL: Duration = Duration::from_millis(100);
const CONNECTION_CHECK_INTERVAL: Duration = Duration::from_secs(5);
const RESET: &str = "\x1b[0m";

/// Keep redrawing the output of `render` until the user quits if `live` is true and stdout is an
/// interactive terminal, otherwise print it once
pub async fn show<F, Fut>(db: &ClientDatabase, live: bool, mut render: F) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<String>>,
{
    if !live || !stdout().is_terminal() || std::env::var("TERM").is_ok_and(|term| term == "dumb") {
        print!("{}", render().await?);
        return Ok(());
    }

    let guard = TerminalGuard::enter()?;
    let mut events = EventStream::new();
    let mut ticker = interval(REFRESH_INTERVAL);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut content = String::new();
    let mut offset: usize = 0;
    let mut last_connection_check = Instant::now();

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                // Database reads succeed even after the host dies, so ask the host directly
                if last_connection_check.elapsed() >= CONNECTION_CHECK_INTERVAL {
                    db.check_connected().await?;
                    last_connection_check = Instant::now();
                }
                let new_content = render().await?;
                if new_content == content {
                    continue;
                }
                content = new_content;
            }
            event = events.next() => {
                let Some(event) = event else { break };
                let page = usize::from(terminal::size()?.1.saturating_sub(1)).max(1);
                match event? {
                    Event::Key(key) => match key_action(key, page) {
                        KeyAction::Quit => break,
                        KeyAction::Scroll(delta) => offset = offset.saturating_add_signed(delta),
                        KeyAction::Top => offset = 0,
                        KeyAction::Bottom => offset = usize::MAX,
                        KeyAction::None => continue,
                    },
                    Event::Resize(..) => {}
                    _ => continue,
                }
            }
        }
        draw(&content, &mut offset)?;
    }

    drop(guard);
    print!("{content}");
    Ok(())
}

enum KeyAction {
    Quit,
    Scroll(isize),
    Top,
    Bottom,
    None,
}

fn key_action(key: KeyEvent, page: usize) -> KeyAction {
    if key.kind != KeyEventKind::Press {
        return KeyAction::None;
    }
    let page = isize::try_from(page).unwrap_or(isize::MAX);
    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => KeyAction::Quit,
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => KeyAction::Quit,
        KeyCode::Up | KeyCode::Char('k') => KeyAction::Scroll(-1),
        KeyCode::Down | KeyCode::Char('j') => KeyAction::Scroll(1),
        KeyCode::PageUp | KeyCode::Char('b') => KeyAction::Scroll(-page),
        KeyCode::PageDown | KeyCode::Char(' ') => KeyAction::Scroll(page),
        KeyCode::Home | KeyCode::Char('g') => KeyAction::Top,
        KeyCode::End | KeyCode::Char('G') => KeyAction::Bottom,
        _ => KeyAction::None,
    }
}

/// Draw the rows of `content` starting at `offset` that fit on the screen, clamping `offset`
fn draw(content: &str, offset: &mut usize) -> Result<()> {
    let (width, height) = terminal::size()?;
    let height = usize::from(height).max(1);
    let rows = wrap(content, usize::from(width));

    *offset = (*offset).min(rows.len().saturating_sub(height));
    let more_below = rows.len() - *offset > height;
    let body = if more_below { height - 1 } else { height };

    let mut buffer = Vec::new();
    queue!(buffer, MoveTo(0, 0))?;
    for (index, row) in rows.iter().skip(*offset).take(body).enumerate() {
        let y = u16::try_from(index)?;
        queue!(
            buffer,
            MoveTo(0, y),
            Clear(ClearType::CurrentLine),
            Print(row)
        )?;
    }
    if more_below {
        let hidden = rows.len() - *offset - body;
        let noun = if hidden == 1 { "line" } else { "lines" };
        let y = u16::try_from(body)?;
        queue!(
            buffer,
            MoveTo(0, y),
            Clear(ClearType::CurrentLine),
            SetAttribute(Attribute::Dim),
            Print(format!("↓ {hidden} more {noun}")),
            SetAttribute(Attribute::Reset),
        )?;
    } else {
        let drawn = rows.len().saturating_sub(*offset).min(body);
        // The terminal clamps an off-screen cursor onto the last row, so clearing there would erase it
        if drawn < height {
            let y = u16::try_from(drawn)?;
            queue!(buffer, MoveTo(0, y), Clear(ClearType::FromCursorDown))?;
        }
    }

    let mut stdout = stdout().lock();
    stdout.write_all(&buffer)?;
    stdout.flush()?;
    Ok(())
}

/// Split `content` into rows no wider than `width` columns, carrying ANSI styles across wrapped rows
fn wrap(content: &str, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    for line in content.lines() {
        let mut active_styles = String::new();
        for row in textwrap::wrap(line, width.max(1)) {
            let mut styled = active_styles.clone();
            styled.push_str(&row);
            update_styles(&mut active_styles, &row);
            if !active_styles.is_empty() {
                styled.push_str(RESET);
            }
            rows.push(styled);
        }
    }
    rows
}

/// Apply the ANSI escape sequences in `text` to `active_styles`
fn update_styles(active_styles: &mut String, text: &str) {
    let mut rest = text;
    while let Some(start) = rest.find("\x1b[") {
        let after = &rest[start + 2..];
        let end = after
            .find(|char: char| ('@'..='~').contains(&char))
            .map_or(after.len(), |index| index + 1);
        let sequence = &rest[start..start + 2 + end];
        if sequence == RESET {
            active_styles.clear();
        } else {
            active_styles.push_str(sequence);
        }
        rest = &after[end..];
    }
}

/// Puts the terminal in raw mode on the alternate screen and restores it when dropped or on panic
struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self> {
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            Self::restore();
            default_hook(info);
        }));

        let guard = Self;
        enable_raw_mode()?;
        execute!(stdout(), EnterAlternateScreen, Hide)?;
        Ok(guard)
    }

    fn restore() {
        let _ = execute!(stdout(), LeaveAlternateScreen, Show);
        let _ = disable_raw_mode();
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        Self::restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wrap_short_lines() {
        assert_eq!(wrap("ab\n\ncd\n", 5), vec!["ab", "", "cd"]);
    }

    #[test]
    fn test_wrap_at_words() {
        assert_eq!(wrap("one two three", 8), vec!["one two", "three"]);
    }

    #[test]
    fn test_wrap_long_word() {
        assert_eq!(wrap("abcdefg", 3), vec!["abc", "def", "g"]);
    }

    #[test]
    fn test_wrap_ignores_escape_width() {
        assert_eq!(wrap("\x1b[32mab\x1b[0m", 2), vec!["\x1b[32mab\x1b[0m"]);
    }

    #[test]
    fn test_wrap_carries_styles_across_words() {
        assert_eq!(
            wrap("\x1b[32mone two\x1b[0m", 4),
            vec!["\x1b[32mone\x1b[0m", "\x1b[32mtwo\x1b[0m"]
        );
    }

    #[test]
    fn test_wrap_carries_styles_within_word() {
        assert_eq!(
            wrap("\x1b[1;32mabcd\x1b[0m", 2),
            vec!["\x1b[1;32mab\x1b[0m", "\x1b[1;32mcd\x1b[0m"]
        );
    }

    #[test]
    fn test_wrap_wide_chars() {
        assert_eq!(wrap("⭐⭐", 2), vec!["⭐", "⭐"]);
    }
}
