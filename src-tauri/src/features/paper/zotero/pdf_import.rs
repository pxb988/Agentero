//! Import a Zotero item's PDF attachments into one paper folder: one main PDF
//! plus `attachments/*.pdf`, recorded in [`Ledger`] so a re-run adds only what
//! is missing and never resurrects a file the user deleted here.
//!
//! Migration and sync both call [`sync_paper_pdfs`], so they agree on the main
//! PDF, on supplement naming, and on which local PDF each Zotero annotation
//! belongs to.

use super::db::{pdf_dest_name, ZoteroPdfMark};
use super::pdf_ledger::{EntryState, Ledger, LedgerEntry, MAIN_PDF_KEY};
use super::pdf_marks::persist_routed_highlights;
use super::pdfs::{choose_main, ZoteroPdfAttachment};
use crate::core::error::AppError;
use agentero_core::features::paper::capabilities::probe_paper_caps;
use agentero_core::features::sync::snapshot::{hash_file, SyncScope};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Why one attachment contributed no new file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub enum ZoteroPdfSkipReason {
    /// The file Zotero points at is gone (moved library, stale `D:\` path).
    Missing,
    /// Zotero's linked-attachment base directory is not readable from here.
    UnsupportedPath,
    /// Byte-identical to a PDF this paper already has; both keys route to it.
    Duplicate,
    /// Deleted in Agentero (by key, or by content under a new key).
    LocallyRemoved,
    /// Copying is off for this run, so nothing was written.
    CopyDisabled,
    /// The vault file changed since import; Zotero never overwrites it.
    LocallyChanged,
    /// Zotero's copy changed since import; the vault copy stays as it is.
    SourceChanged,
    CopyFailed,
    /// The paper was linked by title alone, so its PDFs are left alone.
    TitleMatchOnly,
    /// No local PDF for this attachment, so its marks stay unimported rather
    /// than landing on a sibling PDF.
    PdfUnavailable,
    /// The stored mark differs from what the import produced: a local edit.
    AnnotationEdited,
    /// Whether the stored mark was edited here cannot be established.
    AnnotationUnverified,
}

/// One attachment that produced no new file, named well enough to find it in
/// Zotero again.
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ZoteroPdfSkip {
    pub item_id: i64,
    pub attachment_key: String,
    pub file_name: String,
    pub reason: ZoteroPdfSkipReason,
}

/// A paper whose existing main PDF is not the one the rules would pick.
/// Reported only — swapping it would have to rewrite every mark's scope.
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ZoteroMainWarning {
    pub paper_path: String,
    pub title: String,
    /// File name of the current main PDF.
    pub current_file: String,
    /// File name of the attachment the rules would choose.
    pub suggested_file: String,
}

/// Where one Zotero attachment's annotations belong.
#[derive(Debug, Clone)]
pub(crate) struct MarkRoute {
    /// The PDF whose page geometry the rects were measured against.
    pub pdf: PathBuf,
    /// `"main"` or the paper-relative path, matching the viewer's scope key.
    pub source_pdf_key: String,
    pub previous_paths: Vec<String>,
}

