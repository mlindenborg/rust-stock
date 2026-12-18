//! Instrument interning: `InstrumentId(u32)` and the single resolver
//! (story SS-44 / T18).
//!
//! ## The problem this solves
//!
//! `model/symbol.rs` hardcoded 89 compile-time tickers while
//! `config/instruments.toml` shipped 43 rows. Two sources of truth, free to
//! drift, and adding an instrument meant a code change and a rebuild. A scorer
//! that compares or hashes tickers on the hot path also pays a string key on
//! every call.
//!
//! Interning fixes both: the id is a `u32` assigned once at startup from the
//! shipped config, so identity is a config question and comparison is a
//! machine word.
//!
//! ## What this is *not*
//!
//! This is not a second identity model. `InstrumentIdentity` (SS-10) stays the
//! typed, validated identity — venue, ticker, tick/lot, currency — and
//! `InstrumentId` is the dense, comparable handle a hot path uses to look it up.
//! Two words for two jobs: one for validation, one for speed.
//!
//! ## Why the resolver is here and not on `Symbol`
//!
//! `Symbol(&'static str)` cannot be constructed without a compile-time string,
//! so a config-driven universe needs a runtime mapping. The resolver is the
//! single place that knows the assignment; putting it on `Symbol` would make
//! `Symbol` depend on config it does not own.

use crate::venues::VenueMic as Mic;

/// A dense, comparable handle for one instrument.
///
/// The `u32` is an index into the registry's arena, assigned in
/// `SymbolTable::build` in the order the config rows were read. That makes
/// ids stable for one process and reproducible across runs of the same config,
/// which is what replay needs: the same config produces the same ids.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct SymbolId(pub u32);

impl SymbolId {
    /// The raw index, for arena indexing.
    #[must_use]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// One interned ticker: the id and everything needed to recover the original.
#[derive(Clone, Debug)]
pub struct SymbolEntry {
    /// The dense handle.
    pub id: SymbolId,
    /// The ticker as it appears in config, uppercased.
    pub ticker: &'static str,
    /// The venue this ticker is listed on.
    pub venue_mic: Mic,
}

/// The single mapping from ticker text to interned id.
///
/// Built once at startup from `config/instruments.toml` and never mutated
/// afterwards: a `SymbolTable` that could grow mid-session would change what a
/// stored id means, which is how an audit row becomes unreplayable.
#[derive(Clone, Debug)]
pub struct SymbolTable {
    entries: Vec<SymbolEntry>,
    /// Lookup index: ticker text to id, ordered case-insensitively so the
    /// comparison a binary search makes agrees with the order the keys were
    /// sorted in.
    ///
    /// A `Vec` and binary search, not a `HashMap`, on purpose. The resolver's
    /// job is to map a **provider** symbol to an id, and provider symbols arrive
    /// in whatever case the source used. A `HashMap<String, _>` needs a
    /// normalised `&str` to look up with, which means allocating on every call —
    /// which is exactly what the original draft did, and what made "zero
    /// allocation" unreachable. Binary search over a sorted index compares
    /// without allocating, whatever case the input arrives in.
    lookup: Vec<(&'static str, SymbolId)>,
}

/// Case-insensitive, whitespace-insensitive ordering of two tickers.
///
/// Bytewise over ASCII-lowercased bytes: no allocation, and it agrees with the
/// case-insensitive equality `resolve` needs, so a sorted index stays searchable.
fn ci_key(s: &str) -> impl Iterator<Item = u8> + '_ {
    s.trim().bytes().map(|b| b.to_ascii_lowercase())
}

impl SymbolTable {
    /// Build the table from `(ticker, venue)` pairs, in order.
    ///
    /// The first row wins a duplicate ticker, and the duplicate is reported
    /// rather than silently dropped: an ambiguous universe is the failure mode
    /// SS-8 exists to prevent, and silence here would move it from config to
    /// startup.
    #[must_use]
    pub fn build(rows: &[(String, Mic)]) -> (Self, Vec<String>) {
        let mut entries = Vec::with_capacity(rows.len());
        let mut lookup: Vec<(&'static str, SymbolId)> = Vec::with_capacity(rows.len());
        let mut duplicates = Vec::new();

        for (ticker, venue_mic) in rows {
            let key = ticker.trim();
            if key.is_empty() {
                continue;
            }
            // Already interned, once the case is ignored? That is the duplicate
            // case: two rows for one instrument under one name.
            if lookup
                .binary_search_by(|(k, _)| ci_key(k).cmp(ci_key(key)))
                .is_ok()
            {
                duplicates.push(key.to_ascii_uppercase());
                continue;
            }
            // Leaked once, at startup, so the entry can hold a `&'static str`
            // without making the caller keep the config alive.
            let interned: &'static str = Box::leak(key.to_string().into_boxed_str());
            let id = SymbolId(u32::try_from(entries.len()).unwrap_or(u32::MAX));
            entries.push(SymbolEntry {
                id,
                ticker: interned,
                venue_mic: venue_mic.clone(),
            });
            lookup.push((interned, id));
        }

        // Sorted at build time, so a lookup is a search and never a scan.
        lookup.sort_by(|(a, _), (b, _)| ci_key(a).cmp(ci_key(b)));

        (Self { entries, lookup }, duplicates)
    }

    /// Resolve a ticker, tolerating case and surrounding whitespace.
    ///
    /// Allocation-free by construction: the comparison is bytewise over
    /// ASCII-lowercased bytes, so a provider symbol in lower, upper or mixed case
    /// resolves without allocating anything. The first draft of this called
    /// `to_ascii_uppercase()` on the input and allocated a `String` per lookup.
    #[must_use]
    pub fn resolve(&self, ticker: &str) -> Option<SymbolId> {
        // Hand-rolled rather than `slice::binary_search_by`: the comparator yields
        // an iterator, and a closure cannot hand that iterator to every
        // comparison without taking it by value. Re-deriving it per comparison
        // costs two walks over a few bytes and allocates nothing, which is the
        // property this whole type exists to guarantee.
        let mut lo = 0usize;
        let mut hi = self.lookup.len();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let (key, id) = self.lookup[mid];
            match ci_key(key).cmp(ci_key(ticker)) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Some(id),
            }
        }
        None
    }

