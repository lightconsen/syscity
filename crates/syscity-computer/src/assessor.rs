//! Lightweight goal-level Assessor: checklist plus evidence gate.
//!
//! Single-step verification answers "did this action take effect?". It does
//! not answer "does the evidence cover every requirement the user gave?".
//! This module adds that goal-level question without turning into a second
//! agent: an assessor has no tools, runs only for goal/long runs when enabled,
//! and its output is validated by the orchestrator before a run may finish.
//!
//! The orchestrator never trusts a model's claim on its own. Every
//! `satisfied` requirement must cite at least one eligible evidence reference
//! belonging to the current run, and unresolved uncertainty/cleanup/approval
//! blockers prevent an overall `satisfied` verdict.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::types::{ActionEffect, CleanupState, DeliveryDisposition, ObservationBinding};
use crate::use_loop::{StepRecord, StepVerification};

/// Whether the optional goal-level assessor runs for a given run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AssessorConfig {
    /// Off by default: enabling it makes completion depend on a configured
    /// assessor model and on eligible evidence.
    pub enabled: bool,
    /// Minimum completed steps before the completion gate runs. Default 0
    /// assesses even an immediate `Done` claim; ordinary chat never reaches
    /// this gate, so only goal runs pay for it.
    pub min_steps: usize,
    /// Optional provider name from `[model_router.providers]`. When set, the
    /// provider must exist and the assessor model resolves against it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Optional concrete model id for the assessor. Missing/empty leaves the
    /// assessor without a model, so it reports `unknown` and never accepts a
    /// completion (the conservative no-model fallback).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl AssessorConfig {
    /// Whether a run with `steps` completed steps should assess completion.
    pub fn should_assess(&self, steps: usize) -> bool {
        self.enabled && steps >= self.min_steps
    }
}

/// One explicit requirement extracted from the user's goal or steer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Requirement {
    pub id: String,
    pub text: String,
}

/// What the assessor concluded about one requirement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequirementStatus {
    /// Evidence in this run supports the requirement.
    Satisfied,
    /// Evidence establishes the requirement was not met.
    Unmet,
    /// Nothing established either way.
    Unknown,
}

/// The goal-level verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssessmentOverall {
    Satisfied,
    Unmet,
    Unknown,
}

/// Per-requirement typed result with validated evidence references.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequirementResult {
    pub id: String,
    pub text: String,
    pub status: RequirementStatus,
    #[serde(default)]
    pub evidence_refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Raw proposal returned by an assessor model. The orchestrator validates
/// every field before accepting it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssessmentProposal {
    pub requirements: Vec<RequirementResult>,
    pub overall: AssessmentOverall,
    #[serde(default)]
    pub needs_replan: bool,
}

/// What the orchestrator should do when the model claims completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateAction {
    /// Every requirement is covered by eligible evidence and no blocker is
    /// outstanding: a `Done` decision may complete the run.
    AcceptDone,
    /// Cleanup/uncertainty/failed-step blockers require more observation or
    /// cleanup before completion can be accepted.
    Continue,
    /// Requirements are missing, unmet, unknown, or cite invalid evidence.
    Replan,
    /// An unanswered question or pending approval needs a person.
    AskHuman,
}

/// Validated assessment persisted with the run and its outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assessment {
    pub requirements: Vec<RequirementResult>,
    pub overall: AssessmentOverall,
    #[serde(default)]
    pub needs_replan: bool,
    #[serde(default)]
    pub blockers: Vec<String>,
    #[serde(default)]
    pub reasons: Vec<String>,
    /// Set only by orchestrator validation, never copied from the model.
    #[serde(default)]
    pub accepted_done: bool,
    /// The gate's recommended next step when completion is rejected.
    #[serde(default = "default_gate_action")]
    pub gate_action: GateAction,
}

fn default_gate_action() -> GateAction {
    GateAction::Replan
}

/// Inputs the orchestrator knows about that are not in the step history.
#[derive(Debug, Clone, Default)]
pub struct RunBlockers {
    /// Questions the assistant asked that the user has not answered.
    pub unanswered_questions: Vec<String>,
    /// Approvals/asks still pending.
    pub pending_approvals: Vec<String>,
}

/// One piece of evidence the assessor may cite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceRef {
    pub id: String,
    pub kind: EvidenceKind,
    pub step: usize,
    /// Only eligible evidence can satisfy a requirement.
    pub eligible: bool,
    pub summary: String,
}

/// Where an evidence reference came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    Step,
    Evidence,
    Observation,
    Screenshot,
}

/// Tool-free input handed to an assessor model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssessmentRequest {
    pub goal: String,
    pub requirements: Vec<Requirement>,
    pub evidence: Vec<EvidenceRef>,
    pub blockers: Vec<String>,
}

