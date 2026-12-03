//! A short Markdown view of the train for people: where the target branch is, what is in
//! CI, and who is waiting. A pure function of the state and the time, so the
//! step summary, the tracking issue and `mtctl status` all say the same thing.

use std::fmt::Write;

use merge_train_core::{Batch, BatchPhase, Millis, QueuedPr, ReleasePhase, Sha, State};

use crate::settings::Branches;

pub fn render(state: &State, branches: &Branches, now: Millis) -> String {
    let mut view = String::from("## Merge train\n\n");
    let _ = write!(
        view,
        "`{}` at {}",
        branches.target,
        short_sha(&state.target)
    );
    if state.paused {
        view.push_str(" · **paused**");
    }
    match &state.release {
        Some(ReleasePhase::Testing { sha }) => {
            let _ = write!(view, " · release CI running on {}", short_sha(sha));
        }
        Some(ReleasePhase::Promoting { sha }) => {
            let _ = write!(
                view,
                " · promoting {} to `{}`",
                short_sha(sha),
                branches.release
            );
        }
        None => {}
    }
    view.push_str("\n\n### In flight\n\n");
    if state.stack.is_empty() {
        view.push_str("No batches.\n");
    } else {
        view.push_str("| Batch | Phase | PRs |\n| --- | --- | --- |\n");
        for batch in &state.stack {
            let _ = writeln!(
                view,
                "| {} | {} | {} |",
                batch.id,
                phase(batch, now),
                pr_list(&batch.prs)
            );
        }
    }
    view.push_str("\n### Queue\n\n");
    if state.queue.is_empty() {
        view.push_str("Empty.\n");
    } else {
        view.push_str("| | PR | Waiting |\n| --- | --- | --- |\n");
        for (position, entry) in state.queue.iter().enumerate() {
            let waiting = duration(now.saturating_sub(entry.queued_at));
            let after = if state.is_deferred(entry) {
                let ahead: Vec<String> = entry
                    .deferred_behind
                    .iter()
                    .map(|pr| pr.to_string())
                    .collect();
                format!(", after {}", ahead.join(", "))
            } else {
                String::new()
            };
            let _ = writeln!(
                view,
                "| {} | {} | {waiting}{after} |",
                position + 1,
                entry.pr,
            );
        }
    }
    view
}

fn phase(batch: &Batch, now: Millis) -> String {
    match &batch.phase {
        BatchPhase::Building => "building".to_owned(),
        BatchPhase::Built { .. } => "built, waiting for CI".to_owned(),
        BatchPhase::Testing { started_at, .. } => {
            format!("testing for {}", duration(now.saturating_sub(*started_at)))
        }
        BatchPhase::Passed { .. } => "passed, waiting to land".to_owned(),
        BatchPhase::Failed {
            timed_out: true, ..
        } => "failed (timed out)".to_owned(),
        BatchPhase::Failed { .. } => "failed".to_owned(),
        BatchPhase::Triaging { .. } => "triaging".to_owned(),
        BatchPhase::Landing { .. } => "landing".to_owned(),
    }
}

