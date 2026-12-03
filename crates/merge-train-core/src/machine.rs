//! The engine: `transition(state, now, event) -> (state, effects)`.

use crate::io::{
    BatchPr, CiOutcome, ConflictCause, Effect, EjectReason, Event, Ignored, Notice, RequeueReason,
    TriageVerdict,
};
use crate::model::{
    Batch, BatchId, BatchPhase, Millis, PendingBlame, PrNumber, QueuedPr, ReleasePhase, Sha,
    SplitGroup, SplitStrategy, State,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transition {
    pub state: State,
    pub effects: Vec<Effect>,
    /// Set when the event changed nothing because it was stale or redundant.
    pub ignored: Option<Ignored>,
    /// When to send [`Event::Tick`] if nothing else happens first: the
    /// earliest batch window close or CI timeout after `now` in `state`.
    /// `None` when only an outside event can move the train.
    pub wake_at: Option<Millis>,
}

/// Applies one event. Pure and total: every event yields a state, and stale
/// events are reported in [`Transition::ignored`] rather than as errors.
pub fn transition(state: &State, now: Millis, event: Event) -> Transition {
    let mut machine = Machine {
        state: state.clone(),
        now,
        effects: Vec::new(),
        ignored: None,
    };
    machine.handle(event);
    machine.schedule();
    let wake_at = next_deadline(&machine.state, now);
    Transition {
        state: machine.state,
        effects: machine.effects,
        ignored: machine.ignored,
        wake_at,
    }
}

/// The earliest time after `now` at which a [`Event::Tick`] could change
/// something: a batch window closing or a CI run timing out.
///
/// A deadline at or before `now` has already been acted on: every event
/// reschedules, so a window that closed without cutting a batch (the stack
/// is full) waits for some other event, not for a tick. Skipping it keeps it
/// from hiding a later deadline. A paused train cuts no batches, so its
/// window is no deadline; [`Event::Resume`] cuts one that closed meanwhile.
fn next_deadline(state: &State, now: Millis) -> Option<Millis> {
    let window = state
        .queue_head()
        .filter(|_| !state.paused)
        .map(|head| &state.queue[head])
        .filter(|head| head.split.is_none())
        .map(|head| head.queued_at + state.config.batch_window_ms);
    let timeouts = state.stack.iter().filter_map(|batch| match batch.phase {
        BatchPhase::Testing { started_at, .. } => Some(started_at + state.config.ci_timeout_ms),
        _ => None,
    });
    window
        .into_iter()
        .chain(timeouts)
        .filter(|deadline| *deadline > now)
        .min()
}

struct Machine {
    state: State,
    now: Millis,
    effects: Vec<Effect>,
    ignored: Option<Ignored>,
}

impl Machine {
    fn ignore(&mut self, event: Event, why: &'static str) {
        self.ignored = Some(Ignored { event, why });
    }

    fn handle(&mut self, event: Event) {
        match event.clone() {
            Event::Tick => self.time_out_ci(),
            Event::PrReady { pr, head } => self.pr_ready(event, pr, head),
            Event::PrChanged { pr, head } => match self.tracked_head(pr) {
                None => self.ignore(event, "not tracked"),
                Some(tracked) if tracked == head => self.ignore(event, "same head"),
                Some(_) => self.remove(pr),
            },
            Event::PrLeft { pr } => {
                if self.state.tracked().any(|entry| entry.pr == pr) {
                    self.remove(pr);
                } else {
                    self.ignore(event, "not tracked");
                }
            }
            Event::Prioritize { pr } => self.prioritize(event, pr),
            Event::BatchBuilt { batch, tip } => match self.batch_mut(batch) {
                Some(built) if built.phase == BatchPhase::Building => {
                    built.phase = BatchPhase::Built { tip }
                }
                _ => self.ignore(event, "batch is not building"),
            },
            Event::BatchConflict { batch, pr, cause } => {
                self.batch_conflict(event, batch, pr, cause)
            }
            Event::CiFinished {
                batch,
                tip,
                outcome,
            } => self.ci_finished(event, batch, tip, outcome),
            Event::TriageAnswered {
                batch,
                tip,
                verdict,
            } => match self.state.position_of_batch(batch) {
                Some(index)
                    if self.state.stack[index].phase
                        == (BatchPhase::Triaging { tip: tip.clone() }) =>
                {
                    self.resolve_failure(index, verdict);
                }
                _ => self.ignore(event, "batch is not triaging that tip"),
            },
            Event::Landed { batch } => match self.state.stack.first() {
                Some(bottom)
                    if bottom.id == batch && matches!(bottom.phase, BatchPhase::Landing { .. }) =>
                {
                    self.complete_landing(0);
                }
                _ => self.ignore(event, "batch is not landing"),
            },
            Event::LandRejected { batch, target } => match self.state.stack.first() {
                Some(bottom)
                    if bottom.id == batch && matches!(bottom.phase, BatchPhase::Landing { .. }) =>
                {
                    self.state.target = target;
                    let prs = bottom.prs.clone();
                    self.abort_from(0, prs, RequeueReason::TargetMoved);
                }
                _ => self.ignore(event, "batch is not landing"),
            },
            Event::TargetMoved { target } => self.dev_moved(event, target),
            Event::Pause => self.state.paused = true,
            Event::Resume => self.state.paused = false,
            Event::ReleaseRequested => {
                if self.state.release.is_some() {
                    self.ignore(event, "a release is already in progress");
                } else {
                    let sha = self.state.target.clone();
                    self.state.release = Some(ReleasePhase::Testing { sha: sha.clone() });
                    self.effects.push(Effect::StartReleaseCi { sha });
                }
            }
            Event::ReleaseCiFinished { sha, outcome } => {
                if self.state.release != Some(ReleasePhase::Testing { sha: sha.clone() }) {
                    self.ignore(event, "no release testing that commit");
                    return;
                }
                match outcome {
                    CiOutcome::Green => {
                        self.state.release = Some(ReleasePhase::Promoting { sha: sha.clone() });
                        self.effects.push(Effect::Promote { sha });
                    }
                    CiOutcome::Red => self.state.release = None,
                    CiOutcome::Cancelled => self.effects.push(Effect::StartReleaseCi { sha }),
                }
            }
            Event::Released { sha } | Event::ReleaseRejected { sha } => {
                if self.state.release == Some(ReleasePhase::Promoting { sha }) {
                    self.state.release = None;
                } else {
                    self.ignore(event, "no release promoting that commit");
                }
            }
        }
    }

    fn tracked_head(&self, pr: PrNumber) -> Option<Sha> {
        self.state
            .tracked()
            .find(|entry| entry.pr == pr)
            .map(|entry| entry.head.clone())
    }

    fn batch_mut(&mut self, id: BatchId) -> Option<&mut Batch> {
        self.state.stack.iter_mut().find(|batch| batch.id == id)
    }

    fn pr_ready(&mut self, event: Event, pr: PrNumber, head: Sha) {
        if let Some(tracked) = self.tracked_head(pr) {
            if tracked == head {
                self.ignore(event, "already tracked at that head");
                return;
            }
            self.remove(pr);
        }
        self.state.queue.push(QueuedPr {
            pr,
            head,
            queued_at: self.now,
            split: None,
            requeued: false,
            pending_blame: None,
            deferred_behind: Vec::new(),
            deferrals: 0,
        });
        self.notify(pr, Notice::Queued);
    }

    fn prioritize(&mut self, event: Event, pr: PrNumber) {
        let Some(from) = self.state.queue.iter().position(|entry| entry.pr == pr) else {
            self.ignore(event, "not waiting in the queue");
            return;
        };
        let entry = self.state.queue.remove(from);
        let to = self
            .state
            .queue
            .iter()
            .take_while(|waiting| waiting.split.is_some())
            .count();
        self.state.queue.insert(to, entry);
    }

    /// Takes a PR out of the train. Its batch and everything above it are
    /// rebuilt without it.
    fn remove(&mut self, pr: PrNumber) {
        self.state.queue.retain(|entry| entry.pr != pr);
        if let Some(index) = self.state.stack.iter().position(|batch| batch.contains(pr)) {
            let rest = self.state.stack[index]
                .prs
                .iter()
                .filter(|entry| entry.pr != pr)
                .cloned()
                .collect();
            self.abort_from(index, rest, RequeueReason::BatchChanged);
        }
    }

    /// A PR that does not merge onto its batch. One that does not merge
    /// onto the target branch is ejected. One that clashes only with PRs landing ahead of
    /// it, earlier in its batch or in the batches below, is held back until
    /// those PRs have left the train, a bounded number of times.
    fn batch_conflict(&mut self, event: Event, batch: BatchId, pr: PrNumber, cause: ConflictCause) {
        let Some(index) = self.state.position_of_batch(batch) else {
            self.ignore(event, "unknown batch");
            return;
        };
        let conflicted = &self.state.stack[index];
        let Some(position) = conflicted.prs.iter().position(|entry| entry.pr == pr) else {
            self.ignore(event, "PR is not in the batch");
            return;
        };
        if conflicted.phase != BatchPhase::Building {
            self.ignore(event, "batch is not building");
            return;
        }
        let entry = conflicted.prs[position].clone();
        let mates_ahead: Vec<PrNumber> = conflicted.prs[..position]
            .iter()
            .map(|mate| mate.pr)
            .collect();
        // Empty when the PR does not merge onto the target branch, or when the report
        // contradicts the stack: then nothing is known to be in the way.
        let ahead: Vec<PrNumber> = match cause {
            ConflictCause::Target => Vec::new(),
            ConflictCause::BatchesBelow => self.state.stack[..index]
                .iter()
                .flat_map(|below| below.prs.iter().map(|entry| entry.pr))
                .collect(),
            ConflictCause::EarlierInBatch { prs } => {
                let named: Vec<PrNumber> = mates_ahead
                    .iter()
                    .copied()
                    .filter(|mate| prs.contains(mate))
                    .collect();
                if named.is_empty() { mates_ahead } else { named }
            }
        };
        let base = if ahead.is_empty() {
            self.state.target.clone()
        } else {
            conflicted.base.clone()
        };
        let rest = conflicted
            .prs
            .iter()
            .filter(|other| other.pr != pr)
            .cloned()
            .collect();
        let queued_before = self.state.queue.len();
        self.abort_from(index, rest, RequeueReason::BatchChanged);
        if ahead.is_empty() || entry.deferrals >= self.state.config.max_deferrals {
            self.effects.push(Effect::Eject {
                pr,
                head: entry.head,
                reason: EjectReason::Conflict {
                    base,
                    clashes_with: ahead,
                },
            });
            return;
        }
        // Behind the PRs that came back from the aborted batches, ahead of
        // everyone who was already waiting.
        let requeued = self.state.queue.len() - queued_before;
        self.notify(
            pr,
            Notice::Deferred {
                batch,
                behind: ahead.clone(),
            },
        );
        self.state.queue.insert(
            requeued,
            QueuedPr {
                split: None,
                requeued: true,
                deferred_behind: ahead,
                deferrals: entry.deferrals + 1,
                ..entry
            },
        );
    }

    fn ci_finished(&mut self, event: Event, batch: BatchId, tip: Sha, outcome: CiOutcome) {
        let Some(index) = self.state.position_of_batch(batch) else {
            self.ignore(event, "unknown batch");
            return;
        };
        let tested = &mut self.state.stack[index];
        if !matches!(&tested.phase, BatchPhase::Testing { tip: testing, .. } if *testing == tip) {
            self.ignore(event, "batch is not testing that tip");
            return;
        }
        match outcome {
            CiOutcome::Green => tested.phase = BatchPhase::Passed { tip },
            CiOutcome::Cancelled => tested.phase = BatchPhase::Built { tip },
            CiOutcome::Red => self.fail(index, false),
        }
    }

    fn time_out_ci(&mut self) {
        let timeout = self.state.config.ci_timeout_ms;
        let expired = self.state.stack.iter().position(|batch| {
            matches!(batch.phase, BatchPhase::Testing { started_at, .. } if self.now >= started_at + timeout)
        });
        if let Some(index) = expired {
            self.fail(index, true);
        }
    }

    /// Marks a batch red and abandons everything stacked on it: those batches
    /// contain its changes, so their runs prove nothing.
    fn fail(&mut self, index: usize, timed_out: bool) {
        let batch = &mut self.state.stack[index];
        let Some(tip) = batch.phase.tip().cloned() else {
            return;
        };
        batch.phase = BatchPhase::Failed { tip, timed_out };
        if let Some(above) = self.state.stack.get(index + 1) {
            let prs = above.prs.clone();
            self.abort_from(index + 1, prs, RequeueReason::BelowFailed);
        }
    }

    /// Acts on a red batch once every batch below it has passed, so the blame
    /// cannot belong to a batch below.
    fn resolve_failures(&mut self) -> bool {
        let Some(index) = self.state.stack.iter().position(|batch| {
            matches!(
                batch.phase,
                BatchPhase::Failed { .. } | BatchPhase::Triaging { .. }
            )
        }) else {
            return false;
        };
        let below_green = self.state.stack[..index].iter().all(|batch| {
            matches!(
                batch.phase,
                BatchPhase::Passed { .. } | BatchPhase::Landing { .. }
            )
        });
        let batch = &mut self.state.stack[index];
        let BatchPhase::Failed { tip, timed_out } = batch.phase.clone() else {
            return false;
        };
        if !below_green {
            return false;
        }
        if self.state.config.triage && !timed_out {
            let prs = batch_prs(batch);
            batch.phase = BatchPhase::Triaging { tip: tip.clone() };
            self.effects.push(Effect::RequestTriage {
                batch: batch.id,
                tip,
                prs,
            });
        } else {
            self.resolve_failure(index, TriageVerdict::Unknown);
        }
        true
    }

    fn resolve_failure(&mut self, index: usize, verdict: TriageVerdict) {
        let config = self.state.config.clone();
        let batch = &mut self.state.stack[index];
        let Some(tip) = batch.phase.tip().cloned() else {
            return;
        };
        // A timeout or a run triage called a flake says nothing about which
        // PR is at fault, so no PR is blamed on that run alone.
        let trusted = !matches!(
            batch.phase,
            BatchPhase::Failed {
                timed_out: true,
                ..
            }
        ) && verdict == TriageVerdict::Unknown;
        let verdict = match verdict {
            TriageVerdict::Flake if batch.reruns < config.max_flake_reruns => {
                batch.reruns += 1;
                batch.phase = BatchPhase::Built { tip };
                return;
            }
            TriageVerdict::Culprit { pr } if !batch.contains(pr) => TriageVerdict::Unknown,
            TriageVerdict::Flake => TriageVerdict::Unknown,
            other => other,
        };
        let base = batch.base.clone();
        let prs = batch.prs.clone();
        if let [only] = prs.as_slice() {
            self.abort_from(index, Vec::new(), RequeueReason::Splitting);
            self.effects.push(Effect::Eject {
                pr: only.pr,
                head: only.head.clone(),
                reason: EjectReason::FailedCi { tip },
            });
            return;
        }
        let parts = match (verdict, config.split) {
            // A named culprit is tested on its own on top of the others, so it
            // is only ejected once a run proves it; the helper's word alone
            // never is.
            (TriageVerdict::Culprit { pr }, _) => {
                let (others, culprit) = prs.into_iter().partition(|entry| entry.pr != pr);
                vec![others, culprit]
            }
            (_, SplitStrategy::Halves) => chunks(prs, 2),
            (_, SplitStrategy::Chunks) if trusted => {
                let mut below = prs;
                let Some(last) = below.pop() else {
                    return;
                };
                let blamed = QueuedPr {
                    pending_blame: Some(PendingBlame {
                        tip,
                        base,
                        below: below
                            .iter()
                            .map(|entry| BatchPr {
                                pr: entry.pr,
                                head: entry.head.clone(),
                            })
                            .collect(),
                    }),
                    ..last
                };
                let mut parts = chunks(below, config.depth.max(2));
                parts.push(vec![blamed]);
                parts
            }
            (_, SplitStrategy::Chunks) => chunks(prs, config.depth.max(2)),
        };
        let mut regrouped = Vec::new();
        for part in parts {
            let group = self.next_split();
            regrouped.extend(part.into_iter().map(|entry| QueuedPr {
                split: Some(group),
                ..entry
            }));
        }
        self.abort_from(index, regrouped, RequeueReason::Splitting);
    }

    /// Settles the blame carried by the PR at the head of the queue once
    /// every batch ahead of it is green. If those batches are exactly the
    /// rest of the red run on the same base, the PR alone turned a green
    /// commit red and is ejected with no run of its own. Otherwise the
    /// evidence no longer applies (the target branch moved, a PR changed or left, a chunk
    /// failed) and the PR is tested like any other.
    fn resolve_pending_blame(&mut self) -> bool {
        let Some(head) = self.state.queue_head() else {
            return false;
        };
        let Some(blame) = self.state.queue[head].pending_blame.as_ref() else {
            return false;
        };
        let stack = &self.state.stack;
        let all_green = stack.iter().all(|batch| {
            matches!(
                batch.phase,
                BatchPhase::Passed { .. } | BatchPhase::Landing { .. }
            )
        });
        if !all_green {
            return false;
        }
        let proven = (0..=stack.len()).any(|start| {
            let base = match start {
                0 => Some(&self.state.target),
                _ => stack[start - 1].phase.tip(),
            };
            let tested: Vec<BatchPr> = stack[start..].iter().flat_map(batch_prs).collect();
            base == Some(&blame.base) && tested == blame.below
        });
        if proven {
            let tip = blame.tip.clone();
            let entry = self.state.queue.remove(head);
            self.effects.push(Effect::Eject {
                pr: entry.pr,
                head: entry.head,
                reason: EjectReason::FailedCi { tip },
            });
        } else {
            self.state.queue[head].pending_blame = None;
        }
        true
    }

    fn next_split(&mut self) -> SplitGroup {
        let group = self.state.next_split;
        self.state.next_split = SplitGroup(group.0 + 1);
        group
    }

    /// Removes the batch at `index` and every batch above it. `first` goes to
    /// the front of the queue, followed by the PRs of the batches above, in
    /// order, so no PR is lost or reordered.
    fn abort_from(&mut self, index: usize, first: Vec<QueuedPr>, reason: RequeueReason) {
        let removed = self.state.stack.split_off(index);
        let mut requeued = Vec::new();
        for (offset, batch) in removed.into_iter().enumerate() {
            self.effects.push(Effect::Discard { batch: batch.id });
            let entries = if offset == 0 {
                first.clone()
            } else {
                batch.prs
            };
            for entry in entries {
                let why = match (offset, reason) {
                    (0, reason) | (_, reason @ RequeueReason::TargetMoved) => reason,
                    _ => RequeueReason::BelowFailed,
                };
                self.notify(
                    entry.pr,
                    Notice::Requeued {
                        batch: batch.id,
                        why,
                    },
                );
                requeued.push(QueuedPr {
                    requeued: true,
                    ..entry
                });
            }
        }
        requeued.append(&mut self.state.queue);
        self.state.queue = requeued;
    }

    fn dev_moved(&mut self, event: Event, target: Sha) {
        if target == self.state.target {
            self.ignore(event, "target did not move");
            return;
        }
        // Our own landing, seen before (or instead of) its result: the target branch is at a
        // green tip. Everything up to that batch is in the target branch now.
        let landed = self
            .state
            .stack
            .iter()
            .position(|batch| batch.phase.tip() == Some(&target));
        if let Some(index) = landed {
            let all_green = self.state.stack[..=index].iter().all(|batch| {
                matches!(
                    batch.phase,
                    BatchPhase::Passed { .. } | BatchPhase::Landing { .. }
                )
            });
            if all_green {
                self.complete_landing(index);
                return;
            }
        }
        self.state.target = target;
        if let Some(bottom) = self.state.stack.first() {
            let prs = bottom.prs.clone();
            self.abort_from(0, prs, RequeueReason::TargetMoved);
        }
    }

    /// Batches `0..=index` are in the target branch.
    fn complete_landing(&mut self, index: usize) {
        let landed: Vec<Batch> = self.state.stack.drain(..=index).collect();
        let Some(target) = landed.last().and_then(|batch| batch.phase.tip().cloned()) else {
            return;
        };
        self.state.target = target.clone();
        for batch in &landed {
            let Some(tip) = batch.phase.tip() else {
                continue;
            };
            let landed_prs = batch_prs(batch);
            for entry in &mut self.state.queue {
                if let Some(blame) = &mut entry.pending_blame
                    && blame.base == batch.base
                    && blame.below.starts_with(&landed_prs)
                {
                    blame.base = tip.clone();
                    blame.below.drain(..landed_prs.len());
                }
            }
        }
        for batch in landed {
            self.effects.push(Effect::Discard { batch: batch.id });
            for entry in batch.prs {
                self.notify(
                    entry.pr,
                    Notice::Merged {
                        batch: batch.id,
                        target: target.clone(),
                    },
                );
            }
        }
    }

    fn notify(&mut self, pr: PrNumber, notice: Notice) {
        self.effects.push(Effect::Notify { pr, notice });
    }

    /// Runs after every event until nothing more can happen without a new one.
    fn schedule(&mut self) {
        if self.state.paused {
            return;
        }
        while self.land()
            || self.resolve_failures()
            || self.resolve_pending_blame()
            || self.cut_batch()
            || self.start_ci()
        {}
    }

    fn land(&mut self) -> bool {
        let Some(bottom) = self.state.stack.first_mut() else {
            return false;
        };
        let BatchPhase::Passed { tip } = bottom.phase.clone() else {
            return false;
        };
        if bottom.base != self.state.target {
            let prs = bottom.prs.clone();
            self.abort_from(0, prs, RequeueReason::TargetMoved);
            return true;
        }
        bottom.phase = BatchPhase::Landing { tip: tip.clone() };
        let batch = bottom.id;
        self.effects.push(Effect::MoveTarget {
            batch,
            from: self.state.target.clone(),
            to: tip,
        });
        true
    }

    fn cut_batch(&mut self) -> bool {
        let config = &self.state.config;
        if self.state.stack.len() >= config.depth + config.prebuild {
            return false;
        }
        let Some(head_index) = self.state.queue_head() else {
            return false;
        };
        let head = &self.state.queue[head_index];
        if head.pending_blame.is_some() {
            return false;
        }
        let base = match self.state.stack.last() {
            None => self.state.target.clone(),
            Some(top) => match &top.phase {
                BatchPhase::Built { tip }
                | BatchPhase::Testing { tip, .. }
                | BatchPhase::Passed { tip }
                | BatchPhase::Landing { tip } => tip.clone(),
                BatchPhase::Building | BatchPhase::Failed { .. } | BatchPhase::Triaging { .. } => {
                    return false;
                }
            },
        };
        let split = head.split;
        let candidates = self
            .state
            .queue
            .iter()
            .enumerate()
            .skip(head_index)
            .take_while(|(_, entry)| entry.split == split);
        let picked: Vec<usize> = match split {
            Some(_) => candidates.map(|(index, _)| index).collect(),
            None => {
                let picked: Vec<usize> = candidates
                    .filter(|(_, entry)| !self.state.is_deferred(entry))
                    .map(|(index, _)| index)
                    .take(config.max_batch_size)
                    .collect();
                let full = picked.len() == config.max_batch_size;
                let waited = head.requeued || self.now >= head.queued_at + config.batch_window_ms;
                if !full && !waited {
                    return false;
                }
                picked
            }
        };
        let mut prs = Vec::new();
        let mut waiting = Vec::new();
        for (index, entry) in std::mem::take(&mut self.state.queue)
            .into_iter()
            .enumerate()
        {
            if picked.contains(&index) {
                prs.push(QueuedPr {
                    deferred_behind: Vec::new(),
                    ..entry
                });
            } else {
                waiting.push(entry);
            }
        }
        self.state.queue = waiting;
        let id = self.state.next_batch;
        self.state.next_batch = BatchId(id.0 + 1);
        let batch = Batch {
            id,
            prs,
            base: base.clone(),
            phase: BatchPhase::Building,
            split,
            reruns: 0,
        };
        let resolve_conflicts = self.state.config.resolve_conflicts;
        self.effects.push(Effect::BuildBatch {
            batch: id,
            base,
            target: self.state.target.clone(),
            prs: batch_prs(&batch),
            resolve_conflicts,
        });
        for entry in &batch.prs {
            self.effects.push(Effect::Notify {
                pr: entry.pr,
                notice: Notice::Batched { batch: id },
            });
        }
        self.state.stack.push(batch);
        true
    }

    /// Starts CI bottom-up: a batch starts only once every batch below it has.
    fn start_ci(&mut self) -> bool {
        let depth = self.state.config.depth;
        let testing = self
            .state
            .stack
            .iter()
            .filter(|batch| matches!(batch.phase, BatchPhase::Testing { .. }))
            .count();
        if testing >= depth {
            return false;
        }
        for batch in &mut self.state.stack {
            match &batch.phase {
                BatchPhase::Testing { .. }
                | BatchPhase::Passed { .. }
                | BatchPhase::Landing { .. } => {}
                BatchPhase::Built { tip } => {
                    let tip = tip.clone();
                    batch.phase = BatchPhase::Testing {
                        tip: tip.clone(),
                        started_at: self.now,
                    };
                    self.effects.push(Effect::StartCi {
                        batch: batch.id,
                        tip,
                    });
                    return true;
                }
                BatchPhase::Building | BatchPhase::Failed { .. } | BatchPhase::Triaging { .. } => {
                    return false;
                }
            }
        }
        false
    }
}

/// `parts` contiguous runs of about equal size, the earlier ones no smaller.
fn chunks(prs: Vec<QueuedPr>, parts: usize) -> Vec<Vec<QueuedPr>> {
    let size = prs.len().div_ceil(parts).max(1);
    let mut parts = Vec::new();
    let mut rest = prs;
    while !rest.is_empty() {
        let tail = rest.split_off(size.min(rest.len()));
        parts.push(std::mem::replace(&mut rest, tail));
    }
    parts
}

fn batch_prs(batch: &Batch) -> Vec<BatchPr> {
    batch
        .prs
        .iter()
        .map(|entry| BatchPr {
            pr: entry.pr,
            head: entry.head.clone(),
        })
        .collect()
}
