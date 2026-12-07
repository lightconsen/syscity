//! Model Router - Multi-provider LLM support with fallback chain
//!
//! Provides:
//! - Provider-owned concrete model IDs (e.g. "deepseek-chat")
//! - Multi-provider routing (Anthropic, OpenAI, etc.)
//! - Automatic fallback on failure
//! - Health checking and load balancing
//! - Auth profile rotation with cooldown
//! - Cost-aware routing with pluggable task classification
// Invariants: `provider_oauth::provider_oauth_invariant_checks` — an OAuth access
// token is never persisted, only the refresh token is. Registered from
// `core::invariants::register_builtins`.
//
// Provider *selection* is still stateless per request and failures still carry
// stable codes (see resolver/web); what holds state is the OAuth flow manager.

pub mod auth_profile;
pub mod auth_profile_store;
pub mod classifier;
pub mod config;
pub mod failure_class;
pub mod gateway_client;
pub mod model_catalog;
pub mod oauth_credential;
pub mod oauth_flow;
pub mod pkce;
pub mod provider_oauth;
pub mod roles;
pub mod router;
pub mod usage_fetcher;
pub mod usage_formatter;
pub mod usage_tracker;

// ------------------------------------------------------------------
// Re-exports from sub-modules
// ------------------------------------------------------------------

pub use auth_profile::{
    AuthProfile, AuthProfileConfig, AuthProfileManager, KeyStatus, ProfileStatus,
};
pub use auth_profile_store::AuthProfileStore;
pub use classifier::{KeywordTaskClassifier, TaskClassifierImpl};
pub use config::{
    parse_model_ref, provider_display_name, provider_preset_for_name, provider_presets,
    CircuitState, CostAwareConfig, FallbackEntry, ModelCost, ModelRouterConfig, OAuthConfig,
    ProviderConfig, ProviderHealth, ProviderHealthInfo, ProviderInfo, ProviderKey, ProviderPreset,
    ProviderType, TaskRoutingRule, TaskType,
};
pub use failure_class::FailureClass;
pub use gateway_client::{GatewayClient, HttpGatewayClient, OAuthRefreshTarget};
pub use model_catalog::{ModelCatalog, ModelCatalogEntry, ModelDiscoverySource, ModelPricing};
pub use oauth_credential::{Credential, RefreshOutcome};
pub use oauth_flow::OAuthFlow;
pub use pkce::{challenge_from_verifier, generate_verifier};
pub use provider_oauth::{AuthStatus, ProviderOAuthFlows, StartedFlow, CALLBACK_PATH};
pub use router::{CompletionParams, ModelRouter};
pub use usage_fetcher::{
    LocalBudgetFetcher, OpenAiUsageFetcher, UsageFetcher, UsageFetcherRegistry,
};
pub use usage_formatter::{
    format_provider_snapshot, format_tokens, format_usage_report, format_usage_summary_line,
    format_window, format_window_compact, FormatConfig,
};
pub use usage_tracker::{
    ProviderUsageSnapshot, ProviderUsageTracker, QuotaSource, UsageQuota, UsageTrackerConfig,
};
