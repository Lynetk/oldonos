//! The FIFOs shairport-sync writes to: PCM audio and metadata.
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

/// Reads a FIFO all the time, so that shairport-sync never blocks on it.
pub struct PipeReader {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

fn open(path: &Path) -> io::Result<File> {
    if fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_fifo()) {
        fs::remove_file(path)?;
    }
    let name = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: name is a valid C string.
    if unsafe { libc::mkfifo(name.as_ptr(), 0o666) } != 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::AlreadyExists {
            return Err(e);
        }
    }
    // for writing, too: no end of file when shairport-sync closes its end
    fs::OpenOptions::new().read(true).write(true).custom_flags(libc::O_NONBLOCK).open(path)
}

/// Up to 0.5 s
fn wait_for_data(file: &File) -> bool {
    let mut poll = libc::pollfd { fd: file.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: one valid pollfd.
    unsafe { libc::poll(&mut poll, 1, 500) > 0 }
}

impl PipeReader {
    /// `audio`: goes before other threads.
    pub fn start(path: &Path, audio: bool, mut on_data: impl FnMut(&[u8]) + Send + 'static) -> io::Result<Self> {
        let (mut file, path) = (open(path)?, path.to_path_buf());
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = thread::Builder::new().name("pipe".into()).spawn(move || {
            if audio {
                crate::audio::realtime::prioritize_audio_thread();
            }
            let mut buf = vec![0; 65536];
            while !stopped.load(Relaxed) {
                if !wait_for_data(&file) {
                    continue;
                }
                match file.read(&mut buf) {
                    // one bad item must not stop the reader
                    Ok(n) if catch_unwind(AssertUnwindSafe(|| on_data(&buf[..n]))).is_err() => {
                        log!("{}: panic while reading, see above", path.display());
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => {
                        log!("{}: {e}", path.display());
                        thread::sleep(std::time::Duration::from_millis(500));
                    }
                }
            }
        })?;
        Ok(PipeReader { stop, thread })
    }

    /// It ends within 0.5 s.
    pub fn stop(&self) {
        self.stop.store(true, Relaxed);
    }

    pub fn is_finished(&self) -> bool {
        self.thread.is_finished()
    }
}

impl Drop for PipeReader {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::TempDir;
    use std::io::Write;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn data_arrives_also_after_a_bad_item() {
        let dir = TempDir::new();
        let path = dir.0.join("x.pipe");
        fs::write(&path, "a plain file by accident").unwrap();
        let (tx, rx) = mpsc::channel();
        let reader = PipeReader::start(&path, false, move |data| {
            tx.send(data.to_vec()).unwrap();
            assert_ne!(data, b"bad");
        })
        .unwrap();
        for data in [b"bad", b"one", b"two"] {
            File::options().write(true).open(&path).unwrap().write_all(data).unwrap(); // opened and closed every time
            assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), data);
        }
        reader.stop();
        let begin = std::time::Instant::now();
        while !reader.is_finished() {
            assert!(begin.elapsed().as_secs() < 3, "takes too long");
            thread::sleep(Duration::from_millis(5));
        }
    }
}