/// A model that reviews evidence and proposes requirement statuses.
///
/// It has no tools and returns only a proposal; [`validate_proposal`] decides
/// whether the proposal can be accepted.
#[async_trait]
pub trait AssessmentModel: Send + Sync {
    async fn assess(&self, request: &AssessmentRequest) -> Result<AssessmentProposal, String>;
}

/// Extracts explicit requirements from the goal and later steers.
pub trait RequirementExtractor: Send + Sync {
    fn extract(&self, goal: &str, steers: &[String]) -> Vec<Requirement>;
}

/// Default checklist extraction: split on newlines, semicolons and full
/// stops, keeping each clause as an explicit requirement. A planner or model
/// can replace this via [`Assessor::with_requirements`].
#[derive(Debug, Clone, Default)]
pub struct HeuristicRequirementExtractor;

impl RequirementExtractor for HeuristicRequirementExtractor {
    fn extract(&self, goal: &str, steers: &[String]) -> Vec<Requirement> {
        let mut texts = Vec::new();
        for raw in std::iter::once(goal).chain(steers.iter().map(String::as_str)) {
            for piece in raw.split(['\n', ';', '；', '。']) {
                let trimmed = piece.trim().trim_start_matches(['-', '*', '•']).trim();
                if !trimmed.is_empty() && !texts.iter().any(|t| t == trimmed) {
                    texts.push(trimmed.to_string());
                }
            }
        }
        texts
            .into_iter()
            .take(24)
            .enumerate()
            .map(|(index, text)| Requirement {
                id: format!("req-{}", index + 1),
                text,
            })
            .collect()
    }
}

/// Evidence collected from the current run plus derived/external blockers.
#[derive(Debug, Clone, Default)]
pub struct EvidenceCatalog {
    refs: BTreeMap<String, EvidenceRef>,
    blockers: Vec<String>,
    needs_human: bool,
    needs_continue: bool,
}

impl EvidenceCatalog {
    /// Build the catalog from current-run step history only.
    ///
    /// History from other turns or older step_details is never passed here,
    /// so references to it cannot validate.
    pub fn from_history(history: &[StepRecord], external: &RunBlockers) -> Self {
        let mut catalog = Self::default();
        for record in history {
            let evidence = record.result.evidence.as_ref();
            let eligible = step_is_eligible(record);
            let summary = record.result.message.clone();
            let step = record.step;
            catalog.insert(EvidenceRef {
                id: format!("step-{step}"),
                kind: EvidenceKind::Step,
                step,
                eligible,
                summary: summary.clone(),
            });
            if evidence.is_some() {
                catalog.insert(EvidenceRef {
                    id: format!("evidence-{step}"),
                    kind: EvidenceKind::Evidence,
                    step,
                    eligible,
                    summary: summary.clone(),
                });
            }
            if let Some(obs) = evidence.and_then(|e| e.observation.as_ref()) {
                catalog.insert_observation(step, eligible, obs);
            }
            if screenshot_present(record.screenshot_before.as_ref()) {
                catalog.insert(EvidenceRef {
                    id: format!("screenshot-{step}-before"),
                    kind: EvidenceKind::Screenshot,
                    step,
                    eligible,
                    summary: format!("before frame for step {step}"),
                });
            }
            if screenshot_present(record.screenshot_after.as_ref()) {
                catalog.insert(EvidenceRef {
                    id: format!("screenshot-{step}-after"),
                    kind: EvidenceKind::Screenshot,
                    step,
                    eligible,
                    summary: format!("after frame for step {step}"),
                });
            }
            catalog.blockers_from_step(record);
        }
        catalog.apply_external(external);
        catalog.finalize_blockers(history);
        catalog
    }

    fn insert(&mut self, item: EvidenceRef) {
        self.refs.entry(item.id.clone()).or_insert(item);
    }

    fn insert_observation(&mut self, step: usize, eligible: bool, obs: &ObservationBinding) {
        let summary = format!("observation seq {}", obs.observation_seq);
        if let Some(snapshot) = obs.snapshot_id {
            self.insert(EvidenceRef {
                id: format!("obs-{snapshot}"),
                kind: EvidenceKind::Observation,
                step,
                eligible,
                summary: summary.clone(),
            });
        }
        if obs.observation_seq > 0 {
            self.insert(EvidenceRef {
                id: format!("obs-seq-{}", obs.observation_seq),
                kind: EvidenceKind::Observation,
                step,
                eligible,
                summary,
            });
        }
    }

