//! Production wiring for the optional goal-level Assessor.
//!
//! The assessor model shares the gateway's existing [`ModelRouter`] stack:
//! provider config, credentials, fallback and circuit breaking are the ones
//! the rest of syscity already uses. It is always tool-free and is called only
//! by the completion gate (never once per step). When no usable model is
//! configured, the assessor is built without a model, which makes it report
//! `unknown` and refuse completion instead of guessing.

use std::sync::Arc;

use async_trait::async_trait;
use tracing::warn;

use crate::computer::assessor::{
    AssessmentModel, AssessmentProposal, AssessmentRequest, Assessor, AssessorConfig,
};
use crate::model_router::{CompletionParams, ModelRouter, ProviderConfig};
use crate::providers::Message;

/// System prompt for completion assessment. Deliberately narrow: no tools,
/// no action, only a JSON verdict over the supplied evidence catalog.
const ASSESSOR_SYSTEM_PROMPT: &str = r#"You are a goal-completion assessor. You have NO tools and must not suggest or execute actions.

You receive:
- the user's original goal,
- a numbered checklist of requirements,
- evidence references collected from the current run (each has an id, kind, eligibility, and summary),
- blockers (pending cleanup, uncertain mutations, failed steps, unanswered questions/approvals).

For each requirement decide status:
- "satisfied" only when at least one listed evidence ref that has eligible=true directly supports it;
- "unmet" when the listed evidence shows the requirement was not met;
- "unknown" when the evidence is insufficient or ineligible.

Cite only evidence ids that appear verbatim in the supplied evidence list. A satisfied requirement must cite at least one eligible evidence id. Never invent ids or rely on prior knowledge. If any blocker is present, or the evidence does not cover every requirement, overall must not be "satisfied"; set needs_replan=true.

Return one raw JSON object and nothing else, with this exact shape:
{"requirements":[{"id":"req-1","text":"...","status":"satisfied|unmet|unknown","evidence_refs":["step-1"],"note":"optional"}],"overall":"satisfied|unmet|unknown","needs_replan":false}"#;

/// Assessor model backed by the shared [`ModelRouter`].
pub struct RouterAssessmentModel {
    router: Arc<ModelRouter>,
    provider: Option<String>,
    model: String,
}

impl std::fmt::Debug for RouterAssessmentModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RouterAssessmentModel")
            .field("provider", &self.provider)
            .field("model", &self.model)
            .finish()
    }
}

#[async_trait]
impl AssessmentModel for RouterAssessmentModel {
    async fn assess(&self, request: &AssessmentRequest) -> Result<AssessmentProposal, String> {
        let user = serde_json::to_string_pretty(request)
            .map_err(|e| format!("could not serialize assessment request: {e}"))?;
        let messages = vec![
            Message::system(ASSESSOR_SYSTEM_PROMPT),
            Message::user(format!("Assess completion from this current-run data only:\n\n{user}")),
        ];

        let response = match self.provider.as_deref() {
            Some(provider) => self
                .router
                .complete_with_provider(provider, Some(self.model.clone()), messages, None)
                .await
                .map_err(|e| format!("assessor provider {provider} call failed: {e}"))?,
            None => self
                .router
                .complete_with_params(
                    &self.model,
                    messages,
                    None,
                    CompletionParams {
                        temperature: Some(0.0),
                        max_tokens: Some(2048),
                        extra: None,
                    },
                )
                .await
                .map_err(|e| format!("assessor model {} call failed: {e}", self.model))?,
        };
        let raw = response.message.content;
        parse_proposal(&raw)
    }
}

/// Extract the JSON proposal from a model response, tolerating markdown
/// fences or brief prose around a single object.
pub fn parse_proposal(raw: &str) -> Result<AssessmentProposal, String> {
    let trimmed = raw.trim();
    if let Ok(proposal) = serde_json::from_str::<AssessmentProposal>(trimmed) {
        return Ok(proposal);
    }
    let inner = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .unwrap_or(trimmed);
    let inner = inner.strip_suffix("```").unwrap_or(inner).trim();
    if let Ok(proposal) = serde_json::from_str::<AssessmentProposal>(inner) {
        return Ok(proposal);
    }
    let (Some(start), Some(end)) = (inner.find('{'), inner.rfind('}')) else {
        return Err("assessor response contained no JSON object".to_string());
    };
    if end < start {
        return Err("assessor response contained no JSON object".to_string());
    }
    serde_json::from_str::<AssessmentProposal>(&inner[start..=end])
        .map_err(|e| format!("assessor response was not a valid AssessmentProposal: {e}"))
}