/// Load once per pass. An absent file in a category disabled on this device
/// is not evidence that the user deleted it.
pub(crate) fn vault_scope(vault: &Path) -> SyncScope {
    agentero_core::features::sync::config::get(&vault.to_string_lossy())
        .map(|config| config.primary.scope)
        .unwrap_or_default()
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct PdfImportOptions {
    pub copy: bool,
    pub scope: SyncScope,
}

#[derive(Debug, Default)]
pub(crate) struct PdfImportOutcome {
    pub main_added: bool,
    pub annotations_added: usize,
    pub annotations_moved: usize,
    pub attachments_added: usize,
    pub routes: HashMap<String, MarkRoute>,
    pub skips: Vec<ZoteroPdfSkip>,
    pub main_warning: Option<(String, String)>,
}

/// The same trust gate and annotation routing apply to migration and pull.
/// A title match may still receive marks for a byte-identical local PDF, but
/// never creates files, claims an attachment or upgrades the paper linkage.
pub(crate) fn import_item_pdfs(
    paper_dir: &Path,
    parent_key: Option<&str>,
    attachments: &[ZoteroPdfAttachment],
    marks: &[ZoteroPdfMark],
    trusted: bool,
    mut opts: PdfImportOptions,
) -> Result<PdfImportOutcome, AppError> {
    opts.copy &= trusted;
    let mut out = if opts.copy || !marks.is_empty() {
        sync_paper_pdfs(paper_dir, parent_key, attachments, opts)?
    } else {
        PdfImportOutcome::default()
    };
    if !trusted {
        out.main_warning = None;
        out.skips = attachments
            .iter()
            .map(|att| skip(att, ZoteroPdfSkipReason::TitleMatchOnly))
            .collect();
    }
    if !marks.is_empty() {
        let main = probe_paper_caps(paper_dir).pdf_path;
        let report = persist_routed_highlights(paper_dir, &out.routes, marks, main.as_deref())?;
        out.annotations_added = report.added;
        out.annotations_moved = report.moved;
        out.skips.extend(report.skips);
    }
    Ok(out)
}

/// Local content identity is independent of the file's current name.
#[derive(Default)]
struct LocalPdfs {
    by_hash: HashMap<String, Vec<String>>,
    paths: HashMap<String, PathBuf>,
}

impl LocalPdfs {
    fn read(paper_dir: &Path) -> Result<Self, AppError> {
        let mut local = Self::default();
        // Do not treat an unreadable folder as an empty one.
        fs::read_dir(paper_dir)?;
        if let Some(main) = probe_paper_caps(paper_dir).pdf_path {
            local.add(MAIN_PDF_KEY.to_string(), main)?;
        }
        let dir = paper_dir.join("attachments");
        if dir.is_symlink() {
            return Err(AppError::message("Zotero attachments directory is a symbolic link"));
        }
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(local),
            Err(err) => return Err(err.into()),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
                && fs::metadata(&path)?.is_file()
            {
                local.add(format!("attachments/{}", entry.file_name().to_string_lossy()), path)?;
            }
        }
        Ok(local)
    }

    fn add(&mut self, key: String, path: PathBuf) -> Result<(), AppError> {
        let sha = hash_file(&path)?;
        self.by_hash.entry(sha).or_default().push(key.clone());
        self.paths.insert(key, path);
        Ok(())
    }

    /// Keep an existing route when several local files have the same bytes.
    /// A different file at the old name is not proof that the route survived.
    fn matching_key(&self, sha: &str, preferred: Option<&str>) -> Option<&String> {
        let keys = self.by_hash.get(sha)?;
        preferred
            .and_then(|path| keys.iter().find(|key| *key == path))
            .or_else(|| keys.first())
    }

    /// Reconcile all keys before processing any new key, even when Zotero
    /// removed the old attachment. Otherwise its new key could resurrect it.
    fn reconcile(&self, ledger: &mut Ledger, scope: SyncScope) {
        for entry in &mut ledger.attachments {
            if entry.state != EntryState::Present {
                continue;
            }
            let Some(path) = entry.path.as_deref() else { continue };
            let included = if path == MAIN_PDF_KEY { scope.pdf } else { scope.attachments };
            if let Some(current) = self.matching_key(&entry.sha256, Some(path)) {
                if current == path {
                    continue;
                }
                if !entry.previous_paths.iter().any(|p| p == path) {
                    entry.previous_paths.push(path.to_owned());
                }
                entry.path = Some(current.clone());
            } else if included && !self.paths.contains_key(path) {
                entry.state = EntryState::Tombstone;
            }
        }
    }
}

