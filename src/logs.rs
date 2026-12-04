//! Buffered diagnostics shared by the daemon and `riced logs`.
//!
//! Every record goes to `$XDG_RUNTIME_DIR/riced/logs/<profile>.log`. `--logs`
//! also mirrors it to stderr; without that flag the daemon is quiet.

use std::{
    collections::VecDeque,
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    io::{self, IsTerminal, Read, Seek, SeekFrom, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use riced_extension_sdk::log;
use riced_extension_sdk::log::{LevelFilter, Log, Metadata, Record};

struct Sink {
    path: PathBuf,
    previous: PathBuf,
    file: File,
    retention: Option<Duration>,
    last_prune: Instant,
}

enum Job {
    Line {
        stamp: u128,
        stored: String,
        mirror: Option<String>,
    },
    Flush,
}

static WRITER: Mutex<Option<SyncSender<Job>>> = Mutex::new(None);
static MIRROR: AtomicBool = AtomicBool::new(false);
static COLOR: AtomicBool = AtomicBool::new(false);
static DROPPED: AtomicU64 = AtomicU64::new(0);
/// Bounded so a runaway logger drops lines instead of growing memory.
const QUEUE: usize = 4096;
const BATCH_LINES: usize = 256;
const BATCH_BYTES: usize = 64 * 1024;
static LOGGER: Logger = Logger;
/// Errors and warnings waiting for the shell's `update`, oldest first.
static EVENTS: Mutex<VecDeque<(log::Level, String, String)>> = Mutex::new(VecDeque::new());
const MAX_EVENTS: usize = 32;

/// Takes the pending warnings and errors for delivery as `log` events.
pub fn events() -> Vec<(log::Level, String, String)> {
    let mut events = EVENTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    std::mem::take(&mut *events).into()
}

#[cfg(test)]
pub fn record(level: log::Level, target: &str, message: &str) {
    push_event(level, target, message);
}

fn push_event(level: log::Level, target: &str, message: &str) {
    let mut events = EVENTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if events.len() >= MAX_EVENTS {
        events.pop_front();
    }
    events.push_back((level, target.to_owned(), message.to_owned()));
}

struct Logger;

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let stored = format!("[{}]: {}", record.target(), record.args());
        let mirror = MIRROR.load(Ordering::Relaxed).then(|| {
            let mut output = Vec::new();
            // A closed stderr must not turn a diagnostic into an application failure.
            let _ = riced_extension_sdk::logging::write_record(
                &mut output,
                record,
                COLOR.load(Ordering::Relaxed),
            );
            String::from_utf8_lossy(&output).into_owned()
        });
        send(Job::Line {
            stamp: now_millis(),
            stored,
            mirror,
        });
        if record.level() <= log::Level::Warn {
            push_event(record.level(), record.target(), &record.args().to_string());
        }
    }

    fn flush(&self) {
        let _ = io::stderr().lock().flush();
        send(Job::Flush);
    }
}

fn send(job: Job) {
    let writer = WRITER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(writer) = writer.as_ref() else {
        return;
    };
    match writer.try_send(job) {
        Ok(()) => {}
        // The writer cannot keep up; drop instead of stalling the caller.
        Err(TrySendError::Full(_)) => {
            DROPPED.fetch_add(1, Ordering::Relaxed);
        }
        Err(TrySendError::Disconnected(_)) => {}
    }
}

/// Starts the daemon's log sink, moving the previous run's file aside.
pub fn start(profile: &str, retention: Option<Duration>, mirror: bool) -> io::Result<()> {
    let root = crate::ipc::runtime_dir()?;
    fs::create_dir_all(&root)?;
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
    let directory = root.join("logs");
    fs::create_dir_all(&directory)?;
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
    let path = directory.join(format!("{profile}.log"));
    let previous = directory.join(format!("{profile}.previous.log"));
    // Keep the last run's records for post-mortem instead of truncating them.
    // The next start replaces this file, so at most one run is retained.
    let _ = fs::rename(&path, &previous);
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&path)?;
    let (sender, jobs) = mpsc::sync_channel(QUEUE);
    *WRITER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(sender);
    MIRROR.store(mirror, Ordering::Relaxed);
    COLOR.store(
        io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
        Ordering::Relaxed,
    );
    thread::Builder::new()
        .name("riced-logs".into())
        .stack_size(128 * 1024)
        .spawn(move || {
            run(
                Sink {
                    path,
                    previous,
                    file,
                    retention,
                    last_prune: Instant::now(),
                },
                jobs,
            )
        })?;
    let _ = log::set_logger(&LOGGER);
    log::set_max_level(LevelFilter::Info);
    Ok(())
}

