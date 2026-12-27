//! Small helpers shared by several modules.
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use unicode_normalization::UnicodeNormalization;

/// Zone name -> room key ("Dining Room 2" -> "dining-room-2", "Büro" -> "buero"). Ports and AirPlay IDs hang on it.
pub fn slugify(name: &str) -> String {
    let mut spelled = String::new();
    for c in name.chars() {
        match c {
            'ä' | 'Ä' => spelled.push_str("ae"),
            'ö' | 'Ö' => spelled.push_str("oe"),
            'ü' | 'Ü' => spelled.push_str("ue"),
            'ß' => spelled.push_str("ss"),
            _ => spelled.push(c),
        }
    }
    let ascii: String = spelled.nfkd().filter(char::is_ascii).map(|c| c.to_ascii_lowercase()).collect();
    let words: Vec<&str> = ascii.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()).collect();
    if words.is_empty() { "room".into() } else { words.join("-") }
}

/// Readers see the old or the new content, never a part.
pub fn atomic_write(path: &Path, data: &str) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".{}.tmp", path.file_name().unwrap_or_default().to_string_lossy()));
    fs::write(&tmp, data)?;
    fs::rename(&tmp, path)
}

pub fn atomic_write_json(path: &Path, value: &serde_json::Value) -> io::Result<()> {
    atomic_write(path, &format!("{value:#}\n"))
}

/// After a failed read: a timeout has waited already, anything else must not become a busy loop.
pub fn pause_after(e: &io::Error) {
    if !matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Inode and time of the last change: differs whenever a file was replaced or touched.
pub type FileSig = Option<(u64, i64, i64)>;

pub fn file_sig(path: &Path) -> FileSig {
    fs::metadata(path).ok().map(|m| (m.ino(), m.mtime(), m.mtime_nsec()))
}

/// An empty directory for one test, removed at its end.
#[cfg(test)]
pub struct TempDir(pub std::path::PathBuf);

#[cfg(test)]
impl TempDir {
    pub fn new() -> Self {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let name = format!("oldonos-test-{}-{}", std::process::id(), COUNT.fetch_add(1, Ordering::Relaxed));
        let dir = std::env::temp_dir().join(name);
        fs::create_dir(&dir).unwrap();
        TempDir(dir)
    }
}

#[cfg(test)]
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cases are in tests/slugs.json. A different key would give a room a new AirPlay ID.
    #[test]
    fn same_room_keys_as_the_python_version() {
        let known: serde_json::Value = serde_json::from_str(include_str!("../tests/slugs.json")).unwrap();
        for (name, slug) in known.as_object().unwrap() {
            assert_eq!(slugify(name), slug.as_str().unwrap(), "{name:?}");
        }
    }

    #[test]
    fn write_replaces_the_file() {
        let dir = TempDir::new();
        let path = dir.0.join("state/x.json");
        assert_eq!(file_sig(&path), None);
        atomic_write(&path, "1").unwrap();
        let before = file_sig(&path);
        atomic_write_json(&path, &serde_json::json!({"ü": 1})).unwrap();
        assert_ne!(file_sig(&path), before);
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\n  \"ü\": 1\n}\n");
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }
}
