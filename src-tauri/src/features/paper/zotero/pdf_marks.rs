//! Route Zotero annotations to the PDF they were made on.
//!
//! Zotero stores annotations per attachment, Agentero stores them once per
//! paper in `marks/annotations.json` with `custom.sourcePdfKey` naming the PDF
//! they belong to. Earlier builds dropped the attachment and painted every mark
//! onto the main PDF, so a supplement's highlights landed on whatever the main
//! PDF had on that page number. This module keeps each group on its own PDF and
//! moves such misplaced marks back — but only the ones provably untouched here.

use super::db::{zotero_highlight_items, ZoteroPdfMark};
use super::pdf_import::{MarkRoute, ZoteroPdfSkip, ZoteroPdfSkipReason};
use super::pdf_ledger::MAIN_PDF_KEY;
use crate::core::error::AppError;
use crate::features::pdf::annotations::write_if_current;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

#[derive(Debug, Default)]
pub(crate) struct MarkImportReport {
    pub added: usize,
    /// Marks moved from the wrong PDF onto the one they were made on.
    pub moved: usize,
    pub skips: Vec<ZoteroPdfSkip>,
}

/// Write `marks` onto the PDFs `routes` names, then merge into the paper's
/// annotation sidecar. Marks whose attachment has no local PDF are reported,
/// never painted onto a sibling PDF.
pub(crate) fn persist_routed_highlights(
    paper_dir: &Path,
    routes: &HashMap<String, MarkRoute>,
    marks: &[ZoteroPdfMark],
    main_pdf: Option<&Path>,
) -> Result<MarkImportReport, AppError> {
    let mut report = MarkImportReport::default();
    if marks.is_empty() {
        return Ok(report);
    }

    // Group by attachment so each PDF is read and parsed once.
    let mut groups: Vec<(Option<String>, Vec<&ZoteroPdfMark>)> = Vec::new();
    for mark in marks {
        let key = mark.attachment_key.clone();
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, bucket)) => bucket.push(mark),
            None => groups.push((key, vec![mark])),
        }
    }

    let mut incoming = Vec::new();
    for (attachment_key, group) in groups {
        // A library from before Zotero recorded attachments on annotations:
        // those marks belong to the paper's main PDF, as they always did.
        let route = match attachment_key.as_deref() {
            Some(key) => routes.get(key),
            None => routes.values().find(|r| r.source_pdf_key == MAIN_PDF_KEY),
        };
        let Some(route) = route else {
            for mark in group {
                report.skips.push(mark_skip(
                    mark,
                    attachment_key.as_deref(),
                    ZoteroPdfSkipReason::PdfUnavailable,
                ));
            }
            continue;
        };
        let pdf = match fs::read(&route.pdf) {
            Ok(bytes) => bytes,
            Err(err) => {
                log::warn!("zotero marks: cannot read {}: {err}", route.pdf.display());
                for mark in group {
                    report.skips.push(mark_skip(
                        mark,
                        attachment_key.as_deref(),
                        ZoteroPdfSkipReason::PdfUnavailable,
                    ));
                }
                continue;
            }
        };
        let owned: Vec<ZoteroPdfMark> = group.iter().map(|m| (*m).clone()).collect();
        let mut items = zotero_highlight_items(&pdf, &owned).unwrap_or_else(|err| {
            log::warn!("zotero marks: cannot map {}: {err}", route.pdf.display());
            Vec::new()
        });
        if let Some(zotero_copy) = &route.verify_pdf {
            items = same_place_in(items, &pdf, zotero_copy, &owned);
        }
        if items.len() != owned.len() {
            let placed: HashSet<_> = items.iter().filter_map(annotation_id).collect();
            for mark in &owned {
                if !placed.contains(&mark.id) {
                    report.skips.push(mark_skip(
                        mark,
                        attachment_key.as_deref(),
                        ZoteroPdfSkipReason::AnnotationUnverified,
                    ));
                }
            }
        }
        for item in items {
            incoming.push((item, route));
        }
    }

    if incoming.is_empty() {
        return Ok(report);
    }
    merge_into_sidecar(paper_dir, incoming, marks, main_pdf, &mut report)?;
    Ok(report)
}

