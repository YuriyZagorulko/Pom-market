//! Decision audit of one replay, kept on disk instead of in the heap.
//!
//! A replay emits several decision records per market per step. Held in memory until the
//! result is written, an hour of thirty busy markets is gigabytes. The spool appends each
//! step's envelope to a temporary file as one JSON line and hands them back one at a time,
//! so the job's memory does not grow with the length of the window. The file is bounded by
//! the replay's temporary-disk limit and removed when the spool is dropped, whatever the
//! outcome of the job.

use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;

use super::execute::StepAuditEnvelope;

pub struct AuditSpool {
    path: PathBuf,
    writer: Option<BufWriter<File>>,
    limit_bytes: u64,
    bytes: u64,
    steps: u64,
    decisions: u64,
}

impl AuditSpool {
    pub fn create(limit_bytes: u64) -> Result<Self, String> {
        let path =
            std::env::temp_dir().join(format!("replay-audit-{}.jsonl", uuid::Uuid::new_v4()));
        let file = File::create(&path)
            .map_err(|err| format!("replay audit spool {}: {err}", path.display()))?;
        Ok(Self {
            path,
            writer: Some(BufWriter::new(file)),
            limit_bytes,
            bytes: 0,
            steps: 0,
            decisions: 0,
        })
    }

    pub fn push(&mut self, envelope: &StepAuditEnvelope) -> Result<(), String> {
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| "replay audit spool is already closed".to_string())?;
        let line = serde_json::to_vec(envelope).map_err(|err| err.to_string())?;
        let bytes = self.bytes.saturating_add(line.len() as u64 + 1);
        if bytes > self.limit_bytes {
            return Err(format!(
                "replay audit spool needs {bytes} bytes; temporary disk limit is {}",
                self.limit_bytes
            ));
        }
        writer
            .write_all(&line)
            .and_then(|()| writer.write_all(b"\n"))
            .map_err(|err| format!("replay audit spool write: {err}"))?;
        self.bytes = bytes;
        self.steps += 1;
        self.decisions += envelope.decisions.len() as u64;
        Ok(())
    }

    /// Flush and close the file for writing. Reading is possible only after this.
    pub fn finish(&mut self) -> Result<(), String> {
        if let Some(mut writer) = self.writer.take() {
            writer
                .flush()
                .map_err(|err| format!("replay audit spool flush: {err}"))?;
        }
        Ok(())
    }

    /// Steps that produced an envelope.
    pub fn steps(&self) -> u64 {
        self.steps
    }

    pub fn decisions(&self) -> u64 {
        self.decisions
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// The envelopes in step order, one in memory at a time.
    pub fn read(&self) -> Result<impl Iterator<Item = Result<StepAuditEnvelope, String>>, String> {
        if self.writer.is_some() {
            return Err("replay audit spool is still being written".into());
        }
        let file = File::open(&self.path)
            .map_err(|err| format!("replay audit spool {}: {err}", self.path.display()))?;
        Ok(BufReader::new(file).lines().map(|line| {
            let line = line.map_err(|err| format!("replay audit spool read: {err}"))?;
            serde_json::from_str(&line).map_err(|err| format!("replay audit spool row: {err}"))
        }))
    }
}

impl Drop for AuditSpool {
    fn drop(&mut self) {
        self.writer = None;
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn envelope(step: i64) -> StepAuditEnvelope {
        StepAuditEnvelope {
            step_index: step,
            historical_ts: 1_700_000_000 + step,
            triggers: Vec::new(),
            decisions: Vec::new(),
        }
    }

    #[test]
    fn envelopes_come_back_in_order_and_the_file_is_removed() {
        let mut spool = AuditSpool::create(1 << 20).unwrap();
        for step in 0..50 {
            spool.push(&envelope(step)).unwrap();
        }
        assert!(spool.read().is_err(), "not readable while open for writing");
        spool.finish().unwrap();
        let back: Vec<StepAuditEnvelope> = spool.read().unwrap().map(Result::unwrap).collect();
        assert_eq!(back.len(), 50);
        assert_eq!(spool.steps(), 50);
        assert!(back
            .iter()
            .enumerate()
            .all(|(i, row)| row.step_index == i as i64));
        let path = spool.path.clone();
        assert!(path.is_file());
        drop(spool);
        assert!(!path.exists());
    }

    #[test]
    fn the_disk_limit_stops_the_spool() {
        let mut spool = AuditSpool::create(200).unwrap();
        let mut refused = None;
        for step in 0..50 {
            if let Err(err) = spool.push(&envelope(step)) {
                refused = Some(err);
                break;
            }
        }
        assert!(refused.unwrap().contains("temporary disk limit"));
        assert!(spool.bytes() <= 200);
    }
}