fn pr_list(prs: &[QueuedPr]) -> String {
    prs.iter()
        .map(|entry| entry.pr.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Whole minutes: the view is redrawn every pass, and seconds would make
/// every redraw differ.
fn duration(elapsed: Millis) -> String {
    let minutes = elapsed / 60_000;
    match minutes {
        0 => "<1m".to_owned(),
        1..60 => format!("{minutes}m"),
        _ if minutes < 24 * 60 => format!("{}h {}m", minutes / 60, minutes % 60),
        _ => format!("{}d {}h", minutes / (24 * 60), minutes / 60 % 24),
    }
}

fn short_sha(sha: &Sha) -> String {
    format!("`{}`", sha.0.get(..7).unwrap_or(&sha.0))
}

#[cfg(test)]
mod tests {
    use merge_train_core::{BatchId, Config, PrNumber, SplitGroup};

    use super::*;

    const MINUTE: Millis = 60_000;

    fn queued(pr: u64, queued_at: Millis) -> QueuedPr {
        QueuedPr {
            pr: PrNumber(pr),
            head: Sha::new(format!("h{pr}")),
            queued_at,
            split: None,
            requeued: false,
            pending_blame: None,
            deferred_behind: Vec::new(),
            deferrals: 0,
        }
    }

    #[test]
    fn an_idle_train_says_so() {
        let state = State::new(Sha::new("0123456789abcdef"), Config::default());

        assert_eq!(
            render(&state, &Branches::default(), 0),
            "## Merge train\n\n\
             `dev` at `0123456`\n\n\
             ### In flight\n\n\
             No batches.\n\n\
             ### Queue\n\n\
             Empty.\n"
        );
    }

    #[test]
    fn a_busy_train_shows_batches_bottom_first_and_the_queue_in_order() {
        let mut state = State::new(Sha::new("dev0000000"), Config::default());
        state.paused = true;
        state.release = Some(ReleasePhase::Testing {
            sha: Sha::new("rel0000000"),
        });
        state.stack = vec![
            Batch {
                id: BatchId(3),
                prs: vec![queued(1, 0), queued(2, 0)],
                base: Sha::new("dev0000000"),
                phase: BatchPhase::Testing {
                    tip: Sha::new("tip3"),
                    started_at: 10 * MINUTE,
                },
                split: None,
                reruns: 0,
            },
            Batch {
                id: BatchId(4),
                prs: vec![queued(7, 0)],
                base: Sha::new("tip3"),
                phase: BatchPhase::Failed {
                    tip: Sha::new("tip4"),
                    timed_out: true,
                },
                split: Some(SplitGroup(1)),
                reruns: 0,
            },
            Batch {
                id: BatchId(5),
                prs: vec![queued(8, 0)],
                base: Sha::new("tip4"),
                phase: BatchPhase::Building,
                split: None,
                reruns: 0,
            },
        ];
        state.queue = vec![queued(12, 0), queued(9, 125 * MINUTE)];
        let now = 26 * 60 * MINUTE + 30_000;

        assert_eq!(
            render(&state, &Branches::default(), now),
            "## Merge train\n\n\
             `dev` at `dev0000` · **paused** · release CI running on `rel0000`\n\n\
             ### In flight\n\n\
             | Batch | Phase | PRs |\n\
             | --- | --- | --- |\n\
             | 3 | testing for 1d 1h | #1, #2 |\n\
             | 4 | failed (timed out) | #7 |\n\
             | 5 | building | #8 |\n\n\
             ### Queue\n\n\
             | | PR | Waiting |\n\
             | --- | --- | --- |\n\
             | 1 | #12 | 1d 2h |\n\
             | 2 | #9 | 23h 55m |\n"
        );
    }

    #[test]
    fn durations_are_coarse_enough_to_stay_put_within_a_minute() {
        assert_eq!(duration(59_999), "<1m");
        assert_eq!(duration(MINUTE), "1m");
        assert_eq!(duration(59 * MINUTE + 59_999), "59m");
        assert_eq!(duration(60 * MINUTE), "1h 0m");
        assert_eq!(duration(24 * 60 * MINUTE), "1d 0h");
    }

    #[test]
    fn every_phase_has_words() {
        let tip = Sha::new("t");
        let batch = |phase| Batch {
            id: BatchId(1),
            prs: Vec::new(),
            base: Sha::new("b"),
            phase,
            split: None,
            reruns: 0,
        };
        let words = |phase| super::phase(&batch(phase), 0);

        assert_eq!(
            words(BatchPhase::Built { tip: tip.clone() }),
            "built, waiting for CI"
        );
        assert_eq!(
            words(BatchPhase::Passed { tip: tip.clone() }),
            "passed, waiting to land"
        );
        assert_eq!(
            words(BatchPhase::Failed {
                tip: tip.clone(),
                timed_out: false
            }),
            "failed"
        );
        assert_eq!(words(BatchPhase::Triaging { tip: tip.clone() }), "triaging");
        assert_eq!(words(BatchPhase::Landing { tip }), "landing");
    }
}
