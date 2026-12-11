mod app;
mod logs;
mod source;
mod ui;

use self::app::App;
use crate::cli::TuiArgs;
use anyhow::{Result, bail};
use ratatui::crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use ratatui::crossterm::execute;
use std::io::{IsTerminal, stdout};
use std::panic::{set_hook, take_hook};
use std::path::PathBuf;

/// Implementation for the `tui` CLI command
pub async fn run(data_dir: PathBuf, args: TuiArgs) -> Result<()> {
    if !stdout().is_terminal() {
        bail!("chron tui needs an interactive terminal");
    }

    let mut app = App::new(data_dir, args.job);
    let mut terminal = ratatui::init();
    // ratatui's panic hook restores the terminal but doesn't know about mouse capture
    let hook = take_hook();
    set_hook(Box::new(move |info| {
        let _ = execute!(stdout(), DisableMouseCapture);
        hook(info);
    }));
    let result = match execute!(stdout(), EnableMouseCapture) {
        Ok(()) => app.run(&mut terminal).await,
        Err(err) => Err(err.into()),
    };
    let _ = execute!(stdout(), DisableMouseCapture);
    ratatui::restore();
    result
}
