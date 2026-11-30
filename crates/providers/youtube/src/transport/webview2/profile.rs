//! The WebView2 user data folder. Parabolica always passes its own folder, so the WebView never
//! shares the user's Edge profile or another app's cookies.

use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileDir {
    path: PathBuf,
    disposable: bool,
}

impl ProfileDir {
    /// A profile that outlives the host, such as the signed-in YouTube Music profile. The host
    /// never deletes it.
    pub fn persistent(path: PathBuf) -> Self {
        Self {
            path,
            disposable: false,
        }
    }

    /// A new, empty profile under the system temp folder. The host deletes it after the
    /// browser process has exited.
    pub fn disposable() -> io::Result<Self> {
        let path =
            std::env::temp_dir().join(format!("parabolica-webview2-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&path)?;
        Ok(Self {
            path,
            disposable: true,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_disposable(&self) -> bool {
        self.disposable
    }

    /// Deletes the profile folder. Call only after the browser process has exited; files can
    /// stay locked briefly after that, so it retries until `timeout`.
    pub(super) fn delete(&self, timeout: Duration) -> io::Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            match std::fs::remove_dir_all(&self.path) {
                Ok(()) => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) if Instant::now() >= deadline => return Err(error),
                Err(_) => thread::sleep(Duration::from_millis(100)),
            }
        }
    }
}
