//! Training the local scorer (addendum 2 section 2.8, story SS-32 / L8).

pub mod head;
pub mod registry;

pub use head::{Features, LinearHead, TrainedHead, TrainingConfig, TrainingError};
pub use registry::{ModelRegistry, ModelVersion, RegistryEntry, RegistryError};
