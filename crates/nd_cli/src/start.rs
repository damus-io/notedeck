//! Reaching notedeck over its socket, and starting one when none is running.
//!
//! When nothing listens on the socket, nd starts `notedeck --headless
//! --serve` itself, detached, and waits for its tools to list. That notedeck
//! runs the data apps only, and runs no agents. It exits once its socket goes
//! idle, and it never takes the socket from a notedeck that is running. So a
//! shell or an agent can call a tool without first asking whether the app is
//! open. `--no-start`, or `$ND_NO_START`, keeps the old answer: exit 2.

use crate::{Failure, NOT_RUNNING};
use notedeck_ipc::{Client, Outcome, Reply, Request, Response, ToolInfo};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Names the notedeck binary nd starts, in place of `notedeck` on `PATH`.
pub const BIN_ENV: &str = "NOTEDECK_BIN";

/// Set (to anything but empty or `0`) to keep nd from starting a notedeck,
/// as `--no-start` does.
pub const NO_START_ENV: &str = "ND_NO_START";

/// How long nd waits for a notedeck it started to list its tools.
const START_TIMEOUT: Duration = Duration::from_secs(15);

/// The first pause between polls of the socket; each doubles, up to
/// [`MAX_POLL`].
const FIRST_POLL: Duration = Duration::from_millis(25);
const MAX_POLL: Duration = Duration::from_millis(500);

/// Whether nd may start a notedeck when none answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// Start one, the default.
    IfNeeded,
    /// `--no-start` or `$ND_NO_START`: exit 2 instead.
    Never,
}

impl Start {
    /// `--no-start` when `flag`, else what `$ND_NO_START` says.
    pub fn resolve(flag: bool, env: Option<&str>) -> Self {
        let env_says_no = env.is_some_and(|v| !v.is_empty() && v != "0");
        if flag || env_says_no {
            Start::Never
        } else {
            Start::IfNeeded
        }
    }
}

/// Where nd reaches notedeck, and whether it may start one there.
pub struct Reach {
    path: PathBuf,
    start: Start,
}

/// Why a socket couldn't be reached.
enum Unreached {
    /// Nothing listens there: no file, or a file nobody holds.
    Absent,
    /// Anything else, already worded.
    Failed(Failure),
}

impl Reach {
    /// The socket [`notedeck_ipc::socket_path`] names.
    pub fn new(start: Start) -> Self {
        Self {
            path: notedeck_ipc::socket_path(),
            start,
        }
    }

    /// Whether nd may start a notedeck here when none answers.
    pub fn may_start(&self) -> bool {
        self.start == Start::IfNeeded
    }

    /// The tools of the notedeck on the socket, when one answers within
    /// `timeout`. It never starts one, and a slow or stale socket is `None`
    /// rather than a wait, so help that asks stays instant.
    pub fn peek_tools(&self, timeout: Duration) -> Option<Vec<ToolInfo>> {
        let client = connect(&self.path).ok()?;
        client.set_read_timeout(Some(timeout)).ok()?;
        match talk(client, &Request::ListTools).ok()?.outcome {
            Outcome::Ok(Reply::Tools { tools }) => Some(tools),
            _ => None,
        }
    }

    /// One request and its response over a fresh connection, starting a
    /// notedeck first when none answers and [`Start`] allows it.
    pub fn exchange(&self, request: &Request) -> Result<Response, Failure> {
        talk(self.client()?, request)
    }

    /// Send a subscribe `request` over a fresh connection, starting a
    /// notedeck first as [`exchange`](Self::exchange) does, and hand back
    /// the connection its events arrive on.
    pub fn subscribe(&self, request: &Request) -> Result<Client, Failure> {
        let mut client = self.client()?;
        client
            .send(request)
            .map_err(|e| Failure::new(format!("talking to notedeck: {e}")))?;
        Ok(client)
    }

