use std::path::Path;

use anyhow::{Context, Result};
use merge_train_core::Config;
use serde::Deserialize;

/// `merge-train.toml` at the repository root.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// The label that queues a PR.
    pub label: String,
    /// Check runs that must be green on a PR's head before it may queue.
    pub required_checks: Vec<String>,
    /// The workflow file that runs CI on batches and releases.
    pub ci_workflow: String,
    /// The commit status CI sets on a batch tip.
    pub ci_status: String,
    /// The commit status CI sets on a release commit.
    pub release_status: String,
    pub engine: Config,
    pub helpers: HelperSettings,
}

/// The AI helpers (conflict resolution and triage), run with `codex exec`.
/// They run only when `engine.resolve_conflicts` or `engine.triage` asks for
/// them and an OpenAI API key is set.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HelperSettings {
    /// The model codex uses.
    pub model: String,
    /// A helper still running after this long is killed and counts as no
    /// answer.
    pub timeout_seconds: u64,
}

impl Default for HelperSettings {
    fn default() -> Self {
        Self {
            model: "gpt-6.1-sol".into(),
            timeout_seconds: 600,
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            label: "merge-train".into(),
            required_checks: vec!["check".into()],
            ci_workflow: "ci.yml".into(),
            ci_status: "merge-train/ci".into(),
            release_status: "merge-train/release".into(),
            engine: Config::default(),
            helpers: HelperSettings::default(),
        }
    }
}

impl Settings {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("parse {}", path.display()))
    }
}