    fn blockers_from_step(&mut self, record: &StepRecord) {
        let Some(evidence) = record.result.evidence.as_ref() else {
            return;
        };
        if let Some(cleanup) = evidence.cleanup {
            if !cleanup.permits_input() {
                self.needs_continue = true;
            }
        }
        if is_uncertain_evidence(evidence) {
            self.needs_continue = true;
        }
        if let Some(refusal) = evidence.preflight_refusal.as_ref() {
            let code = refusal.code.to_ascii_lowercase();
            if code.contains("approval") || code.contains("ask") {
                self.needs_human = true;
            }
        }
    }

    fn apply_external(&mut self, external: &RunBlockers) {
        if !external.unanswered_questions.is_empty() {
            self.needs_human = true;
            for question in &external.unanswered_questions {
                self.blockers
                    .push(format!("unanswered question: {question}"));
            }
        }
        if !external.pending_approvals.is_empty() {
            self.needs_human = true;
            for approval in &external.pending_approvals {
                self.blockers.push(format!("pending approval: {approval}"));
            }
        }
    }

    fn finalize_blockers(&mut self, history: &[StepRecord]) {
        let mut pending_cleanup = false;
        let mut uncertain_step: Option<usize> = None;
        for record in history {
            if let Some(evidence) = record.result.evidence.as_ref() {
                match evidence.cleanup {
                    Some(CleanupState::Pending | CleanupState::Failed | CleanupState::Unknown) => {
                        pending_cleanup = true;
                    }
                    Some(CleanupState::NotNeeded | CleanupState::Completed) => {
                        pending_cleanup = false;
                    }
                    None => {}
                }
                if is_uncertain_evidence(evidence) {
                    uncertain_step = Some(record.step);
                } else if uncertain_step.is_some() && step_is_eligible(record) {
                    uncertain_step = None;
                }
            } else if uncertain_step.is_some() && step_is_eligible(record) {
                uncertain_step = None;
            }
        }
        if pending_cleanup {
            self.needs_continue = true;
            self.blockers
                .push("held input cleanup is pending or failed".to_string());
        }
        if let Some(step) = uncertain_step {
            self.needs_continue = true;
            self.blockers.push(format!(
                "step {step} left an uncertain mutation that has not been re-observed"
            ));
        }
        if let Some(last) = history.last() {
            if last.verification == StepVerification::Failed {
                self.needs_continue = true;
                self.blockers
                    .push(format!("last step {} failed verification", last.step));
            } else if last.verification == StepVerification::Unverifiable && !step_is_eligible(last)
            {
                self.needs_continue = true;
                self.blockers
                    .push(format!("last step {} could not be verified", last.step));
            }
        }
    }

    /// All evidence references keyed by id.
    pub fn refs(&self) -> &BTreeMap<String, EvidenceRef> {
        &self.refs
    }

    /// Whether a reference exists and is eligible.
    pub fn is_eligible(&self, id: &str) -> bool {
        self.refs.get(id).map(|r| r.eligible).unwrap_or(false)
    }
}

fn step_is_eligible(record: &StepRecord) -> bool {
    if record.verification == StepVerification::Failed {
        return false;
    }
    if record.verification == StepVerification::Verified {
        return true;
    }
    record
        .result
        .evidence
        .as_ref()
        .map(|e| {
            e.effect == ActionEffect::Confirmed
                && !is_uncertain_evidence(e)
                && e.delivery != DeliveryDisposition::NotDelivered
        })
        .unwrap_or(false)
}

fn is_uncertain_evidence(e: &crate::types::ActionEvidence) -> bool {
    e.delivery == DeliveryDisposition::DeliveryUncertain
        || e.effect == ActionEffect::Partial
        || (e.mutation_may_have_occurred == Some(true)
            && matches!(e.effect, ActionEffect::Unverifiable | ActionEffect::Partial))
}

fn screenshot_present(screenshot: Option<&crate::types::Screenshot>) -> bool {
    screenshot
        .map(|s| !s.base64.is_empty() || s.file_path.is_some())
        .unwrap_or(false)
}

/// The gate that reviews proposed completion.
#[derive(Clone)]
pub struct Assessor {
    config: AssessorConfig,
    model: Option<Arc<dyn AssessmentModel>>,
    extractor: Arc<dyn RequirementExtractor>,
    requirements: Option<Vec<Requirement>>,
}

impl std::fmt::Debug for Assessor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Assessor")
            .field("config", &self.config)
            .field("has_model", &self.model.is_some())
            .field("has_fixed_requirements", &self.requirements.is_some())
            .finish()
    }
}

impl Assessor {
    /// Build an assessor. With no model it reports only `unknown` and never
    /// accepts completion (the plan's no-LLM fallback).
    pub fn new(config: AssessorConfig) -> Self {
        Self {
            config,
            model: None,
            extractor: Arc::new(HeuristicRequirementExtractor),
            requirements: None,
        }
    }