/// Merge `incoming` (item, sourcePdfKey) pairs under the viewer's own
/// conditional write, retrying when the reader saves in between.
fn merge_into_sidecar(
    paper_dir: &Path,
    incoming: Vec<(Value, &MarkRoute)>,
    marks: &[ZoteroPdfMark],
    main_pdf: Option<&Path>,
    report: &mut MarkImportReport,
) -> Result<(), AppError> {
    for attempt in 0..4 {
        let raw = read_sidecar(paper_dir)?;
        let mut existing: Vec<Value> = match raw.as_deref() {
            None => Vec::new(),
            Some(text) if text.trim().is_empty() => Vec::new(),
            Some(text) => match serde_json::from_str::<Value>(text) {
                Ok(Value::Array(items)) => items,
                // Never flatten a file the viewer may still own.
                _ => {
                    return Err(AppError::message(
                        "marks/annotations.json is unreadable; Zotero annotations were not written",
                    ))
                }
            },
        };

        let mut added = 0usize;
        let mut moved = 0usize;
        let mut skips: Vec<ZoteroPdfSkip> = Vec::new();
        for (item, route) in &incoming {
            let Some(id) = annotation_id(item) else {
                continue;
            };
            let stamped = stamp_source_pdf_key(item.clone(), &route.source_pdf_key);
            match existing
                .iter_mut()
                .find(|slot| annotation_id(slot).as_deref() == Some(id.as_str()))
            {
                None => {
                    existing.push(stamped);
                    added += 1;
                }
                Some(slot) => {
                    if source_key_of(slot) == route.source_pdf_key {
                        continue;
                    }
                    match legacy_unedited(slot, &id, marks, paper_dir, main_pdf, route) {
                        Ok(true) => {
                            let mut replacement = stamped;
                            // Keep the mark's identity: same id, original date.
                            if let Some(created) = slot
                                .get("annotation")
                                .and_then(|a| a.get("created"))
                                .cloned()
                            {
                                replacement["annotation"]["created"] = created;
                            }
                            *slot = replacement;
                            moved += 1;
                        }
                        Ok(false) => skips.push(id_skip(
                            &id,
                            marks,
                            ZoteroPdfSkipReason::AnnotationEdited,
                        )),
                        Err(_) => skips.push(id_skip(
                            &id,
                            marks,
                            ZoteroPdfSkipReason::AnnotationUnverified,
                        )),
                    }
                }
            }
        }

        if added == 0 && moved == 0 {
            report.skips.extend(skips);
            return Ok(());
        }
        let body = format!("{}\n", serde_json::to_string_pretty(&existing)?);
        if write_if_current(paper_dir, raw.as_deref(), &body)? {
            report.added += added;
            report.moved += moved;
            report.skips.extend(skips);
            return Ok(());
        }
        log::debug!("zotero marks: sidecar changed during merge, retry {attempt}");
    }
    Err(AppError::message(
        "marks/annotations.json kept changing; Zotero annotations were not written",
    ))
}

/// Zotero attachment key → how many of its annotations the sidecar holds on
/// the main PDF. Builds before per-attachment routing put every mark there,
/// so this shows which attachment a pre-ledger main PDF was copied from.
/// An unreadable sidecar is no evidence; the import then assumes nothing.
pub(crate) fn main_mark_owners(
    paper_dir: &Path,
    annotations: &[ZoteroPdfMark],
) -> HashMap<String, usize> {
    let items = read_sidecar(paper_dir)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<Vec<Value>>(&raw).ok())
        .unwrap_or_default();
    let on_main: HashSet<String> = items
        .iter()
        .filter(|item| source_key_of(item) == MAIN_PDF_KEY)
        .filter_map(annotation_id)
        .collect();
    let mut owners = HashMap::new();
    for mark in annotations.iter().filter(|mark| on_main.contains(&mark.id)) {
        if let Some(key) = &mark.attachment_key {
            *owners.entry(key.clone()).or_insert(0) += 1;
        }
    }
    owners
}

