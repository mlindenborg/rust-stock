//! What each use of a document needs permission for (story SS-65 / D2).
//!
//! The three uses in section 4.2 of the stories doc. Separated rather than
//! collapsed into one flag because a source can permit one and refuse another,
//! and a single boolean would either understate what we may do or overstate it.

use serde::{Deserialize, Serialize};

/// How a document is obtained, so a source with no method is a config error.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AccessMethod {
    /// A feed we subscribe to.
    #[serde(rename = "push")]
    Push,
    /// An RSS or Atom endpoint we poll.
    #[serde(rename = "rss")]
    Rss,
    /// An HTTP API with a contract.
    #[serde(rename = "api")]
    Api,
    /// A page a human reads.
    #[serde(rename = "page")]
    Page,
}

/// One permitted use of a document.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Usage {
    /// Keep a copy in the raw document archive (SS-66).
    #[serde(rename = "store")]
    Store,
    /// Show it to a human on the company page or live view.
    #[serde(rename = "display")]
    Display,
    /// Use it as training input for a model.
    #[serde(rename = "train")]
    Train,
}

impl Usage {
    /// The stable name stored in config and audit rows.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Store => "store",
            Self::Display => "display",
            Self::Train => "train",
        }
    }
}

/// What a source may be used for, and who said so.
///
/// The approver is mandatory. A verdict nobody recorded is a verdict nobody
/// gave, and section 4.2 requires owner approval on record for every enabled
/// source - an approver field is how that requirement survives into code.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TermsVerdict {
    /// Uses this verdict permits.
    pub permits: Vec<Usage>,
    /// Who approved it. Required: an unapproved source does not start.
    pub approver: String,
    /// When it was approved, so a verdict can be re-checked.
    pub approved_at: String,
    /// Free text for the reasoning, kept with the verdict.
    pub notes: String,
}

impl TermsVerdict {
    /// Whether `usage` is permitted.
    #[must_use]
    pub fn permits(&self, usage: Usage) -> bool {
        self.permits.contains(&usage)
    }

    /// Whether an approver is on record.
    ///
    /// A name and a date: an empty approver is not a record, and a verdict with
    /// no date cannot be re-checked against the terms that existed at the time.
    #[must_use]
    pub fn is_approved(&self) -> bool {
        !self.approver.trim().is_empty() && !self.approved_at.trim().is_empty()
    }
}

/// One registered source, as config/sources.toml describes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceConfig {
    /// Short stable id, used in audit rows and the coverage report.
    pub id: String,
    /// Human-readable name.
    pub name: String,
    /// What the source covers.
    pub covers: String,
    /// How documents are obtained.
    pub method: AccessMethod,
    /// The endpoint or location.
    pub url: String,
    /// Whether this source costs money.
    #[serde(default)]
    pub paid: bool,
    /// Requests per minute we will not exceed.
    #[serde(default)]
    pub rate_limit_per_minute: Option<u32>,
    /// Whether robots rules permit automated access.
    #[serde(default)]
    pub robots_allowed: bool,
    /// Cost note, mandatory when `paid` is true.
    #[serde(default)]
    pub cost_note: String,
    /// Timestamp precision, so a reader knows how stale a document can look.
    #[serde(default)]
    pub timestamp_precision: String,
    /// The terms verdict. Absent means unapproved, never approved-by-default.
    #[serde(default)]
    pub verdict: Option<TermsVerdict>,
}
impl SourceConfig {
    /// Whether this source covers `symbol`.
    ///
    /// Matches on the ticker as a whole word, case-insensitively, so the
    /// coverage report does not count a source whose `covers` merely mentions
    /// a ticker inside another word. A `covers` string listing many tickers is
    /// normal for a Nordic announcement feed that reaches the whole universe.
    #[must_use]
    pub fn covers_matches(&self, symbol: &str) -> bool {
        let needle = symbol.to_ascii_uppercase();
        self.covers
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '.')
            .any(|word| word.trim().eq_ignore_ascii_case(needle.as_str()))
    }
}
