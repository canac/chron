# chron

`chron` is a cross-platform CLI tool inspired by `cron` and `systemd`/`launchd` that runs commands on startup or on a predetermined schedule. For example, it can be used to launch web servers and startup database processes and restart them if they crash. It can be used to perform daily online backup or clear out temporary files on a monthly basis.

## Installation

Install `chron` via Homebrew.

```sh
brew install canac/tap/chron
```

## Basic `chronfile.toml`

Jobs are defined in a `chronfile` written in TOML. Here is a simple example:

```toml
# Define a job named "webserver" that will run when chron starts
[jobs.webserver]
command = "./start-server.sh"
workingDir = "~/dev/server"

# Define a job named "online-backup" that will run on a schedule
[jobs.online-backup]
command = "./backup.sh"
schedule = "0 0 * * * *" # Run every hour
```

The job name must only contain letters and numbers in kebab case, like "my-1st-job". The `command` value is the command that `chron` will execute when it is running the job. The `workingDir` value is optional and sets the current working directory when executing the job. "~" will be expanded to the current user's home directory. Jobs with a `schedule` cron expression run on that schedule. Jobs without a `schedule` run once on startup. [crontab.guru](https://crontab.guru) is a helpful tool for creating and debugging cron expressions. Note that `chron` supports an additional sixth field for the year that crontab.guru does not.

