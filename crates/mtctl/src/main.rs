use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use merge_train_core::{Event, PrNumber};

use mtctl::git::Git;
use mtctl::github::{self, GitHub, GitHubActions};
use mtctl::helpers::{Codex, CodexResolver, CodexTriage};
use mtctl::ports::{Ci, ConflictResolver, Forge, Sleeper, StateStore, Triage};
use mtctl::runtime::{Ports, Progress, pass_and_linger};
use mtctl::settings::{CiSettings, ForgeSettings, Settings};
use mtctl::status;

#[derive(Parser)]
#[command(about = "Runs the merge train")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// One engine pass against the forge and CI named in the settings. The
    /// train workflow runs this.
    Pass {
        #[command(flatten)]
        repo: RepoArgs,
        /// Commands applied before observing: pause, resume, release,
        /// "remove N", "prioritize N".
        #[arg(long = "command")]
        commands: Vec<String>,
        /// Stay up to this long (`90s`, `10m`, `1h`) after the pass to run
        /// another one at each engine deadline (batch window, CI timeout)
        /// that falls inside it, so no outside trigger is needed.
        #[arg(long, value_parser = parse_duration_ms, default_value = "0s")]
        linger: u64,
    },
    /// Print the train's state as the Markdown view the train publishes.
    Status {
        #[command(flatten)]
        repo: RepoArgs,
        /// Print the raw engine state as JSON instead.
        #[arg(long)]
        json: bool,
    },
}

#[derive(clap::Args)]
struct RepoArgs {
    /// A clone of the repository, with the remote the settings name.
    #[arg(long, default_value = ".")]
    workdir: PathBuf,
    #[arg(long, default_value = "merge-train.toml")]
    settings: PathBuf,
    #[command(flatten)]
    github: GitHubArgs,
}

/// Used when the forge or the CI is GitHub; Actions sets all of them.
#[derive(clap::Args)]
struct GitHubArgs {
    /// owner/name
    #[arg(long = "github-repo", env = "GITHUB_REPOSITORY")]
    repo: Option<String>,
    #[arg(long = "github-token", env = "GITHUB_TOKEN", hide_env_values = true)]
    token: Option<String>,
    #[arg(long = "github-api-url", env = "GITHUB_API_URL", default_value = github::DEFAULT_API_URL)]
    api_url: String,
    #[arg(long = "github-server-url", env = "GITHUB_SERVER_URL", default_value = github::DEFAULT_SERVER_URL)]
    server_url: String,
}

impl GitHubArgs {
    fn client(&self) -> Result<github::Client> {
        let repo = self
            .repo
            .as_deref()
            .context("GitHub needs --github-repo or GITHUB_REPOSITORY")?;
        let token = self
            .token
            .clone()
            .context("GitHub needs --github-token or GITHUB_TOKEN")?;
        github::Client::new(&self.api_url, &self.server_url, repo, token)
    }
}

/// The adapters the settings name. Each `kind` in `[forge]` and `[ci]` is one
/// arm here.
fn forge(settings: &Settings, args: &GitHubArgs) -> Result<Box<dyn Forge>> {
    Ok(match &settings.forge {
        ForgeSettings::Github(github) => Box::new(GitHub::new(
            args.client()?,
            github.clone(),
            settings.branches.target.clone(),
        )),
    })
}

