//! Poll an existing bootstrap workspace without holding up its writer.
use apkg_build::stages::{Manifest, Status};
use serde::Serialize;
use std::fs::{File, TryLockError};
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

#[derive(PartialEq, Serialize)]
struct Snapshot {
    writer_active: bool,
    #[serde(flatten)]
    status: Status,
}

impl Snapshot {
    fn print(&self, json: bool) -> io::Result<()> {
        let mut out = io::BufWriter::new(io::stdout().lock());
        if json {
            serde_json::to_writer(&mut out, self)?;
        } else {
            let s = &self.status;
            let state = if self.writer_active {
                "running"
            } else {
                "stopped"
            };
            write!(
                out,
                "{} {state}  {}/{} package jobs, {} archives",
                apkg_build::__private::timestamp(),
                s.completed_jobs,
                s.total_jobs,
                s.archives
            )?;
            if let Some(checks) = &s.guest_checks_passed {
                write!(out, "  guest checks passed {checks:?}")?;
            }
            if let Some(job) = &s.next {
                write!(
                    out,
                    "  first unfinished stage{} {} {}",
                    job.stage, job.package, job.version
                )?;
            }
        }
        writeln!(out)?;
        out.flush()
    }
}

fn writer_active(root: &Path) -> io::Result<bool> {
    match File::open(root)?.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

pub(super) fn follow(
    manifest: &Manifest,
    root: &Path,
    interval: u64,
    json: bool,
) -> Result<(), String> {
    let mut previous = None;
    loop {
        // Probe before reading so a writer's final save is visible on exit.
        // Release the probe before reading, printing or waiting.
        let writer_active =
            writer_active(root).map_err(|e| format!("checking {}: {e}", root.display()))?;
        let snapshot = Snapshot {
            writer_active,
            status: manifest.status(root)?,
        };
        if previous.as_ref() != Some(&snapshot) {
            match snapshot.print(json) {
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => break,
                Err(e) => return Err(format!("stdout: {e}")),
                Ok(()) => previous = Some(snapshot),
            }
        }
        if !writer_active {
            break;
        }
        std::thread::sleep(Duration::from_secs(interval));
    }
    Ok(())
}
