//! Fixture loading and JSON Lines format for replay (spec §13, §19.6).
//!
//! Fixtures are stored as JSON Lines (one JSON object per line) for easy
//! diffing and manual editing. Each line is a complete NewsEvent with
//! all fields needed for deterministic replay.

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::model::{NewsEvent, Symbol, NewsCategory, Sentiment};

/// A single event in a replay fixture, with optional expected decision for validation.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReplayEvent {
    /// The news event itself.
    #[serde(flatten)]
    pub event: NewsEvent,
    /// Optional expected decision for validation (CODE: detail format).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_decision: Option<String>,
    /// Optional expected latency snapshot for timing validation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_latency_us: Option<u64>,
}

/// Complete replay fixture containing events and metadata.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReplayFixture {
    /// Metadata about this fixture.
    pub metadata: FixtureMetadata,
    /// The events to replay in order.
    pub events: Vec<ReplayEvent>,
}

/// Metadata about a fixture file.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FixtureMetadata {
    /// Human-readable name.
    pub name: String,
    /// Description of what this fixture tests.
    pub description: String,
    /// Version of the fixture format.
    pub version: u32,
    /// When this fixture was created.
    pub created_at: String,
    /// Source of the events (e.g., "recorded", "synthetic", "historical").
    pub source: String,
    /// Config version used when recording (for replay validation).
    pub config_version: Option<String>,
    /// Custom tags for filtering fixtures.
    pub tags: Vec<String>,
}

impl Default for FixtureMetadata {
    fn default() -> Self {
        Self {
            name: "unnamed".to_string(),
            description: String::new(),
            version: 1,
            created_at: chrono::Utc::now().to_rfc3339(),
            source: "synthetic".to_string(),
            config_version: None,
            tags: Vec::new(),
        }
    }
}

/// Load a fixture from a file path.
pub fn load_fixture<P: AsRef<std::path::Path>>(path: P) -> Result<ReplayFixture, std::io::Error> {
    let path = path.as_ref();
    let text = std::fs::read_to_string(path)?;
    parse_fixture(&text).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// Parse a fixture from a JSON Lines string.
pub fn parse_fixture(text: &str) -> Result<ReplayFixture, serde_json::Error> {
    let lines: Vec<&str> = text.lines()
        .filter(|line| !line.trim().is_empty() && !line.trim().starts_with('#'))
        .collect();
    
    if lines.is_empty() {
        return Ok(ReplayFixture {
            metadata: FixtureMetadata::default(),
            events: Vec::new(),
        });
    }
    
    // First line might be metadata
    let first: serde_json::Value = serde_json::from_str(lines[0])?;
    
    let (metadata, event_lines) = if first.get("metadata").is_some() {
        let metadata: FixtureMetadata = serde_json::from_value(first.clone())?;
        (metadata, &lines[1..])
    } else {
        (FixtureMetadata::default(), lines.as_slice())
    };
    
    let mut events = Vec::new();
    for line in event_lines {
        if line.trim().is_empty() {
            continue;
        }
        let event: ReplayEvent = serde_json::from_str(line)?;
        events.push(event);
    }
    
    Ok(ReplayFixture { metadata, events })
}

/// Builder for creating replay fixtures programmatically.
pub struct FixtureBuilder {
    metadata: FixtureMetadata,
    events: Vec<ReplayEvent>,
}

impl FixtureBuilder {
    pub fn new(name: &str, description: &str) -> Self {
        Self {
            metadata: FixtureMetadata {
                name: name.to_string(),
                description: description.to_string(),
                ..Default::default()
            },
            events: Vec::new(),
        }
    }
    
    pub fn with_source(mut self, source: &str) -> Self {
        self.metadata.source = source.to_string();
        self
    }
    
    pub fn with_config_version(mut self, version: &str) -> Self {
        self.metadata.config_version = Some(version.to_string());
        self
    }
    
    pub fn with_tag(mut self, tag: &str) -> Self {
        self.metadata.tags.push(tag.to_string());
        self
    }
    
    pub fn add_event(mut self, event: crate::model::NewsEvent, expected_decision: Option<String>) -> Self {
        self.events.push(ReplayEvent {
            event,
            expected_decision,
            expected_latency_us: None,
        });
        self
    }
    
    pub fn build(self) -> ReplayFixture {
        ReplayFixture {
            metadata: self.metadata,
            events: self.events,
        }
    }
    
    /// Write the fixture to a file in JSON Lines format.
    pub fn write_to_file<P: AsRef<std::path::Path>>(self, path: P) -> std::io::Result<()> {
        let fixture = self.build();
        let mut output = String::new();
        
        // Write metadata as first line (JSON object with "metadata" key)
        let meta_json = serde_json::json!({ "metadata": self.metadata });
        output.push_str(&serde_json::to_string(&meta_json)?);
        output.push('\n');
        
        // Write each event as a separate line
        for event in &self.events {
            output.push_str(&serde_json::to_string(event)?);
            output.push('\n');
        }
        
        std::fs::write(path, output)
    }
}

/// Load a fixture with validation against known symbols.
pub fn load_fixture_validated<P: AsRef<std::path::Path>>(path: P) -> Result<ReplayFixture, std::io::Error> {
    let fixture = load_fixture(path)?;
    
    // Validate all symbols are known
    for event in &fixture.events {
        if !crate::model::KNOWN_SYMBOLS.contains(&event.event.symbol.as_str()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown symbol in fixture: {}", event.event.symbol),
            ));
        }
    }
    
    Ok(fixture)
}

