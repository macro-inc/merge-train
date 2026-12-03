use std::collections::BTreeSet;

use crate::model::{BatchPhase, State};

/// Properties every reachable state has. Tests and the simulator check them
/// after every transition.
pub fn check_invariants(state: &State) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for entry in state.tracked() {
        if !seen.insert(entry.pr) {
            return Err(format!("{} is tracked twice", entry.pr));
        }
    }

    if let Some(batch) = state
        .stack
        .iter()
        .find(|batch| batch.prs.iter().any(|entry| entry.pending_blame.is_some()))
    {
        return Err(format!(
            "batch {} holds a PR whose blame is still pending",
            batch.id
        ));
    }

    let mut base = &state.dev;
    for (index, batch) in state.stack.iter().enumerate() {
        if batch.prs.is_empty() {
            return Err(format!("batch {} is empty", batch.id));
        }
        if batch.base != *base {
            return Err(format!(
                "batch {} is not built on the batch below it",
                batch.id
            ));
        }
        let top = index + 1 == state.stack.len();
        let blocks_above = matches!(
            batch.phase,
            BatchPhase::Building | BatchPhase::Failed { .. } | BatchPhase::Triaging { .. }
        );
        if blocks_above && !top {
            return Err(format!(
                "batch {} has a batch stacked on it while {:?}",
                batch.id, batch.phase
            ));
        }
        if matches!(batch.phase, BatchPhase::Landing { .. }) && index != 0 {
            return Err(format!("batch {} is landing above the bottom", batch.id));
        }
        match batch.phase.tip() {
            Some(tip) => base = tip,
            None => break,
        }
    }

    let testing = state
        .stack
        .iter()
        .filter(|batch| matches!(batch.phase, BatchPhase::Testing { .. }))
        .count();
    if testing > state.config.depth {
        return Err(format!(
            "{testing} batches in CI, depth is {}",
            state.config.depth
        ));
    }
    if state.stack.len() > state.config.depth + state.config.prebuild {
        return Err(format!("{} batches in flight", state.stack.len()));
    }
    Ok(())
}
