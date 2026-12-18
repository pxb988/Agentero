//! Zotero PDF attachments → one Agentero paper: a main PDF plus
//! `attachments/*.pdf`. Migration and pull share these rules so both paths
//! pick the same main PDF and treat supplements the same way.

use std::path::PathBuf;

/// One PDF attachment of a Zotero parent item.
#[derive(Debug, Clone)]
pub(crate) struct ZoteroPdfAttachment {
    pub item_id: i64,
    /// Zotero attachment key (stable across database rebuilds, unlike itemID).
    pub key: String,
    /// Attachment title (`itemData.title`); often the file name or "PDF".
    pub title: String,
    /// Last path segment of the stored path (storage:, absolute or relative).
    pub file_name: String,
    /// Resolved readable file. `None` when missing or unresolvable.
    pub path: Option<PathBuf>,
    /// The stored path is relative to Zotero's linked-attachment base directory.
    pub unsupported_path: bool,
    /// Non-deleted Zotero annotations on this attachment.
    pub annotation_count: usize,
}

/// Case-insensitive substrings that mark a supplement.
const SUPPLEMENT_SUBSTRINGS: &[&str] = &["appendix", "supplement", "online appendix", "附录", "补充材料"];

/// Whether a file name or attachment title names a supplement.
///
/// `suppl` only counts as a whole word (otherwise "supply chain" matches) and
/// `SI` / `ESM` only as upper-case whole words (otherwise the author "Si" does).
pub(crate) fn is_supplement_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    if SUPPLEMENT_SUBSTRINGS.iter().any(|needle| lower.contains(needle)) {
        return true;
    }
    words(name).any(|word| word.eq_ignore_ascii_case("suppl") || word == "SI" || word == "ESM")
}

/// Alphanumeric runs. CJK characters count as alphanumeric, so `SI` glued to
/// Chinese text is not a separate word.
fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty())
}

pub(crate) fn is_supplement(att: &ZoteroPdfAttachment) -> bool {
    is_supplement_name(&att.file_name) || is_supplement_name(&att.title)
}

/// Index of the attachment that should become the paper's main PDF.
///
/// Only readable files qualify. A single readable PDF is always the main PDF.
/// Otherwise supplements are excluded, then the most annotated wins, then the
/// smallest itemID. `None` when every readable PDF is a supplement.
pub(crate) fn choose_main(atts: &[ZoteroPdfAttachment]) -> Option<usize> {
    let readable: Vec<usize> = (0..atts.len()).filter(|&i| atts[i].path.is_some()).collect();
    if readable.len() == 1 {
        return readable.first().copied();
    }
    readable
        .into_iter()
        .filter(|&i| !is_supplement(&atts[i]))
        .min_by_key(|&i| (std::cmp::Reverse(atts[i].annotation_count), atts[i].item_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn att(item_id: i64, file_name: &str, title: &str, annotations: usize) -> ZoteroPdfAttachment {
        ZoteroPdfAttachment {
            item_id,
            key: format!("KEY{item_id:05}"),
            title: title.to_string(),
            file_name: file_name.to_string(),
            path: Some(PathBuf::from(format!("/z/{file_name}"))),
            unsupported_path: false,
            annotation_count: annotations,
        }
    }

    #[test]
    fn supplement_names_match_appendix_variants() {
        for name in [
            "He 等 _ 2026 _ Air pollution_appendix.pdf",
            "Appendix_Lu 等 _ 2023 _ Special Economic Zones.pdf",
            "Lane _ 2025 _ Manufacturing Revolutions _Online Appendix..pdf",
            "Online Appendix",
            "paper_Supplementary_Material.pdf",
            "paper_suppl.pdf",
            "张军 等 _ 2025 _ 附录.pdf",
            "补充材料.pdf",
            "paper_SI.pdf",
            "paper-ESM-1.pdf",
        ] {
            assert!(is_supplement_name(name), "{name}");
        }
    }

    #[test]
    fn supply_and_author_si_are_not_supplements() {
        for name in [
            "Shikimi _ 2020 _ Bank loan supply shocks and leverage adjustment.pdf",
            "Bonadio 等 _ 2021 _ Global supply chains in the pandemic.pdf",
            "Si和Luo _ 2024 _ The Productivity Spillover Effect.pdf",
            "Si and Luo 2024.pdf",
            "SIMULATION.pdf",
            "Analysis.pdf",
            "Fan 等 _ 2025 _ Skills and the City in China 2.pdf",
            "PDF",
        ] {
            assert!(!is_supplement_name(name), "{name}");
        }
    }

    #[test]
    fn choose_main_prefers_annotated_non_supplement() {
        let atts = vec![
            att(1, "paper_appendix.pdf", "Appendix", 30),
            att(2, "paper.pdf", "paper", 0),
            att(3, "paper 2.pdf", "paper", 7),
        ];
        assert_eq!(choose_main(&atts), Some(2));
    }

    #[test]
    fn choose_main_breaks_ties_by_item_id_independent_of_order() {
        let atts = vec![att(9, "b.pdf", "", 0), att(4, "a.pdf", "", 0)];
        assert_eq!(choose_main(&atts), Some(1));
        let reversed = vec![att(4, "a.pdf", "", 0), att(9, "b.pdf", "", 0)];
        assert_eq!(choose_main(&reversed), Some(0));
    }

    #[test]
    fn choose_main_none_when_all_readable_pdfs_are_supplements() {
        let atts = vec![att(1, "x_appendix.pdf", "", 0), att(2, "y_SI.pdf", "", 0)];
        assert_eq!(choose_main(&atts), None);
    }

    #[test]
    fn single_readable_pdf_is_main_even_when_named_like_a_supplement() {
        let mut missing = att(1, "paper.pdf", "", 5);
        missing.path = None;
        let atts = vec![missing, att(2, "Appendix_paper.pdf", "Appendix", 0)];
        assert_eq!(choose_main(&atts), Some(1));
    }

    #[test]
    fn missing_file_cannot_be_main() {
        let mut missing = att(1, "paper.pdf", "", 9);
        missing.path = None;
        let atts = vec![missing, att(2, "paper 2.pdf", "", 0), att(3, "paper 3.pdf", "", 0)];
        assert_eq!(choose_main(&atts), Some(1));
    }
}
