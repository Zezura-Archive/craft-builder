//! Output sink, failure list and final summary.

use crate::config::Config;
use crate::gitenv;
use std::fmt::Display;
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitCode, ExitStatus, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tokio::signal::unix::{SignalKind, signal};

/// How long a cargo step may run before it is killed.
pub const CARGO_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);

/// How long a quick control command, such as sccache's `--stop-server`, may take.
pub const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);

/// Child output kept per buffered step; the oldest output is dropped first.
const MAX_CHILD_OUTPUT: usize = 4 << 20;

/// How long to wait for a child's output to end once it has exited.
const OUTPUT_GRACE: Duration = Duration::from_secs(5);

/// Process groups of the timed children running now.
static LIVE_GROUPS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// Failure entries such as `owner/name (clone)`, in occurrence order.
pub type Failures = Vec<String>;

enum Sink {
    Live,
    Buffered(String),
}

/// Output sink for one repo's work: live to stdout/stderr, or buffered for `-j > 1`,
/// with a child's stdout and stderr interleaved in arrival order.
pub struct Log(Sink);

impl Log {
    pub fn live() -> Self {
        Self(Sink::Live)
    }

    pub fn buffered() -> Self {
        Self(Sink::Buffered(String::new()))
    }

    pub fn out(&mut self, msg: impl Display) {
        match &mut self.0 {
            Sink::Live => {
                let _ = writeln!(io::stdout().lock(), "{msg}");
            }
            Sink::Buffered(buf) => push_line(buf, &msg),
        }
    }

    pub fn err(&mut self, msg: impl Display) {
        match &mut self.0 {
            Sink::Live => {
                let _ = writeln!(io::stderr().lock(), "{msg}");
            }
            Sink::Buffered(buf) => push_line(buf, &msg),
        }
    }

    /// Print a blank line then `==== title ====`.
    pub fn header(&mut self, title: impl Display) {
        self.out("");
        self.out(format_args!("==== {title} ===="));
    }

    /// Run a child with stdin closed: output streams live, or is captured into the buffer.
    pub fn run(&mut self, cmd: &mut Command) -> io::Result<ExitStatus> {
        self.run_until(cmd, None)
    }

    /// Like [`Log::run`], but the child gets its own process group, which is killed with it
    /// after `limit` (failing with `TimedOut`) and when the child exits.
    pub fn run_with_timeout(
        &mut self,
        cmd: &mut Command,
        limit: Duration,
    ) -> io::Result<ExitStatus> {
        self.run_until(cmd, Some(limit))
    }

    fn run_until(&mut self, cmd: &mut Command, limit: Option<Duration>) -> io::Result<ExitStatus> {
        cmd.stdin(Stdio::null());
        let pipe = match self.0 {
            Sink::Live => None,
            Sink::Buffered(_) => {
                let (reader, writer) = io::pipe()?;
                cmd.stdout(writer.try_clone()?).stderr(writer);
                Some(reader)
            }
        };
        let spawned = match limit {
            Some(_) => spawn_group_leader(cmd),
            None => cmd.spawn(),
        };
        if pipe.is_some() {
            // `cmd` still owns the write end, which would keep the pipe open past the child's exit.
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        }
        let mut child = spawned?;
        let capture = pipe.map(|reader| Capture::start(reader, MAX_CHILD_OUTPUT));
        let status = match limit {
            Some(limit) => wait_in_group(&mut child, limit),
            None => child.wait(),
        };
        if let (Sink::Buffered(buf), Some(capture)) = (&mut self.0, capture) {
            buf.push_str(&capture.finish(OUTPUT_GRACE));
        }
        status
    }

    /// Append an already-captured block: printed when live, added to the buffer otherwise.
    pub fn write_block(&mut self, block: &str) {
        match &mut self.0 {
            Sink::Live => print_block(block),
            Sink::Buffered(buf) => buf.push_str(block),
        }
    }

