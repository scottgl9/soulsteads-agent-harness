//! Workflow owner journals reuse session framing and locking, but are never
//! ordinary model sessions. Their durable authority is a single bounded replay.
use super::{
    corrupt, decode_record_line, encode_line, is_harness_id, now_ms, HarnessError, Journal, Record,
    SessionIdentity, SessionLock, SessionStore,
};
use crate::image::is_sha256_hex;
use crate::RunStatus;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

const MAX_BYTES: usize = 128 * 1024;
// v1 follows the route schema's bounds, independently of future Markdown
// syntax or limit changes; historical owner journals keep the v1 contract.
const MAX_STEPS: usize = 32;
const MAX_GATES: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowBinding {
    pub version: u8,
    pub route_sha256: String,
    pub policy_sha256: String,
    pub bindings_sha256: String,
    pub boot_id: String,
    pub started_ms: u64,
    pub expires_ms: u64,
    pub verification: WorkflowVerification,
    pub steps: Vec<WorkflowStep>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowStep {
    pub relative_path: String,
    pub sha256: String,
    pub gates: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkflowVerification {
    #[serde(rename = "reply_contract_only")]
    Reply,
    #[serde(rename = "local_artifact_contract_only")]
    Artifact,
    #[serde(rename = "reply_and_local_artifact_contracts")]
    Mixed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepReservation {
    pub index: usize,
    pub step_sha256: String,
    pub session_id: String,
    pub run_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepDecision {
    pub reservation: StepReservation,
    #[serde(deserialize_with = "deserialize_run_status")]
    pub run_status: RunStatus,
    pub gates: Vec<bool>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub failure: Option<WorkflowFailure>,
}

fn deserialize_run_status<'de, D: Deserializer<'de>>(de: D) -> Result<RunStatus, D::Error> {
    use RunStatus::*;
    match String::deserialize(de)?.as_str() {
        "completed" => Ok(Completed),
        "failed" => Ok(Failed),
        "cancelled" => Ok(Cancelled),
        "timed_out" => Ok(TimedOut),
        "limit_exceeded" => Ok(LimitExceeded),
        "uncertain" => Ok(Uncertain),
        "blocked" => Ok(Blocked),
        _ => Err(serde::de::Error::custom("unknown workflow run status")),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowFailure {
    IncompleteTurn,
    ReplyMismatch,
    ArtifactUnavailable,
    ArtifactSha256Mismatch,
    Cancelled,
    DeadlineExceeded,
}

// Public because Record is public; its containing module has crate visibility.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkflowEvent {
    Started {
        agent_id: String,
        session_id: String,
    },
    Bound {
        binding: WorkflowBinding,
    },
    StepReserved {
        reservation: StepReservation,
    },
    DecisionPrepared {
        decision: StepDecision,
    },
    DecisionConfirmed {
        reservation: StepReservation,
    },
}

pub(super) fn ordinary_refusal() -> HarnessError {
    HarnessError::SessionInvalid("workflow owner journal requires the workflow controller".into())
}

pub(super) fn has_owner_kind(raw: &[u8]) -> bool {
    #[derive(Deserialize)]
    struct Kind {
        kind: String,
    }
    serde_json::from_slice::<Kind>(raw).is_ok_and(|frame| frame.kind == "workflow")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkflowState {
    pub binding: WorkflowBinding,
    pub decisions: Vec<StepDecision>,
    pub pending: Option<StepReservation>,
    prepared: Option<StepDecision>,
}

fn markdown_id(text: &str) -> bool {
    (1..=64).contains(&text.len())
        && text
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

// An inline step is a fragment of one of two fixed entry files. The
// fragment is an ID, never a path to open. Old journals keep Markdown paths.
fn valid_step_location(location: &str) -> bool {
    if let Some((entry, id)) = location.split_once('#') {
        return matches!(entry, "WORKFLOW.yaml" | "WORKFLOW.md") && markdown_id(id);
    }
    location
        .strip_suffix(".md")
        .is_some_and(|path| path.split('/').all(markdown_id))
}

fn validate_binding(binding: &WorkflowBinding) -> Result<(), &'static str> {
    if binding.version != 1 {
        return Err("unsupported workflow binding version");
    }
    if ![
        &binding.route_sha256,
        &binding.policy_sha256,
        &binding.bindings_sha256,
    ]
    .into_iter()
    .all(|digest| is_sha256_hex(digest))
        || !uuid::Uuid::try_parse(&binding.boot_id).is_ok_and(|boot| {
            !boot.is_nil()
                && boot
                    .hyphenated()
                    .to_string()
                    .eq_ignore_ascii_case(&binding.boot_id)
        })
        || binding.started_ms >= binding.expires_ms
        || !(1..=MAX_STEPS).contains(&binding.steps.len())
    {
        return Err("invalid workflow binding");
    }
    // An entry uses one inline list or follows linked documents, never
    // both. Offline status must enforce the same rule as inspection.
    fn fragment_entry(step: &WorkflowStep) -> Option<&str> {
        step.relative_path.split_once('#').map(|(entry, _)| entry)
    }
    let entry = fragment_entry(&binding.steps[0]);
    let mut paths = BTreeSet::new();
    for step in &binding.steps {
        let mut gates = BTreeSet::new();
        if !valid_step_location(&step.relative_path)
            || fragment_entry(step) != entry
            || !paths.insert(&step.relative_path)
            || !is_sha256_hex(&step.sha256)
            || !(1..=MAX_GATES).contains(&step.gates.len())
            || !step
                .gates
                .iter()
                .all(|gate| markdown_id(gate) && gates.insert(gate))
        {
            return Err("invalid or repeated workflow step or gate");
        }
    }
    Ok(())
}

impl WorkflowState {
    /// Exactly one reservation per step, followed by exactly its decision.
    /// A failure is terminal; EOF with a pending reservation is not success.
    fn apply(&mut self, owner: &str, event: WorkflowEvent) -> Result<(), &'static str> {
        let Some(step) = self.binding.steps.get(self.decisions.len()) else {
            return Err("workflow event after completion");
        };
        if self
            .decisions
            .last()
            .is_some_and(|decision| decision.failure.is_some())
        {
            return Err("workflow event after a failed step");
        }
        match event {
            WorkflowEvent::Started { .. } | WorkflowEvent::Bound { .. } => {
                Err("repeated workflow genesis")
            }
            WorkflowEvent::StepReserved { reservation } => {
                if self.pending.is_some()
                    || reservation.index != self.decisions.len()
                    || reservation.step_sha256 != step.sha256
                    || reservation.session_id == reservation.run_id
                    || [&reservation.session_id, &reservation.run_id]
                        .into_iter()
                        .any(|id| {
                            !is_harness_id(id)
                                || id == owner
                                || self.decisions.iter().any(|done| {
                                    id == &done.reservation.session_id
                                        || id == &done.reservation.run_id
                                })
                        })
                {
                    return Err("invalid or repeated workflow step reservation");
                }
                self.pending = Some(reservation);
                Ok(())
            }
            WorkflowEvent::DecisionPrepared { decision } => {
                if self.pending.as_ref() != Some(&decision.reservation) || self.prepared.is_some() {
                    return Err("workflow decision does not identify the pending reservation");
                }
                if !valid_decision(&self.binding, step, &decision) {
                    return Err("workflow decision contradicts its run status or gates");
                }
                self.prepared = Some(decision);
                Ok(())
            }
            WorkflowEvent::DecisionConfirmed { reservation } => {
                if self.prepared.as_ref().map(|decision| &decision.reservation)
                    != Some(&reservation)
                {
                    return Err("workflow confirmation does not identify the prepared decision");
                }
                self.pending = None;
                self.decisions
                    .push(self.prepared.take().expect("matched above"));
                Ok(())
            }
        }
    }
}

fn valid_decision(binding: &WorkflowBinding, step: &WorkflowStep, decision: &StepDecision) -> bool {
    use WorkflowFailure::*;
    let all_checked = decision.gates.len() == step.gates.len();
    let all_passed = decision.gates.iter().all(|passed| *passed);
    let completed = decision.run_status == RunStatus::Completed;
    match decision.failure {
        None => completed && all_checked && all_passed,
        Some(ReplyMismatch) => {
            completed
                && all_checked
                && !all_passed
                && binding.verification != WorkflowVerification::Artifact
        }
        Some(ArtifactUnavailable | ArtifactSha256Mismatch) => {
            completed
                && all_checked
                && !all_passed
                && binding.verification != WorkflowVerification::Reply
        }
        Some(IncompleteTurn) => {
            decision.gates.is_empty()
                && !matches!(
                    decision.run_status,
                    RunStatus::Cancelled | RunStatus::TimedOut
                )
        }
        // The controller can cancel or expire acceptance even when the child
        // finished first. A stop does not admit any gate evidence.
        Some(Cancelled | DeadlineExceeded) => decision.gates.is_empty(),
    }
}

fn require_owner_id(id: &str) -> Result<(), HarnessError> {
    if !is_harness_id(id) {
        return Err(HarnessError::SessionInvalid(
            "invalid workflow owner session id".into(),
        ));
    }
    Ok(())
}

fn check_size(size: usize) -> Result<(), HarnessError> {
    if size > MAX_BYTES {
        return Err(HarnessError::SessionInvalid(
            "workflow journal exceeds its byte limit".into(),
        ));
    }
    Ok(())
}

// Bound the complete run before creating its owner file. This uses the real
// encoder and upper-bounds every byte that will be supplied later by the
// controller: canonical UUIDs, longest enum labels, and false gate booleans.
fn check_future_capacity(
    size: usize,
    from: usize,
    steps: &[WorkflowStep],
) -> Result<(), HarnessError> {
    const ID: &str = "00000000-0000-4000-8000-000000000000";
    let mut size = size;
    for (index, step) in steps.iter().enumerate().skip(from) {
        let reservation = StepReservation {
            index,
            step_sha256: step.sha256.clone(),
            session_id: ID.into(),
            run_id: ID.into(),
        };
        for event in [
            WorkflowEvent::StepReserved {
                reservation: reservation.clone(),
            },
            WorkflowEvent::DecisionPrepared {
                decision: StepDecision {
                    reservation: reservation.clone(),
                    run_status: RunStatus::LimitExceeded,
                    gates: vec![false; step.gates.len()],
                    failure: Some(WorkflowFailure::ArtifactSha256Mismatch),
                },
            },
            WorkflowEvent::DecisionConfirmed { reservation },
        ] {
            size += encode_line(&Record::Workflow { event }, u128::MAX)?.len();
            check_size(size)?;
        }
    }
    Ok(())
}

fn project(bytes: &[u8], agent: &str, owner: &str) -> Result<WorkflowState, HarnessError> {
    require_owner_id(owner)?;
    check_size(bytes.len())?;
    if !bytes.ends_with(b"\n") {
        return Err(HarnessError::SessionInvalid(
            "workflow journal has no complete final frame".into(),
        ));
    }
    let mut state: Option<WorkflowState> = None;
    let mut offset = 0;
    for raw in bytes.split_inclusive(|b| *b == b'\n') {
        let line = decode_record_line(raw, offset)
            .map_err(|_| corrupt(offset, "invalid workflow journal frame"))?
            .ok_or_else(|| corrupt(offset, "incomplete workflow journal frame"))?;
        match line.record {
            Record::Workflow {
                event:
                    WorkflowEvent::Started {
                        agent_id,
                        session_id,
                    },
            } if offset == 0 => {
                check_frame_keys(raw, offset, &["ts_ms", "kind", "event"])?;
                if agent_id != agent {
                    return Err(HarnessError::SessionAgentMismatch);
                }
                if !markdown_id(&agent_id) || session_id != owner {
                    return Err(corrupt(offset, "invalid workflow owner header identity"));
                }
            }
            Record::Workflow { event } if offset != 0 => {
                check_frame_keys(raw, offset, &["ts_ms", "kind", "event"])?;
                match (&mut state, event) {
                    (Some(state), event) => state
                        .apply(owner, event)
                        .map_err(|why| corrupt(offset, why))?,
                    (None, WorkflowEvent::Bound { binding }) => {
                        validate_binding(&binding).map_err(|why| corrupt(offset, why))?;
                        state = Some(WorkflowState {
                            binding,
                            decisions: vec![],
                            pending: None,
                            prepared: None,
                        });
                    }
                    (None, _) => {
                        return Err(corrupt(offset, "workflow binding must precede step events"))
                    }
                }
            }
            _ => return Err(corrupt(offset, "unexpected workflow owner journal record")),
        }
        offset += raw.len();
    }
    state.ok_or_else(|| corrupt(offset, "missing workflow binding"))
}

// Keep ordinary Record/Line decoding backwards compatible. The owner reader
// additionally requires the exact emitted envelope keys; typed decoding above
// already rejects duplicate known keys and the nested workflow schemas are closed.
fn check_frame_keys(raw: &[u8], offset: usize, keys: &[&str]) -> Result<(), HarnessError> {
    let fields: BTreeMap<String, serde::de::IgnoredAny> = serde_json::from_slice(raw)
        .map_err(|_| corrupt(offset, "invalid workflow frame envelope"))?;
    if fields.len() != keys.len() || keys.iter().any(|key| !fields.contains_key(*key)) {
        return Err(corrupt(offset, "unexpected workflow frame envelope fields"));
    }
    Ok(())
}

fn load(
    store: &SessionStore,
    id: &str,
    file: &mut File,
    path: &Path,
) -> Result<(WorkflowState, usize), HarnessError> {
    store.check_link(file, path)?;
    if file.metadata()?.mode() & 0o077 != 0 {
        return Err(HarnessError::SessionInvalid(
            "workflow journal is not private".into(),
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    Ok((project(&bytes, store.agent_id(), id)?, bytes.len()))
}

fn open_error(id: &str, error: std::io::Error) -> HarnessError {
    if error.kind() == ErrorKind::NotFound {
        HarnessError::SessionNotFound(id.into())
    } else {
        error.into()
    }
}

/// Bounded snapshot; never opens a write descriptor, acquires a lock, or repairs a tail.
pub(crate) fn inspect(store: &SessionStore, id: &str) -> Result<WorkflowState, HarnessError> {
    require_owner_id(id)?;
    let store = store.clone().with_single_link(true);
    let path = store.path(id)?;
    let mut file =
        crate::private::open_read(store.home(), &path).map_err(|err| open_error(id, err))?;
    load(&store, id, &mut file, &path).map(|(state, _)| state)
}

/// Owns the ordinary session's exclusive flock from admission through dispatch
/// and decision publication. No other code receives the append descriptor.
pub(crate) struct WorkflowWriter {
    journal: Journal,
    _lock: SessionLock,
    owner: String,
    state: WorkflowState,
    bytes: usize,
    writable: bool,
}

impl WorkflowWriter {
    pub(crate) fn create(
        store: &SessionStore,
        id: &str,
        identity: &SessionIdentity,
        binding: WorkflowBinding,
    ) -> Result<Self, HarnessError> {
        require_owner_id(id)?;
        if identity.workspace.is_some() || !identity.tools.is_empty() {
            return Err(ordinary_refusal());
        }
        let header = Record::Workflow {
            event: WorkflowEvent::Started {
                agent_id: store.agent_id().into(),
                session_id: id.into(),
            },
        };
        let binding = Record::Workflow {
            event: WorkflowEvent::Bound { binding },
        };
        // Preview the same producer's frames using conservative timestamp widths.
        // No owner lock/file is created before this initial state projects.
        let mut preview = encode_line(&header, u128::MAX)?;
        preview.extend(encode_line(&binding, u128::MAX)?);
        let state = project(&preview, store.agent_id(), id)?;
        check_future_capacity(preview.len(), 0, &state.binding.steps)?;
        let store = store.clone().with_single_link(true);
        let lock = store.lock_session(id, true)?;
        let journal = store.publish_session_records(id, &header, &[binding])?;
        let bytes = journal
            .file
            .lock()
            .map_err(|_| HarnessError::Journal("journal writer poisoned".into()))?
            .metadata()?
            .len() as usize;
        Ok(Self {
            journal,
            _lock: lock,
            owner: id.into(),
            state,
            bytes,
            writable: true,
        })
    }

    pub(crate) fn open(store: &SessionStore, id: &str) -> Result<Self, HarnessError> {
        require_owner_id(id)?;
        let store = store.clone().with_single_link(true);
        let path = store.path(id)?;
        let lock = store.lock_session(id, true)?;
        let mut file = crate::private::open_read_append(store.home(), &path)
            .map_err(|err| open_error(id, err))?;
        let (state, bytes) = load(&store, id, &mut file, &path)?;
        if state.pending.is_none()
            && state
                .decisions
                .last()
                .is_none_or(|decision| decision.failure.is_none())
        {
            check_future_capacity(bytes, state.decisions.len(), &state.binding.steps)?;
        }
        // Confirm any fully observed confirmation frame on the writer's
        // descriptor before it can authorize the next dispatch after restart.
        file.sync_data()?;
        let journal = Journal {
            file: std::sync::Arc::new(std::sync::Mutex::new(file)),
            path,
        };
        Ok(Self {
            journal,
            _lock: lock,
            owner: id.into(),
            state,
            bytes,
            writable: true,
        })
    }

    pub(crate) fn state(&self) -> &WorkflowState {
        &self.state
    }

    pub(crate) fn reserve(&mut self, reservation: StepReservation) -> Result<(), HarnessError> {
        self.append(WorkflowEvent::StepReserved { reservation })
    }

    #[cfg(test)]
    fn decide(&mut self, decision: StepDecision) -> Result<(), HarnessError> {
        self.publish_decision(decision, || true).map(|_| ())
    }

    /// A prepared record contains the gate evidence but never advances the
    /// cursor. Emit its confirmation only after that exact record has synced
    /// and the controller admits it against the original deadline. There is
    /// no second namespace publication and no inference at this boundary.
    pub(crate) fn publish_decision(
        &mut self,
        decision: StepDecision,
        admit: impl FnOnce() -> bool,
    ) -> Result<bool, HarnessError> {
        let reservation = decision.reservation.clone();
        self.append(WorkflowEvent::DecisionPrepared { decision })?;
        self.append_if(WorkflowEvent::DecisionConfirmed { reservation }, admit)
    }

    fn append(&mut self, event: WorkflowEvent) -> Result<(), HarnessError> {
        self.append_if(event, || true).map(|_| ())
    }

    fn append_if(
        &mut self,
        event: WorkflowEvent,
        admit: impl FnOnce() -> bool,
    ) -> Result<bool, HarnessError> {
        if !self.writable {
            return Err(HarnessError::Journal(
                "workflow writer stopped after a failed append".into(),
            ));
        }
        let mut next = self.state.clone();
        next.apply(&self.owner, event.clone())
            .map_err(|why| HarnessError::SessionInvalid(why.into()))?;
        let bytes = encode_line(&Record::Workflow { event }, now_ms())?;
        check_size(self.bytes + bytes.len())?;
        // A write or fsync error may leave uncertain bytes. Do not attempt
        // another append through this writer, even if the caller ignores it.
        self.writable = false;
        if !admit() {
            return Ok(false);
        }
        self.journal.append_encoded(&bytes)?;
        self.writable = true;
        self.bytes += bytes.len();
        self.state = next;
        Ok(true)
    }
}

#[cfg(test)]
mod tests;
