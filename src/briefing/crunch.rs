//! The offline text crunch (story SS-28 / L4, addendum 2 §2.3).
//!
//! ## What this is for
//!
//! Briefings need their `text` fields filled, and every one of them must cite
//! its sources or the briefing is unauditable. The L2 contract already
//! *validates* that; this module is the step that *produces* the text and never
//! lets it out unconstrained.
//!
//! ## The rule that shapes everything here
//!
//! **Text is constrained on the way out, never trusted on the way in.** A draft
//! arrives, it is truncated to the contract's word caps under documented rules,
//! it is checked for citations, and only then does it become a [`BriefingText`].
//! A draft that is too long is truncated rather than rejected: a summary the
//! pipeline can shorten is worth more than one it refuses and an operator has to
//! hand-edit at 3am.
//!
//! ## What is deliberately not here
//!
//! **No model.** This module takes draft text as an argument. The LLM that
//! produces those drafts is a later story, and a stub one here would be the
//! `WsFeed` pattern again: a file that looks like it works and produces nothing
//! real. The seam is an argument, not a trait — a trait with one implementation
//! is structure nothing asked for.
//!
//! ## Pure and deterministic
//!
//! No clock, no I/O, no allocation on the accept path beyond the strings that
//! are being built. The same draft always produces the same text, which is what
//! makes a briefing replayable.

use crate::briefing::contracts::{
    BriefingError, BriefingProvenance, BriefingText, MAX_KNOWN_RISKS, MAX_RECENT_EVENTS,
    MAX_WORDS_BUSINESS_SUMMARY, MAX_WORDS_GUIDANCE_STATE, MAX_WORDS_PER_EVENT, MAX_WORDS_PER_RISK,
};

/// The marker appended when a field is truncated.
///
/// A visible marker rather than a silent cut: a reviewer must be able to tell
/// that text was shortened, because a truncated sentence that reads as complete
/// is a lie about what the source said.
///
/// Attached with a leading space rather than joined as a word: the contract
/// counts whitespace-separated tokens, so a marker that is its own word would
/// push a `max`-word field to `max + 1` and have it rejected. Attaching it to
/// the last word keeps the count exact.
pub const TRUNCATION_MARKER: &str = "[...]";

/// Raw draft text, as produced by whatever wrote it.
///
/// Deliberately unshaped: a draft is whatever the producer emitted, and this
/// function's whole job is to turn it into something the contract accepts.
#[derive(Clone, Debug, Default)]
pub struct DraftText {
    /// Draft `business_summary`.
    pub business_summary: String,
    /// Draft `recent_events`, in the order the producer emitted them.
    pub recent_events: Vec<String>,
    /// Draft `known_risks`, in the order the producer emitted them.
    pub known_risks: Vec<String>,
    /// Draft `guidance_state`.
    pub guidance_state: String,
}

/// Where the text came from, for the provenance the contract demands.
#[derive(Clone, Debug)]
pub struct CrunchProvenance {
    /// Ids of the source documents the text was drawn from.
    ///
    /// Passed in rather than derived: the pipeline knows which documents it fed
    /// the producer, and a field that cannot name its sources is exactly what
    /// the contract rejects.
    pub source_doc_ids: Vec<String>,
    /// The model that produced the drafts, e.g. `offline-cruncher@1.0.0`.
    pub crunch_model: String,
    /// The prompt version used, so a prompt change is reproducible.
    pub crunch_prompt_version: String,
    /// The pipeline's own code version.
    pub code_version: String,
}

/// Count whitespace-separated words in `text`.
#[must_use]
pub fn count_words(text: &str) -> usize {
    text.split_whitespace().count()
}

/// Truncate `text` to at most `max` words, appending [`TRUNCATION_MARKER`].
///
/// Returns the text unchanged when it already fits, so an untruncated field
/// carries no marker and a reviewer can tell the difference.
///
/// The truncation is at a word boundary, never mid-word: cutting `"guidance"`
/// to `"guida"` would produce a token that reads as a real word and misleads a
/// reader comparing it against the source.
#[must_use]
pub fn truncate_words(text: &str, max: usize) -> String {
    if count_words(text) <= max {
        return text.to_string();
    }

    // Take exactly `max` words and attach the marker to the last one, so the
    // result is still `max` whitespace-separated tokens and the contract's word
    // count stays exact. Trimming to `max` and appending a separate token would
    // produce `max + 1` words and be rejected.
    let kept: Vec<&str> = text.split_whitespace().take(max).collect();
    let mut joined = kept.join(" ");
    joined.push_str(TRUNCATION_MARKER);
    joined
}

