use std::collections::HashSet;
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::Path;

use zstd::stream::read::Decoder as ZstdDecoder;

use super::schema::RecordEnvelope;

/// Result of a sequence-gap check for one stream on one day.
#[derive(Clone, Debug, Default)]
pub struct GapReport {
    /// Stream name that was checked.
    pub stream: String,
    /// Date string (YYYY-MM-DD).
    pub date: String,
    /// Total records read.
    pub total_records: u64,
    /// Number of gaps detected (missing sequence numbers).
    pub gap_count: u64,
    /// First record sequence number seen.
    pub first_seq: Option<u64>,
    /// Last record sequence number seen.
    pub last_seq: Option<u64>,
    /// List of missing sequence numbers (truncated to first 100).
    pub missing_sequences: Vec<u64>,
    /// Whether the SHA-256 manifest matches.
    pub manifest_ok: bool,
    /// Any error encountered during verification.
    pub error: Option<String>,
}

impl GapReport {
    /// Whether the check passed (no gaps, manifest OK, no errors).
    pub fn is_clean(&self) -> bool {
        self.gap_count == 0 && self.manifest_ok && self.error.is_none()
    }
}

/// Verify a single day's data file for a stream.
///
/// Expects records to have a `seq` field (u64) in the payload for sequence checking.
/// If no `seq` field is present, only manifest verification is performed.
pub fn verify_day_stream(base_dir: &Path, stream: &str, date_str: &str) -> io::Result<GapReport> {
    let mut report = GapReport {
        stream: stream.to_string(),
        date: date_str.to_string(),
        ..Default::default()
    };

    let data_path = base_dir.join(stream).join(format!("{date_str}.jsonl.zst"));
    let manifest_path = base_dir
        .join(stream)
        .join(format!("{date_str}.jsonl.zst.sha256"));

    // Verify manifest first
    report.manifest_ok = verify_manifest(&data_path, &manifest_path)?;

    if !data_path.exists() {
        report.error = Some(format!("data file not found: {}", data_path.display()));
        return Ok(report);
    }

    // Open and decompress the file
    let file = fs::File::open(&data_path)?;
    let decoder =
        ZstdDecoder::new(file).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let reader = BufReader::new(decoder);

    let mut sequences = Vec::new();
    let mut has_seq_field = false;

    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        report.total_records += 1;

        // Try to parse as envelope first
        if let Ok(envelope) = serde_json::from_str::<RecordEnvelope<serde_json::Value>>(&line) {
            // Check for seq field in payload
            if let Some(seq_val) = envelope.payload.get("seq") {
                has_seq_field = true;
                if let Some(seq) = seq_val.as_u64() {
                    sequences.push(seq);
                }
            }
        } else if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) {
            // Raw record - check for seq at top level
            if let Some(seq_val) = value.get("seq") {
                has_seq_field = true;
                if let Some(seq) = seq_val.as_u64() {
                    sequences.push(seq);
                }
            }
        }
    }

    if has_seq_field && !sequences.is_empty() {
        sequences.sort_unstable();
        report.first_seq = Some(sequences[0]);
        report.last_seq = Some(sequences[sequences.len() - 1]);

        // Check for gaps
        let expected_count = (report.last_seq.unwrap() - report.first_seq.unwrap() + 1) as usize;
        if sequences.len() < expected_count {
            // Find missing sequences
            let seq_set: HashSet<u64> = sequences.iter().copied().collect();
            for seq in report.first_seq.unwrap()..=report.last_seq.unwrap() {
                if !seq_set.contains(&seq) {
                    report.gap_count += 1;
                    if report.missing_sequences.len() < 100 {
                        report.missing_sequences.push(seq);
                    }
                }
            }
        }
    }

    Ok(report)
}

/// Verify all streams for a given day.
pub fn verify_day(base_dir: &Path, date_str: &str) -> io::Result<Vec<GapReport>> {
    let mut reports = Vec::new();

    if let Ok(entries) = fs::read_dir(base_dir) {
        for entry in entries.flatten() {
            if entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                let stream = entry.file_name().to_string_lossy().to_string();
                let report = verify_day_stream(base_dir, &stream, date_str)?;
                reports.push(report);
            }
        }
    }

    Ok(reports)
}

/// Verify a SHA-256 manifest file against the data file.
fn verify_manifest(data_path: &Path, manifest_path: &Path) -> io::Result<bool> {
    if !manifest_path.exists() {
        return Ok(false);
    }

    // Read the expected hash from manifest
    let manifest_content = fs::read_to_string(manifest_path)?;
    let expected_hash = manifest_content
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_lowercase();

    if expected_hash.is_empty() {
        return Ok(false);
    }

    // Compute actual hash of data file
    use sha2::{Digest, Sha256};
    let data = fs::read(data_path)?;
    let mut hasher = Sha256::new();
    hasher.update(&data);
    let actual_hash = format!("{:x}", hasher.finalize());

    Ok(actual_hash == expected_hash)
}

/// Verify all days in the data lake.
pub fn verify_all(base_dir: &Path) -> io::Result<Vec<GapReport>> {
    let mut all_reports = Vec::new();

    if let Ok(entries) = fs::read_dir(base_dir) {
        for entry in entries.flatten() {
            if entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                let stream = entry.file_name().to_string_lossy().to_string();
                let stream_dir = base_dir.join(&stream);

                if let Ok(day_entries) = fs::read_dir(&stream_dir) {
                    for day_entry in day_entries.flatten() {
                        if let Some(name) = day_entry.file_name().to_str()
                            && name.ends_with(".jsonl.zst")
                        {
                            let date_str = name.trim_end_matches(".jsonl.zst");
                            let report = verify_day_stream(base_dir, &stream, date_str)?;
                            all_reports.push(report);
                        }
                    }
                }
            }
        }
    }

    Ok(all_reports)
}

