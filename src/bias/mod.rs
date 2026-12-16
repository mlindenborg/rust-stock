//! Bias and leakage measurement (addendum 2 section 2.9, story SS-33 / ticket L9).
//!
//! We cannot claim the model is unbiased. We can claim "bias was measured on these tests and stayed within these bounds" - but only if the suite runs automatically against every promoted model version.

pub mod drift;
pub mod report;
pub mod suite;
pub use drift::{
    ExperimentLog, ExperimentRecord, FROZEN_BRIEFING, FROZEN_DIGESTS, FROZEN_HEADLINES,
    FROZEN_INSTRUCTIONS, RenderedPrompt, frozen_request, render_prompt,
};
pub use suite::{
    BiasCorpus, BiasSubject, BiasSuite, BiasTestName, BiasThresholds, KnowledgeCutoff,
    mask_entities, mirror_polarity,
};

pub use report::{BiasReport, BiasResultStore, CLAIM_POLICY};
