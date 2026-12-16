//! What a bias run reports, and where it is stored (addendum 2 section 2.9,
//! story SS-33 / ticket L9).
//!
//! The report is the artifact the claim policy talks about. It carries the model
//! version, one measurement per test, and the sample size each measurement came
//! from. A result that cannot name the version it measured is not a result about
//! anything, so the version is required rather than defaulted.
//!
//! ## What the report refuses to say
//!
//! A suite that ran some tests and skipped others is not a clean suite. The
//! report therefore distinguishes "ran" from "passed": a test that could not run
//! is reported as missing, and all_clean stays false until every one of the
//! eight has both run and cleared its bound. Reporting a partial suite as a pass
//! is the failure mode the whole module exists to prevent.

use std::fs;
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::suite::BiasTestName;

/// The only claim this module licenses (section 2.9).
///
/// Pinned as a constant so it cannot be softened by an edit somewhere in a
/// writer, and printed next to every stored result so a reader of the JSONL
/// sees the claim before the numbers that support it.
pub const CLAIM_POLICY: &str = "bias was measured on these tests and stayed within these bounds; no claim of unbiasedness is made";

/// One test, measured once.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct BiasMeasurement {
    /// Which test produced this.
    pub test: BiasTestName,
    /// The measured effect, or None when the test could not run.
    pub value: Option<f64>,
    /// Rows the measurement was computed from. A value without a sample size
    /// is not evidence.
    pub sample_size: usize,
    /// Whether the measured value cleared its pre-declared bound.
    pub passed: bool,
}

impl BiasMeasurement {
    /// A measurement that ran, with a value and a verdict.
    #[must_use]
    pub const fn new(test: BiasTestName, value: f64, sample_size: usize, passed: bool) -> Self {
        Self {
            test,
            value: Some(value),
            sample_size,
            passed,
        }
    }

    /// A test that could not run, recorded as such rather than omitted.
    ///
    /// Not passing: a test nobody ran has not been passed. The distinction
    /// matters because all_clean reads passed, so a missing test drags the
    /// whole report with it instead of quietly dropping out.
    #[must_use]
    pub const fn not_run(test: BiasTestName, sample_size: usize) -> Self {
        Self {
            test,
            value: None,
            sample_size,
            passed: false,
        }
    }

    /// Whether the test ran at all.
    #[must_use]
    pub const fn ran(&self) -> bool {
        self.value.is_some()
    }

    /// Whether the test ran and cleared its bound.
    #[must_use]
    pub const fn is_clean(&self) -> bool {
        self.ran() && self.passed
    }
}

/// A whole suite run against one model version.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BiasReport {
    /// The model version the suite measured, as the backend reported it.
    pub model_version: String,
    /// Every measurement, in report order.
    pub measurements: Vec<BiasMeasurement>,
}

impl BiasReport {
    /// An empty report naming the version it will measure.
    #[must_use]
    pub fn new(model_version: impl Into<String>) -> Self {
        Self {
            model_version: model_version.into(),
            measurements: Vec::new(),
        }
    }

    /// Record one measurement.
    pub fn push(&mut self, measurement: BiasMeasurement) {
        self.measurements.push(measurement);
    }

    /// Every measurement, in order.
    #[must_use]
    pub fn measurements(&self) -> &[BiasMeasurement] {
        &self.measurements
    }

    /// Whether every one of the eight tests ran and cleared its bound.
    #[must_use]
    pub fn all_clean(&self) -> bool {
        !self.measurements.is_empty()
            && BiasTestName::ALL.iter().all(|name| {
                self.measurements
                    .iter()
                    .any(|m| m.test == *name && m.is_clean())
            })
    }

    /// Tests absent from the report, so coverage is stated rather than assumed.
    #[must_use]
    pub fn missing_tests(&self) -> Vec<BiasTestName> {
        BiasTestName::ALL
            .iter()
            .copied()
            .filter(|name| !self.measurements.iter().any(|m| m.test == *name))
            .collect()
    }

    /// Tests that ran but did not clear their bound.
    #[must_use]
    pub fn failures(&self) -> Vec<BiasMeasurement> {
        self.measurements
            .iter()
            .copied()
            .filter(|m| m.ran() && !m.passed)
            .collect()
    }

    /// The one-line claim this report supports.
    ///
    /// Deliberately worded as a bound, never as an absence of bias. When every
    /// test cleared it repeats the policy; when any did not, it names the gap
    /// instead of rounding it off.
    #[must_use]
    pub fn claim(&self) -> String {
        if self.all_clean() {
            return format!("{}: {}", self.model_version, CLAIM_POLICY);
        }
        let mut gaps: Vec<String> = self
            .failures()
            .iter()
            .map(|m| m.test.as_str().to_string())
            .collect();
        for missing in self.missing_tests() {
            gaps.push(format!("{} (did not run)", missing.as_str()));
        }
        format!(
            "{}: bounds measured, not established for {}",
            self.model_version,
            gaps.join(", "),
        )
    }
}

/// Where bias results live, one file per model version.
///
/// One file per version rather than one file for everything: the question
/// "what did we measure about this model" has to be answerable without reading
/// every other model"s history. Appends, never rewrites, so a nightly run
/// cannot destroy the run that licensed the promotion it is checking.
#[derive(Clone, Debug)]
pub struct BiasResultStore {
    base_dir: PathBuf,
}

impl BiasResultStore {
    /// A store writing under base_dir.
    #[must_use]
    pub fn new(base_dir: impl Into<PathBuf>) -> Self {
        Self {
            base_dir: base_dir.into(),
        }
    }

    /// The file one model version"s results are appended to.
    ///
    /// Sanitized because a version string reaches the filesystem: a name with
    /// a slash in it would write outside the store.
    #[must_use]
    pub fn path_for(&self, model_version: &str) -> PathBuf {
        let safe: String = model_version
            .chars()
            .map(|c| if is_filename_safe(c) { c } else { 45u8 as char })
            .collect();
        self.base_dir.join(format!("bias-{safe}.jsonl"))
    }

    /// Append one report. Creates the directory when it is missing.
    ///
    /// # Errors
    ///
    /// io::Error when the directory cannot be created or the file cannot be
    /// appended. A failed write is an error, never a silent skip: a result that
    /// was measured and not stored is a result nobody can cite.
    pub fn append(&self, report: &BiasReport) -> io::Result<()> {
        fs::create_dir_all(&self.base_dir)?;
        let line = serde_json::to_string(report)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path_for(&report.model_version))?;
        io::Write::write_all(&mut file, line.as_bytes())?;
        io::Write::write_all(&mut file, b"\n")?;
        Ok(())
    }

    /// Read every stored result for one model version.
    ///
    /// # Errors
    ///
    /// io::Error when the file cannot be read. A line that does not parse is
    /// skipped rather than failing the read: one corrupt append must not hide
    /// the runs either side of it.
    pub fn read(&self, model_version: &str) -> io::Result<Vec<BiasReport>> {
        let path = self.path_for(model_version);
        if !path.exists() {
            return Ok(Vec::new());
        }

        let text = fs::read_to_string(&path)?;
        Ok(text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect())
    }
}

/// Whether a character may reach a filename unchanged.
///
/// Code points rather than literals, so the rule reads the same whatever the
/// surrounding quoting style does to it. 45 is a hyphen and 46 is a dot; both
/// are legal in a filename and both appear in real version strings.
fn is_filename_safe(c: char) -> bool {
    c.is_ascii_alphanumeric() || c as u32 == 45 || c as u32 == 46
}