fn ci(settings: &Settings, args: &GitHubArgs) -> Result<Box<dyn Ci>> {
    Ok(match &settings.ci {
        CiSettings::GithubActions(actions) => Box::new(GitHubActions::new(
            args.client()?,
            actions.clone(),
            settings.branches.target.clone(),
        )),
    })
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Pass {
            repo,
            commands,
            linger,
        } => {
            let settings = Settings::load(&repo.workdir.join(&repo.settings))?;
            let commands = commands
                .iter()
                .map(|command| parse_command(command))
                .collect::<Result<_>>()?;
            let forge = forge(&settings, &repo.github)?;
            let ci = ci(&settings, &repo.github)?;
            let git = Git::new(repo.workdir.clone(), settings.git.clone());
            let (resolver, triage) = match Codex::from_environment(&settings.helpers) {
                Ok(codex) => (
                    Some(CodexResolver::new(codex.clone())),
                    Some(CodexTriage::new(
                        codex,
                        forge.as_ref(),
                        ci.as_ref(),
                        repo.workdir.clone(),
                    )),
                ),
                Err(unavailable) => {
                    eprintln!("{unavailable}");
                    (None, None)
                }
            };
            let ports = Ports {
                forge: forge.as_ref(),
                ci: ci.as_ref(),
                vcs: &git,
                store: &git,
                resolver: resolver
                    .as_ref()
                    .map(|resolver| resolver as &dyn ConflictResolver),
                triage: triage.as_ref().map(|triage| triage as &dyn Triage),
                clock: &clock,
            };
            let state = pass_and_linger(
                &ports,
                &ThreadSleeper,
                &settings.branches,
                settings.engine.clone(),
                commands,
                linger,
                &mut |progress| match progress {
                    Progress::Passed { report, .. } => print_pass(report),
                    Progress::Waiting { wait_ms, .. } => {
                        eprintln!(
                            "lingering {}s for the engine's next deadline",
                            wait_ms.div_ceil(1000)
                        );
                        Ok(())
                    }
                },
            )?;
            eprintln!(
                "{} {} · {} queued · {} batches in flight{}",
                settings.branches.target,
                state.target,
                state.queue.len(),
                state.stack.len(),
                if state.paused { " · paused" } else { "" }
            );
        }
        Command::Status { repo, json } => {
            let settings = Settings::load(&repo.workdir.join(&repo.settings))?;
            let git = Git::new(repo.workdir, settings.git);
            match git.load()? {
                Some((state, _)) if json => {
                    println!("{}", serde_json::to_string_pretty(&state)?)
                }
                Some((state, _)) => {
                    print!("{}", status::render(&state, &settings.branches, clock()))
                }
                None => println!("no state yet"),
            }
        }
    }
    Ok(())
}

fn print_pass(report: &mtctl::runtime::PassReport) -> Result<()> {
    for entry in &report.journal {
        println!("{}", serde_json::to_string(entry)?);
    }
    for warning in &report.warnings {
        eprintln!("warning: {warning}");
    }
    // Set by GitHub Actions for each step.
    if let Some(path) = std::env::var_os("GITHUB_STEP_SUMMARY") {
        let mut summary = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&path)
            .with_context(|| format!("open {}", PathBuf::from(&path).display()))?;
        writeln!(summary, "{}", report.view)?;
    }
    Ok(())
}

struct ThreadSleeper;

impl Sleeper for ThreadSleeper {
    fn sleep(&self, milliseconds: u64) {
        std::thread::sleep(Duration::from_millis(milliseconds));
    }
}

/// `90s`, `10m`, `1h` (or a bare number of seconds) as milliseconds.
fn parse_duration_ms(text: &str) -> Result<u64, String> {
    let split = text
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let number: u64 = number
        .parse()
        .map_err(|_| format!("not a duration: {text:?} (try 90s, 10m or 1h)"))?;
    let unit_ms = match unit {
        "" | "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        _ => return Err(format!("unknown unit in {text:?}: use s, m or h")),
    };
    number
        .checked_mul(unit_ms)
        .ok_or_else(|| format!("duration too long: {text:?}"))
}

fn clock() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default()
}

fn parse_command(command: &str) -> Result<Event> {
    let words: Vec<&str> = command.split_whitespace().collect();
    let pr = |number: &str| -> Result<PrNumber> {
        let number = number.trim_start_matches('#');
        Ok(PrNumber(
            number
                .parse()
                .with_context(|| format!("not a PR number: {number}"))?,
        ))
    };
    Ok(match words.as_slice() {
        ["pause"] => Event::Pause,
        ["resume"] => Event::Resume,
        ["release"] => Event::ReleaseRequested,
        ["remove", number] => Event::PrLeft { pr: pr(number)? },
        ["prioritize", number] => Event::Prioritize { pr: pr(number)? },
        _ => bail!("unknown command: {command}"),
    })
}

#[cfg(test)]
mod tests {
    use super::parse_duration_ms;

    #[test]
    fn durations_parse_to_milliseconds() {
        assert_eq!(parse_duration_ms("90s"), Ok(90_000));
        assert_eq!(parse_duration_ms("10m"), Ok(600_000));
        assert_eq!(parse_duration_ms("1h"), Ok(3_600_000));
        assert_eq!(parse_duration_ms("45"), Ok(45_000));
        assert!(parse_duration_ms("10x").is_err());
        assert!(parse_duration_ms("m").is_err());
        assert!(parse_duration_ms("").is_err());
    }
}