    /// The entry for an id, or `None` when the id was never assigned.
    #[must_use]
    pub fn entry(&self, id: SymbolId) -> Option<&SymbolEntry> {
        self.entries.get(id.index())
    }

    /// Every entry, in assignment order.
    pub fn entries(&self) -> &[SymbolEntry] {
        &self.entries
    }

    /// How many tickers are interned.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether nothing is interned.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn xcse() -> Mic {
        "XCSE".parse().expect("valid MIC")
    }

    /// Ids are dense and stable: the first row gets 0, and the same config
    /// produces the same assignment every time.
    #[test]
    fn ids_are_dense_and_stable() {
        let (table, duplicates) =
            SymbolTable::build(&[("NOVO-B".into(), xcse()), ("DSV".into(), xcse())]);

        assert!(duplicates.is_empty());
        assert_eq!(table.len(), 2);
        let first = table.resolve("NOVO-B").expect("present");
        let second = table.resolve("DSV").expect("present");
        assert_eq!(first.0, 0);
        assert_eq!(second.0, 1);
        assert_eq!(table.entry(first).expect("present").ticker, "NOVO-B");
        assert_ne!(first, second);
    }

    /// Resolution tolerates case and whitespace, matching what a provider does.
    #[test]
    fn resolution_tolerates_case_and_whitespace() {
        let (table, _) = SymbolTable::build(&[("NOVO-B".into(), xcse())]);

        let upper = table.resolve("NOVO-B").expect("present");
        assert_eq!(table.resolve(" novo-b "), Some(upper));
        assert_eq!(table.resolve("  nOvO-b"), Some(upper));
        assert!(table.resolve("XYZZY").is_none());
    }

    /// A duplicate ticker is reported, and the first row wins.
    ///
    /// Silent acceptance would make the universe ambiguous, which is exactly
    /// what SS-8 exists to prevent.
    #[test]
    fn a_duplicate_ticker_is_reported_and_first_wins() {
        let (table, duplicates) = SymbolTable::build(&[
            ("NOVO-B".into(), xcse()),
            (" novo-b ".into(), "XSTO".parse().expect("valid MIC")),
            ("DSV".into(), xcse()),
        ]);

        assert_eq!(duplicates, vec!["NOVO-B".to_string()]);
        assert_eq!(table.len(), 2, "the duplicate was not interned");
        assert_eq!(
            table
                .entry(table.resolve("NOVO-B").expect("present"))
                .expect("entry")
                .venue_mic,
            xcse(),
            "the first row wins"
        );
    }

    /// An empty ticker is skipped rather than interning an unusable key.
    #[test]
    fn empty_tickers_are_skipped() {
        let (table, duplicates) =
            SymbolTable::build(&[("  ".into(), xcse()), ("DSV".into(), xcse())]);

        assert!(duplicates.is_empty());
        assert_eq!(table.len(), 1);
        assert!(table.resolve("").is_none());
    }

    /// An unassigned id resolves to `None`, not to a wrong entry.
    #[test]
    fn an_unassigned_id_is_none() {
        let (table, _) = SymbolTable::build(&[("NOVO-B".into(), xcse())]);

        assert!(table.entry(SymbolId(99)).is_none());
        assert_eq!(table.entries().len(), 1);
    }

    /// Every entry of a large table resolves, in the case a provider sends.
    ///
    /// This is the one that protects the binary search. The lookup index is
    /// sorted by a case-insensitive comparison, and a binary search over an
    /// index sorted by a *different* comparison returns wrong answers rather
    /// than failing loudly — so a test that resolves only two tickers would not
    /// catch it, and this one walks the whole table in mixed case.
    #[test]
    fn a_large_table_resolves_every_entry_in_provider_case() {
        let rows: Vec<(String, Mic)> = (0..500)
            .map(|i| (format!("tick {i:04} b"), xcse()))
            .collect();
        let (table, duplicates) = SymbolTable::build(&rows);

        assert!(duplicates.is_empty());
        assert_eq!(table.len(), 500);

        for i in 0..500 {
            let expected = table
                .resolve(&format!("tick {i:04} b"))
                .expect("present in build order");
            assert_eq!(expected.index(), i);

            // Same instrument, in the three case/whitespace shapes a provider
            // actually sends.
            for shape in [
                format!("  TICK {i:04} B "),
                format!("tick {i:04} b"),
                format!("TiCk {i:04} b"),
            ] {
                assert_eq!(
                    table.resolve(&shape),
                    Some(expected),
                    "entry {i} must resolve whatever case it arrives in"
                );
            }
        }

        assert!(
            table.resolve("tick 0500 b").is_none(),
            "absent stays absent"
        );
        assert!(table.resolve("tick 000 b").is_none(), "no prefix match");
    }
}