    /// The buffered text (empty for a live log).
    pub fn into_buffer(self) -> String {
        match self.0 {
            Sink::Live => String::new(),
            Sink::Buffered(buf) => buf,
        }
    }
}

/// Waits for `child`; after `limit` kills it, and its process group if it leads one, and fails with `TimedOut`.
pub fn wait(child: &mut Child, limit: Duration) -> io::Result<ExitStatus> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            kill_group(child.id());
            child.kill()?;
            child.wait()?;
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("timed out after {}s and was killed", limit.as_secs()),
            ));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// The output of a command that prints less than a pipe holds (64 KiB); fails with `TimedOut` after `limit`.
pub fn output_with_timeout(cmd: &mut Command, limit: Duration) -> io::Result<Output> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    wait(&mut child, limit)?;
    child.wait_with_output()
}

/// Starts `cmd` in its own process group and records the group. The lock is held throughout, so
/// [`exit_killing_builds`] can't miss a child that has only just started.
fn spawn_group_leader(cmd: &mut Command) -> io::Result<Child> {
    let mut live = LIVE_GROUPS.lock().unwrap();
    let child = cmd.process_group(0).spawn()?;
    live.push(child.id());
    Ok(child)
}

/// Waits for `child` from [`spawn_group_leader`], then kills what is left of the group:
/// build scripts and daemons a finished build leaves behind must not keep running or hold its output open.
fn wait_in_group(child: &mut Child, limit: Duration) -> io::Result<ExitStatus> {
    let pgid = child.id();
    let status = wait(child, limit);
    kill_group(pgid);
    LIVE_GROUPS.lock().unwrap().retain(|&live| live != pgid);
    status
}

/// Kills every process in group `pgid`; does nothing if there is none.
fn kill_group(pgid: u32) {
    // SAFETY: `killpg` takes only integers and touches no memory.
    unsafe { libc::killpg(pgid as libc::pid_t, libc::SIGKILL) };
}

/// On SIGINT, SIGTERM, SIGQUIT or SIGHUP kills every running timed child's process group, then exits with the shell's
/// `128 + signal` status. Those children are not in the terminal's foreground group, so Ctrl-C
/// doesn't reach them. SIGHUP stays ignored under `nohup`. Call inside the tokio runtime.
pub fn exit_on_signal() -> io::Result<()> {
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut quit = signal(SignalKind::quit())?;
    let mut hangup = if is_ignored(libc::SIGHUP) {
        None
    } else {
        Some(signal(SignalKind::hangup())?)
    };
    tokio::spawn(async move {
        let code = tokio::select! {
            _ = interrupt.recv() => 130,
            _ = terminate.recv() => 143,
            _ = quit.recv() => 131,
            Some(_) = async { hangup.as_mut()?.recv().await } => 129,
        };
        exit_killing_builds(code);
    });
    Ok(())
}

fn is_ignored(signal: libc::c_int) -> bool {
    // SAFETY: a null new action only queries, writing the current one to `current`.
    unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        libc::sigaction(signal, std::ptr::null(), &mut current) == 0
            && current.sa_sigaction == libc::SIG_IGN
    }
}

/// Kills every running timed child's process group, then exits the process with `code`.
pub fn exit_killing_builds(code: i32) -> ! {
    // Held until the process is gone, so no further child can start.
    let live = LIVE_GROUPS.lock().unwrap();
    for &pgid in live.iter() {
        kill_group(pgid);
    }
    std::process::exit(code)
}

/// The last `cap` bytes read from a child's merged output.
struct Tail {
    cap: usize,
    bytes: Vec<u8>,
    dropped: bool,
}

impl Tail {
    fn push(&mut self, chunk: &[u8]) {
        self.bytes.extend_from_slice(chunk);
        // Trimming only past twice the cap keeps the copying amortized.
        if self.bytes.len() > 2 * self.cap {
            self.trim();
        }
    }

    fn trim(&mut self) {
        if let Some(excess) = self.bytes.len().checked_sub(self.cap) {
            self.bytes.drain(..excess);
            self.dropped |= excess > 0;
        }
    }