/// Forwards one line produced by an extension's own logger.
pub fn external(target: &str, message: &str) {
    let line = format!("[{target}]: {message}");
    let mirror = MIRROR.load(Ordering::Relaxed).then(|| format!("{line}\n"));
    send(Job::Line {
        stamp: now_millis(),
        stored: line,
        mirror,
    });
}

/// Prints stored logs, or truncates the file when `clear` is set.
pub fn show(profile: &str, previous: bool, clear: bool) -> io::Result<()> {
    let path = crate::ipc::runtime_dir()?.join("logs").join(format!(
        "{profile}{}.log",
        if previous { ".previous" } else { "" }
    ));
    if clear {
        let file = match OpenOptions::new().write(true).open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        file.lock()?;
        return file.set_len(0);
    }
    let contents = match read_log(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if previous {
                // The main log is skipped silently, but asking for a rotation
                // that never happened is a mistake worth reporting.
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("no previous log for profile {profile}"),
                ));
            }
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let mut stdout = io::stdout().lock();
    for line in contents.lines() {
        // Stored lines start with an epoch-millisecond stamp; the CLI shows the
        // same `[event]: information` shape as `--logs`.
        writeln!(
            stdout,
            "{}",
            line.split_once(' ').map_or(line, |(_, line)| line)
        )?;
    }
    Ok(())
}

/// Reads the log under a shared lock and releases it before the caller prints.
fn read_log(path: &Path) -> io::Result<String> {
    let mut file = OpenOptions::new().read(true).open(path)?;
    file.lock_shared()?;
    let length = file.metadata()?.len();
    let truncated = length > MAX_LOG_BYTES;
    if truncated {
        file.seek(SeekFrom::Start(length - MAX_LOG_BYTES))?;
    }
    let mut contents = String::new();
    file.read_to_string(&mut contents)?;
    if truncated {
        // The window starts mid-line; drop the partial first record.
        if let Some(index) = contents.find('\n') {
            contents.drain(..=index);
        }
    }
    Ok(contents)
}

