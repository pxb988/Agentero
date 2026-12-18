//! `papers/<id>/.zotero-pdfs.json` — which Zotero attachment produced which
//! local PDF, and which ones the user deleted here.
//!
//! It lives inside the paper folder (not in catalog SQLite or `metadata.json`)
//! so it moves with the paper, survives a catalog rebuild, and needs no shared
//! schema change. A dot file in the paper root is not shown in the sidebar
//! (`isPaperChildDocName` only lists document extensions) but does take part in
//! cloud sync, so a deletion made on one device is not undone by another one
//! re-importing the same attachment.

use crate::core::error::AppError;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

pub(crate) const LEDGER_FILE: &str = ".zotero-pdfs.json";

/// Paper-relative path of the main PDF. Stored symbolically so renaming the
/// paper folder (which renames `<id>.pdf`) does not invalidate the entry.
pub(crate) const MAIN_PDF_KEY: &str = "main";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum EntryState {
    /// The file is in the vault (possibly renamed; `path` is kept current).
    Present,
    /// The user removed it here. Never re-imported, and any attachment with
    /// the same `sha256` stays suppressed for this paper.
    Tombstone,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LedgerEntry {
    /// Zotero parent item key, so one paper can record several merged items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_key: Option<String>,
    /// Zotero attachment key (stable across database rebuilds).
    pub attachment_key: String,
    /// `"main"` or a paper-relative path such as `attachments/x.pdf`. Kept on
    /// a tombstone as the last known location, so no later file may take it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Hash-confirmed renames. Marks may still refer to an earlier name when
    /// annotation import was off, or the previous run stopped after the ledger.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub previous_paths: Vec<String>,
    pub size: u64,
    pub sha256: String,
    pub state: EntryState,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Ledger {
    pub version: u32,
    pub attachments: Vec<LedgerEntry>,
}

impl Ledger {
    pub fn new() -> Self {
        Self {
            version: 1,
            attachments: Vec::new(),
        }
    }

    /// `Ok(None)` when the paper has no ledger yet (never imported by a build
    /// that writes one). `Err` when the file exists but cannot be parsed —
    /// callers must stop and report instead of treating it as empty, which
    /// would resurrect every attachment the user deleted.
    pub fn load(paper_dir: &Path) -> Result<Option<Self>, AppError> {
        let path = paper_dir.join(LEDGER_FILE);
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let ledger = serde_json::from_str::<Self>(&raw)
            .map_err(|err| AppError::message(format!("{LEDGER_FILE} is unreadable: {err}")))?;
        if ledger.version != 1 || ledger.attachments.iter().any(|a| a.path.is_none()) {
            return Err(AppError::message(format!("{LEDGER_FILE} has an invalid format")));
        }
        Ok(Some(ledger))
    }

    pub fn save(&self, paper_dir: &Path) -> Result<(), AppError> {
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        agentero_core::fs::atomic_write(&paper_dir.join(LEDGER_FILE), &bytes)?;
        Ok(())
    }

    pub fn entry(&self, attachment_key: &str) -> Option<&LedgerEntry> {
        self.attachments
            .iter()
            .find(|e| e.attachment_key == attachment_key)
    }

    /// Record an imported attachment, replacing any earlier row for its key.
    pub fn upsert(&mut self, entry: LedgerEntry) {
        match self
            .attachments
            .iter_mut()
            .find(|e| e.attachment_key == entry.attachment_key)
        {
            Some(slot) => *slot = entry,
            None => self.attachments.push(entry),
        }
    }

    /// Whether this exact content was deleted here under any attachment key.
    /// Keeps a re-added Zotero attachment (new key, same file) from coming back.
    pub fn content_tombstoned(&self, sha256: &str) -> bool {
        self.attachments
            .iter()
            .any(|e| e.state == EntryState::Tombstone && e.sha256 == sha256)
    }

    /// Paper-relative paths a live or tombstoned entry still claims. A new file
    /// must not take one of these, or marks scoped to that path would reattach
    /// to unrelated content.
    pub fn claimed_paths(&self) -> Vec<String> {
        self.attachments
            .iter()
            .flat_map(|e| e.path.iter().chain(&e.previous_paths).cloned())
            .collect()
    }

    /// Whether an imported main PDF is still in place.
    pub fn has_main(&self) -> bool {
        self.attachments
            .iter()
            .any(|e| e.state == EntryState::Present && e.was_main())
    }

    /// True when the main PDF was imported and then deleted here.
    pub fn main_tombstoned(&self) -> bool {
        self.attachments
            .iter()
            .any(|e| e.state == EntryState::Tombstone && e.was_main())
    }

    /// Whether another attachment already owns this local file.
    pub fn path_claimed_by_other(&self, path: &str, attachment_key: &str) -> bool {
        self.attachments.iter().any(|e| {
            e.state == EntryState::Present
                && e.attachment_key != attachment_key
                && e.path.as_deref() == Some(path)
        })
    }
}

impl LedgerEntry {
    fn was_main(&self) -> bool {
        self.path.as_deref() == Some(MAIN_PDF_KEY)
            || self.previous_paths.iter().any(|p| p == MAIN_PDF_KEY)
    }

    pub fn present(
        parent_key: Option<String>,
        attachment_key: String,
        path: String,
        size: u64,
        sha256: String,
    ) -> Self {
        Self {
            parent_key,
            attachment_key,
            path: Some(path),
            previous_paths: Vec::new(),
            size,
            sha256,
            state: EntryState::Present,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "motif-ledger-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_ledger_is_none_and_corrupt_ledger_is_an_error() {
        let dir = temp_dir("load");
        assert!(Ledger::load(&dir).unwrap().is_none());
        fs::write(dir.join(LEDGER_FILE), b"{ not json").unwrap();
        assert!(
            Ledger::load(&dir).is_err(),
            "a corrupt ledger must not read as empty"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn round_trips_entries_and_tombstones() {
        let dir = temp_dir("roundtrip");
        let mut ledger = Ledger::new();
        ledger.upsert(LedgerEntry::present(
            Some("ABCD1234".into()),
            "EFGH5678".into(),
            MAIN_PDF_KEY.into(),
            10,
            "aa".into(),
        ));
        ledger.upsert(LedgerEntry::present(
            Some("ABCD1234".into()),
            "IJKL9012".into(),
            "attachments/x.pdf".into(),
            20,
            "bb".into(),
        ));
        ledger.save(&dir).unwrap();

        let loaded = Ledger::load(&dir).unwrap().unwrap();
        assert_eq!(loaded.version, 1);
        assert!(loaded.has_main());
        assert_eq!(
            loaded.entry("IJKL9012").unwrap().path.as_deref(),
            Some("attachments/x.pdf")
        );
        assert_eq!(
            loaded.claimed_paths(),
            vec![MAIN_PDF_KEY.to_string(), "attachments/x.pdf".to_string()]
        );
        assert!(!loaded.content_tombstoned("bb"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tombstoned_content_stays_suppressed_under_a_new_key() {
        let mut ledger = Ledger::new();
        let mut entry = LedgerEntry::present(
            None,
            "IJKL9012".into(),
            "attachments/x.pdf".into(),
            20,
            "bb".into(),
        );
        entry.state = EntryState::Tombstone;
        ledger.upsert(entry);
        assert!(ledger.content_tombstoned("bb"));
        assert!(
            ledger.entry("NEWKEY00").is_none(),
            "a re-added attachment has a different key, so only the hash can stop it"
        );
    }
}
