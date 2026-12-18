# Nordic document sources (SS-65 / D2)

**Status**: one source approved in full, one approved for display only. O1 (which Nordic document sources are approved, and what their terms allow) is **open** for anything beyond that.
**Decision Makers**: ML
**Related Stories**: SS-2 (ADR 001), SS-24 (epic), SS-66 (raw document archive), SS-67 (nightly ingestion)

---

## Why this exists

Nothing can be stored or displayed until we know which document sources exist and what their terms allow. SEC EDGAR does not apply to Nordic companies, and the announcement feed SS-2 settled is a *trigger* feed for news, not the answer to where filings, reports and press releases come from. This document plus `config/sources.toml` is that answer, and `src/sources/` is the code that refuses to let the system use a source that is not on the list.

## Where it lives

| Artefact | What it holds |
|---|---|
| `config/sources.toml` | One `[[sources]]` row per registered source, with its terms verdict. |
| `src/sources/terms.rs` | `SourceConfig`, `TermsVerdict`, `AccessMethod`, `Usage` (store / display / train). |
| `src/sources/validation.rs` | `validate_source`, `permit`, `SourceValidationError` — the refusals. |
| `src/sources/registry.rs` | `SourceRegistry`, `SourceCoverage` — the lookup and the coverage count. |
| `src/config.rs` | `AppConfig.sources`, `validate_sources`, `ConfigValidationError::InvalidSourceRegistry`. `config/sources.toml` is in the default `--config` list, so it is loaded with everything else. |
| `tests/sources_registry.rs` | The acceptance criteria, against the shipped files and against fixtures. |

## The two sources

Coverage is **structural**, not a vendor claim. All 43 instruments are listed on XCSE, XSTO, XHEL or XICE, and those venues distribute their own issuers' announcements and reports. The choice of *carrier* is a separate question (ADR 001 D2 is still PROPOSAL — awaiting sign-off), and changing the carrier does not change the reach, so it does not change the coverage claim below.

| | `announcements` | `company-reports` |
|---|---|---|
| What it is | Exchange/newswire channel for Nordic issuers — the least-processed announcement path available (ADR 001 §3.2) | Annual, interim and quarterly reports for the same universe |
| Access method | `api` | `rss` |
| Verdict — store | **Permitted** | **Refused** |
| Verdict — display | **Permitted** | **Permitted** |
| Verdict — train | **Permitted** | **Refused** |
| Rate limit | 60 req/min | 30 req/min |
| Robots rules | Allow automated access | Allow automated access |
| Cost | Free (carries with the entitlement SS-2 settled) | Not yet priced — O1 is open |
| Timestamp precision | Minute | Hour |
| Approved by | ML, 2026-12-13 | ML, 2026-12-18 |
| Status | Working verdict; re-check when the provider contract is signed | Proposal. Display-only because citing a filing needs no redistribution right; keeping a copy and training on one both do. |

### Why the report verdict is display-only

A terms verdict is a per-use record, not an `allowed` flag. A feed we may read, store and quote from may not be usable for model training, and a paid API may be usable for display but not for training. Collapsing that into one boolean would either understate what we may do or overstate it.

`company-reports` is the row that proves the mechanism works on real config: SS-67 will try to store a report, get `source 'company-reports' does not permit use 'store'; only ["display"]`, and have to come back with a signed verdict rather than a workaround. That is the intended outcome, not a gap in the registry.

## Coverage (AC1)

Each of the 43 instruments maps to at least one source that may be stored, so **no instrument is listed as uncovered**. `the_shipped_registry_covers_every_instrument` re-computes this from both config files rather than trusting the table.