**Important note**: `chron` currently uses the [`cron` crate](https://github.com/zslayton/cron) for parsing schedules, and it uses Quartz-style expressions with 0 representing January and 1 representing Sunday, not 1 representing January and 0 representing Sunday like in Unix cron. Consider referring to days and weeks by their name instead of by their index to improve readability and avoid confusion.

## Running chron

Now that you have a chronfile, you can run `chron` like this: `chron run chronfile.toml`. Assuming that you provided a valid chronfile, `chron` will run the `webserver` job immediately, run the `online-backup` job every hour, and continue running indefinitely. If you modify the chronfile, `chron` will automatically reload with the new jobs.

## Configuring chron

There are a few job configuration options available.

### `disabled`

Jobs can set `disabled` to `true` to be ignored and not run.

```toml
[jobs.webserver]
command = "./start-server.sh"
disabled = true
```

Commenting out the job achieves the same effect

```toml
# [jobs.webserver]
# command = "./start-server.sh"
```

### `shell`

`shell` is an optional string that sets the shell that runs this job's command. If omitted, the job uses [`config.shell`](#configshell), which defaults to `/bin/sh`.

```toml
[jobs.backup]
command = "./backup.sh"
shell = "/bin/bash"
```

### `timeout`

Set `timeout` to control how long runs have to complete. If they take longer than the timeout, chron terminates them.

```toml
[jobs.online-backup]
command = "./backup.sh"
schedule = "0 0 * * * *"
# Kill a stuck backup after 30 minutes and try again in 5 minutes
timeout = "30m"
retry = { limit = 2, delay = "5m" }
```

### `retry`

chron can rerun jobs that fail with a non-zero exit code or [time out](#timeout).

#### `retry.limit`

Set `retry.limit` to control how many times the job will be rerun when it fails. For example, if `retry.limit = 3`, the job will run at most 4 times: once for the initial run plus 3 reruns. Set the limit to `"unlimited"` to rerun it an unlimited number of times. `limit` defaults to 0 (i.e. no retries).

#### `retry.delay`

Set `retry.delay` to control how long to wait after the job terminates before rerunning it. For example, if `retry.delay = "1m 30s"`, the job will be rerun after 90 seconds. If omitted, `delay` defaults to `"5s"` for startup jobs and one-sixth of the schedule period for scheduled jobs. For example, if the schedule is `"0 0 * * * *"` to run every hour, the `delay` would default to `10m` or 10 minutes.

#### Example

```toml
[jobs.webserver]
command = "./start-server.sh"
# Restart the server an unlimited number of times with no delay
retry.limit = "unlimited"

[jobs.online-backup]
command = "./backup.sh"
schedule = "0 0 * * * *"
# Retry the backup up to 5 times after a 30 second delay
retry = { limit = 5, delay = "30s" }
```

### `overlap`

Set `overlap` to control what a scheduled job does when its schedule comes due while its last run is still running.

- `"kill"` (default): kill the running process and start the new run.
- `"skip"`: let the running process finish and skip the new run.

```toml
[jobs.sync]
command = "./sync.sh"
schedule = "0 */5 * * * *"
# If a sync takes longer than 5 minutes, let it finish
overlap = "skip"
```

### `env`

Set `env` to a table of environment variables to pass to the job's command. The `onError` handler does not receive them.

```toml
[jobs.online-backup]
command = "./backup.sh"
schedule = "0 0 * * * *"
env = { BUCKET = "s3://my-bucket" }
```

### `config`

At the top level of the chronfile, you can define configuration for the entire `chron` instance.

#### `config.shell`

`shell` is a string that specifies which shell to use when executing all commands in the chronfile. If you want to run just one job in a different shell, set that job's [`shell`](#shell) field.

#### `config.onError`

`onError` is an optional string that specifies an error handler when any job fails (exits with a non-zero status code or reaches its [`timeout`](#timeout)). The script will be executed using `config.shell`, even if the failed job set its own `shell`. It is also executed in the job's working directory, if configured.

Information about the current run is passed to the `onError` error handler through environment variables:

- `CHRON_JOB`: The name of the job that failed
- `CHRON_COMMAND`: The command that failed
- `CHRON_EXIT_CODE`: The failed command's exit code, unset if it timed out
- `CHRON_TIMED_OUT`: Set to `1` if the command timed out, unset otherwise

#### `config.logRetention`

`logRetention` is an optional duration that species how long to keep the log files of finished runs. Runs whose logs were deleted still appear in `chron runs`.

#### Example

```toml
[config]
onError = 'echo "Job $CHRON_JOB ($CHRON_COMMAND) failed with exit code $CHRON_EXIT_CODE" >> /var/log/chron.log'
logRetention = "30d"
```

## Making Up Missed Runs

On startup `chron` will automatically check whether any jobs were scheduled to run since `chron` itself stopped running and run any that it finds. For example, suppose that you have your online backup configured to run every hour. If you shutdown your computer at 11:55am and then turn it back on at 12:05pm, `chron` will make up the 12pm execution on startup.

## Data Directory

By default `chron` stores its state database and logs in a platform-specific directory. You can manually specify the data directory through the `--data-dir` flag or the `CHRON_DATA_DIR` environment variable. If you want to have two `chron` processes running simultaneously, they will need to have separate data directories to avoid conflicting.

```sh
$ chron run --data-dir=~/.local/share/chron-1 chronfile1.toml &
$ chron run --data-dir=~/.local/share/chron-2 chronfile2.toml
```

## Management CLI

You can view and manage a running `chron` process through the CLI.

### `tui` Subcommand

`chron tui` opens an interactive dashboard showing jobs, runs, and logs. Pass a job name to preselect that job.

```sh
$ chron tui
$ chron tui online-backup
```

- `↑`/`↓`, `j`/`k`: select a job or run, or scroll the logs
- `Space`/`b`: page down or up
- `g`/`G`: jump to the top or bottom
- `Enter`/`Tab`, `Esc`/`Shift+Tab`: move to the next or previous pane
- `t`: trigger another run of the selected job
- `x`: kill the selected job's current run
- `o`: open the selected run's log file in `$PAGER` (defaults to `less -R`)
- `e`: open the chronfile in `$VISUAL` or `$EDITOR` (defaults to `vi`)
- `f`: toggle the time format between relative and absolute
- `?`: show help
- `q`: quit

### `jobs` Subcommand

`chron jobs` will print the registered jobs, their command, and their status. In a terminal, the output updates live until you press `q`. Pass `--no-live` flag to print it once and exit.

```sh
$ chron jobs
online-backup
./backup.sh
next run in 40 minutes

webserver
./start-server.sh
running
```

### `status` Subcommand

`chron status [job]` will print more detailed information about a specific job. It also supports live-updates and the `--no-live` flag.

```sh
$ chron status online-backup
command: ./backup.sh
schedule: 0 0 * * * *
status: not running (next run in 40 minutes)
```

### `runs` Subcommand

`chron runs [job]` will print a table of the job's most recent runs and their exit codes. It also supports live-updates and the `--no-live` flag.

```sh
$ chron runs online-backup
time                   execution time     status
20 minutes ago         25 seconds         0
1 hour ago             27 seconds         0
2 hours ago            26 seconds         0
3 hours ago            1 second           1
4 hours ago            25 seconds         0
```

### `logs` Subcommand

`chron logs [job]` will print the stdout and stderr from the job's most recent execution. Pass the `--lines=n` flag to only print the last `n` lines. Pass the `--follow` flag to keep printing logs from a running job as they are written.

```sh
$ chron logs online-backup
[2025-01-01 12:00:00] Starting backup process...
[2025-01-01 12:00:15] Backing up database...
[2025-01-01 12:00:20] Backup completed successfully
```

### `trigger` Subcommand

`chron trigger [job]` will trigger a one-off run of a job if it is not already running. Pass the `--wait` flag to wait for the run to complete, streaming its output to the terminal and exiting with the job's exit code.

```sh
$ chron trigger online-backup
Triggered job online-backup

$ chron trigger --wait online-backup
[2025-01-01 12:00:00] Starting backup process...
[2025-01-01 12:00:15] Backing up database...
[2025-01-01 12:00:20] Backup completed successfully
```

### `kill` Subcommand

`chron kill [job]` will kill the job's running process, if it is running. The job's process group receives `SIGTERM` first, then `SIGKILL` if any of it is still running 5 seconds later. The job will run again the next time that it is scheduled to.

```sh
$ chron kill online-backup
Killed process 12345
```