/// Owns the log file. Callers only enqueue, so a slow disk or a log flood
/// never blocks the UI or an extension's stderr reader.
fn run(mut sink: Sink, jobs: Receiver<Job>) {
    loop {
        let first = match jobs.recv_timeout(Duration::from_secs(1)) {
            Ok(job) => Some(job),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let mut batch = String::new();
        let mut mirror = String::new();
        let mut lines = 0;
        let mut flush = false;
        let mut disconnected = false;
        if let Some(job) = first {
            collect(job, &mut batch, &mut mirror, &mut lines, &mut flush);
        }
        while lines < BATCH_LINES && batch.len() < BATCH_BYTES {
            match jobs.try_recv() {
                Ok(job) => collect(job, &mut batch, &mut mirror, &mut lines, &mut flush),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        let dropped = DROPPED.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            append_line(
                &mut batch,
                now_millis(),
                &format!("log queue full; dropped {dropped} records"),
            );
        }
        if !batch.is_empty() {
            write_batch(&mut sink, &batch);
        }
        if !mirror.is_empty() {
            let mut stderr = io::stderr().lock();
            let _ = stderr.write_all(mirror.as_bytes());
            if flush {
                let _ = stderr.flush();
            }
        }
        if flush {
            let _ = sink.file.flush();
        }
        if let Some(retention) = sink.retention
            && sink.last_prune.elapsed() >= prune_interval(retention)
        {
            sink.last_prune = Instant::now();
            let _ = prune_sink(&sink.path, retention);
        }
        if disconnected {
            break;
        }
    }
}

fn collect(job: Job, batch: &mut String, mirror: &mut String, lines: &mut usize, flush: &mut bool) {
    match job {
        Job::Line {
            stamp,
            stored,
            mirror: text,
        } => {
            append_line(batch, stamp, &stored);
            *lines += 1;
            if let Some(text) = text {
                mirror.push_str(&text);
            }
        }
        Job::Flush => *flush = true,
    }
}

/// Rewriting the whole file costs more than the lines it removes, so prune
/// every quarter of the retention window, clamped to 1-30 seconds.
fn prune_interval(retention: Duration) -> Duration {
    (retention / 4).clamp(Duration::from_secs(1), Duration::from_secs(30))
}

/// Blocking `flock`, retrying signals so an interrupted lock does not drop
/// the line; any other error keeps the silent skip.
fn lock_file(mut lock: impl FnMut() -> io::Result<()>) -> bool {
    loop {
        match lock() {
            Ok(()) => return true,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
}

/// Hard cap for one profile's log; retention prunes by age, but `--log-retention 0`
/// keeps everything, so a runaway profile must still not fill the runtime dir.
const MAX_LOG_BYTES: u64 = 8 * 1024 * 1024;

fn append_line(batch: &mut String, stamp: u128, line: &str) {
    for line in line.split('\n') {
        let _ = writeln!(batch, "{stamp} {line}");
    }
}

fn write_batch(sink: &mut Sink, batch: &str) {
    if !lock_file(|| sink.file.lock()) {
        return;
    }
    if sink
        .file
        .metadata()
        .map(|metadata| metadata.len() >= MAX_LOG_BYTES)
        .unwrap_or(false)
    {
        rotate(sink);
    }
    let _ = sink.file.write_all(batch.as_bytes());
    let _ = sink.file.flush();
    let _ = sink.file.unlock();
}

/// Keeps recent records instead of erasing the whole file at the cap. This
/// replaces the prior run's `.previous.log`, which `start` already limits to one.
fn rotate(sink: &mut Sink) {
    if fs::rename(&sink.path, &sink.previous).is_err() {
        let _ = sink.file.set_len(0);
        return;
    }
    if let Ok(file) = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&sink.path)
    {
        // Keep the new inode locked until `write_batch` finishes; replacing
        // the old handle releases its lock.
        if lock_file(|| file.lock()) {
            sink.file = file;
        }
    }
}

#[cfg(test)]
fn write_line(sink: &mut Sink, line: &str) {
    let mut batch = String::new();
    append_line(&mut batch, now_millis(), line);
    write_batch(sink, &batch);
}

fn prune_sink(path: &Path, retention: Duration) -> io::Result<()> {
    // The CLI runs in another process, so hold a file lock across read and rewrite.
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    file.lock()?;
    let mut contents = String::new();
    file.read_to_string(&mut contents)?;
    let kept = prune_lines(
        &contents,
        now_millis().saturating_sub(retention.as_millis()),
    );
    if kept.len() == contents.len() {
        return Ok(());
    }
    // Rewrite the same inode. A rename here would let a concurrent
    // `riced logs --clear` truncate the unlinked file and silently lose the clear.
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(kept.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

fn prune_lines(contents: &str, cutoff: u128) -> String {
    let mut kept = String::with_capacity(contents.len());
    for line in contents.lines() {
        let recent = line
            .split_once(' ')
            .and_then(|(stamp, _)| stamp.parse::<u128>().ok())
            .is_some_and(|stamp| stamp >= cutoff);
        if recent {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    kept
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_sink(name: &str) -> Sink {
        let path = std::env::temp_dir().join(format!("riced-logs-{name}-{}", std::process::id()));
        let file = OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(&path)
            .unwrap();
        Sink {
            previous: path.with_extension("previous.log"),
            path,
            file,
            retention: None,
            last_prune: Instant::now(),
        }
    }

    #[test]
    fn writer_thread_drains_queued_lines_before_exiting() {
        let sink = test_sink("writer");
        let path = sink.path.clone();
        let (sender, jobs) = mpsc::sync_channel(8);
        sender
            .send(Job::Line {
                stamp: 1,
                stored: "[lua]: one".into(),
                mirror: None,
            })
            .unwrap();
        sender
            .send(Job::Line {
                stamp: 2,
                stored: "[lua]: two".into(),
                mirror: None,
            })
            .unwrap();
        drop(sender);
        run(sink, jobs);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "1 [lua]: one\n2 [lua]: two\n"
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn rotating_keeps_the_previous_file_and_reopens_the_current() {
        let mut sink = test_sink("rotate");
        fs::write(&sink.path, "old").unwrap();
        rotate(&mut sink);
        assert_eq!(fs::read_to_string(&sink.previous).unwrap(), "old");
        write_line(&mut sink, "[lua]: new");
        assert!(
            fs::read_to_string(&sink.path)
                .unwrap()
                .ends_with("[lua]: new\n")
        );
        let _ = fs::remove_file(&sink.path);
        let _ = fs::remove_file(&sink.previous);
    }

    #[test]
    fn multiline_records_survive_pruning_and_expire_together() {
        let mut sink = test_sink("multiline");
        writeln!(sink.file, "0 expired").unwrap();
        write_line(&mut sink, "[lua]: first\nsecond line\n\nlast line\n");
        prune_sink(&sink.path, Duration::from_secs(30)).unwrap();
        let contents = fs::read_to_string(&sink.path).unwrap();
        let lines: Vec<_> = contents.lines().collect();
        let stamp = lines[0].split_once(' ').unwrap().0;
        assert_eq!(
            contents,
            format!(
                "{stamp} [lua]: first\n{stamp} second line\n{stamp} \n{stamp} last line\n{stamp} \n"
            )
        );
        assert!(prune_lines(&contents, stamp.parse::<u128>().unwrap() + 1).is_empty());
        fs::remove_file(&sink.path).unwrap();
    }

    #[test]
    fn pruning_waits_for_a_clear_and_does_not_restore_records() {
        let mut sink = test_sink("prune-lock");
        writeln!(sink.file, "0 expired").unwrap();
        write_line(&mut sink, "[lua]: retained");
        let clear = OpenOptions::new().write(true).open(&sink.path).unwrap();
        clear.lock().unwrap();
        std::thread::scope(|scope| {
            let (started_tx, started_rx) = std::sync::mpsc::channel();
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let sink = &mut sink;
            let prune = scope.spawn(move || {
                started_tx.send(()).unwrap();
                prune_sink(&sink.path, Duration::from_secs(30)).unwrap();
                done_tx.send(()).unwrap();
            });
            started_rx.recv().unwrap();
            let waiting = done_rx.recv_timeout(Duration::from_millis(100)).is_err();
            clear.set_len(0).unwrap();
            clear.unlock().unwrap();
            prune.join().unwrap();
            assert!(waiting, "prune finished before clearing released its lock");
        });
        assert!(fs::read(&sink.path).unwrap().is_empty());
        fs::remove_file(&sink.path).unwrap();
    }

    #[test]
    fn pruning_keeps_recent_lines_and_drops_malformed_ones() {
        let contents = "9990 old\n9995 recent\nnot a log line\n";
        assert_eq!(prune_lines(contents, 9992), "9995 recent\n");
    }

    #[test]
    fn reading_the_log_releases_the_lock_before_printing() {
        let mut sink = test_sink("read-lock");
        writeln!(sink.file, "0 [lua]: kept").unwrap();
        assert_eq!(read_log(&sink.path).unwrap(), "0 [lua]: kept\n");
        // A leaking shared lock would keep this exclusive lock from being taken.
        let exclusive = OpenOptions::new().write(true).open(&sink.path).unwrap();
        exclusive.try_lock().unwrap();
        fs::remove_file(&sink.path).unwrap();
    }

    #[test]
    fn prune_interval_tracks_retention() {
        assert_eq!(
            prune_interval(Duration::from_secs(4)),
            Duration::from_secs(1)
        );
        assert_eq!(
            prune_interval(Duration::from_secs(120)),
            Duration::from_secs(30)
        );
        assert_eq!(
            prune_interval(Duration::from_secs(3600)),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn interrupted_locks_are_retried_and_other_errors_skip_the_line() {
        let mut attempts = vec![
            Err(io::Error::new(io::ErrorKind::Interrupted, "signal")),
            Ok(()),
        ];
        assert!(lock_file(|| attempts.remove(0)));
        assert!(attempts.is_empty());
        assert!(!lock_file(|| Err(io::Error::other("busy"))));
    }

    static RUNTIME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn show_reads_the_previous_log_or_reports_it_missing() {
        let _guard = RUNTIME_LOCK.lock().unwrap();
        let root = std::env::temp_dir().join(format!("riced-logs-show-{}", std::process::id()));
        let logs = root.join("riced").join("logs");
        fs::create_dir_all(&logs).unwrap();
        let restore = std::env::var_os("XDG_RUNTIME_DIR");
        // SAFETY: single-threaded under the RUNTIME_LOCK guard, then restored.
        unsafe { std::env::set_var("XDG_RUNTIME_DIR", &root) };
        fs::write(logs.join("t.previous.log"), "123 [lua]: old\n").unwrap();

        assert_eq!(
            read_log(&logs.join("t.previous.log")).unwrap(),
            "123 [lua]: old\n"
        );
        show("t", true, false).unwrap();
        let error = show("missing", true, false).unwrap_err();
        assert!(error.to_string().contains("no previous log"), "{error}");
        // The main log stays skipped silently, as before.
        show("t", false, false).unwrap();

        // SAFETY: single-threaded under the RUNTIME_LOCK guard, restoring the
        // value captured above.
        match restore {
            Some(dir) => unsafe { std::env::set_var("XDG_RUNTIME_DIR", dir) },
            None => unsafe { std::env::remove_var("XDG_RUNTIME_DIR") },
        }
        let _ = fs::remove_dir_all(root);
    }
}
