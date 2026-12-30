//! Keeps the log in a file on this PC, so a problem can be looked into after it happened.
//!
//! What is logged here ends up in bug reports. Never log keys, clipboard contents or window titles.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tracing::{Level, Metadata};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer, fmt};

/// A full file is kept as `<name>-old.log` until the next one is full.
const MAX_BYTES: u64 = 1024 * 1024;
/// How long the same warning is only counted. Some come with every mouse movement.
const REPEAT_AFTER: Duration = Duration::from_secs(60);

enum Line {
    Text { counted: bool, text: String },
    Flush(flume::Sender<()>),
}

/// The folder with the log files.
pub fn log_dir() -> Option<PathBuf> {
    crate::runtime::prefs_file_path().map(|p| p.with_file_name("logs"))
}

/// Logs to the console, if there is one, and to `<name>.log`.
pub fn start_logging(name: &str) {
    let filter = || EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let writer = log_dir().and_then(|dir| LogFile::start(&dir, name));
    let lines = writer.as_ref().map(|w| w.0.clone());
    let file = writer.map(|writer| {
        fmt::layer()
            .with_ansi(false)
            .without_time()
            .with_writer(writer)
            .with_filter(filter())
    });
    let started = tracing_subscriber::registry()
        .with(fmt::layer().with_filter(filter()))
        .with(file)
        .try_init();
    if started.is_ok()
        && let Some(lines) = lines
    {
        log_panics(lines);
    }
}

/// The app has no console, so nobody would see why it closed.
fn log_panics(lines: flume::Sender<Line>) {
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let (tx, rx) = flume::bounded(1);
        let _ = lines.try_send(Line::Text {
            counted: false,
            text: format!("ERROR {info}\n"),
        });
        if lines.try_send(Line::Flush(tx)).is_ok() {
            let _ = rx.recv_timeout(Duration::from_secs(1));
        }
        before(info);
    }));
}

/// Hands the lines to a thread of its own: the disk must not hold up the mouse.
struct LogFile(flume::Sender<Line>);

