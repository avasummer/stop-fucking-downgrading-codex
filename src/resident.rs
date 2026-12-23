//! One scheduler owns a profile. A returning UI holds the foreground lock
//! and waits for the resident to finish its in-flight work and release ownership.
use anyhow::{Context, Result, bail};
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read, Write},
    os::unix::{fs::OpenOptionsExt, process::CommandExt},
    path::Path,
    process::{Command, Stdio},
    thread,
    time::Duration,
};

pub(crate) struct Owner {
    foreground: File,
    _scheduler: File,
}

fn open(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(path)
}

fn acquired(file: &File) -> io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

impl Owner {
    pub fn claim(dir: &Path, resident: bool) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let foreground = open(&dir.join("foreground.lock"))?;
        let scheduler = open(&dir.join("scheduler.lock"))?;
        if !resident && !acquired(&foreground)? {
            // The resident takes this lock very briefly to poll for a UI.
            thread::sleep(Duration::from_millis(30));
            if !acquired(&foreground)? {
                bail!(
                    "SFDC is already open for this profile. Use the existing window to avoid duplicate monitoring."
                );
            }
        }
        if !acquired(&scheduler)? {
            if resident {
                bail!("Another scheduler already owns this profile");
            }
            eprintln!("Waiting for the resident monitor to finish active operations…");
            scheduler.lock()?;
        }
        Ok(Self {
            foreground,
            _scheduler: scheduler,
        })
    }

    pub fn foreground_requested(&self) -> io::Result<bool> {
        if acquired(&self.foreground)? {
            self.foreground.unlock()?;
            Ok(false)
        } else {
            Ok(true)
        }
    }
}

pub(crate) fn ready() -> io::Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(b"R")?;
    out.flush()
}

pub(crate) fn launch(socket: &Path, limit: usize) -> Result<()> {
    let mut child = Command::new(std::env::current_exe()?)
        .arg("--resident-worker")
        .arg("--socket")
        .arg(std::path::absolute(socket)?)
        .arg("--session-limit")
        .arg(limit.to_string())
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("start resident monitor")?;
    let mut ack = [0u8; 1];
    let mut output = child
        .stdout
        .take()
        .context("missing resident status pipe")?;
    if output.read_exact(&mut ack).is_err() || ack != *b"R" {
        let _ = child.wait();
        bail!("resident monitor failed to start");
    }
    eprintln!(
        "SFDC is monitoring in the background (PID {}). Reopen SFDC to return.",
        child.id()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resident_releases_the_scheduler_to_a_single_returning_ui() {
        let dir = std::env::temp_dir().join(format!("sfdc-owner-{}", std::process::id()));
        let resident = Owner::claim(&dir, true).unwrap();
        assert!(Owner::claim(&dir, true).is_err());
        assert!(!resident.foreground_requested().unwrap());
        let path = dir.clone();
        let incoming = thread::spawn(move || Owner::claim(&path, false).unwrap());
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !resident.foreground_requested().unwrap() {
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!incoming.is_finished());
        drop(resident);
        let foreground = incoming.join().unwrap();
        assert!(Owner::claim(&dir, false).is_err());
        drop(foreground);
        assert!(Owner::claim(&dir, false).is_ok());
        fs::remove_dir_all(dir).unwrap();
    }
}