/// A deleted PDF may still own user annotations even without a ledger.
pub(crate) fn reserved_pdf_paths(paper_dir: &Path) -> Result<HashSet<String>, AppError> {
    let Some(raw) = read_sidecar(paper_dir)? else {
        return Ok(HashSet::new());
    };
    let items: Vec<Value> = serde_json::from_str(&raw)?;
    Ok(items.iter().map(source_key_of).collect())
}

/// Raw sidecar text, preferring `marks/` and falling back to the legacy root
/// file, matching what `write_if_current` compares against.
fn read_sidecar(paper_dir: &Path) -> Result<Option<String>, AppError> {
    for path in [
        paper_dir.join("marks").join("annotations.json"),
        paper_dir.join("annotations.json"),
    ] {
        match fs::read_to_string(&path) {
            Ok(text) => return Ok(Some(text)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(None)
}

/// Whether a stored mark is exactly what an earlier Agentero build would have
/// written for this Zotero annotation — same content fields *and* the geometry
/// the old code produced by measuring every mark against the main PDF.
///
/// Only then is it safe to move: the user has not edited it here. `Err` when
/// that cannot be established (no main PDF to re-measure against).
fn legacy_unedited(
    stored: &Value,
    id: &str,
    marks: &[ZoteroPdfMark],
    paper_dir: &Path,
    main_pdf: Option<&Path>,
    route: &MarkRoute,
) -> Result<bool, AppError> {
    // The old text-only schema used a numeric itemID, not a stable key.
    if !id.strip_prefix("zotero-").is_some_and(|key| {
        key.len() == 8 && key.bytes().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    }) {
        return Err(AppError::message("no stable Zotero annotation key"));
    }
    let Some(mark) = marks.iter().find(|m| m.id == id) else {
        return Err(AppError::message("annotation is not in the Zotero library"));
    };
    // A pre-routing mark defaults to the main PDF. For an explicitly
    // scoped mark only re-measure against that exact, local attachment.
    let old_key = source_key_of(stored);
    let old_pdf = if route.previous_paths.contains(&old_key) {
        // The ledger verified a byte-identical rename. Recompute against
        // those same bytes, never against a replacement at the old path.
        route.pdf.clone()
    } else if old_key == MAIN_PDF_KEY {
        main_pdf.ok_or_else(|| AppError::message("no main PDF to compare against"))?.to_owned()
    } else {
        let name = old_key.strip_prefix("attachments/")
            .filter(|name| Path::new(name).file_name().and_then(|f| f.to_str()) == Some(*name))
            .ok_or_else(|| AppError::message("invalid previous PDF key"))?;
        let path = paper_dir.join("attachments").join(name);
        if path.is_symlink() || !path.is_file() {
            return Err(AppError::message("previous PDF unavailable"));
        }
        path
    };
    let pdf = fs::read(old_pdf)?;
    let legacy = zotero_highlight_items(&pdf, std::slice::from_ref(mark))?;
    let Some(legacy) = legacy.first() else {
        return Err(AppError::message("legacy geometry is not reproducible"));
    };
    Ok(same_mark(stored, legacy))
}

/// Field-by-field comparison of a stored mark against a freshly generated one.
/// `created` and `sourcePdfKey` are expected to differ; everything a user can
/// change in the reader (color, comment, quote, shape, geometry) must match.
fn same_mark(stored: &Value, fresh: &Value) -> bool {
    let (Some(a), Some(b)) = (stored.get("annotation"), fresh.get("annotation")) else {
        return false;
    };
    if a.get("modified").is_some() {
        // The reader rewrote this mark at some point.
        return false;
    }
    for field in ["type", "strokeColor", "opacity", "contents"] {
        if a.get(field) != b.get(field) {
            return false;
        }
    }
    if a.pointer("/custom/quote") != b.pointer("/custom/quote") {
        return false;
    }
    if a.pointer("/custom/paletteKey") != b.pointer("/custom/paletteKey") {
        return false;
    }
    same_place(stored, fresh)
}

/// Keep the marks that `other` (Zotero's current copy of the PDF) puts on the
/// same page at the same place as `vault_pdf` does. A different page count
/// means pages were added or removed, so page N is not the same page and
/// nothing is kept.
fn same_place_in(
    items: Vec<Value>,
    vault_pdf: &[u8],
    other: &Path,
    marks: &[ZoteroPdfMark],
) -> Vec<Value> {
    use agentero_core::features::pdf::text::extract_text;
    let page_count = |pdf: &[u8]| extract_text(pdf, Some(&[]), 0).map(|text| text.page_count);
    let theirs = fs::read(other).map_err(AppError::from).and_then(|pdf| {
        if page_count(&pdf)? != page_count(vault_pdf)? {
            return Ok(Vec::new());
        }
        zotero_highlight_items(&pdf, marks)
    });
    let theirs = match theirs {
        Ok(theirs) => theirs,
        Err(err) => {
            log::warn!("zotero marks: cannot map {}: {err}", other.display());
            return Vec::new();
        }
    };
    items
        .into_iter()
        .filter(|item| {
            let id = annotation_id(item);
            theirs.iter().any(|t| annotation_id(t) == id && same_place(item, t))
        })
        .collect()
}

fn same_place(a: &Value, b: &Value) -> bool {
    let (a, b) = (&a["annotation"], &b["annotation"]);
    a.get("pageIndex") == b.get("pageIndex")
        && same_geometry(a.get("rect"), b.get("rect"))
        && same_geometry(a.get("segmentRects"), b.get("segmentRects"))
}

/// Numeric comparison with a sub-pixel tolerance: the same rect may serialize
/// as `30` or `30.000002` depending on the mapping path.
fn same_geometry(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(Value::Array(a)), Some(Value::Array(b))) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|(x, y)| same_geometry(Some(x), Some(y)))
        }
        (Some(Value::Object(a)), Some(Value::Object(b))) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, v)| same_geometry(Some(v), b.get(k).or(Some(&Value::Null))))
        }
        (Some(Value::Number(a)), Some(Value::Number(b))) => {
            match (a.as_f64(), b.as_f64()) {
                (Some(a), Some(b)) => (a - b).abs() < 0.01,
                _ => a == b,
            }
        }
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