impl LogFile {
    fn start(dir: &Path, name: &str) -> Option<Self> {
        std::fs::create_dir_all(dir).ok()?;
        let mut file = RollingFile::open(dir, name)?;
        let (tx, rx) = flume::bounded(4096);
        std::thread::Builder::new()
            .name("yestkvm-log".into())
            .spawn(move || {
                let mut repeats = Repeats::default();
                while let Ok(line) = rx.recv() {
                    match line {
                        Line::Text { counted, text } => {
                            if !counted {
                                file.write(&text);
                            } else if let Some(text) = repeats.pass(text, Instant::now()) {
                                file.write(&text);
                            }
                        }
                        Line::Flush(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            })
            .ok()?;
        Some(Self(tx))
    }
}

impl<'a> MakeWriter<'a> for LogFile {
    type Writer = LineWriter;

    fn make_writer(&'a self) -> Self::Writer {
        LineWriter {
            lines: self.0.clone(),
            counted: false,
            text: Vec::new(),
        }
    }

    fn make_writer_for(&'a self, meta: &Metadata<'_>) -> Self::Writer {
        let mut writer = self.make_writer();
        writer.counted = *meta.level() <= Level::WARN;
        writer
    }
}

struct LineWriter {
    lines: flume::Sender<Line>,
    counted: bool,
    text: Vec<u8>,
}

impl Write for LineWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.text.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for LineWriter {
    fn drop(&mut self) {
        let _ = self.lines.try_send(Line::Text {
            counted: self.counted,
            text: String::from_utf8_lossy(&self.text).into_owned(),
        });
    }
}

/// Warnings written lately, and how often they came again since.
#[derive(Default)]
struct Repeats(HashMap<String, (Instant, u32)>);

impl Repeats {
    fn pass(&mut self, text: String, now: Instant) -> Option<String> {
        if self.0.len() > 200 {
            self.0
                .retain(|_, (written, _)| now.duration_since(*written) < REPEAT_AFTER);
        }
        let Some((written, more)) = self.0.get_mut(&text) else {
            self.0.insert(text.clone(), (now, 0));
            return Some(text);
        };
        if now.duration_since(*written) < REPEAT_AFTER {
            *more += 1;
            return None;
        }
        let missed = std::mem::take(more);
        *written = now;
        Some(if missed == 0 {
            text
        } else {
            format!("{} ({missed} more since the last time)\n", text.trim_end())
        })
    }
}

struct RollingFile {
    path: PathBuf,
    old: PathBuf,
    file: Option<File>,
    size: u64,
}

impl RollingFile {
    fn open(dir: &Path, name: &str) -> Option<Self> {
        let path = dir.join(format!("{name}.log"));
        let old = dir.join(format!("{name}-old.log"));
        let file = append_to(&path)?;
        let size = file.metadata().map_or(0, |m| m.len());
        Some(Self {
            path,
            old,
            file: Some(file),
            size,
        })
    }

    fn write(&mut self, text: &str) {
        if self.size >= MAX_BYTES {
            self.file = None;
            let _ = std::fs::rename(&self.path, &self.old);
            self.file = append_to(&self.path);
            self.size = 0;
        }
        let line = format!("{} {text}", local_time());
        if let Some(file) = &mut self.file
            && file.write_all(line.as_bytes()).is_ok()
        {
            self.size += line.len() as u64;
        }
    }
}

fn append_to(path: &Path) -> Option<File> {
    OpenOptions::new().create(true).append(true).open(path).ok()
}

#[cfg(windows)]
fn local_time() -> String {
    // SAFETY: Reads the clock.
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    )
}

#[cfg(not(windows))]
fn local_time() -> String {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    format!("{:.3}", since.unwrap_or_default().as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_warning_that_floods_is_counted() {
        let mut repeats = Repeats::default();
        let start = Instant::now();
        let mut pass = |text: &str, after| repeats.pass(text.into(), start + after);
        assert_eq!(pass("a\n", Duration::ZERO).as_deref(), Some("a\n"));
        assert_eq!(pass("b\n", Duration::ZERO).as_deref(), Some("b\n"));
        for ms in 1..1000 {
            assert_eq!(pass("a\n", Duration::from_millis(ms)), None);
        }
        assert_eq!(
            pass("a\n", REPEAT_AFTER).as_deref(),
            Some("a (999 more since the last time)\n")
        );
        assert_eq!(pass("b\n", REPEAT_AFTER).as_deref(), Some("b\n"));
    }

    #[test]
    fn logs_reach_the_file_and_it_does_not_grow_forever() {
        let dir = std::env::temp_dir().join(format!("yestkvm-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let writer = LogFile::start(&dir, "test").unwrap();
        let lines = writer.0.clone();
        let subscriber = tracing_subscriber::registry().with(
            fmt::layer()
                .with_ansi(false)
                .without_time()
                .with_writer(writer),
        );
        tracing::subscriber::with_default(subscriber, || {
            for _ in 0..50 {
                tracing::warn!("comes often");
            }
            for _ in 0..2 {
                tracing::info!(x = 5, "the mouse crosses");
            }
        });
        let flush = || {
            let (tx, rx) = flume::bounded(1);
            lines.send(Line::Flush(tx)).unwrap();
            rx.recv().unwrap();
        };
        flush();
        let path = dir.join("test.log");
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches("comes often").count(), 1, "{text}");
        assert_eq!(text.matches("the mouse crosses").count(), 2, "{text}");

        for _ in 0..30 {
            let text = "x".repeat(100 * 1024);
            lines
                .send(Line::Text {
                    counted: false,
                    text,
                })
                .unwrap();
        }
        flush();
        let sizes: Vec<u64> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|f| f.unwrap().metadata().unwrap().len())
            .collect();
        assert_eq!(sizes.len(), 2);
        assert!(sizes.iter().all(|s| *s < MAX_BYTES + 200 * 1024));
        drop(lines);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