/// Resolve the concrete model an assessor should use.
///
/// A `model` picks that concrete id. If only `provider` is set, that
/// provider's configured default model is used (when it exists). Anything
/// missing or unknown returns `None`, leaving the assessor conservative.
pub async fn resolve_assessor_model(
    router: &ModelRouter,
    config: &AssessorConfig,
) -> Option<String> {
    let router_config = router.router_config().await;
    let provider = config
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty());
    let configured_model = config
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_string);

    if let Some(provider_name) = provider {
        let Some(provider_cfg) = router_config.providers.get(provider_name) else {
            warn!(
                provider = provider_name,
                "assessor provider is not configured; assessor will report unknown"
            );
            return None;
        };
        let model = match configured_model {
            Some(model) => model,
            None => provider_default_model(provider_cfg)?,
        };
        if !provider_cfg.supports_model(&model) {
            warn!(
                provider = provider_name,
                model = %model,
                "assessor model is not listed on the configured provider; assessor will report unknown"
            );
            return None;
        }
        return Some(model);
    }

    let model = configured_model?;
    if router_config.provider_for_model(&model).is_none() {
        warn!(
            model = %model,
            "assessor model is not owned by any configured provider; assessor will report unknown"
        );
        return None;
    }
    Some(model)
}

fn provider_default_model(provider: &ProviderConfig) -> Option<String> {
    let model = provider.default_model();
    (!model.is_empty()).then(|| model.to_string())
}

