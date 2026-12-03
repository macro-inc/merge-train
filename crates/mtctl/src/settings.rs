use std::path::Path;

use anyhow::{Context, Result};
use merge_train_core::Config;
use serde::Deserialize;

/// `merge-train.toml` at the repository root.
///
/// The engine and the git side work on any git host. Only `[forge]` (where
/// PRs live) and `[ci]` (what tests batches) name a system, each by `kind`,
/// and each kind has its own adapter behind [`crate::ports`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub branches: Branches,
    pub forge: ForgeSettings,
    pub ci: CiSettings,
    pub git: GitSettings,
    pub engine: Config,
    pub helpers: HelperSettings,
}

/// The branches the train moves.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Branches {
    /// Where PRs land, always green: `dev` in the RFC.
    pub target: String,
    /// Where a release promotes a tested commit of `target`.
    pub release: String,
}

impl Default for Branches {
    fn default() -> Self {
        Self {
            target: "dev".into(),
            release: "main".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum ForgeSettings {
    Github(GitHubSettings),
}

impl Default for ForgeSettings {
    fn default() -> Self {
        Self::Github(GitHubSettings::default())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GitHubSettings {
    /// The label that asks for the train.
    pub label: String,
    /// Check runs that must be green on a PR's head before it may queue.
    pub required_checks: Vec<String>,
    /// Path prefixes the train's token may not push. A PR that touches one
    /// is told to merge by hand.
    pub protected_paths: Vec<String>,
}

impl Default for GitHubSettings {
    fn default() -> Self {
        Self {
            label: "merge-train".into(),
            required_checks: vec!["check".into()],
            // The Actions token cannot push workflow changes.
            protected_paths: vec![".github/workflows/".into()],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum CiSettings {
    GithubActions(GitHubActionsSettings),
}

impl Default for CiSettings {
    fn default() -> Self {
        Self::GithubActions(GitHubActionsSettings::default())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GitHubActionsSettings {
    /// The workflow file that runs CI on batches and releases. The train
    /// starts it with `workflow_dispatch` and inputs `mode`, `batch`, `tip`.
    pub workflow: String,
    /// The commit status the workflow sets on a batch tip.
    pub batch_status: String,
    /// The commit status the workflow sets on a release commit.
    pub release_status: String,
}

impl Default for GitHubActionsSettings {
    fn default() -> Self {
        Self {
            workflow: "ci.yml".into(),
            batch_status: "merge-train/ci".into(),
            release_status: "merge-train/release".into(),
        }
    }
}

/// How the train talks to the repository with plain git.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GitSettings {
    pub remote: String,
    /// The ref a PR's head can be fetched from when the host refuses to
    /// fetch a commit by SHA; `{}` is the PR number. `refs/pull/{}/head` on
    /// GitHub, `refs/merge-requests/{}/head` on GitLab.
    pub pr_ref: String,
    /// Author and committer of the train's merge commits.
    pub user_name: String,
    pub user_email: String,
}

impl Default for GitSettings {
    fn default() -> Self {
        Self {
            remote: "origin".into(),
            pr_ref: "refs/pull/{}/head".into(),
            user_name: "merge-train".into(),
            user_email: "merge-train@users.noreply.github.com".into(),
        }
    }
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

impl Settings {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("parse {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self> {
        Ok(toml::from_str(text)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_file_is_the_defaults() {
        assert_eq!(Settings::parse("").unwrap(), Settings::default());
    }

    #[test]
    fn forge_and_ci_are_chosen_by_kind() {
        let settings = Settings::parse(
            r#"
            [branches]
            target = "staging"
            release = "production"

            [forge]
            kind = "github"
            label = "ship-it"

            [ci]
            kind = "github-actions"
            workflow = "batch.yml"
            "#,
        )
        .unwrap();

        assert_eq!(settings.branches.target, "staging");
        assert_eq!(
            settings.forge,
            ForgeSettings::Github(GitHubSettings {
                label: "ship-it".into(),
                ..GitHubSettings::default()
            })
        );
        assert_eq!(
            settings.ci,
            CiSettings::GithubActions(GitHubActionsSettings {
                workflow: "batch.yml".into(),
                ..GitHubActionsSettings::default()
            })
        );
    }

    #[test]
    fn unknown_kinds_and_fields_are_errors() {
        assert!(Settings::parse("[forge]\nkind = \"gitlab\"").is_err());
        assert!(Settings::parse("[forge]\nkind = \"github\"\nlabels = []").is_err());
        assert!(Settings::parse("label = \"merge-train\"").is_err());
    }
}
