#![warn(
    clippy::clone_on_ref_ptr,
    clippy::str_to_string,
    clippy::pedantic,
    clippy::nursery
)]
#![cfg_attr(not(test), warn(clippy::expect_used, clippy::unwrap_used))]
#![allow(clippy::cognitive_complexity, clippy::missing_const_for_fn)]

mod chron_service;
mod chronfile;
mod cli;
mod commands;
mod database;
mod format;
mod live;
mod tui;

use crate::{cli::Cli, database::ClientDatabase};
use anyhow::{Context, Result};
use clap::Parser;
use cli::Command;
use std::path::PathBuf;
#[cfg(not(unix))]
use tokio::fs::create_dir_all;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    // Make sure that the chron directory exists
    let data_dir = match cli.data_dir {
        Some(dir) => dir,
        None => {
            if std::env::var("CARGO").is_ok() {
                // Default to storing files in ./data during development
                PathBuf::from("data")
            } else {
                directories::ProjectDirs::from("com", "canac", "chron")
                    .context("Failed to determine application directories")?
                    .data_local_dir()
                    .to_owned()
            }
        }
    };

    let mut builder = tokio::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(&data_dir).await?;
    // Jobs report log paths from here, so a relative --data-dir must not depend on each process's cwd
    let data_dir = std::path::absolute(&data_dir)?;

    match cli.command {
        Command::Run(args) => {
            commands::run(data_dir, args).await?;
        }
        Command::Jobs(args) => {
            let db = ClientDatabase::open(data_dir).await?;
            commands::jobs(db, args).await?;
        }
        Command::Status(args) => {
            let db = ClientDatabase::open(data_dir).await?;
            commands::status(db, args).await?;
        }
        Command::Runs(args) => {
            let db = ClientDatabase::open(data_dir).await?;
            commands::runs(db, args).await?;
        }
        Command::Logs(args) => {
            let db = ClientDatabase::open(data_dir).await?;
            commands::logs(db, args).await?;
        }
        Command::Trigger(args) => {
            let db = ClientDatabase::open(data_dir).await?;
            commands::trigger(db, args).await?;
        }
        Command::Kill(args) => {
            let db = ClientDatabase::open(data_dir).await?;
            commands::kill(db, args).await?;
        }
        Command::Tui(args) => {
            tui::run(data_dir, args).await?;
        }
    }

    Ok(())
}