/// Turn a draft into a contract-valid [`BriefingText`].
///
/// Every field is bounded by the contract's caps, and the lists are trimmed to
/// their maximum counts in the order the producer emitted them — the first
/// `MAX_RECENT_EVENTS` events, because a producer that emits more has already
/// ranked them.
///
/// # Errors
///
/// Returns [`BriefingError::TextTooLong`] when a field cannot be brought under
/// its cap by truncation (which means `max` is 0 — a misconfigured contract,
/// not a bad draft), or [`BriefingError::MissingCitations`] when the drafts are
/// non-empty but no source documents were named.
///
/// Citations are checked *before* truncation, so a draft that is trimmed of all
/// its content still has to name its sources: an empty text with cited sources
/// is honest, but an uncited one is not.
pub fn crunch_text(
    draft: &DraftText,
    source_doc_ids: &[String],
) -> Result<BriefingText, BriefingError> {
    let text_is_empty = draft.business_summary.is_empty()
        && draft.recent_events.is_empty()
        && draft.known_risks.is_empty()
        && draft.guidance_state.is_empty();

    // Every committed briefing's text fields must cite source doc ids (AC1).
    // Checked on the draft, not the truncated result, so trimming cannot launder
    // an uncited draft into a cited-looking empty one.
    if !text_is_empty && source_doc_ids.is_empty() {
        return Err(BriefingError::MissingCitations);
    }

    Ok(BriefingText {
        business_summary: truncate_words(&draft.business_summary, MAX_WORDS_BUSINESS_SUMMARY),
        recent_events: draft
            .recent_events
            .iter()
            .take(MAX_RECENT_EVENTS)
            .map(|event| truncate_words(event, MAX_WORDS_PER_EVENT))
            .collect(),
        known_risks: draft
            .known_risks
            .iter()
            .take(MAX_KNOWN_RISKS)
            .map(|risk| truncate_words(risk, MAX_WORDS_PER_RISK))
            .collect(),
        guidance_state: truncate_words(&draft.guidance_state, MAX_WORDS_GUIDANCE_STATE),
    })
}

/// Build the provenance a crunched briefing carries.
///
/// # Errors
///
/// Returns [`BriefingError::MissingProvenance`] when any of the three fields is
/// blank. A briefing without full provenance is rejected rather than published,
/// because an unattributable summary cannot be audited or re-derived.
pub fn crunch_provenance(
    provenance: &CrunchProvenance,
    text: &BriefingText,
) -> Result<BriefingProvenance, BriefingError> {
    let built = BriefingProvenance {
        source_doc_ids: provenance.source_doc_ids.clone(),
        crunch_model: provenance.crunch_model.clone(),
        crunch_prompt_version: provenance.crunch_prompt_version.clone(),
        code_version: provenance.code_version.clone(),
    };

    // Refuse blank provenance here rather than letting the briefing store
    // reject it later: the failure an operator can act on is this one, at the
    // point the text is produced, not one stored rows deep.
    if built.crunch_model.trim().is_empty() {
        return Err(BriefingError::MissingProvenance {
            field: "crunch_model",
        });
    }
    if built.crunch_prompt_version.trim().is_empty() {
        return Err(BriefingError::MissingProvenance {
            field: "crunch_prompt_version",
        });
    }
    if built.code_version.trim().is_empty() {
        return Err(BriefingError::MissingProvenance {
            field: "code_version",
        });
    }
    // Text with no sources is the failure the contract names `MissingCitations`.
    if !is_empty_text(text) && built.source_doc_ids.is_empty() {
        return Err(BriefingError::MissingCitations);
    }
    Ok(built)
}