    /// Supply the model that proposes requirement coverage.
    pub fn with_model(mut self, model: Arc<dyn AssessmentModel>) -> Self {
        self.model = Some(model);
        self
    }

    /// Supply a planner/extractor for the requirement checklist.
    pub fn with_extractor(mut self, extractor: Arc<dyn RequirementExtractor>) -> Self {
        self.extractor = extractor;
        self
    }

    /// Use an explicit checklist (for example one produced by a planner).
    pub fn with_requirements(mut self, requirements: Vec<Requirement>) -> Self {
        self.requirements = Some(requirements);
        self
    }

    /// The assessor configuration.
    pub fn config(&self) -> &AssessorConfig {
        &self.config
    }

    /// Whether a run with this many completed steps should be assessed.
    pub fn should_assess(&self, steps: usize) -> bool {
        self.config.should_assess(steps)
    }

    /// Extract the requirement checklist for a goal and its steers.
    pub fn requirements(&self, goal: &str, steers: &[String]) -> Vec<Requirement> {
        match &self.requirements {
            Some(fixed) => fixed.clone(),
            None => self.extractor.extract(goal, steers),
        }
    }

    /// Assess completion against current-run evidence and blockers.
    pub async fn assess(
        &self,
        goal: &str,
        steers: &[String],
        history: &[StepRecord],
        blockers: &RunBlockers,
    ) -> Assessment {
        let requirements = self.requirements(goal, steers);
        let catalog = EvidenceCatalog::from_history(history, blockers);
        let request = AssessmentRequest {
            goal: goal.to_string(),
            requirements: requirements.clone(),
            evidence: catalog.refs().values().cloned().collect(),
            blockers: catalog.blockers.clone(),
        };
        let Some(model) = self.model.as_ref() else {
            return unassessed(
                &requirements,
                &catalog,
                "no assessor model configured; completion cannot be verified",
            );
        };
        match model.assess(&request).await {
            Ok(proposal) => validate_proposal(&requirements, proposal, &catalog),
            Err(error) => {
                unassessed(&requirements, &catalog, &format!("assessor model failed: {error}"))
            }
        }
    }
}

/// Validate a model proposal against the requirement checklist and the
/// current run's evidence catalog. This is the orchestrator's security gate:
/// the model's statuses are advisory until they pass it.
pub fn validate_proposal(
    requirements: &[Requirement],
    proposal: AssessmentProposal,
    catalog: &EvidenceCatalog,
) -> Assessment {
    let mut reasons = Vec::new();
    let mut validated = Vec::with_capacity(requirements.len());
    let mut seen: HashSet<String> = HashSet::new();
    let mut duplicate = false;

    for requirement in requirements {
        let matches: Vec<&RequirementResult> = proposal
            .requirements
            .iter()
            .filter(|r| r.id == requirement.id)
            .collect();
        if matches.len() > 1 {
            duplicate = true;
            reasons.push(format!("requirement {} was reported more than once", requirement.id));
        }
        let Some(proposed) = matches.first() else {
            reasons.push(format!("requirement {} was not assessed", requirement.id));
            validated.push(RequirementResult {
                id: requirement.id.clone(),
                text: requirement.text.clone(),
                status: RequirementStatus::Unknown,
                evidence_refs: Vec::new(),
                note: Some("missing from assessor output".to_string()),
            });
            continue;
        };
        seen.insert(requirement.id.clone());

        let mut row = RequirementResult {
            id: requirement.id.clone(),
            text: requirement.text.clone(),
            status: proposed.status,
            evidence_refs: proposed.evidence_refs.clone(),
            note: proposed.note.clone(),
        };
        let mut invalid_ref = false;
        let mut eligible_refs = 0usize;
        for reference in &row.evidence_refs {
            match catalog.refs().get(reference) {
                Some(evidence) if evidence.eligible => eligible_refs += 1,
                Some(_) => {
                    invalid_ref = true;
                    reasons.push(format!(
                        "requirement {} cites ineligible evidence {reference}",
                        requirement.id
                    ));
                }
                None => {
                    invalid_ref = true;
                    reasons.push(format!(
                        "requirement {} cites unknown evidence {reference}",
                        requirement.id
                    ));
                }
            }
        }
        if invalid_ref {
            row.status = RequirementStatus::Unknown;
            row.note = Some("cited evidence is not valid for this run".to_string());
        } else if row.status == RequirementStatus::Satisfied && eligible_refs == 0 {
            row.status = RequirementStatus::Unknown;
            row.note = Some("no eligible evidence was cited".to_string());
            reasons.push(format!(
                "requirement {} claimed satisfied without eligible evidence",
                requirement.id
            ));
        }
        validated.push(row);
    }

    for proposed in &proposal.requirements {
        if !seen.contains(&proposed.id) && !requirements.iter().any(|r| r.id == proposed.id) {
            reasons.push(format!("assessor reported unknown requirement {}", proposed.id));
        }
    }
    if duplicate {
        reasons.push("duplicate requirement ids in assessor output".to_string());
    }

    let all_satisfied = !validated.is_empty()
        && validated
            .iter()
            .all(|r| r.status == RequirementStatus::Satisfied);
    let proposal_consistent = proposal.overall == AssessmentOverall::Satisfied
        && proposal.requirements.len() == requirements.len()
        && !proposal.needs_replan;
    let accepted_done =
        all_satisfied && catalog.blockers.is_empty() && reasons.is_empty() && proposal_consistent;
    if !accepted_done && reasons.is_empty() && catalog.blockers.is_empty() {
        if proposal.overall != AssessmentOverall::Satisfied {
            reasons
                .push(format!("assessor reported overall {:?}, not satisfied", proposal.overall));
        } else if proposal.needs_replan {
            reasons.push("assessor requested a replan".to_string());
        } else if !all_satisfied {
            reasons.push("not every requirement is satisfied".to_string());
        }
    }
    let overall = if accepted_done {
        AssessmentOverall::Satisfied
    } else if validated
        .iter()
        .any(|r| r.status == RequirementStatus::Unmet)
        || (proposal.overall == AssessmentOverall::Satisfied && !catalog.blockers.is_empty())
    {
        AssessmentOverall::Unmet
    } else {
        AssessmentOverall::Unknown
    };
    let needs_replan = !accepted_done;
    let gate_action = if accepted_done {
        GateAction::AcceptDone
    } else if catalog.needs_human {
        GateAction::AskHuman
    } else if catalog.needs_continue {
        GateAction::Continue
    } else {
        GateAction::Replan
    };

    Assessment {
        requirements: validated,
        overall,
        needs_replan,
        blockers: catalog.blockers.clone(),
        reasons,
        accepted_done,
        gate_action,
    }
}