/// Add files without overwriting. Publish the ledger after the PDFs and before
/// annotations, so a retry can adopt even an interrupted copy by its hash.
pub(crate) fn sync_paper_pdfs(
    paper_dir: &Path,
    parent_key: Option<&str>,
    attachments: &[ZoteroPdfAttachment],
    opts: PdfImportOptions,
) -> Result<PdfImportOutcome, AppError> {
    let mut out = PdfImportOutcome::default();
    if attachments.is_empty() {
        return Ok(out);
    }
    let original = Ledger::load(paper_dir)?.unwrap_or_else(Ledger::new);
    let mut ledger = original.clone();
    let mut local = LocalPdfs::read(paper_dir)?;
    local.reconcile(&mut ledger, opts.scope);
    let main_index = choose_main(attachments);
    // Process the winner first: an earlier byte-identical supplement must not
    // cause the chosen main PDF to be adopted under attachments/ instead.
    let order = main_index
        .into_iter()
        .chain((0..attachments.len()).filter(|i| Some(*i) != main_index));
    let reserved = if opts.copy && (attachments.len() > 1 || !local.paths.is_empty() || ledger.main_tombstoned()) {
        super::pdf_marks::reserved_pdf_paths(paper_dir)?
    } else {
        HashSet::new()
    };
    for index in order {
        let att = &attachments[index];
        let entry = ledger.entry(&att.key);
        if entry.is_some_and(|e| e.state == EntryState::Tombstone) {
            out.skips.push(skip(att, ZoteroPdfSkipReason::LocallyRemoved));
            continue;
        }
        let Some(source) = att.path.as_ref() else {
            let reason = if att.unsupported_path {
                ZoteroPdfSkipReason::UnsupportedPath
            } else {
                ZoteroPdfSkipReason::Missing
            };
            out.skips.push(skip(att, reason));
            continue;
        };
        let Ok(sha) = hash_file(source) else {
            out.skips.push(skip(att, ZoteroPdfSkipReason::CopyFailed));
            continue;
        };
        let key = if let Some(entry) = entry {
            if entry.sha256 != sha {
                out.skips.push(skip(att, ZoteroPdfSkipReason::SourceChanged));
                continue;
            }
            let Some(key) = local.matching_key(&sha, entry.path.as_deref()) else {
                let reason = if entry.path.as_ref().is_some_and(|p| local.paths.contains_key(p)) {
                    ZoteroPdfSkipReason::LocallyChanged
                } else {
                    ZoteroPdfSkipReason::PdfUnavailable
                };
                out.skips.push(skip(att, reason));
                continue;
            };
            key.clone()
        } else if ledger.content_tombstoned(&sha) {
            out.skips.push(skip(att, ZoteroPdfSkipReason::LocallyRemoved));
            continue;
        } else if let Some(key) = local.matching_key(&sha, None) {
            if ledger.path_claimed_by_other(key, &att.key) {
                out.skips.push(skip(att, ZoteroPdfSkipReason::Duplicate));
            }
            key.clone()
        } else if !opts.copy {
            out.skips.push(skip(att, ZoteroPdfSkipReason::CopyDisabled));
            continue;
        } else {
            let as_main = Some(index) == main_index
                && !local.paths.contains_key(MAIN_PDF_KEY)
                && !original.has_main()
                && !ledger.main_tombstoned();
            let dest = if as_main {
                main_pdf_path(paper_dir)
            } else {
                let dir = paper_dir.join("attachments");
                fs::create_dir_all(&dir)?;
                free_attachment_path(&dir, &att.file_name, &ledger, &reserved)
            };
            if let Err(err) = copy_new_pdf(source, &dest, &sha) {
                log::warn!("zotero pdf import: {}: {err}", dest.display());
                out.skips.push(skip(att, ZoteroPdfSkipReason::CopyFailed));
                continue;
            }
            let key = if as_main {
                out.main_added = true;
                MAIN_PDF_KEY.to_string()
            } else {
                out.attachments_added += 1;
                format!("attachments/{}", dest.file_name().unwrap().to_string_lossy())
            };
            local.by_hash.insert(sha.clone(), vec![key.clone()]);
            local.paths.insert(key.clone(), dest);
            key
        };
        let pdf = local.paths[&key].clone();
        if opts.copy && entry.is_none() {
            ledger.upsert(LedgerEntry::present(
                parent_key.map(str::to_owned),
                att.key.clone(),
                key.clone(),
                fs::metadata(&pdf)?.len(),
                sha,
            ));
        }
        let previous_paths = ledger.entry(&att.key)
            .map(|entry| entry.previous_paths.clone())
            .unwrap_or_default();
        out.routes.insert(att.key.clone(), MarkRoute {
            pdf,
            source_pdf_key: key,
            previous_paths,
        });
    }

    // Compare resolved content, not attachment keys. This also recognizes a
    // pre-ledger main on the first rerun, without flagging identical copies.
    if let (Some(main), Some(idx)) = (local.paths.get(MAIN_PDF_KEY), main_index) {
        let suggested = out.routes.get(&attachments[idx].key).filter(|route| {
            route.source_pdf_key != MAIN_PDF_KEY
                && out.routes.values().any(|r| r.source_pdf_key == MAIN_PDF_KEY)
        });
        if let Some(suggested) = suggested {
            out.main_warning = Some((
                main.file_name().unwrap().to_string_lossy().into_owned(),
                suggested.pdf.file_name().unwrap().to_string_lossy().into_owned(),
            ));
        }
    }
    if opts.copy && ledger != original {
        ledger.save(paper_dir)?;
    }
    Ok(out)
}

