//! nlclient's event log, followed from the start of the current file: an
//! event's columns are declared once, at the top of each (opentherm.rs).
//! From unfr0zen (#167). motion.rs follows the same log for itself, from its
//! end and more often, for what it says of people about.

use std::fs::File;
use std::io::{BufRead, BufReader, Seek};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::logf;

/// How often the log is read for new lines.
const POLL: Duration = if cfg!(test) { Duration::from_millis(10) } else { Duration::from_secs(2) };

/// What reads the log: each whole line, and a moment to act on what it has
/// read, whenever it's up to date.
pub trait Reader: Send + Sync {
    fn line(&self, line: &str);
    fn tick(&self, now: i64);
}

fn tick(reader: &dyn Reader) {
    reader.tick(chrono::Utc::now().timestamp());
}

/// Follows the event log on a thread of its own, from the start of the
/// current file into each new one.
pub fn watch(reader: Arc<dyn Reader>, path: PathBuf) {
    std::thread::spawn(move || {
        let mut missing = false;
        loop {
            let file = match File::open(&path) {
                Ok(f) => f,
                Err(e) => {
                    if !missing {
                        logf!("event log: {}: {e}", path.display());
                        missing = true;
                    }
                    tick(&*reader);
                    std::thread::sleep(POLL);
                    continue;
                }
            };
            missing = false;
            follow(&*reader, file, &path);
        }
    });
}

/// Reads one file of the log until it is no longer the one at path.
fn follow(to: &dyn Reader, file: File, path: &Path) {
    let Ok(inode) = file.metadata().map(|m| m.ino()) else {
        return;
    };
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => {
                tick(to);
                std::thread::sleep(POLL);
                let position = reader.stream_position().unwrap_or(0);
                match std::fs::metadata(path) {
                    Ok(m) if m.ino() == inode && m.len() >= position => {}
                    _ => return, // rotated, or cut short: reopen
                }
            }
            Ok(_) if line.ends_with('\n') => {
                to.line(&line);
            }
            // Half a line: nlclient is still writing it.
            Ok(n) => {
                let _ = reader.seek_relative(-(n as i64));
                tick(to);
                std::thread::sleep(POLL);
                let position = reader.stream_position().unwrap_or(0);
                match std::fs::metadata(path) {
                    Ok(m) if m.ino() == inode && m.len() >= position + n as u64 => {}
                    _ => return,
                }
            }
            Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Lines(Mutex<Vec<String>>);

    impl Reader for Lines {
        fn line(&self, line: &str) {
            self.0.lock().unwrap().push(line.trim_end().into());
        }
        fn tick(&self, _now: i64) {}
    }

    #[test]
    fn whole_lines_from_the_start_and_on_into_a_new_file() {
        let dir = std::env::temp_dir().join(format!("nestlocal-eventlog-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("nlevent");
        std::fs::write(&path, "one\ntw").unwrap();
        let lines = Arc::new(Lines::default());
        watch(lines.clone(), path.clone());
        let read = |want: &[&str]| {
            for _ in 0..500 {
                if *lines.0.lock().unwrap() == want {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("read {:?}, not {want:?}", lines.0.lock().unwrap());
        };
        read(&["one"]);
        std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b"o\n").unwrap();
        read(&["one", "two"]);
        // Rotated: a new file takes the name.
        std::fs::rename(&path, dir.join("nlevent.1")).unwrap();
        std::fs::write(&path, "three\n").unwrap();
        read(&["one", "two", "three"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