/// Group events by symbol for parallel replay testing.
pub fn group_events_by_symbol(fixture: &ReplayFixture) -> std::collections::HashMap<crate::model::Symbol, Vec<&ReplayEvent>> {
    let mut groups = std::collections::HashMap::new();
    for event in &fixture.events {
        groups.entry(event.event.symbol).or_insert_with(Vec::new).push(event);
    }
    groups
}

/// Split a fixture into time-based windows for time-travel testing.
pub fn split_fixture_by_time(fixture: &ReplayFixture, window_duration: chrono::Duration) -> Vec<ReplayFixture> {
    if fixture.events.is_empty() {
        return vec![fixture.clone()];
    }
    
    let mut windows = Vec::new();
    let mut current_window = Vec::new();
    let mut window_start = fixture.events[0].event.published_at;
    
    for event in &fixture.events {
        let event_time = event.event.published_at;
        if (event_time - window_start) > window_duration && !current_window.is_empty() {
            windows.push(ReplayFixture {
                metadata: fixture.metadata.clone(),
                events: current_window.drain(..).collect(),
            });
            window_start = event_time;
        }
        current_window.push(event.clone());
    }
    
    if !current_window.is_empty() {
        windows.push(ReplayFixture {
            metadata: fixture.metadata.clone(),
            events: current_window,
        });
    }
    
    windows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feeds::news::NewsEventBuilder;
    use crate::model::{Symbol, NewsCategory, Sentiment};
    
    #[test]
    fn fixture_parsing_works() {
        let jsonl = r#"{"metadata":{"name":"test","description":"test fixture","version":1,"created_at":"2026-01-01T00:00:00Z","source":"test","config_version":"test-v1","tags":["unit"]},"event":{"id":"11111111-1111-1111-1111-111111111111","symbol":"AAPL","published_at":"2026-01-01T14:30:00Z","source":"test","headline":"Test event","body_summary":"","sentiment":"Positive","sentiment_score":0.8,"category":"Earnings","confidence":0.9},"expected_decision":"SIGNAL_OK: test"}"#;
        
        let fixture = parse_fixture(jsonl).unwrap();
        assert_eq!(fixture.metadata.name, "test");
        assert_eq!(fixture.events.len(), 1);
        assert_eq!(fixture.events[0].event.symbol, crate::model::Symbol("NOVO-B"));
        assert_eq!(fixture.events[0].expected_decision, Some("SIGNAL_OK: test".to_string()));
    }
    
    #[test]
    fn fixture_builder_works() {
        let event = crate::feeds::news::NewsEventBuilder::new(crate::model::Symbol("NOVO-B"), "Test event")
            .category(crate::model::NewsCategory::Earnings)
            .sentiment(crate::model::Sentiment::Positive, 0.8)
            .confidence(0.9)
            .build();
        
        let fixture = FixtureBuilder::new("test", "test fixture")
            .with_source("test")
            .add_event(event, Some("SIGNAL_OK: test".to_string()))
            .build();
        
        assert_eq!(fixture.events.len(), 1);
        assert_eq!(fixture.metadata.source, "test");
    }
    
    #[test]
    fn jsonl_roundtrip() {
        let event = crate::feeds::news::NewsEventBuilder::new(crate::model::Symbol("NOVO-B"), "Roundtrip test")
            .category(crate::model::NewsCategory::Earnings)
            .sentiment(crate::model::Sentiment::Positive, 0.8)
            .confidence(0.9)
            .build();
        
        let fixture = FixtureBuilder::new("rt", "roundtrip")
            .add_event(event, Some("SIGNAL_OK: test".to_string()))
            .build();
        
        let jsonl = fixture.events.iter()
            .map(|e| serde_json::to_string(e).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        
        let parsed = parse_fixture(&jsonl).unwrap();
        assert_eq!(parsed.events.len(), 1);
        assert_eq!(parsed.events[0].event.symbol, crate::model::Symbol("NOVO-B"));
    }
}