/// A failed or racing copy never leaves a partial PDF or replaces a user file.
fn copy_new_pdf(source: &Path, dest: &Path, sha: &str) -> Result<(), AppError> {
    let mut tmp = tempfile::NamedTempFile::new_in(dest.parent().unwrap())?;
    std::io::copy(&mut fs::File::open(source)?, &mut tmp)?;
    if hash_file(tmp.path())? != sha {
        return Err(AppError::message("Zotero PDF changed while copying"));
    }
    tmp.persist_noclobber(dest).map_err(|e| e.error)?;
    Ok(())
}

fn main_pdf_path(paper_dir: &Path) -> PathBuf {
    let name = paper_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "paper".to_string());
    paper_dir.join(pdf_dest_name(&name))
}

/// A free `attachments/<name>` that no existing file and no ledger entry (live
/// or tombstoned) claims, so a mark scoped to an old path cannot reattach to
/// unrelated content. Suffixes `-2`, `-3`, … like `unique_attachment_path`.
fn free_attachment_path(
    dir: &Path,
    file_name: &str,
    ledger: &Ledger,
    reserved: &HashSet<String>,
) -> PathBuf {
    let claimed = ledger.claimed_paths();
    let taken = |name: &str| {
        let rel = format!("attachments/{name}");
        dir.join(name).symlink_metadata().is_ok() || claimed.contains(&rel) || reserved.contains(&rel)
    };
    let name = file_name.trim();
    let name = if name.is_empty() { "attachment.pdf" } else { name };
    // Zotero identifies PDFs by MIME type. The viewer and the next scan use
    // the extension, so a linked PDF without it must still end with .pdf.
    let with_extension;
    let name = if Path::new(name).extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf")) {
        name
    } else {
        with_extension = format!("{name}.pdf");
        &with_extension
    };
    if !taken(name) {
        return dir.join(name);
    }
    let as_path = Path::new(name);
    let stem = as_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("attachment");
    let ext = as_path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    for n in 2u32.. {
        let candidate = format!("{stem}-{n}{ext}");
        if !taken(&candidate) {
            return dir.join(candidate);
        }
    }
    unreachable!("attachment name space exhausted")
}

