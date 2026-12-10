//! Output sink, failure list and final summary.

use crate::config::Config;
use crate::gitenv;
use std::fmt::Display;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// How long a cargo step may run before it is killed.
pub const CARGO_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);

/// Child output kept per buffered step; the oldest output is dropped first.
const MAX_CHILD_OUTPUT: usize = 4 << 20;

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

    /// Like [`Log::run`], but kills the child and fails with `TimedOut` after `limit`.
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
        let spawned = cmd.spawn();
        if pipe.is_some() {
            // `cmd` still owns the write end, which would keep the pipe open past the child's exit.
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        }
        let mut child = spawned?;
        let capture = pipe.map(|reader| Capture::start(reader, MAX_CHILD_OUTPUT));
        let status = wait(&mut child, limit);
        if let (Sink::Buffered(buf), Some(capture)) = (&mut self.0, capture) {
            // After a timeout a grandchild may still hold the pipe open: take what is there.
            buf.push_str(&capture.finish(status.is_ok()));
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

/// Waits for `child`; after `limit` kills it and fails with `TimedOut`.
pub fn wait(child: &mut Child, limit: Option<Duration>) -> io::Result<ExitStatus> {
    let Some(limit) = limit else {
        return child.wait();
    };
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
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
    reader: thread::JoinHandle<()>,
}

impl Capture {
    fn start(mut pipe: io::PipeReader, cap: usize) -> Self {
        let tail = Arc::new(Mutex::new(Tail {
            cap,
            bytes: Vec::new(),
            dropped: false,
        }));
        let shared = Arc::clone(&tail);
        let reader = thread::spawn(move || {
            let mut chunk = [0; 8192];
            while let Ok(n @ 1..) = pipe.read(&mut chunk) {
                shared.lock().unwrap().push(&chunk[..n]);
            }
        });
        Self { tail, reader }
    }

    /// The captured text; `exited` waits for the pipe to close, otherwise the reader is left behind.
    fn finish(self, exited: bool) -> String {
        if exited {
            let _ = self.reader.join();
        }
        self.tail.lock().unwrap().take_text()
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
        let _ = cmd.arg("--show-stats").status();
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
