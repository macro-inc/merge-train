use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use merge_train_core::{Event, PrNumber};

use mtctl::git::Git;
use mtctl::github::GitHub;
use mtctl::helpers::{Codex, CodexResolver, CodexTriage};
use mtctl::ports::{ConflictResolver, StateStore, Triage};
use mtctl::runtime::{Ports, pass};
use mtctl::settings::Settings;
use mtctl::status;

#[derive(Parser)]
#[command(about = "Runs the merge train")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// One engine pass against GitHub. The train workflow runs this.
    Pass {
        #[command(flatten)]
        repo: RepoArgs,
        /// Commands applied before observing: pause, resume, release,
        /// "remove N", "prioritize N".
        #[arg(long = "command")]
        commands: Vec<String>,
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
    /// owner/name
    #[arg(long, env = "GITHUB_REPOSITORY")]
    repo: String,
    #[arg(long, env = "GITHUB_TOKEN", hide_env_values = true)]
    token: String,
    /// A clone of the repository with `origin` pointing at it.
    #[arg(long, default_value = ".")]
    workdir: PathBuf,
    #[arg(long, default_value = "merge-train.toml")]
    settings: PathBuf,
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Pass { repo, commands } => {
            let settings = Settings::load(&repo.workdir.join(&repo.settings))?;
            let commands = commands
                .iter()
                .map(|command| parse_command(command))
                .collect::<Result<_>>()?;
            let forge = GitHub::new(&repo.repo, repo.token, &settings)?;
            let git = Git::new(repo.workdir.clone());
            let (resolver, triage) = match Codex::from_environment(&settings.helpers) {
                Ok(codex) => (
                    Some(CodexResolver::new(codex.clone())),
                    Some(CodexTriage::new(codex, &forge, repo.workdir.clone())),
                ),
                Err(unavailable) => {
                    eprintln!("{unavailable}");
                    (None, None)
                }
            };
            let ports = Ports {
                forge: &forge,
                vcs: &git,
                store: &git,
                resolver: resolver
                    .as_ref()
                    .map(|resolver| resolver as &dyn ConflictResolver),
                triage: triage.as_ref().map(|triage| triage as &dyn Triage),
                clock: &clock,
            };
            let (state, report) = pass(&ports, settings.engine.clone(), commands)?;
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
            eprintln!(
                "dev {} · {} queued · {} batches in flight{}",
                state.dev,
                state.queue.len(),
                state.stack.len(),
                if state.paused { " · paused" } else { "" }
            );
        }
        Command::Status { repo, json } => {
            let git = Git::new(repo.workdir);
            match git.load()? {
                Some((state, _)) if json => {
                    println!("{}", serde_json::to_string_pretty(&state)?)
                }
                Some((state, _)) => print!("{}", status::render(&state, clock())),
                None => println!("no state yet"),
            }
        }
    }
    Ok(())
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