/// Build the production assessor for a gateway run.
///
/// Disabled config returns a plain disabled assessor (the gate never runs).
/// Enabled config with no resolvable model returns an assessor without a
/// model, so completion remains `unknown`/refused.
pub async fn build_assessor(router: &Arc<ModelRouter>, config: &AssessorConfig) -> Assessor {
    let assessor = Assessor::new(config.clone());
    if !config.enabled {
        return assessor;
    }
    let Some(model) = resolve_assessor_model(router, config).await else {
        warn!("computer.assessor is enabled but no usable provider/model is configured");
        return assessor;
    };
    let provider = config
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string);
    let model: Arc<dyn AssessmentModel> = Arc::new(RouterAssessmentModel {
        router: router.clone(),
        provider,
        model,
    });
    assessor.with_model(model)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::computer::assessor::{AssessmentOverall, AssessmentRequest, Requirement};
    use crate::providers::mock::MockProvider;
    use crate::providers::Provider;

    fn test_provider_config(models: &[&str]) -> crate::model_router::ProviderConfig {
        crate::model_router::ProviderConfig {
            provider_type: crate::model_router::ProviderType::OpenAi,
            models: models.iter().map(|m| m.to_string()).collect(),
            default_model: models.first().copied().unwrap_or_default().to_string(),
            api_key: "sk-test".to_string().into(),
            api_keys: Vec::new(),
            auth_profile: None,
            oauth: None,
            base_url: None,
            timeout: std::time::Duration::from_secs(30),
            max_retries: 3,
            retry_delay_ms: 1000,
            cache_ttl: None,
        }
    }

    async fn router_with_mock(models: &[&str]) -> (Arc<ModelRouter>, MockProvider) {
        let mut config = crate::model_router::ModelRouterConfig::default();
        config
            .providers
            .insert("mock".to_string(), test_provider_config(models));
        let router = ModelRouter::new(config);
        let mock = MockProvider::new().with_responses(vec![Message::assistant(
            r#"{"requirements":[{"id":"req-1","text":"save hello.txt","status":"satisfied","evidence_refs":["step-1"]}],"overall":"satisfied","needs_replan":false}"#,
        )]);
        let provider: Arc<dyn Provider> = Arc::new(mock.clone());
        router
            .add_provider_instance("mock", provider)
            .await
            .expect("mock provider registers");
        (Arc::new(router), mock)
    }

    fn request() -> AssessmentRequest {
        AssessmentRequest {
            goal: "save hello.txt".to_string(),
            requirements: vec![Requirement {
                id: "req-1".to_string(),
                text: "save hello.txt".to_string(),
            }],
            evidence: Vec::new(),
            blockers: Vec::new(),
        }
    }

    #[test]
    fn parses_raw_fenced_and_embedded_json() {
        let json = r#"{"requirements":[],"overall":"unknown","needs_replan":true}"#;
        assert!(parse_proposal(json).is_ok());
        assert!(parse_proposal(&format!("```json\n{json}\n```")).is_ok());
        assert!(parse_proposal(&format!("Here it is: {json} done")).is_ok());
        assert!(parse_proposal("not json").is_err());
    }

    #[tokio::test]
    async fn configured_provider_and_model_call_the_router_without_tools() {
        let (router, mock) = router_with_mock(&["judge-model"]).await;
        let cfg = AssessorConfig {
            enabled: true,
            min_steps: 0,
            provider: Some("mock".to_string()),
            model: Some("judge-model".to_string()),
        };
        let model = resolve_assessor_model(&router, &cfg).await;
        assert_eq!(model.as_deref(), Some("judge-model"));

        let built = build_assessor(&router, &cfg).await;
        let req = request();
        let proposal = crate::computer::AssessmentModel::assess(
            &RouterAssessmentModel {
                router: router.clone(),
                provider: Some("mock".to_string()),
                model: "judge-model".to_string(),
            },
            &req,
        )
        .await
        .expect("mock returns proposal");
        assert_eq!(proposal.overall, AssessmentOverall::Satisfied);
        let calls = mock.history();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].tools.is_none(), "assessor must be tool-free");
        // The production builder attaches a model when configuration resolves.
        let debug = format!("{built:?}");
        assert!(debug.contains("has_model: true"), "{debug}");
    }

    #[tokio::test]
    async fn provider_only_uses_the_providers_default_model() {
        let (router, _mock) = router_with_mock(&["judge-default"]).await;
        let cfg = AssessorConfig {
            enabled: true,
            min_steps: 0,
            provider: Some("mock".to_string()),
            model: None,
        };
        assert_eq!(resolve_assessor_model(&router, &cfg).await.as_deref(), Some("judge-default"));
    }

    #[tokio::test]
    async fn missing_or_unknown_model_stays_conservative_unknown() {
        let (router, mock) = router_with_mock(&["judge-model"]).await;
        let missing = AssessorConfig {
            enabled: true,
            min_steps: 0,
            provider: None,
            model: None,
        };
        assert!(resolve_assessor_model(&router, &missing).await.is_none());
        let unknown = AssessorConfig {
            enabled: true,
            min_steps: 0,
            provider: None,
            model: Some("ghost-model".to_string()),
        };
        assert!(resolve_assessor_model(&router, &unknown).await.is_none());
        let wrong_provider = AssessorConfig {
            enabled: true,
            min_steps: 0,
            provider: Some("missing-provider".to_string()),
            model: Some("judge-model".to_string()),
        };
        assert!(resolve_assessor_model(&router, &wrong_provider)
            .await
            .is_none());

        let built = build_assessor(&router, &missing).await;
        let history = Vec::new();
        let assessment = built
            .assess("save hello.txt", &[], &history, &crate::computer::RunBlockers::default())
            .await;
        assert!(!assessment.accepted_done);
        assert_eq!(assessment.overall, AssessmentOverall::Unknown);
        assert_eq!(mock.call_count(), 0, "no model call without a model");
    }

    #[tokio::test]
    async fn disabled_config_never_calls_the_model() {
        let (router, mock) = router_with_mock(&["judge-model"]).await;
        let cfg = AssessorConfig {
            enabled: false,
            min_steps: 0,
            provider: Some("mock".to_string()),
            model: Some("judge-model".to_string()),
        };
        let built = build_assessor(&router, &cfg).await;
        assert!(!built.should_assess(10));
        // Even if called directly, no model was attached for disabled config.
        let history = Vec::new();
        let assessment = built
            .assess("save hello.txt", &[], &history, &crate::computer::RunBlockers::default())
            .await;
        assert!(!assessment.accepted_done);
        assert_eq!(mock.call_count(), 0);
    }

    #[tokio::test]
    async fn router_failure_returns_error_and_assessor_reports_unknown() {
        let mut router_config = crate::model_router::ModelRouterConfig::default();
        router_config
            .providers
            .insert("mock".to_string(), test_provider_config(&["judge-model"]));
        let router = ModelRouter::new(router_config);
        let mock = MockProvider::new().with_error_callback(|_| {
            Some(crate::error::SyscityError::ExternalService {
                source: "mock failure".to_string(),
                cause: None,
            })
        });
        let provider: Arc<dyn Provider> = Arc::new(mock);
        router
            .add_provider_instance("mock", provider)
            .await
            .expect("mock provider registers");
        let router = Arc::new(router);
        let cfg = AssessorConfig {
            enabled: true,
            min_steps: 0,
            provider: Some("mock".to_string()),
            model: Some("judge-model".to_string()),
        };
        let built = build_assessor(&router, &cfg).await;
        let assessment = built
            .assess("save hello.txt", &[], &[], &crate::computer::RunBlockers::default())
            .await;
        assert!(!assessment.accepted_done);
        assert_eq!(assessment.overall, AssessmentOverall::Unknown);
    }
}
