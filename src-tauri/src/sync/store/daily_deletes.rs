//! Rolling per-roost protection against a slow external disappearance.
//! The app-private file holds only a limit and timestamps, never note paths.
//! Reserve durably before an inferred tombstone. A crash or failed save can
//! cost one slot, but cannot silently reset the allowance on the next launch.
use std::io::{self, Read, Write};
use std::path::Path;

const FILE: &str = "inferred-deletes-v1.json";
const DAY_MS: u64 = 86_400_000;
const MAX: usize = 500;
const MAX_BYTES: u64 = 16_384;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct DailyDeletes {
    pub(crate) limit: u32,
    attempts: Vec<u64>,
}

impl Default for DailyDeletes {
    fn default() -> Self {
        Self {
            limit: 100,
            attempts: Vec::new(),
        }
    }
}

impl DailyDeletes {
    pub(crate) fn load(dir: &Path) -> io::Result<Self> {
        let file = match std::fs::File::open(dir.join(FILE)) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e),
        };
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(io::Error::other("oversized external deletion history"));
        }
        let value: Self = serde_json::from_slice(&bytes)?;
        if !Self::valid_limit(value.limit) || value.attempts.len() > MAX {
            return Err(io::Error::other("invalid external deletion history"));
        }
        Ok(value)
    }

    pub(crate) fn valid_limit(limit: u32) -> bool {
        matches!(limit, 20 | 100 | 500)
    }

    pub(crate) fn available(&self, now: u64) -> usize {
        let used = self
            .attempts
            .iter()
            .filter(|&&at| now.saturating_sub(at) < DAY_MS)
            .count();
        (self.limit as usize).saturating_sub(used)
    }

    fn save(&mut self, dir: &Path, next: Self) -> io::Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(&serde_json::to_vec(&next)?)?;
        tmp.as_file().sync_all()?;
        tmp.persist(dir.join(FILE)).map_err(|e| e.error)?;
        *self = next;
        // Keep the reservation in memory even if syncing the rename fails.
        // The caller refuses the external deletion on any durability error.
        #[cfg(unix)]
        std::fs::File::open(dir)?.sync_all()?;
        Ok(())
    }

    pub(crate) fn configure(&mut self, dir: &Path, limit: u32) -> io::Result<()> {
        if !Self::valid_limit(limit) {
            return Err(io::Error::other("unsupported daily limit"));
        }
        let mut next = self.clone();
        next.limit = limit;
        self.save(dir, next)
    }

    pub(crate) fn reserve(&mut self, dir: &Path, now: u64) -> io::Result<bool> {
        if self.available(now) == 0 {
            return Ok(false);
        }
        let mut next = self.clone();
        next.attempts.retain(|&at| now.saturating_sub(at) < DAY_MS);
        next.attempts.push(now);
        self.save(dir, next)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_vanish_survives_restart_limit_changes_and_a_backwards_clock() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let mut guard = DailyDeletes::load(dir).unwrap();
        assert_eq!(guard.limit, 100);
        guard.configure(dir, 20).unwrap();
        // One per half-hour passes both the per-minute and ten-minute checks.
        for i in 0..20 {
            assert!(guard.reserve(dir, 100 + i * 1_800_000).unwrap());
        }
        let mut reopened = DailyDeletes::load(dir).unwrap();
        assert!(!reopened.reserve(dir, 0).unwrap());
        assert!(!reopened.reserve(dir, DAY_MS).unwrap());
        assert_eq!(reopened.available(DAY_MS + 100), 1);
        reopened.configure(dir, 100).unwrap();
        assert_eq!(reopened.available(DAY_MS), 80);
        assert!(reopened.configure(dir, 0).is_err());
        assert_eq!(DailyDeletes::load(dir).unwrap().limit, 100);
    }

    #[test]
    fn a_broken_file_never_silently_resets_the_limit() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        std::fs::write(dir.join(FILE), b"{").unwrap();
        assert!(DailyDeletes::load(dir).is_err());
        std::fs::write(dir.join(FILE), vec![0; MAX_BYTES as usize + 1]).unwrap();
        assert!(DailyDeletes::load(dir).is_err());
        let mut guard = DailyDeletes::default();
        assert!(guard.reserve(&dir.join("unavailable"), 1).is_err());
        assert_eq!(guard.available(1), 100);
    }
}