    fn take_text(&mut self) -> String {
        self.trim();
        let text = String::from_utf8_lossy(&std::mem::take(&mut self.bytes)).into_owned();
        if self.dropped {
            format!("[earlier output dropped]\n{text}")
        } else {
            text
        }
    }
}

/// Reads a child's output pipe on a thread so the child never blocks on a full pipe.
struct Capture {
    tail: Arc<Mutex<Tail>>,
    /// Receives once the reader has seen the pipe close.
    done: Receiver<()>,
}

impl Capture {
    fn start(mut pipe: io::PipeReader, cap: usize) -> Self {
        let tail = Arc::new(Mutex::new(Tail {
            cap,
            bytes: Vec::new(),
            dropped: false,
        }));
        let shared = Arc::clone(&tail);
        let (sender, done) = mpsc::channel();
        thread::spawn(move || {
            let mut chunk = [0; 8192];
            while let Ok(n @ 1..) = pipe.read(&mut chunk) {
                shared.lock().unwrap().push(&chunk[..n]);
            }
            let _ = sender.send(());
        });
        Self { tail, done }
    }

    /// The captured text. A process that escaped the child's group may keep the pipe open
    /// forever, so after `grace` the reader is left behind and the text ends with a note.
    fn finish(self, grace: Duration) -> String {
        let closed = self.done.recv_timeout(grace).is_ok();
        let mut text = self.tail.lock().unwrap().take_text();
        if !closed {
            text.push_str(
                "[a leftover process still holds the output open; later output is lost]\n",
            );
        }
        text
    }
}

fn push_line(buf: &mut String, msg: &dyn Display) {
    buf.push_str(&msg.to_string());
    buf.push('\n');
}

/// Print a buffered block to stdout in one write.
pub fn print_block(block: &str) {
    let _ = io::stdout().lock().write_all(block.as_bytes());
}

pub fn sccache_stats(cfg: &Config) {
    if Path::new(&cfg.rustc_wrapper)
        .file_name()
        .is_some_and(|n| n == "sccache")
    {
        let _ = writeln!(io::stdout().lock());
        let mut cmd = Command::new(&cfg.rustc_wrapper);
        gitenv::apply_sccache(&mut cmd, cfg);
        let result = cmd
            .arg("--show-stats")
            .spawn()
            .and_then(|mut child| wait(&mut child, CONTROL_TIMEOUT));
        if let Err(err) = result {
            eprintln!("WARNING: can't show the sccache statistics: {err}");
        }
    }
}

