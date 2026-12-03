//! WebSocket RPC handlers for admin-style operations. Each domain lives in
//! its own submodule (`approvals`, `providers`, `plugins`, `device`, `cloud`,
//! ...); this facade re-exports them for the `ws/core.rs` dispatcher and holds
//! the shared cloud-status helpers. The remaining REST surface is only where
//! HTTP is required: OpenAI compatibility, OAuth login, webhooks,
//! artifact/file downloads, and health/metrics probes.

use super::{WsRequest, WsResponse};

/// Shared parameter helpers from the `ws` module (used by every submodule).
pub(crate) use super::required_str_param;
use crate::gateway::GatewayState;

mod agents;
mod approvals;
mod audit;
mod auth_profiles;
mod cloud;
pub(crate) mod computer;
mod cost;
mod cron;
mod debug;
mod device;
mod kb_sync;
mod marketplace;
mod mcp;
mod memory;
mod mention;
mod onboarding;
mod plugins;
mod providers;
mod security;
mod skills;
mod status;
mod system;
mod traces;
mod update;

pub(crate) use agents::*;
pub(crate) use approvals::*;
pub(crate) use audit::*;
pub(crate) use auth_profiles::*;
pub(crate) use cloud::*;
pub(crate) use computer::*;
pub(crate) use cost::*;
pub(crate) use cron::*;
pub(crate) use debug::handle_debug_tool_invoke;
pub(crate) use device::*;
pub(crate) use kb_sync::*;
pub(crate) use marketplace::*;
pub(crate) use mcp::*;
pub(crate) use memory::*;
pub(crate) use mention::*;
pub(crate) use onboarding::*;
pub(crate) use plugins::*;
pub(crate) use providers::*;
pub(crate) use security::*;
pub(crate) use skills::*;
pub(crate) use status::*;
pub(crate) use system::*;
pub(crate) use traces::*;
pub(crate) use update::*;

/// Error helper for the common "cloud not enabled / not signed in" case.
fn cloud_unavailable(req: &WsRequest) -> WsResponse {
    WsResponse::err(&req.id, "UNAUTHORIZED", "cloud not enabled or not signed in")
}

/// Build the cloud status block (mirrors `status_handler`'s cloud JSON).
async fn cloud_status_json(state: &GatewayState) -> serde_json::Value {
    #[cfg(feature = "cloud")]
    {
        let cfg = { state.config.read().await.cloud.clone() };
        if !cfg.enabled {
            return serde_json::json!({ "enabled": false, "logged_in": false, "user": null });
        }
        let logged_in = crate::cloud::session::logged_in(&state.secrets).await;
        let mut user = None;
        if logged_in {
            if let Some(token) = crate::cloud::session::get_token(&state.secrets).await {
                if let Ok(Some(v)) =
                    crate::cloud::client::CloudClient::new(&cfg, token, state.secrets.clone())
                        .me()
                        .await
                {
                    // /auth/me wraps the identity ({ "user": { id, name, ... } });
                    // unwrap it so the WS payload is flat — clients read
                    // `status.user.name`, not `status.user.user.name`.
                    user = v.get("user").cloned().or(Some(v));
                }
            }
        }
        serde_json::json!({
            "enabled": true,
            "logged_in": logged_in,
            "user": user,
            "console_url": cfg.console_url,
        })
    }
    #[cfg(not(feature = "cloud"))]
    {
        let _ = state;
        serde_json::json!(null)
    }
}

#[cfg(test)]
mod tests;