fn stamp_source_pdf_key(mut item: Value, source_pdf_key: &str) -> Value {
    let Some(anno) = item.get_mut("annotation").and_then(Value::as_object_mut) else {
        return item;
    };
    let custom = anno.entry("custom").or_insert_with(|| json!({}));
    if let Some(custom) = custom.as_object_mut() {
        custom.insert("sourcePdfKey".into(), json!(source_pdf_key));
    }
    item
}

fn source_key_of(item: &Value) -> String {
    item.pointer("/annotation/custom/sourcePdfKey")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(MAIN_PDF_KEY)
        .to_string()
}

fn annotation_id(item: &Value) -> Option<String> {
    item.pointer("/annotation/id")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn mark_skip(
    mark: &ZoteroPdfMark,
    attachment_key: Option<&str>,
    reason: ZoteroPdfSkipReason,
) -> ZoteroPdfSkip {
    ZoteroPdfSkip {
        item_id: 0,
        attachment_key: attachment_key.unwrap_or_default().to_string(),
        file_name: mark.id.clone(),
        reason,
    }
}

fn id_skip(id: &str, marks: &[ZoteroPdfMark], reason: ZoteroPdfSkipReason) -> ZoteroPdfSkip {
    ZoteroPdfSkip {
        item_id: 0,
        attachment_key: marks
            .iter()
            .find(|m| m.id == id)
            .and_then(|m| m.attachment_key.clone())
            .unwrap_or_default(),
        file_name: id.to_string(),
        reason,
    }
}