    /// A fresh connection to the socket, starting a notedeck first when none
    /// answers and [`Start`] allows it.
    fn client(&self) -> Result<Client, Failure> {
        let client = match connect(&self.path) {
            Ok(client) => client,
            Err(Unreached::Failed(failure)) => return Err(failure),
            Err(Unreached::Absent) => match self.start {
                Start::Never => {
                    return Err(self.not_running(&format!(
                        "--no-start / ${NO_START_ENV} keeps nd from starting one"
                    )));
                }
                Start::IfNeeded => {
                    self.start_notedeck()?;
                    connect(&self.path).map_err(|unreached| match unreached {
                        Unreached::Failed(failure) => failure,
                        Unreached::Absent => self.not_running("the notedeck nd started went away"),
                    })?
                }
            },
        };
        Ok(client)
    }

    /// Exit 2, saying why.
    fn not_running(&self, why: &str) -> Failure {
        Failure {
            code: NOT_RUNNING,
            message: format!(
                "notedeck isn't running (no socket at {}), and {why}",
                self.path.display()
            ),
        }
    }

    /// Start `notedeck --headless --serve` detached, and wait until it lists
    /// its tools. The registry fills on the notedeck's first tick, so an
    /// empty list means "not yet".
    fn start_notedeck(&self) -> Result<(), Failure> {
        let log = log_path(&self.path);
        let mut child = spawn_detached(&log).map_err(|why| self.not_running(&why))?;

        let deadline = Instant::now() + START_TIMEOUT;
        let mut pause = FIRST_POLL;
        let mut answered = false;
        loop {
            match tool_count(&self.path) {
                Some(0) => answered = true,
                Some(_) => return Ok(()),
                None => {}
            }
            // A notedeck that exited without a socket answering crashed or
            // refused; one that exited cleanly found another notedeck there,
            // which the next connect reaches.
            if let Ok(Some(status)) = child.try_wait()
                && !status.success()
                && !answered
            {
                return Err(self.not_running(&format!(
                    "the notedeck nd started exited ({status}); see {}",
                    log.display()
                )));
            }
            if Instant::now() >= deadline {
                // It answers, with no tools: let the call say what it will.
                if answered {
                    return Ok(());
                }
                return Err(self.not_running(&format!(
                    "the notedeck nd started didn't answer within {}s; see {}",
                    START_TIMEOUT.as_secs(),
                    log.display()
                )));
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(MAX_POLL);
        }
    }
}

/// How many tools the notedeck on `path` lists, or `None` when none answers
/// with a list.
fn tool_count(path: &Path) -> Option<usize> {
    let client = connect(path).ok()?;
    match talk(client, &Request::ListTools).ok()?.outcome {
        Outcome::Ok(Reply::Tools { tools }) => Some(tools.len()),
        _ => None,
    }
}

/// Connect to the socket at `path`. Windows answers `ConnectionRefused`
/// both for no file and for one nobody holds.
fn connect(path: &Path) -> Result<Client, Unreached> {
    match Client::connect(path) {
        Ok(client) => Ok(client),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => {
            Err(Unreached::Absent)
        }
        Err(e) => Err(Unreached::Failed(Failure::new(format!(
            "connecting to {}: {e}",
            path.display()
        )))),
    }
}

/// Send `request` on `client` and read its response.
fn talk(mut client: Client, request: &Request) -> Result<Response, Failure> {
    client
        .request(request)
        .map_err(|e| Failure::new(format!("talking to notedeck: {e}")))
}

/// Where a started notedeck's stdout and stderr go: beside the socket, as
/// `notedeck.log` for `notedeck.sock`, holding the last start's output only.
/// Its own rolling log is in its data dir as always; this catches what comes
/// before that, and any panic.
fn log_path(socket: &Path) -> PathBuf {
    socket.with_extension("log")
}

/// Start the notedeck binary with `--headless --serve`, detached from nd's
/// terminal so closing it doesn't stop the notedeck, with its output in
/// `log`. Returns why it couldn't, worded for [`Reach::not_running`].
fn spawn_detached(log: &Path) -> Result<Child, String> {
    let bin = std::env::var_os(BIN_ENV)
        .filter(|bin| !bin.is_empty())
        .unwrap_or_else(|| "notedeck".into());
    if let Some(dir) = log.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let out = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(log)
        .map_err(|e| format!("can't open the log {}: {e}", log.display()))?;
    let err = out
        .try_clone()
        .map_err(|e| format!("can't open the log {}: {e}", log.display()))?;

    let mut command = Command::new(&bin);
    command
        .args(["--headless", "--serve"])
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err);
    detach(&mut command);
    spawn_keeping_stdio(&mut command).map_err(|e| match e.kind() {
        ErrorKind::NotFound => format!(
            "there is no `{}` to start (put notedeck on PATH, or name it with ${BIN_ENV})",
            bin.to_string_lossy()
        ),
        _ => format!("starting {}: {e}", bin.to_string_lossy()),
    })
}