/// Prints the final summary; exit code 1 if any failure.
pub fn summary(cfg: &Config, processed: usize, failures: &Failures) -> ExitCode {
    let mut out = io::stdout().lock();
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Processed {processed} repo(s): sources in {}",
        cfg.dest_dir.display()
    );
    if cfg.build {
        let _ = writeln!(
            out,
            "Binaries in {} (macOS skipped: no cross toolchain from Linux)",
            cfg.build_dir.display()
        );
    }
    if failures.is_empty() {
        return ExitCode::SUCCESS;
    }
    let mut err = io::stderr().lock();
    let _ = writeln!(err, "The following steps failed:");
    for entry in failures {
        let _ = writeln!(err, "  {entry}");
    }
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffered_log_merges_streams_in_order() {
        let mut log = Log::buffered();
        log.out("a");
        log.err("b");
        log.header("x");
        assert_eq!(log.into_buffer(), "a\nb\n\n==== x ====\n");
    }

    #[test]
    fn buffered_log_appends_block() {
        let mut log = Log::buffered();
        log.out("a");
        log.write_block("b\nc\n");
        assert_eq!(log.into_buffer(), "a\nb\nc\n");
    }

    #[test]
    fn buffered_run_captures_child_output() {
        let mut log = Log::buffered();
        let status = log
            .run(Command::new("sh").args(["-c", "echo hi; echo oops >&2"]))
            .unwrap();
        assert!(status.success());
        assert_eq!(log.into_buffer(), "hi\noops\n");
    }

    #[test]
    fn buffered_run_interleaves_streams_in_arrival_order() {
        let mut log = Log::buffered();
        let script = "echo 1; echo 2 >&2; echo 3; echo 4 >&2";
        log.run(Command::new("sh").args(["-c", script])).unwrap();
        assert_eq!(log.into_buffer(), "1\n2\n3\n4\n");
    }

    #[test]
    fn buffered_output_keeps_only_the_tail() {
        let mut tail = Tail {
            cap: 4,
            bytes: Vec::new(),
            dropped: false,
        };
        tail.push(b"abcdefghij");
        tail.push(b"kl");
        assert_eq!(tail.take_text(), "[earlier output dropped]\nijkl");
    }

    #[test]
    fn output_with_timeout_returns_output_or_kills() {
        let limit = Duration::from_millis(200);
        let out = output_with_timeout(Command::new("sh").args(["-c", "echo hi"]), limit * 50);
        assert_eq!(out.unwrap().stdout, b"hi\n");
        let err = output_with_timeout(Command::new("sleep").arg("30"), limit).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn run_with_timeout_kills_a_slow_child() {
        for mut log in [Log::live(), Log::buffered()] {
            let start = Instant::now();
            let err = log
                .run_with_timeout(Command::new("sleep").arg("30"), Duration::from_millis(100))
                .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            assert!(start.elapsed() < Duration::from_secs(10));
        }
    }

    /// Whether process `pid` is alive; an unreaped zombie doesn't count.
    fn is_running(pid: &str) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            stat.rsplit_once(')')
                .is_some_and(|(_, rest)| !rest.trim_start().starts_with('Z'))
        })
    }

    /// Runs `script` with the path of a file it can write a background `sleep`'s pid to;
    /// returns the result and that pid once the process is gone or after two seconds.
    fn run_leaving_sleeper(
        log: &mut Log,
        script: &str,
        limit: Duration,
    ) -> (io::Result<ExitStatus>, bool) {
        let pid_file = std::env::temp_dir().join(format!(
            "craft-builder-pid-{}-{:?}",
            std::process::id(),
            thread::current().id()
        ));
        let result = log.run_with_timeout(
            Command::new("sh").args(["-c", script, "sh"]).arg(&pid_file),
            limit,
        );
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        std::fs::remove_file(&pid_file).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while is_running(pid.trim()) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        (result, is_running(pid.trim()))
    }

    #[test]
    fn timeout_kills_the_grandchildren_too() {
        let script = r#"sleep 30 & echo $! > "$1"; wait"#;
        let (result, alive) =
            run_leaving_sleeper(&mut Log::buffered(), script, Duration::from_secs(1));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(!alive);
    }

    #[test]
    fn leftover_background_processes_are_killed_after_a_normal_exit() {
        let script = r#"sleep 30 & echo $! > "$1""#;
        let start = Instant::now();
        let (result, alive) =
            run_leaving_sleeper(&mut Log::buffered(), script, Duration::from_secs(60));
        assert!(result.unwrap().success());
        assert!(!alive);
        assert!(start.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn output_held_open_by_an_escaped_process_ends_after_the_grace_period() {
        let (reader, mut writer) = io::pipe().unwrap();
        let capture = Capture::start(reader, 1024);
        writer.write_all(b"partial\n").unwrap();
        let text = capture.finish(Duration::from_millis(100));
        assert!(text.starts_with("partial\n[a leftover process"), "{text}");
    }

    #[test]
    fn run_with_timeout_returns_the_status_of_a_fast_child() {
        let mut log = Log::buffered();
        let status = log
            .run_with_timeout(
                Command::new("sh").args(["-c", "echo hi; exit 3"]),
                Duration::from_secs(30),
            )
            .unwrap();
        assert_eq!(status.code(), Some(3));
        assert_eq!(log.into_buffer(), "hi\n");
    }
}