| Venue | Ticker | Name | Source that may store it |
|---|---|---|---|
| XCSE (13) | NOVO-B | Novo Nordisk A/S | announcements |
| XCSE | DSV | DSV A/S | announcements |
| XCSE | NSIS-B | Novonesis A/S | announcements |
| XCSE | VWS | Vestas Wind Systems A/S | announcements |
| XCSE | ORSTED | Orsted A/S | announcements |
| XCSE | CARL-B | Carlsberg A/S | announcements |
| XCSE | COLO-B | Coloplast A/S | announcements |
| XCSE | GMAB | Genmab A/S | announcements |
| XCSE | DANSKE | Danske Bank A/S | announcements |
| XCSE | MAERSK-B | A.P. Moller - Maersk A/S | announcements |
| XCSE | TRYG | Tryg A/S | announcements |
| XCSE | PNDORA | Pandora A/S | announcements |
| XCSE | NETC | Netcompany Group A/S | announcements |
| XSTO (14) | VOLV-B | Volvo AB | announcements |
| XSTO | ERIC-B | Telefonaktiebolaget LM Ericsson AB | announcements |
| XSTO | SEB-A | Skandinaviska Enskilda Banken AB | announcements |
| XSTO | SWED-A | Swedbank AB | announcements |
| XSTO | SHB-A | Handelsbanken AB | announcements |
| XSTO | EQT | EQT AB | announcements |
| XSTO | INVE-B | Investor AB | announcements |
| XSTO | ATCO-A | Atlas Copco AB | announcements |
| XSTO | ASSA-B | Assa Abloy AB | announcements |
| XSTO | SAND | Sandvik AB | announcements |
| XSTO | EVO | Evolution AB | announcements |
| XSTO | HM-B | H & M Hennes & Mauritz AB | announcements |
| XSTO | SECU-B | Securitas AB | announcements |
| XSTO | TELIA | Telia Company AB | announcements |
| XHEL (13) | NESTE | Neste Oyj | announcements |
| XHEL | NOKIA | Nokia Oyj | announcements |
| XHEL | SAMPO | Sampo Oyj | announcements |
| XHEL | UPM | UPM-Kymmene Oyj | announcements |
| XHEL | FORTUM | Fortum Oyj | announcements |
| XHEL | STERV | Stora Enso Oyj | announcements |
| XHEL | METSO | Metso Oyj | announcements |
| XHEL | KNEBV | Kone Oyj | announcements |
| XHEL | WRT1V | Wartsila Oyj Abp | announcements |
| XHEL | TIETO | TietoEVRY Oyj | announcements |
| XHEL | KEMIRA | Kemira Oyj | announcements |
| XHEL | VALMT | Valmet Oyj | announcements |
| XHEL | ELISA | Elisa Oyj | announcements |
| XICE (3) | ARION | Arion banki hf. | announcements |
| XICE | ISB | Islandsbanki hf. | announcements |
| XICE | SIMINN | Siminn hf. | announcements |

**Uncovered: none.** `company-reports` also reaches all 43 tickers, but it permits no storing, so it contributes nothing to the count above — coverage means "a source we may hold a copy from", not "a source we can read".

## How the refusal is enforced

Three layers, because one layer that is only consulted at startup lets a later code path bypass it:

1. **At startup.** `AppConfig::validate` calls `validate_sources`, which refuses on the first row missing a field, missing a verdict, missing an approver, or a paid row with no cost note. The process exits with `ConfigValidationError::InvalidSourceRegistry` naming the source. `startup_refuses_an_unapproved_source` covers this by blanking the approver in a copy of the shipped file and asserting the refusal.
2. **At lookup.** `SourceRegistry::permit(id, usage)` refuses an id the registry does not know about with `UnknownSource`, so a typo in a caller cannot silently fall through to "no source".
3. **At use.** `permit` refuses any use a verdict does not grant, naming the use and the uses that are permitted. A source with no verdict refuses *every* use, including `Store`: the absence of a verdict is not a permission.

Default-false everywhere: `robots_allowed` defaults to false, a verdict defaults to absent, and the coverage count only credits a source that may be stored.

### A verdict can change under an existing archive

A verdict is re-checkable — `approved_at` is recorded precisely so it can be. That has a consequence this registry does **not** solve: when a verdict narrows, documents already held in the archive stay held under the verdict that permitted storing them. The registry answers "may we *take* this document", not "may we still hold the one we took".

So a narrowing verdict is a two-step answer: change the verdict here, and have SS-67 or SS-66 decide what happens to the rows stored under the old one. The registry flags the change; it does not perform the purge. Until O1 narrows a verdict this is a note rather than a task.

## Deliberately out of scope

- **A general crawler.** One registered source at a time, each with a recorded verdict.
- **Enabling a source without a terms verdict, or a paid source without owner approval.** Both are refusals, not warnings.
- **Fetching code.** That is SS-67. This story carries no HTTP client, no poller and no archive write.

## Open decision — O1

Which Nordic document sources are approved, and what do their terms allow (store, display, model training)?

Answered here only as far as it can be answered honestly: the announcement feed carries the verdict SS-2 settled, and the report source carries display-only, because that is the one use that needs no redistribution right. **Storing or training on anything beyond the announcement feed is blocked on O1**, and so is the choice of report carrier.

To answer it, per source: which provider, what the contract permits for each of the three uses, who approved it, and on what date. The row then changes in `config/sources.toml` and nothing else — the registry, the startup gate and the coverage count all read the file.