/// Run `command` in a session of its own, so the terminal's hangup never
/// reaches it.
#[cfg(unix)]
fn detach(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    // SAFETY: setsid is async-signal-safe and touches no state of this
    // process, which is all that may run between fork and exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Run `command` with no console and in a process group of its own, so
/// closing nd's console window, or Ctrl-C in it, never reaches it.
#[cfg(windows)]
fn detach(command: &mut Command) {
    use std::os::windows::process::CommandExt;

    /// No console at all: its output already goes to the log.
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    /// Out of the console's Ctrl-C group.
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
}

/// Spawn `command`. On unix the child's stdio is its own already: fds 0-2
/// are replaced and every other fd std opens is close-on-exec.
#[cfg(unix)]
fn spawn_keeping_stdio(command: &mut Command) -> std::io::Result<Child> {
    command.spawn()
}

/// Spawn `command` without handing it nd's own stdio.
///
/// Windows gives a child every inheritable handle of its parent, not only
/// the ones its stdio names, and nd's stdin, stdout and stderr came to it
/// inheritable. A notedeck holding them would keep nd's caller reading its
/// output until that notedeck exits: `$out = nd tools` in PowerShell, or an
/// agent capturing nd's output, would wait out the serve's idle time. So
/// they're made uninheritable for the spawn, and put back after it, for
/// whatever nd runs with inherited stdio later (a pager).
#[cfg(windows)]
fn spawn_keeping_stdio(command: &mut Command) -> std::io::Result<Child> {
    use windows_sys::Win32::Foundation::{
        GetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
        SetHandleInformation,
    };
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };

    /// One std handle that was inheritable, to make so again.
    struct Inheritable(HANDLE);

    let mut cleared = Vec::with_capacity(3);
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: GetStdHandle only reads the process's std handle table.
        let handle = unsafe { GetStdHandle(which) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            continue;
        }
        let mut flags = 0;
        // SAFETY: `handle` is this process's own std handle, open for the
        // call, and `flags` is a live u32 to write into.
        let inheritable = unsafe { GetHandleInformation(handle, &mut flags) } != 0
            && flags & HANDLE_FLAG_INHERIT != 0;
        // SAFETY: as above; this only clears the handle's inherit flag.
        if inheritable && unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } != 0 {
            cleared.push(Inheritable(handle));
        }
    }
    let spawned = command.spawn();
    for Inheritable(handle) in cleared {
        // SAFETY: the same std handle, still open; this sets the flag back.
        unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) };
    }
    spawned
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_flag_or_the_env_keeps_nd_from_starting() {
        assert_eq!(Start::resolve(false, None), Start::IfNeeded);
        assert_eq!(Start::resolve(true, None), Start::Never);
        assert_eq!(Start::resolve(false, Some("1")), Start::Never);
        assert_eq!(Start::resolve(false, Some("yes")), Start::Never);
        assert_eq!(Start::resolve(false, Some("0")), Start::IfNeeded);
        assert_eq!(Start::resolve(false, Some("")), Start::IfNeeded);
    }

    #[test]
    fn the_log_sits_beside_the_socket() {
        assert_eq!(
            log_path(Path::new("/run/user/1/notedeck/notedeck.sock")),
            PathBuf::from("/run/user/1/notedeck/notedeck.log")
        );
    }
}