fn unassessed(requirements: &[Requirement], catalog: &EvidenceCatalog, reason: &str) -> Assessment {
    let rows = requirements
        .iter()
        .map(|r| RequirementResult {
            id: r.id.clone(),
            text: r.text.clone(),
            status: RequirementStatus::Unknown,
            evidence_refs: Vec::new(),
            note: Some(reason.to_string()),
        })
        .collect();
    let gate_action = if catalog.needs_human {
        GateAction::AskHuman
    } else if catalog.needs_continue {
        GateAction::Continue
    } else {
        GateAction::Replan
    };
    Assessment {
        requirements: rows,
        overall: AssessmentOverall::Unknown,
        needs_replan: true,
        blockers: catalog.blockers.clone(),
        reasons: vec![reason.to_string()],
        accepted_done: false,
        gate_action,
    }
}

/// Build a one-line rejection message for a run that may not complete.
pub fn rejection_message(assessment: &Assessment) -> String {
    let mut parts = Vec::new();
    if !assessment.reasons.is_empty() {
        parts.push(assessment.reasons.join("; "));
    }
    if !assessment.blockers.is_empty() {
        parts.push(format!("blockers: {}", assessment.blockers.join("; ")));
    }
    if parts.is_empty() {
        parts.push("completion is not supported by eligible evidence".to_string());
    }
    format!(
        "completion rejected by assessor ({:?}); {}",
        assessment.gate_action,
        parts.join("; ")
    )
}

/// A tiny mock model for tests and callers that want deterministic behavior:
/// mark the given requirement ids satisfied citing the given evidence, or
/// mark them unknown.
#[derive(Debug, Clone, Default)]
pub struct MockAssessorModel {
    /// requirement id -> status and evidence refs
    statuses: Vec<(String, RequirementStatus, Vec<String>)>,
    overall: Option<AssessmentOverall>,
    needs_replan: bool,
}

impl MockAssessorModel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn satisfy(mut self, id: impl Into<String>, refs: Vec<String>) -> Self {
        self.statuses
            .push((id.into(), RequirementStatus::Satisfied, refs));
        self
    }

    pub fn set(
        mut self,
        id: impl Into<String>,
        status: RequirementStatus,
        refs: Vec<String>,
    ) -> Self {
        self.statuses.push((id.into(), status, refs));
        self
    }

    pub fn overall(mut self, overall: AssessmentOverall) -> Self {
        self.overall = Some(overall);
        self
    }

    pub fn needs_replan(mut self, needs_replan: bool) -> Self {
        self.needs_replan = needs_replan;
        self
    }
}

