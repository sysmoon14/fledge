//! Replacing a file so that a power cut leaves the old one or the new one,
//! never a short or empty one: the unit loses power whenever it is pulled
//! off its base. And reading one back, an unreadable one told from none.

use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Replaces the file at `path` with `bytes`, made with `mode`: written to a
/// sibling and synced, renamed over it, then the directory synced.
pub fn replace(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let mut partial = path.as_os_str().to_owned();
    partial.push(".partial");
    let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(mode).open(&partial)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&partial, path)?;
    let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::File::open(dir)?.sync_all()
}

/// The JSON kept at `path`, or None with no file there. A file that can't be
/// read, or isn't the JSON it should be, is an error naming it.
pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    serde_json::from_slice(&bytes).map(Some).map_err(|e| format!("{}: {e} ({} bytes)", path.display(), bytes.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_half_written_file_is_an_error_and_no_file_is_none() {
        let dir = std::env::temp_dir().join(format!("nestlocal-durable-json-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("kept");
        assert_eq!(read_json::<serde_json::Value>(&path), Ok(None));
        std::fs::write(&path, "{\"on\": true}").unwrap();
        assert_eq!(read_json(&path), Ok(Some(serde_json::json!({"on": true}))));
        for broken in ["", "{\"on\": tr"] {
            std::fs::write(&path, broken).unwrap();
            let e = read_json::<serde_json::Value>(&path).unwrap_err();
            assert!(e.contains("kept: ") && e.contains(&format!("({} bytes)", broken.len())), "{e}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_is_replaced_whole_with_its_mode_and_nothing_left_beside_it() {
        let dir = std::env::temp_dir().join(format!("nestlocal-durable-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.config");
        std::fs::write(&path, "old, and longer than the new").unwrap();
        replace(&path, b"new", 0o600).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let names: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["settings.config"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