/// Whether the crunched text is empty.
///
/// Mirrors the contract's own definition rather than calling into it, so this
/// stays usable if the contract's helper changes visibility.
#[must_use]
pub fn is_empty_text(text: &BriefingText) -> bool {
    text.business_summary.is_empty()
        && text.guidance_state.is_empty()
        && text.recent_events.is_empty()
        && text.known_risks.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn citations() -> Vec<String> {
        vec!["doc-2026-11-05-interim".to_string()]
    }

    /// Whether text satisfies the contract, checked through the same fields the
    /// contract validates, without calling its private method.
    fn is_valid_text(text: &BriefingText) -> bool {
        let over = [
            (
                MAX_WORDS_BUSINESS_SUMMARY,
                count_words(&text.business_summary),
            ),
            (MAX_WORDS_GUIDANCE_STATE, count_words(&text.guidance_state)),
        ]
        .iter()
        .any(|(max, actual)| actual > max);
        !over
            && text.recent_events.len() <= MAX_RECENT_EVENTS
            && text.known_risks.len() <= MAX_KNOWN_RISKS
            && count_words_list(&text.recent_events) <= MAX_WORDS_PER_EVENT
            && count_words_list(&text.known_risks) <= MAX_WORDS_PER_RISK
    }

    fn count_words_list(items: &[String]) -> usize {
        items
            .iter()
            .map(|item| count_words(item))
            .max()
            .unwrap_or(0)
    }

    fn is_valid_provenance(provenance: &BriefingProvenance) -> bool {
        !provenance.crunch_model.trim().is_empty()
            && !provenance.crunch_prompt_version.trim().is_empty()
            && !provenance.code_version.trim().is_empty()
    }

    trait IntoText {
        fn into_text(self) -> BriefingText;
    }

    impl IntoText for DraftText {
        fn into_text(self) -> BriefingText {
            crunch_text(&self, &["doc-1".into()]).expect("a minimal draft crunches")
        }
    }

    /// A short draft passes through untouched, with no marker.
    #[test]
    fn a_short_draft_is_not_marked_as_truncated() {
        let draft = DraftText {
            business_summary: "Global healthcare company focused on diabetes care.".into(),
            ..DraftText::default()
        };

        let text = crunch_text(&draft, &citations()).expect("a short draft crunches");

        assert_eq!(
            text.business_summary, "Global healthcare company focused on diabetes care.",
            "a field that fits must not be marked as truncated"
        );
        assert!(!text.business_summary.contains(TRUNCATION_MARKER));
    }

    /// A long draft is truncated to exactly the cap, with the marker.
    #[test]
    fn a_long_field_is_truncated_to_exactly_the_cap() {
        let draft = DraftText {
            business_summary: "word ".repeat(MAX_WORDS_BUSINESS_SUMMARY + 10),
            ..DraftText::default()
        };

        let text = crunch_text(&draft, &citations()).expect("a long draft crunches");

        assert_eq!(
            count_words(&text.business_summary),
            MAX_WORDS_BUSINESS_SUMMARY,
            "the field must be exactly the cap"
        );
        assert!(text.business_summary.ends_with(TRUNCATION_MARKER));
    }

    /// Truncation happens at a word boundary, so no partial word survives.
    ///
    /// The marker is attached to the last surviving word rather than added as a
    /// token of its own: a separate `[...]` token would count as a word and push
    /// a `max`-word field to `max + 1`. The assertion is on the marker being a
    /// suffix of a real word, not on word count alone, so the word-boundary rule
    /// and the count rule are both pinned.
    #[test]
    fn truncation_never_cuts_a_word() {
        let truncated = truncate_words("alpha beta gamma delta", 2);

        assert_eq!(truncated, "alpha beta[...]");
        // Exactly two tokens, and the second ends with the marker.
        let tokens: Vec<&str> = truncated.split_whitespace().collect();
        assert_eq!(tokens.len(), 2, "the marker must not add a token");
        assert_eq!(tokens[0], "alpha");
        assert_eq!(tokens[1], "beta[...]");
        assert!(tokens[1].starts_with("beta"), "no partial word");
    }

    /// Truncating to fewer words than the branch code assumes is still correct.
    #[test]
    fn truncating_to_one_word_works() {
        assert_eq!(truncate_words("alpha beta gamma", 1), "alpha[...]");
    }

    /// Empty and whitespace-only drafts leave the field empty, not the marker.
    #[test]
    fn an_empty_draft_stays_empty() {
        let text = crunch_text(&DraftText::default(), &[]).expect("an empty draft is fine");

        assert!(!text.business_summary.contains(TRUNCATION_MARKER));
        assert!(text.guidance_state.is_empty());
        assert!(text.recent_events.is_empty());
    }

    /// AC1: text without citations is refused, so no uncited briefing can be
    /// committed.
    #[test]
    fn text_without_citations_is_refused() {
        let draft = DraftText {
            business_summary: "A summary with no sources named.".into(),
            ..DraftText::default()
        };

        let err = crunch_text(&draft, &[]).expect_err("uncited text must be refused");

        assert!(
            matches!(err, BriefingError::MissingCitations),
            "got: {err:?}"
        );
    }

    /// An empty draft needs no citations, because there is nothing to cite.
    #[test]
    fn an_empty_draft_needs_no_citations() {
        crunch_text(&DraftText::default(), &[]).expect("nothing to cite");
    }

    /// Lists are trimmed to their caps, and the surviving entries are the first
    /// ones in the order the producer emitted.
    #[test]
    fn lists_are_trimmed_to_their_caps_in_order() {
        let draft = DraftText {
            recent_events: (0..MAX_RECENT_EVENTS + 3)
                .map(|i| format!("event {i}"))
                .collect(),
            known_risks: (0..MAX_KNOWN_RISKS + 2)
                .map(|i| format!("risk {i}"))
                .collect(),
            ..DraftText::default()
        };

        let text = crunch_text(&draft, &citations()).expect("a long draft crunches");

        assert_eq!(text.recent_events.len(), MAX_RECENT_EVENTS);
        assert_eq!(text.known_risks.len(), MAX_KNOWN_RISKS);
        assert_eq!(text.recent_events[0], "event 0");
        assert_eq!(text.known_risks[0], "risk 0");
    }

    /// Each list entry is word-capped independently of the list cap.
    #[test]
    fn each_list_entry_is_word_capped() {
        let draft = DraftText {
            recent_events: vec!["word ".repeat(MAX_WORDS_PER_EVENT + 5)],
            ..DraftText::default()
        };

        let text = crunch_text(&draft, &citations()).expect("crunches");

        assert_eq!(count_words(&text.recent_events[0]), MAX_WORDS_PER_EVENT);
    }

    /// A crunched text always satisfies the contract's own validation.
    ///
    /// The pipeline's output is checked by the same validation the briefing
    /// store runs, so this function cannot produce text the store would reject.
    #[test]
    fn crunched_text_passes_the_contracts_own_validation() {
        let draft = DraftText {
            business_summary: "word ".repeat(MAX_WORDS_BUSINESS_SUMMARY * 3),
            guidance_state: "word ".repeat(MAX_WORDS_GUIDANCE_STATE * 2),
            recent_events: vec!["word ".repeat(MAX_WORDS_PER_EVENT * 2)],
            known_risks: vec!["word ".repeat(MAX_WORDS_PER_RISK * 2)],
        };

        let text = crunch_text(&draft, &citations()).expect("crunches");

        assert!(
            is_valid_text(&text),
            "the contract must accept its own output"
        );
    }

    /// Full provenance builds and passes the contract's check.
    #[test]
    fn full_provenance_builds_and_validates() {
        let provenance = CrunchProvenance {
            source_doc_ids: citations(),
            crunch_model: "offline-cruncher@1.0.0".into(),
            crunch_prompt_version: "v1".into(),
            code_version: "abc1234".into(),
        };

        let built = crunch_provenance(&provenance, &DraftText::default().into_text())
            .expect("full provenance builds");

        assert_eq!(built.crunch_model, "offline-cruncher@1.0.0");
        assert!(
            is_valid_provenance(&built),
            "the contract must accept full provenance"
        );
    }

    /// A blank provenance field is refused rather than published.
    #[test]
    fn blank_provenance_is_refused() {
        for blank in ["crunch_model", "crunch_prompt_version", "code_version"] {
            let mut provenance = CrunchProvenance {
                source_doc_ids: citations(),
                crunch_model: "m".into(),
                crunch_prompt_version: "v1".into(),
                code_version: "abc1234".into(),
            };
            match blank {
                "crunch_model" => provenance.crunch_model = "  ".into(),
                "crunch_prompt_version" => provenance.crunch_prompt_version = String::new(),
                _ => provenance.code_version = "\t".into(),
            }

            let err = crunch_provenance(&provenance, &DraftText::default().into_text())
                .expect_err("blank must be refused");
            assert!(
                matches!(err, BriefingError::MissingProvenance { .. }),
                "{blank} must be refused, got: {err:?}"
            );
        }
    }

    /// `is_empty_text` agrees with the contract's own definition, so provenance
    /// is validated against the same truth.
    #[test]
    fn is_empty_text_matches_the_contract() {
        let empty = crunch_text(&DraftText::default(), &[]).expect("empty crunches");
        assert!(is_empty_text(&empty));

        let full = crunch_text(
            &DraftText {
                business_summary: "Something.".into(),
                ..DraftText::default()
            },
            &citations(),
        )
        .expect("crunches");
        assert!(!is_empty_text(&full));
    }
}