/// Print a human-readable summary of gap reports.
pub fn print_verification_summary(reports: &[GapReport]) {
    let total_streams = reports.len();
    let clean_streams = reports.iter().filter(|r| r.is_clean()).count();
    let total_records: u64 = reports.iter().map(|r| r.total_records).sum();
    let total_gaps: u64 = reports.iter().map(|r| r.gap_count).sum();
    let manifest_failures = reports.iter().filter(|r| !r.manifest_ok).count();

    println!("=== Data Lake Verification Summary ===");
    println!("Streams checked:     {total_streams}");
    println!("Clean streams:       {clean_streams}");
    println!("Total records:       {total_records}");
    println!("Total gaps:          {total_gaps}");
    println!("Manifest failures:   {manifest_failures}");
    println!();

    for report in reports {
        if !report.is_clean() {
            println!(
                "  [{}] {}: records={}, gaps={}, manifest_ok={}, first_seq={:?}, last_seq={:?}",
                if report.is_clean() { "OK" } else { "FAIL" },
                report.stream,
                report.total_records,
                report.gap_count,
                report.manifest_ok,
                report.first_seq,
                report.last_seq
            );
            if !report.missing_sequences.is_empty() {
                println!("    Missing (first 100): {:?}", report.missing_sequences);
            }
            if let Some(err) = &report.error {
                println!("    Error: {err}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let base = std::env::temp_dir();
        let p = base.join(format!(
            "verify_test_{name}_{:?}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
        ));
        fs::create_dir_all(&p).ok();
        p
    }

    fn write_test_file(path: &Path, lines: &[&str]) -> io::Result<()> {
        let file = fs::File::create(path)?;
        let mut encoder = zstd::stream::write::Encoder::new(file, 3)?;
        for line in lines {
            writeln!(encoder, "{line}")?;
        }
        encoder.finish()?;
        Ok(())
    }

    fn write_manifest(path: &Path, data_path: &Path) -> io::Result<()> {
        use sha2::{Digest, Sha256};
        let data = fs::read(data_path)?;
        let mut hasher = Sha256::new();
        hasher.update(&data);
        let digest = hasher.finalize();
        let content = format!(
            "{:x}  {}\n",
            digest,
            data_path.file_name().unwrap().to_string_lossy()
        );
        fs::write(path, content)
    }

    #[test]
    fn verify_detects_gaps() {
        let base = temp_dir("verify_gaps");
        let stream_dir = base.join("test_stream");
        fs::create_dir_all(&stream_dir).unwrap();

        // Write records with seq: 1, 2, 4, 5 (missing 3)
        let lines = vec![
            r#"{"seq":1,"data":"a"}"#,
            r#"{"seq":2,"data":"b"}"#,
            r#"{"seq":4,"data":"d"}"#,
            r#"{"seq":5,"data":"e"}"#,
        ];
        let data_path = stream_dir.join("2026-12-13.jsonl.zst");
        write_test_file(&data_path, &lines).unwrap();
        write_manifest(&stream_dir.join("2026-12-13.jsonl.zst.sha256"), &data_path).unwrap();

        let report = verify_day_stream(&base, "test_stream", "2026-12-13").unwrap();
        assert_eq!(report.total_records, 4);
        assert_eq!(report.gap_count, 1);
        assert_eq!(report.missing_sequences, vec![3]);
        assert!(report.manifest_ok);
        assert!(!report.is_clean());

        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn verify_passes_clean_sequence() {
        let base = temp_dir("verify_clean");
        let stream_dir = base.join("test_stream");
        fs::create_dir_all(&stream_dir).unwrap();

        let lines = vec![
            r#"{"seq":1,"data":"a"}"#,
            r#"{"seq":2,"data":"b"}"#,
            r#"{"seq":3,"data":"c"}"#,
        ];
        let data_path = stream_dir.join("2026-12-13.jsonl.zst");
        write_test_file(&data_path, &lines).unwrap();
        write_manifest(&stream_dir.join("2026-12-13.jsonl.zst.sha256"), &data_path).unwrap();

        let report = verify_day_stream(&base, "test_stream", "2026-12-13").unwrap();
        assert_eq!(report.total_records, 3);
        assert_eq!(report.gap_count, 0);
        assert!(report.manifest_ok);
        assert!(report.is_clean());

        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn verify_detects_corrupted_manifest() {
        let base = temp_dir("verify_corrupt");
        let stream_dir = base.join("test_stream");
        fs::create_dir_all(&stream_dir).unwrap();

        let lines = vec![r#"{"seq":1,"data":"a"}"#];
        let data_path = stream_dir.join("2026-12-13.jsonl.zst");
        write_test_file(&data_path, &lines).unwrap();

        // Write wrong manifest
        fs::write(
            stream_dir.join("2026-12-13.jsonl.zst.sha256"),
            "deadbeef  2026-12-13.jsonl.zst\n",
        )
        .unwrap();

        let report = verify_day_stream(&base, "test_stream", "2026-12-13").unwrap();
        assert!(!report.manifest_ok);
        assert!(!report.is_clean());

        fs::remove_dir_all(&base).ok();
    }
}