#[async_trait]
impl AssessmentModel for MockAssessorModel {
    async fn assess(&self, request: &AssessmentRequest) -> Result<AssessmentProposal, String> {
        let mut rows = Vec::new();
        for requirement in &request.requirements {
            if let Some((_, status, refs)) = self
                .statuses
                .iter()
                .find(|(id, _, _)| id == &requirement.id)
            {
                rows.push(RequirementResult {
                    id: requirement.id.clone(),
                    text: requirement.text.clone(),
                    status: *status,
                    evidence_refs: refs.clone(),
                    note: None,
                });
            } else {
                rows.push(RequirementResult {
                    id: requirement.id.clone(),
                    text: requirement.text.clone(),
                    status: RequirementStatus::Unknown,
                    evidence_refs: Vec::new(),
                    note: Some("mock left requirement unknown".to_string()),
                });
            }
        }
        let overall = self.overall.unwrap_or_else(|| {
            let all = !rows.is_empty()
                && rows
                    .iter()
                    .all(|r| r.status == RequirementStatus::Satisfied);
            if all && !self.needs_replan {
                AssessmentOverall::Satisfied
            } else {
                AssessmentOverall::Unknown
            }
        });
        Ok(AssessmentProposal {
            requirements: rows,
            overall,
            needs_replan: self.needs_replan,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ActionResult, DesktopAction, Rung};

    fn step(
        number: usize,
        message: &str,
        verification: StepVerification,
        evidence: Option<crate::types::ActionEvidence>,
    ) -> StepRecord {
        StepRecord {
            step: number,
            action: DesktopAction::ReadUiTree { app: None },
            result: ActionResult {
                success: verification != StepVerification::Failed,
                message: message.to_string(),
                screenshot_after: None,
                data: None,
                evidence,
            },
            verification,
            screenshot_before: None,
            screenshot_after: None,
            snapshots_taken: 0,
            sensitive: false,
            aim_missed: None,
        }
    }

    fn confirmed(observation: Option<ObservationBinding>) -> crate::types::ActionEvidence {
        let mut evidence =
            crate::types::ActionEvidence::new(Rung::AxAction, ActionEffect::Confirmed)
                .with_delivery(DeliveryDisposition::DeliveredVerified)
                .with_dispatched(true)
                .with_native_backend("test_backend");
        if let Some(binding) = observation {
            evidence = evidence.with_observation(Some(binding), 1);
        }
        evidence
    }

    fn config() -> AssessorConfig {
        AssessorConfig {
            enabled: true,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn heuristic_extracts_explicit_clauses_but_not_file_dots() {
        let extractor = HeuristicRequirementExtractor;
        let reqs = extractor.extract(
            "save the file as hello.txt; click Submit。不要关闭浏览器",
            &["keep the path unchanged".to_string()],
        );
        assert_eq!(reqs.len(), 4);
        assert_eq!(reqs[0].text, "save the file as hello.txt");
        assert_eq!(reqs[1].text, "click Submit");
        assert_eq!(reqs[2].text, "不要关闭浏览器");
        assert_eq!(reqs[3].text, "keep the path unchanged");
    }

    #[tokio::test]
    async fn config_gate_does_not_run_when_disabled_and_honours_min_steps() {
        let disabled = AssessorConfig::default();
        assert!(!disabled.should_assess(5));
        assert!(config().should_assess(0));
        assert!(config().should_assess(1));
        let long_only = AssessorConfig {
            enabled: true,
            min_steps: 2,
            ..Default::default()
        };
        assert!(!long_only.should_assess(1));
        assert!(long_only.should_assess(2));
    }

    #[tokio::test]
    async fn model_claim_without_evidence_is_rejected() {
        let history = vec![step(
            0,
            "clicked submit",
            StepVerification::Verified,
            Some(confirmed(None)),
        )];
        let model = MockAssessorModel::new()
            .satisfy("req-1", vec![])
            .overall(AssessmentOverall::Satisfied);
        let assessor = Assessor::new(config()).with_model(Arc::new(model));
        let assessment = assessor
            .assess("save the file as hello.txt", &[], &history, &RunBlockers::default())
            .await;
        assert!(!assessment.accepted_done);
        assert_eq!(assessment.overall, AssessmentOverall::Unknown);
        assert_eq!(assessment.gate_action, GateAction::Replan);
        assert!(assessment.requirements[0].evidence_refs.is_empty());
        assert!(assessment
            .reasons
            .iter()
            .any(|r| r.contains("without eligible evidence")));
    }

    #[tokio::test]
    async fn forged_observation_reference_is_rejected() {
        let history = vec![step(
            0,
            "clicked submit",
            StepVerification::Verified,
            Some(confirmed(Some(ObservationBinding {
                snapshot_id: Some(7),
                observation_seq: 2,
                ..Default::default()
            }))),
        )];
        let model = MockAssessorModel::new()
            .satisfy("req-1", vec!["obs-999".to_string()])
            .overall(AssessmentOverall::Satisfied);
        let assessor = Assessor::new(config()).with_model(Arc::new(model));
        let assessment = assessor
            .assess("save the file as hello.txt", &[], &history, &RunBlockers::default())
            .await;
        assert!(!assessment.accepted_done);
        assert_eq!(assessment.requirements[0].status, RequirementStatus::Unknown);
        assert!(assessment
            .reasons
            .iter()
            .any(|r| r.contains("unknown evidence obs-999")));
    }

    #[tokio::test]
    async fn real_verified_observation_passes_checklist() {
        let history = vec![step(
            0,
            "saved hello.txt",
            StepVerification::Verified,
            Some(confirmed(Some(ObservationBinding {
                snapshot_id: Some(7),
                observation_seq: 2,
                ..Default::default()
            }))),
        )];
        let model = MockAssessorModel::new()
            .satisfy("req-1", vec!["step-0".to_string(), "obs-7".to_string()])
            .overall(AssessmentOverall::Satisfied);
        let assessor = Assessor::new(config()).with_model(Arc::new(model));
        let assessment = assessor
            .assess("save the file as hello.txt", &[], &history, &RunBlockers::default())
            .await;
        assert!(assessment.accepted_done);
        assert_eq!(assessment.overall, AssessmentOverall::Satisfied);
        assert_eq!(assessment.gate_action, GateAction::AcceptDone);
    }

    #[tokio::test]
    async fn unmet_requirement_prevents_satisfied_overall() {
        let history = vec![step(
            0,
            "clicked submit",
            StepVerification::Verified,
            Some(confirmed(None)),
        )];
        let model = MockAssessorModel::new()
            .satisfy("req-1", vec!["step-0".to_string()])
            .set("req-2", RequirementStatus::Unmet, vec![])
            .overall(AssessmentOverall::Satisfied);
        let assessor = Assessor::new(config())
            .with_requirements(vec![
                Requirement {
                    id: "req-1".into(),
                    text: "click Submit".into(),
                },
                Requirement {
                    id: "req-2".into(),
                    text: "confirm the dialog".into(),
                },
            ])
            .with_model(Arc::new(model));
        let assessment = assessor
            .assess("click Submit; confirm the dialog", &[], &history, &RunBlockers::default())
            .await;
        assert!(!assessment.accepted_done);
        assert_eq!(assessment.overall, AssessmentOverall::Unmet);
        assert_eq!(assessment.requirements[1].status, RequirementStatus::Unmet);
    }

    #[tokio::test]
    async fn missing_requirement_in_model_output_is_rejected() {
        let history = vec![step(
            0,
            "clicked submit",
            StepVerification::Verified,
            Some(confirmed(None)),
        )];
        let requirements = vec![
            Requirement {
                id: "req-1".into(),
                text: "click Submit".into(),
            },
            Requirement {
                id: "req-2".into(),
                text: "confirm the dialog".into(),
            },
        ];
        let catalog = EvidenceCatalog::from_history(&history, &RunBlockers::default());
        let proposal = AssessmentProposal {
            requirements: vec![RequirementResult {
                id: "req-1".into(),
                text: "click Submit".into(),
                status: RequirementStatus::Satisfied,
                evidence_refs: vec!["step-0".into()],
                note: None,
            }],
            overall: AssessmentOverall::Satisfied,
            needs_replan: false,
        };
        let assessment = validate_proposal(&requirements, proposal, &catalog);
        assert!(!assessment.accepted_done);
        assert_eq!(assessment.requirements[1].status, RequirementStatus::Unknown);
        assert!(assessment
            .reasons
            .iter()
            .any(|r| r.contains("was not assessed")));
    }

    #[tokio::test]
    async fn uncertain_mutation_blocks_done_even_with_model_claim() {
        let uncertain = crate::types::ActionEvidence::new(Rung::Pixel, ActionEffect::Unverifiable)
            .with_uncertain_mutation(None)
            .with_cleanup(CleanupState::Pending);
        let history = vec![step(
            0,
            "click may have fired",
            StepVerification::Unverifiable,
            Some(uncertain),
        )];
        let model = MockAssessorModel::new()
            .satisfy("req-1", vec!["step-0".to_string()])
            .overall(AssessmentOverall::Satisfied);
        let assessor = Assessor::new(config()).with_model(Arc::new(model));
        let assessment = assessor
            .assess("click Submit", &[], &history, &RunBlockers::default())
            .await;
        assert!(!assessment.accepted_done);
        assert_eq!(assessment.gate_action, GateAction::Continue);
        assert!(assessment
            .blockers
            .iter()
            .any(|b| b.contains("uncertain mutation")));
        assert!(assessment.blockers.iter().any(|b| b.contains("cleanup")));
    }

    #[tokio::test]
    async fn pending_approval_asks_human() {
        let history = vec![step(
            0,
            "clicked submit",
            StepVerification::Verified,
            Some(confirmed(None)),
        )];
        let model = MockAssessorModel::new()
            .satisfy("req-1", vec!["step-0".to_string()])
            .overall(AssessmentOverall::Satisfied);
        let assessor = Assessor::new(config()).with_model(Arc::new(model));
        let blockers = RunBlockers {
            unanswered_questions: Vec::new(),
            pending_approvals: vec!["delete file".to_string()],
        };
        let assessment = assessor
            .assess("click Submit", &[], &history, &blockers)
            .await;
        assert!(!assessment.accepted_done);
        assert_eq!(assessment.gate_action, GateAction::AskHuman);
    }

    #[tokio::test]
    async fn no_model_reports_unknown_and_cannot_accept() {
        let history = vec![step(
            0,
            "clicked submit",
            StepVerification::Verified,
            Some(confirmed(None)),
        )];
        let assessor = Assessor::new(config());
        let assessment = assessor
            .assess("click Submit", &[], &history, &RunBlockers::default())
            .await;
        assert!(!assessment.accepted_done);
        assert_eq!(assessment.overall, AssessmentOverall::Unknown);
        assert!(assessment
            .reasons
            .iter()
            .any(|r| r.contains("no assessor model")));
    }

    #[tokio::test]
    async fn old_history_without_new_evidence_fields_is_safe_unknown() {
        let history = vec![step(0, "legacy step", StepVerification::Verified, None)];
        let model = MockAssessorModel::new()
            .satisfy("req-1", vec!["step-0".to_string()])
            .overall(AssessmentOverall::Satisfied);
        let assessor = Assessor::new(config()).with_model(Arc::new(model));
        let assessment = assessor
            .assess("do the thing", &[], &history, &RunBlockers::default())
            .await;
        assert!(assessment.accepted_done);
    }

    #[tokio::test]
    async fn forged_evidence_ref_is_rejected_even_when_other_ref_valid() {
        let history = vec![step(
            0,
            "clicked submit",
            StepVerification::Verified,
            Some(confirmed(Some(ObservationBinding {
                snapshot_id: Some(1),
                observation_seq: 1,
                ..Default::default()
            }))),
        )];
        let model = MockAssessorModel::new()
            .satisfy("req-1", vec!["step-0".to_string(), "obs-999".to_string()])
            .overall(AssessmentOverall::Satisfied);
        let assessor = Assessor::new(config()).with_model(Arc::new(model));
        let assessment = assessor
            .assess("click Submit", &[], &history, &RunBlockers::default())
            .await;
        assert!(!assessment.accepted_done);
        assert_eq!(assessment.requirements[0].status, RequirementStatus::Unknown);
    }

    #[tokio::test]
    async fn failed_last_step_blocks_done() {
        let history = vec![
            step(0, "clicked submit", StepVerification::Verified, Some(confirmed(None))),
            step(1, "click failed", StepVerification::Failed, None),
        ];
        let model = MockAssessorModel::new()
            .satisfy("req-1", vec!["step-0".to_string()])
            .overall(AssessmentOverall::Satisfied);
        let assessor = Assessor::new(config()).with_model(Arc::new(model));
        let assessment = assessor
            .assess("click Submit", &[], &history, &RunBlockers::default())
            .await;
        assert!(!assessment.accepted_done);
        assert_eq!(assessment.gate_action, GateAction::Continue);
        assert!(assessment
            .blockers
            .iter()
            .any(|b| b.contains("failed verification")));
    }

    #[tokio::test]
    async fn preflight_approval_blocker_asks_human() {
        let refusal = crate::types::PreflightRefusal::new("approval_required", "ask");
        let evidence = crate::types::ActionEvidence::new(Rung::Pixel, ActionEffect::Refused)
            .with_preflight_refusal(refusal);
        let history = vec![step(
            0,
            "approval pending",
            StepVerification::Unverifiable,
            Some(evidence),
        )];
        let catalog = EvidenceCatalog::from_history(&history, &RunBlockers::default());
        assert!(catalog.needs_human);
    }
}