fn skip(att: &ZoteroPdfAttachment, reason: ZoteroPdfSkipReason) -> ZoteroPdfSkip {
    ZoteroPdfSkip {
        item_id: att.item_id,
        attachment_key: att.key.clone(),
        file_name: att.file_name.clone(),
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        base: PathBuf,
        paper: PathBuf,
        zotero: PathBuf,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let base = std::env::temp_dir().join(format!(
                "motif-zpdf-{tag}-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let paper = base.join("papers").join("smith2020");
            let zotero = base.join("zotero");
            fs::create_dir_all(&paper).unwrap();
            fs::create_dir_all(&zotero).unwrap();
            Self {
                base,
                paper,
                zotero,
            }
        }

        /// A readable attachment whose file holds `body` (distinct bytes make
        /// content-based adoption and dedup observable).
        fn att(&self, item_id: i64, file_name: &str, body: &str) -> ZoteroPdfAttachment {
            let path = self.zotero.join(format!("{item_id}-{file_name}"));
            fs::write(&path, body.as_bytes()).unwrap();
            ZoteroPdfAttachment {
                item_id,
                key: format!("KEY{item_id:05}"),
                title: String::new(),
                file_name: file_name.to_string(),
                path: Some(path),
                unsupported_path: false,
                annotation_count: 0,
            }
        }

        fn run(&self, atts: &[ZoteroPdfAttachment], copy: bool) -> PdfImportOutcome {
            sync_paper_pdfs(
                &self.paper,
                Some("PARENT01"),
                atts,
                PdfImportOptions {
                    copy,
                    scope: SyncScope::all(),
                },
            )
            .unwrap()
        }

        fn attachment_names(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(self.paper.join("attachments"))
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }

        fn main_exists(&self) -> bool {
            self.paper.join("smith2020.pdf").is_file()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    #[test]
    fn annotated_duplicate_wins_main_even_when_later_in_item_order() {
        let fx = Fixture::new("later");
        let first = fx.att(11, "paper.pdf", "same");
        let mut second = fx.att(12, "paper 2.pdf", "same");
        second.annotation_count = 2;
        let out = fx.run(&[first, second], true);
        assert!(out.main_added);
        assert_eq!(out.attachments_added, 0);
        assert_eq!(out.routes["KEY00011"].source_pdf_key, "main");
    }

    #[test]
    fn untracked_legacy_main_is_checked_on_first_backfill() {
        let fx = Fixture::new("legacy-main");
        fs::write(fx.paper.join("smith2020.pdf"), "appendix").unwrap();
        let out = fx.run(&[
            fx.att(11, "appendix.pdf", "appendix"),
            fx.att(12, "paper.pdf", "main"),
        ], true);
        assert_eq!(out.main_warning.unwrap().1, "paper.pdf");
        assert_eq!(fs::read(fx.paper.join("smith2020.pdf")).unwrap(), b"appendix");
    }

    #[test]
    fn changed_pdfs_are_not_overwritten_or_used_for_marks() {
        let fx = Fixture::new("replaced");
        let atts = [fx.att(11, "paper.pdf", "main"), fx.att(12, "appendix.PDF", "more")];
        fx.run(&atts, true);
        fs::write(atts[0].path.as_ref().unwrap(), "new version").unwrap();
        let local = fx.paper.join("attachments/appendix.PDF");
        fs::write(&local, "local edit").unwrap();
        let out = fx.run(&atts, true);
        assert!(out.routes.is_empty());
        assert!(out.skips.iter().any(|s| s.reason == ZoteroPdfSkipReason::LocallyChanged));
        assert!(out.skips.iter().any(|s| s.reason == ZoteroPdfSkipReason::SourceChanged));
        assert_eq!(fs::read(local).unwrap(), b"local edit");
        assert_eq!(fs::read(fx.paper.join("smith2020.pdf")).unwrap(), b"main");
    }

    #[test]
    fn paths_referenced_by_marks_are_reserved_without_a_ledger() {
        let fx = Fixture::new("reserved");
        fs::write(fx.paper.join("annotations.json"),
            r#"[{"annotation":{"custom":{"sourcePdfKey":"attachments/appendix.pdf"}}}]"#,
        ).unwrap();
        let out = fx.run(&[
            fx.att(11, "paper.pdf", "main"), fx.att(12, "appendix.pdf", "different"),
        ], true);
        assert_eq!(out.routes["KEY00012"].source_pdf_key, "attachments/appendix-2.pdf");
    }

    #[test]
    fn deleted_content_stays_suppressed_when_old_zotero_key_is_gone() {
        let fx = Fixture::new("removed-key");
        let main = fx.att(11, "paper.pdf", "main");
        fx.run(&[main.clone(), fx.att(12, "appendix.pdf", "gone")], true);
        fs::remove_file(fx.paper.join("attachments/appendix.pdf")).unwrap();
        let out = fx.run(&[main, fx.att(13, "other.pdf", "gone")], true);
        assert_eq!(out.attachments_added, 0);
        assert_eq!(out.skips[0].reason, ZoteroPdfSkipReason::LocallyRemoved);
    }

    #[test]
    fn imports_main_and_every_supplement() {
        let fx = Fixture::new("multi");
        let atts = vec![
            fx.att(11, "paper.pdf", "main body"),
            fx.att(12, "paper_Online Appendix.pdf", "appendix body"),
            fx.att(13, "paper_appendix.pdf", "second appendix"),
        ];
        let out = fx.run(&atts, true);

        assert!(out.main_added);
        assert_eq!(out.attachments_added, 2);
        assert!(fx.main_exists());
        assert_eq!(
            fx.attachment_names(),
            vec!["paper_Online Appendix.pdf", "paper_appendix.pdf"]
        );
        assert_eq!(out.routes["KEY00011"].source_pdf_key, MAIN_PDF_KEY);
        assert_eq!(
            out.routes["KEY00012"].source_pdf_key,
            "attachments/paper_Online Appendix.pdf"
        );
        assert!(out.skips.is_empty(), "{:?}", out.skips);
    }

    #[test]
    fn keeps_distinct_numbered_versions_and_dedupes_identical_bytes() {
        let fx = Fixture::new("dedup");
        let atts = vec![
            fx.att(11, "paper.pdf", "v1"),
            fx.att(12, "paper 2.pdf", "v2 differs"),
            fx.att(13, "paper copy.pdf", "v1"),
        ];
        let out = fx.run(&atts, true);

        assert_eq!(out.attachments_added, 1, "only the different version copies");
        assert_eq!(fx.attachment_names(), vec!["paper 2.pdf"]);
        assert_eq!(
            out.routes["KEY00013"].source_pdf_key,
            MAIN_PDF_KEY,
            "a byte-identical attachment routes to the file already in the vault"
        );
        assert_eq!(
            out.skips
                .iter()
                .map(|s| (s.attachment_key.as_str(), s.reason))
                .collect::<Vec<_>>(),
            vec![("KEY00013", ZoteroPdfSkipReason::Duplicate)]
        );
    }

    #[test]
    fn all_supplements_leave_the_paper_without_a_main_pdf() {
        let fx = Fixture::new("allsupp");
        let atts = vec![
            fx.att(11, "x_appendix.pdf", "a"),
            fx.att(12, "y_SI.pdf", "b"),
        ];
        let out = fx.run(&atts, true);

        assert!(!out.main_added);
        assert!(!fx.main_exists());
        assert_eq!(out.attachments_added, 2);
    }

    #[test]
    fn a_single_pdf_named_like_a_supplement_still_becomes_the_main_pdf() {
        let fx = Fixture::new("single");
        let atts = vec![fx.att(11, "Appendix_paper.pdf", "only one")];
        let out = fx.run(&atts, true);

        assert!(out.main_added, "a lone PDF must stay openable as the paper");
        assert!(fx.main_exists());
    }

    #[test]
    fn copy_disabled_writes_no_file_and_no_ledger() {
        let fx = Fixture::new("nocopy");
        let atts = vec![fx.att(11, "paper.pdf", "main")];
        let out = fx.run(&atts, false);

        assert!(!fx.main_exists());
        assert!(!fx.paper.join(super::super::pdf_ledger::LEDGER_FILE).exists());
        assert_eq!(
            out.skips.first().map(|s| s.reason),
            Some(ZoteroPdfSkipReason::CopyDisabled)
        );
    }

    #[test]
    fn missing_and_unresolvable_attachments_are_reported() {
        let fx = Fixture::new("missing");
        let mut gone = fx.att(11, "paper.pdf", "main");
        gone.path = None;
        let mut linked = fx.att(12, "base.pdf", "x");
        linked.path = None;
        linked.unsupported_path = true;
        let out = fx.run(&[gone, linked], true);

        assert_eq!(
            out.skips
                .iter()
                .map(|s| s.reason)
                .collect::<Vec<_>>(),
            vec![
                ZoteroPdfSkipReason::Missing,
                ZoteroPdfSkipReason::UnsupportedPath
            ]
        );
        assert!(!fx.main_exists());
    }

    #[test]
    fn a_second_run_adds_nothing() {
        let fx = Fixture::new("idempotent");
        let atts = vec![
            fx.att(11, "paper.pdf", "main"),
            fx.att(12, "paper_appendix.pdf", "appendix"),
        ];
        fx.run(&atts, true);
        let again = fx.run(&atts, true);

        assert!(!again.main_added);
        assert_eq!(again.attachments_added, 0);
        assert!(again.skips.is_empty(), "{:?}", again.skips);
        assert_eq!(again.routes.len(), 2, "routing still covers both PDFs");
        assert_eq!(fx.attachment_names(), vec!["paper_appendix.pdf"]);
    }

    #[test]
    fn backfills_supplements_into_a_paper_migrated_before_this_feature() {
        let fx = Fixture::new("backfill");
        let main = fx.att(11, "paper.pdf", "main body");
        // Legacy state: the main PDF is already there, with no ledger at all.
        fs::copy(main.path.as_ref().unwrap(), fx.paper.join("smith2020.pdf")).unwrap();
        let out = fx.run(&[main, fx.att(12, "paper_appendix.pdf", "appendix")], true);

        assert!(!out.main_added, "the existing main PDF is never replaced");
        assert_eq!(out.attachments_added, 1);
        assert_eq!(
            out.routes["KEY00011"].source_pdf_key,
            MAIN_PDF_KEY,
            "the existing main PDF is adopted by content, not copied again"
        );
        assert_eq!(fx.attachment_names(), vec!["paper_appendix.pdf"]);
    }

    #[test]
    fn a_deleted_supplement_is_not_reimported_even_under_a_new_key() {
        let fx = Fixture::new("tombstone");
        let atts = vec![
            fx.att(11, "paper.pdf", "main"),
            fx.att(12, "paper_appendix.pdf", "appendix"),
        ];
        fx.run(&atts, true);
        fs::remove_file(fx.paper.join("attachments").join("paper_appendix.pdf")).unwrap();

        let out = fx.run(&atts, true);
        assert_eq!(out.attachments_added, 0);
        assert_eq!(
            out.skips.iter().map(|s| s.reason).collect::<Vec<_>>(),
            vec![ZoteroPdfSkipReason::LocallyRemoved]
        );
        assert!(fx.attachment_names().is_empty());

        // Zotero re-adds the same file under a different attachment key.
        let mut readded = fx.att(13, "paper_appendix.pdf", "appendix");
        readded.key = "FRESHKEY".into();
        let out = fx.run(&[atts[0].clone(), readded], true);
        assert_eq!(out.attachments_added, 0, "content tombstone still applies");
        assert!(fx.attachment_names().is_empty());
    }

    #[test]
    fn renaming_a_supplement_keeps_it_tracked() {
        let fx = Fixture::new("rename");
        let atts = vec![
            fx.att(11, "paper.pdf", "main"),
            fx.att(12, "paper_appendix.pdf", "appendix"),
        ];
        fx.run(&atts, true);
        let dir = fx.paper.join("attachments");
        fs::rename(dir.join("paper_appendix.pdf"), dir.join("附录.pdf")).unwrap();

        let out = fx.run(&atts, true);
        assert_eq!(out.attachments_added, 0, "renamed, not deleted");
        assert!(out.skips.is_empty(), "{:?}", out.skips);
        assert_eq!(
            out.routes["KEY00012"].source_pdf_key,
            "attachments/附录.pdf",
            "marks follow the file to its new name"
        );
        assert_eq!(fx.attachment_names(), vec!["附录.pdf"]);
    }

    #[test]
    fn a_corrupt_ledger_stops_the_paper_instead_of_reimporting() {
        let fx = Fixture::new("corrupt");
        fs::write(
            fx.paper.join(super::super::pdf_ledger::LEDGER_FILE),
            b"{ truncated",
        )
        .unwrap();
        let result = sync_paper_pdfs(
            &fx.paper,
            None,
            &[fx.att(11, "paper.pdf", "main")],
            PdfImportOptions {
                copy: true,
                scope: SyncScope::all(),
            },
        );
        assert!(result.is_err());
        assert!(!fx.main_exists());
    }

    #[test]
    fn a_new_file_never_takes_a_tombstoned_path() {
        let fx = Fixture::new("pathreuse");
        let main = fx.att(11, "paper.pdf", "main");
        let appendix = fx.att(12, "appendix.pdf", "first appendix");
        fx.run(&[main.clone(), appendix.clone()], true);
        fs::remove_file(fx.paper.join("attachments").join("appendix.pdf")).unwrap();

        // A different Zotero attachment arrives with the same file name.
        let mut other = fx.att(13, "appendix.pdf", "different content");
        other.key = "OTHERKEY".into();
        let out = fx.run(&[main, appendix, other], true);

        assert_eq!(
            out.routes["OTHERKEY"].source_pdf_key, "attachments/appendix-2.pdf",
            "the deleted path stays reserved so old marks cannot reattach"
        );
        assert_eq!(fx.attachment_names(), vec!["appendix-2.pdf"]);
    }

    #[test]
    fn reports_a_main_pdf_the_rules_would_not_pick() {
        let fx = Fixture::new("mismatch");
        let appendix = fx.att(12, "paper_appendix.pdf", "appendix body");
        // Legacy import chose the appendix as the main PDF.
        let out = fx.run(&[appendix.clone()], true);
        assert!(out.main_added, "a lone PDF becomes the main PDF");

        let main = fx.att(11, "paper.pdf", "main body");
        let out = fx.run(&[main, appendix], true);
        let (current, suggested) = out.main_warning.expect("mismatch should be reported");
        assert_eq!(current, "smith2020.pdf");
        assert_eq!(suggested, "paper.pdf");
        assert_eq!(
            out.attachments_added, 1,
            "the real main PDF lands in attachments instead of replacing it"
        );
    }

    #[test]
    fn excluded_attachments_do_not_become_tombstones() {
        let fx = Fixture::new("excluded");
        let atts = [fx.att(11, "paper.pdf", "main"), fx.att(12, "appendix.pdf", "more")];
        fx.run(&atts, true);
        fs::remove_file(fx.paper.join("attachments/appendix.pdf")).unwrap();
        sync_paper_pdfs(
            &fx.paper, Some("PARENT01"), &atts,
            PdfImportOptions {
                copy: true,
                scope: SyncScope { attachments: false, ..SyncScope::all() },
            },
        ).unwrap();
        let ledger = Ledger::load(&fx.paper).unwrap().unwrap();
        assert_eq!(ledger.entry("KEY00012").unwrap().state, EntryState::Present);
    }
}
