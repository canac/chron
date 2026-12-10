//! End-to-end tests that run the chron binary and real shell commands
#![cfg(unix)]

use nix::errno::Errno;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(10);

/// A `chron run` process with its own data directory, shut down when dropped
struct Host {
    dir: PathBuf,
    process: Child,
}

impl Host {
    /// Start chron with a chronfile, and wait until it serves the job named `job`
    fn start(test: &str, chronfile: &str) -> Self {
        let dir = test_dir(test);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let chronfile_path = dir.join("Chronfile.toml");
        std::fs::write(&chronfile_path, chronfile).unwrap();
        let process = chron(&dir)
            .args(["run", "--quiet"])
            .arg(&chronfile_path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let host = Self { dir, process };
        wait_until("host to serve job", || {
            host.cli(&["status", "job"]).status.success()
        });
        host
    }

    fn cli(&self, args: &[&str]) -> Output {
        chron(&self.dir).args(args).output().unwrap()
    }

    fn signal(&self) {
        let pid = Pid::from_raw(i32::try_from(self.process.id()).unwrap());
        let _ = kill(pid, Signal::SIGTERM);
    }

    fn wait_for_exit(&mut self) -> bool {
        let deadline = Instant::now() + TIMEOUT;
        while Instant::now() < deadline {
            if self.process.try_wait().unwrap().is_some() {
                return true;
            }
            sleep(Duration::from_millis(20));
        }
        false
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.signal();
        if !self.wait_for_exit() {
            // A second signal forces chron to kill every job's process group and exit
            self.signal();
            if !self.wait_for_exit() {
                let _ = self.process.kill();
            }
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn test_dir(test: &str) -> PathBuf {
    std::env::temp_dir().join(format!("chron-e2e-{}-{test}", std::process::id()))
}

fn chron(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_chron"));
    command.arg("--data-dir").arg(dir).env("NO_COLOR", "1");
    command
}

/// A chronfile with one job named `job` that only runs when triggered
fn chronfile(command: &str, on_error: Option<&str>) -> String {
    let on_error = on_error.map_or_else(String::new, |script| format!("onError = '{script}'\n"));
    format!(
        "[config]
{on_error}
[jobs.job]
schedule = '0 0 0 1 1 *'
command = '{command}'
"
    )
}

fn wait_for<T>(what: &str, mut poll: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(value) = poll() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        sleep(Duration::from_millis(20));
    }
}

fn wait_until(what: &str, mut poll: impl FnMut() -> bool) {
    wait_for(what, || poll().then_some(()));
}

#[test]
fn test_reloads_after_each_rename_save() {
    let host = Host::start("rename_save", &chronfile("true", None));
    let chronfile_path = host.dir.join("Chronfile.toml");
    let temp_path = host.dir.join("Chronfile.toml.tmp");
    let mut contents = chronfile("true", None);

    for job in ["job2", "job3"] {
        write!(
            contents,
            "\n[jobs.{job}]\nschedule = '0 0 0 1 1 *'\ncommand = 'true'\n"
        )
        .unwrap();
        std::fs::write(&temp_path, &contents).unwrap();
        std::fs::rename(&temp_path, &chronfile_path).unwrap();

        wait_until(&format!("host to serve {job}"), || {
            host.cli(&["status", job]).status.success()
        });
    }
}

#[test]
fn test_trigger_logs_output_and_code() {
    let host = Host::start("exit_code", &chronfile("echo hello; exit 3", None));

    let output = host.cli(&["trigger", "--wait", "job"]);

    assert_eq!(output.status.code(), Some(3));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "hello\n");
}

#[test]
fn test_error_handler_gets_exit_code() {
    let out = test_dir("error_handler").join("out");
    let handler = format!("echo $CHRON_JOB $CHRON_EXIT_CODE > {}", out.display());
    let host = Host::start("error_handler", &chronfile("exit 2", Some(&handler)));

    let output = host.cli(&["trigger", "--wait", "job"]);

    assert_eq!(output.status.code(), Some(2));
    let contents = wait_for("error handler output", || {
        std::fs::read_to_string(&out)
            .ok()
            .filter(|contents| contents.ends_with('\n'))
    });
    assert_eq!(contents, "job 2\n");
}

#[test]
fn test_kill_kills_process_group() {
    let pid_file = test_dir("kill_group").join("grandchild.pid");
    let command = format!("sleep 30 & echo $! > {}; wait", pid_file.display());
    let host = Host::start("kill_group", &chronfile(&command, None));
    assert!(host.cli(&["trigger", "job"]).status.success());
    let grandchild = wait_for("pid file", || {
        let pid = std::fs::read_to_string(&pid_file).ok()?;
        Some(Pid::from_raw(pid.trim().parse().ok()?))
    });

    let output = host.cli(&["kill", "job"]);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // The killed grandchild lingers as a zombie until init reaps it
    wait_until("grandchild to exit", || {
        kill(grandchild, None) == Err(Errno::ESRCH)
    });
    wait_until("run to be killed", || {
        String::from_utf8_lossy(&host.cli(&["runs", "job"]).stdout).contains("killed")
    });
}

#[test]
fn test_kill_waits_out_grace_period() {
    let ready = test_dir("kill_grace").join("ready");
    let command = format!(
        "trap \"\" TERM; touch {}; while true; do sleep 1; done",
        ready.display()
    );
    let host = Host::start("kill_grace", &chronfile(&command, None));
    assert!(host.cli(&["trigger", "job"]).status.success());
    wait_until("trap to be set", || ready.exists());

    let output = host.cli(&["kill", "job"]);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&host.cli(&["runs", "job"]).stdout).contains("killed"));
}
