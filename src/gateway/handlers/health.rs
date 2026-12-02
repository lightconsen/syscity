use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::{
    extract::State,
    http::{header, StatusCode},
    response::{IntoResponse, Json},
};

use crate::gateway::*;
use crate::gateway::{GatewayState, HealthReport, SubsystemHealth};

// HTTP Handlers

/// Comprehensive health check with all subsystem statuses.
/// Returns 200 if healthy, 503 if any critical subsystem is down.
pub async fn health_handler(State(state): State<Arc<GatewayState>>) -> impl IntoResponse {
    let report = build_health_report(&state).await;
    let status_code = if report.overall_healthy {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };

    (status_code, Json(report))
}

/// Readiness probe — returns 200 when the gateway is ready to serve traffic.
/// Checks: agents, providers, channels.
pub async fn ready_handler(State(state): State<Arc<GatewayState>>) -> impl IntoResponse {
    let agents = state.agents.agents.read().await;
    let agent_ready = agents.get("default").is_some();
    let agent_count = agents.len();
    drop(agents);

    let router_health = state.infra.model_router.get_health_status().await;
    let healthy_providers = router_health
        .values()
        .filter(|h| matches!(h.state, crate::model_router::CircuitState::Closed))
        .count();

    let channels = state.channels.channels.read().await;
    let channel_count = channels.len();
    drop(channels);

    let ready = agent_ready && healthy_providers > 0 && channel_count > 0;

    let status_code = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };

    (
        status_code,
        Json(serde_json::json!({
            "ready": ready,
            "agents": { "ready": agent_ready, "count": agent_count },
            "providers": { "healthy": healthy_providers, "total": router_health.len() },
            "channels": { "count": channel_count },
        })),
    )
}

/// Liveness probe — returns 200 if the gateway process is alive.
/// Lightweight check that just confirms the process is running.
pub async fn live_handler() -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "alive": true,
            "timestamp": chrono::Utc::now().to_rfc3339(),
        })),
    )
}

/// Metrics endpoint — returns Prometheus text format metrics.
pub async fn metrics_handler(State(state): State<Arc<GatewayState>>) -> impl IntoResponse {
    let metrics = build_prometheus_metrics(&state).await;
    (StatusCode::OK, [(header::CONTENT_TYPE, "text/plain; version=0.0.4")], metrics)
}

/// Build Prometheus text format metrics from GatewayState.
pub async fn build_prometheus_metrics(state: &Arc<GatewayState>) -> String {
    let mut lines = Vec::new();

    // Helper to emit a gauge
    let mut gauge = |name: &str, value: f64, help: &str| {
        lines.push(format!("# HELP {name} {help}"));
        lines.push(format!("# TYPE {name} gauge"));
        lines.push(format!("{name} {value}"));
    };

    // Uptime
    let uptime_secs = state.start_time.elapsed().as_secs() as f64;
    gauge(
        "syscity_uptime_seconds",
        uptime_secs,
        "Number of seconds since the gateway started",
    );

    // Agents
    let agents = state.agents.agents.read().await;
    let agent_count = agents.len() as f64;
    drop(agents);
    gauge("syscity_agents_active", agent_count, "Number of active agents");

    // Channels
    let channels = state.channels.channels.read().await;
    let channel_count = channels.len() as f64;
    drop(channels);
    gauge("syscity_channels_configured", channel_count, "Number of configured channels");

    // Providers
    let router_health = state.infra.model_router.get_health_status().await;
    let healthy_providers = router_health
        .values()
        .filter(|h| matches!(h.state, crate::model_router::CircuitState::Closed))
        .count() as f64;
    let total_providers = router_health.len() as f64;
    gauge(
        "syscity_providers_healthy",
        healthy_providers,
        "Number of healthy LLM providers",
    );
    gauge(
        "syscity_providers_total",
        total_providers,
        "Total number of configured LLM providers",
    );

    // Memory subsystems
    let vector_memory_ready = if state.memory.vector.read().await.is_some() {
        1.0
    } else {
        0.0
    };
    let memory_manager_ready = if state.memory.manager.read().await.is_some() {
        1.0
    } else {
        0.0
    };
    gauge(
        "syscity_vector_memory_ready",
        vector_memory_ready,
        "Whether vector memory is initialized (1 = ready, 0 = not)",
    );
    gauge(
        "syscity_memory_manager_ready",
        memory_manager_ready,
        "Whether memory manager is initialized (1 = ready, 0 = not)",
    );

    // Cron
    let cron_ready = if state.scheduler.cron_scheduler.read().await.is_some() {
        1.0
    } else {
        0.0
    };
    gauge(
        "syscity_cron_ready",
        cron_ready,
        "Whether cron scheduler is running (1 = ready, 0 = not)",
    );

    // Plugins
    let plugin_count = state.infra.plugin_manager.list_plugins().await.len() as f64;
    gauge("syscity_plugins_loaded", plugin_count, "Number of loaded plugins");

    // MCP
    let mcp_count = state.tools.mcp_manager.list_servers().await.len() as f64;
    gauge("syscity_mcp_servers_connected", mcp_count, "Number of connected MCP servers");

    // Storage
    let storage_healthy = match state.infra.storage.read().await.health_check().await {
        Ok(_) => 1.0,
        Err(_) => 0.0,
    };
    gauge(
        "syscity_storage_healthy",
        storage_healthy,
        "Whether storage backend is healthy (1 = healthy, 0 = not)",
    );

    // Cost guard
    let daily_spend = state.agents.cost_guard.daily_spend_cents() as f64;
    let hourly_actions = state.agents.cost_guard.hourly_action_count() as f64;
    let budget_exceeded = if state.agents.cost_guard.is_exceeded() {
        1.0
    } else {
        0.0
    };
    gauge("syscity_cost_daily_spend_cents", daily_spend, "Daily LLM spend in cents");
    gauge(
        "syscity_cost_hourly_actions",
        hourly_actions,
        "Number of LLM actions in the current hour",
    );
    gauge(
        "syscity_cost_budget_exceeded",
        budget_exceeded,
        "Whether cost budget is exceeded (1 = yes, 0 = no)",
    );

    // Audit log
    let audit_entries = state.auth.audit_log.persisted_count().await as f64;
    gauge("syscity_audit_log_entries", audit_entries, "Total number of audit log entries");

    // Dream metrics
    if let Some(dm) = state.memory.dream_scheduler.read().await.clone() {
        let metrics = dm.metrics();
        gauge(
            "syscity_dreams_total",
            metrics
                .dreams_total
                .load(std::sync::atomic::Ordering::Relaxed) as f64,
            "Total number of dream cycles run",
        );
        gauge(
            "syscity_dreams_failed_total",
            metrics
                .dreams_failed
                .load(std::sync::atomic::Ordering::Relaxed) as f64,
            "Total number of dream cycles that failed",
        );
        gauge(
            "syscity_dream_memories_processed_total",
            metrics
                .memories_processed_total
                .load(std::sync::atomic::Ordering::Relaxed) as f64,
            "Total memories processed by dream cycles",
        );
        gauge(
            "syscity_dream_memories_created_total",
            metrics
                .memories_created_total
                .load(std::sync::atomic::Ordering::Relaxed) as f64,
            "Total memories created by dream cycles",
        );
        gauge(
            "syscity_dream_memories_removed_total",
            metrics
                .memories_removed_total
                .load(std::sync::atomic::Ordering::Relaxed) as f64,
            "Total memories removed by dream cycles",
        );
        gauge(
            "syscity_dream_memories_promoted_total",
            metrics
                .memories_promoted_total
                .load(std::sync::atomic::Ordering::Relaxed) as f64,
            "Total memories promoted by dream cycles",
        );
        gauge(
            "syscity_dream_memories_demoted_total",
            metrics
                .memories_demoted_total
                .load(std::sync::atomic::Ordering::Relaxed) as f64,
            "Total memories demoted by dream cycles",
        );
        gauge(
            "syscity_dream_duration_ms_total",
            metrics
                .dream_duration_ms_total
                .load(std::sync::atomic::Ordering::Relaxed) as f64,
            "Total dream cycle duration in milliseconds",
        );
        gauge(
            "syscity_dream_llm_tokens_input_total",
            metrics
                .llm_tokens_input_total
                .load(std::sync::atomic::Ordering::Relaxed) as f64,
            "Total estimated LLM input tokens consumed during dreams",
        );
        gauge(
            "syscity_dream_llm_tokens_output_total",
            metrics
                .llm_tokens_output_total
                .load(std::sync::atomic::Ordering::Relaxed) as f64,
            "Total estimated LLM output tokens produced during dreams",
        );
    }

    // Per-plugin metrics
    let plugin_snapshots = state.infra.plugin_manager.metrics().all_snapshots().await;
    for (plugin_id, snap) in &plugin_snapshots {
        let plugin_label = &plugin_id.replace('"', "");
        lines
            .push("# HELP syscity_plugin_tool_calls_total Total tool calls per plugin".to_string());
        lines.push("# TYPE syscity_plugin_tool_calls_total counter".to_string());
        lines.push(format!(
            "syscity_plugin_tool_calls_total{{plugin=\"{}\"}} {}",
            plugin_label, snap.tool_calls
        ));

        lines.push(
            "# HELP syscity_plugin_tool_errors_total Total tool errors per plugin".to_string(),
        );
        lines.push("# TYPE syscity_plugin_tool_errors_total counter".to_string());
        lines.push(format!(
            "syscity_plugin_tool_errors_total{{plugin=\"{}\"}} {}",
            plugin_label, snap.tool_errors
        ));

        lines.push(
            "# HELP syscity_plugin_http_requests_total Total HTTP requests per plugin".to_string(),
        );
        lines.push("# TYPE syscity_plugin_http_requests_total counter".to_string());
        lines.push(format!(
            "syscity_plugin_http_requests_total{{plugin=\"{}\"}} {}",
            plugin_label, snap.http_requests
        ));

        lines.push(
            "# HELP syscity_plugin_http_errors_total Total HTTP errors per plugin".to_string(),
        );
        lines.push("# TYPE syscity_plugin_http_errors_total counter".to_string());
        lines.push(format!(
            "syscity_plugin_http_errors_total{{plugin=\"{}\"}} {}",
            plugin_label, snap.http_errors
        ));

        lines
            .push("# HELP syscity_plugin_memory_bytes Current memory usage per plugin".to_string());
        lines.push("# TYPE syscity_plugin_memory_bytes gauge".to_string());
        lines.push(format!(
            "syscity_plugin_memory_bytes{{plugin=\"{}\"}} {}",
            plugin_label, snap.memory_usage_bytes
        ));
    }

    // Observability record write failures (per-turn JSON files)
    lines
        .push("# HELP syscity_observe_write_failures_total Total per-turn observability record write failures".to_string());
    lines.push("# TYPE syscity_observe_write_failures_total counter".to_string());
    lines.push(format!(
        "syscity_observe_write_failures_total {}",
        crate::observe::WRITE_FAILURES.load(std::sync::atomic::Ordering::Relaxed)
    ));

    // Online self-update counters
    lines
        .push("# HELP syscity_update_check_total Total online update checks performed".to_string());
    lines.push("# TYPE syscity_update_check_total counter".to_string());
    lines.push(format!(
        "syscity_update_check_total {}",
        state.update.checks_total.load(Ordering::Relaxed)
    ));
    lines.push("# HELP syscity_update_failures_total Total online update failures".to_string());
    lines.push("# TYPE syscity_update_failures_total counter".to_string());
    lines.push(format!(
        "syscity_update_failures_total {}",
        state.update.failures_total.load(Ordering::Relaxed)
    ));

    lines.extend(cache_metric_lines());

    lines.push(String::new());
    lines.join("\n")
}

/// Prompt-cache read ratios, cached for a minute: the numbers come from the
/// per-turn observability records on disk, and a `/metrics` scrape must not
/// turn into a directory walk per scrape.
/// One minute of memoised metric lines: `(scrape time, rendered lines)`.
type CacheMetricCache = std::sync::Mutex<Option<(std::time::Instant, Vec<String>)>>;

static CACHE_METRIC_LINES: std::sync::LazyLock<CacheMetricCache> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

fn cache_metric_lines() -> Vec<String> {
    const TTL: std::time::Duration = std::time::Duration::from_secs(60);
    let mut cache = CACHE_METRIC_LINES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, lines)) = cache.as_ref() {
        if at.elapsed() < TTL {
            return lines.clone();
        }
    }
    let lines = render_cache_metric_lines();
    *cache = Some((std::time::Instant::now(), lines.clone()));
    lines
}

/// Per-provider and per-model prompt-cache read ratios over the last 24 h,
/// folded from the per-round observability records. Measuring is the
/// precondition for acting on cache economics (warming, prefix sharing) —
/// without the ratio, such work is guesswork.
fn render_cache_metric_lines() -> Vec<String> {
    render_cache_metric_lines_for(&crate::dirs::turns_dir())
}

/// The same, over an explicit store — the seam the test drives.
fn render_cache_metric_lines_for(base: &std::path::Path) -> Vec<String> {
    let since = (chrono::Local::now() - chrono::Duration::hours(24))
        .format("%Y-%m-%d")
        .to_string();
    let (records, _skipped) = crate::observe::aggregate::load_records(base, Some(&since));
    if records.is_empty() {
        return Vec::new();
    }

    let mut lines = Vec::new();
    let total_prompt: u64 = records
        .iter()
        .flat_map(|r| r.llm_rounds.iter())
        .filter_map(|rd| rd.usage.as_ref())
        .map(|u| u.prompt_tokens as u64)
        .sum();
    let total_read: u64 = records
        .iter()
        .flat_map(|r| r.llm_rounds.iter())
        .filter_map(|rd| rd.usage.as_ref())
        .map(|u| u.cache_read_tokens as u64)
        .sum();

    let help = "# HELP syscity_cache_read_ratio Fraction of prompt tokens served from the provider prompt cache (24h window)";
    let type_line = "# TYPE syscity_cache_read_ratio gauge";
    if total_prompt > 0 {
        lines.push(help.to_string());
        lines.push(type_line.to_string());
        lines.push(format!(
            "syscity_cache_read_ratio {:.4}",
            total_read as f64 / total_prompt as f64
        ));
    }

    let by_provider = crate::observe::aggregate::cache_ratios_by_provider(&records);
    if !by_provider.is_empty() {
        lines.push("# HELP syscity_provider_cache_read_ratio Prompt-cache read ratio per provider (24h window)".to_string());
        lines.push("# TYPE syscity_provider_cache_read_ratio gauge".to_string());
        for r in by_provider {
            if let Some(ratio) = r.ratio() {
                lines.push(format!(
                    "syscity_provider_cache_read_ratio{{provider=\"{}\"}} {:.4}",
                    r.key, ratio
                ));
            }
        }
    }

    let by_model = crate::observe::aggregate::cache_ratios_by_model(&records);
    if !by_model.is_empty() {
        lines.push(
            "# HELP syscity_model_cache_read_ratio Prompt-cache read ratio per model (24h window)"
                .to_string(),
        );
        lines.push("# TYPE syscity_model_cache_read_ratio gauge".to_string());
        for r in by_model {
            if let Some(ratio) = r.ratio() {
                lines.push(format!(
                    "syscity_model_cache_read_ratio{{model=\"{}\"}} {:.4}",
                    r.key, ratio
                ));
            }
        }
    }

    lines
}

/// Build a comprehensive health report covering all subsystems.
pub async fn build_health_report(state: &Arc<GatewayState>) -> HealthReport {
    // Agents
    let agents = state.agents.agents.read().await;
    let agent_ready = agents.get("default").is_some();
    let agent_count = agents.len();
    drop(agents);

    // Providers
    let router_health = state.infra.model_router.get_health_status().await;
    let healthy_providers = router_health
        .values()
        .filter(|h| matches!(h.state, crate::model_router::CircuitState::Closed))
        .count();
    let total_providers = router_health.len();

    // Channels
    let channels = state.channels.channels.read().await;
    let channel_count = channels.len();
    drop(channels);

    // Vector memory
    let vector_memory_ready = state.memory.vector.read().await.is_some();

    // Memory manager
    let memory_manager_ready = state.memory.manager.read().await.is_some();

    // Cron scheduler
    let cron_ready = state.scheduler.cron_scheduler.read().await.is_some();

    // Plugins
    let plugin_count = state.infra.plugin_manager.list_plugins().await.len();

    // MCP servers
    let mcp_count = state.tools.mcp_manager.list_servers().await.len();

    // Storage
    let storage_healthy = state
        .infra
        .storage
        .read()
        .await
        .health_check()
        .await
        .is_ok();

    // Cost guard
    let cost_exceeded = state.agents.cost_guard.is_exceeded();
    let daily_spend = state.agents.cost_guard.daily_spend_cents() as f64 / 100.0;

    // Dream metrics
    let dream_report = state
        .memory
        .dream_scheduler
        .read()
        .await
        .clone()
        .map(|scheduler| {
            let metrics = scheduler.metrics();
            crate::gateway::DreamHealthReport {
                dreams_total: metrics.dreams_total.load(Ordering::Relaxed),
                dreams_failed: metrics.dreams_failed.load(Ordering::Relaxed),
                memories_processed_total: metrics.memories_processed_total.load(Ordering::Relaxed),
                memories_created_total: metrics.memories_created_total.load(Ordering::Relaxed),
                memories_removed_total: metrics.memories_removed_total.load(Ordering::Relaxed),
                memories_promoted_total: metrics.memories_promoted_total.load(Ordering::Relaxed),
                memories_demoted_total: metrics.memories_demoted_total.load(Ordering::Relaxed),
                dream_duration_ms_total: metrics.dream_duration_ms_total.load(Ordering::Relaxed),
                llm_tokens_input_total: metrics.llm_tokens_input_total.load(Ordering::Relaxed),
                llm_tokens_output_total: metrics.llm_tokens_output_total.load(Ordering::Relaxed),
            }
        });

    // Overall: agents + providers are critical; others are warnings
    let overall_healthy = agent_ready && healthy_providers > 0;

    HealthReport {
        status: if overall_healthy {
            "healthy".to_string()
        } else {
            "degraded".to_string()
        },
        version: crate::VERSION.to_string(),
        timestamp: chrono::Utc::now().to_rfc3339(),
        overall_healthy,
        subsystems: SubsystemHealth {
            agents: HealthStatus {
                healthy: agent_ready,
                message: format!("{} agents active", agent_count),
            },
            providers: HealthStatus {
                healthy: healthy_providers > 0,
                message: format!("{}/{} healthy", healthy_providers, total_providers),
            },
            channels: HealthStatus {
                healthy: channel_count > 0,
                message: format!("{} channels configured", channel_count),
            },
            vector_memory: HealthStatus {
                healthy: vector_memory_ready,
                message: if vector_memory_ready {
                    "ready".to_string()
                } else {
                    "not initialized".to_string()
                },
            },
            memory_manager: HealthStatus {
                healthy: memory_manager_ready,
                message: if memory_manager_ready {
                    "ready".to_string()
                } else {
                    "not initialized".to_string()
                },
            },
            cron: HealthStatus {
                healthy: cron_ready,
                message: if cron_ready {
                    "running".to_string()
                } else {
                    "not initialized".to_string()
                },
            },
            plugins: HealthStatus {
                healthy: true,
                message: format!("{} plugins loaded", plugin_count),
            },
            mcp: HealthStatus {
                healthy: mcp_count > 0,
                message: format!("{} MCP servers connected", mcp_count),
            },
            storage: HealthStatus {
                healthy: storage_healthy,
                message: if storage_healthy {
                    "healthy".to_string()
                } else {
                    "unavailable".to_string()
                },
            },
            cost_guard: HealthStatus {
                healthy: !cost_exceeded,
                message: format!("${:.4} today", daily_spend),
            },
        },
        dream: dream_report,
    }
}

pub async fn repair_status_handler(State(state): State<Arc<GatewayState>>) -> impl IntoResponse {
    use std::sync::atomic::Ordering;
    let last_cycle = state
        .agents
        .repair_state
        .last_cycle_at
        .read()
        .await
        .map(|t| t.to_rfc3339());
    let loop_running = state
        .agents
        .repair_state
        .loop_running
        .load(Ordering::Relaxed);
    let records: Vec<_> = state
        .agents
        .repair_state
        .records
        .read()
        .await
        .values()
        .cloned()
        .collect();
    Json(serde_json::json!({
        "loop_running": loop_running,
        "last_cycle_at": last_cycle,
        "repairs": records,
    }))
}

/// GET /api/v1/cost/status
///
/// Returns current spend and action-rate counters from the live CostGuard.
/// Useful for monitoring budget burn in real-time.
pub async fn cost_status_handler(State(state): State<Arc<GatewayState>>) -> impl IntoResponse {
    use std::sync::atomic::Ordering;

    let daily_cents = state.agents.cost_guard.daily_spend_cents();
    let hourly_actions = state.agents.cost_guard.hourly_action_count();
    let budget_exceeded = state
        .agents
        .cost_guard
        .budget_exceeded
        .load(Ordering::Relaxed);
    let daily_limit = state.agents.cost_guard.daily_limit_cents;
    let hourly_limit = state.agents.cost_guard.hourly_action_limit;

    Json(serde_json::json!({
        "daily_spend_cents": daily_cents,
        "daily_limit_cents": daily_limit,
        "hourly_actions": hourly_actions,
        "hourly_action_limit": hourly_limit,
        "budget_exceeded": budget_exceeded,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A turn record whose single round carries known cache numbers.
    fn record_with_cache(prompt: u32, read: u32, provider: &str, model: &str) -> serde_json::Value {
        use crate::observe::record::ObservedUsage;
        serde_json::json!({
            "schema_version": 1,
            "turn_id": "t-1",
            "session_id": null,
            "conversation_id": "c1",
            "agent_id": "agent",
            "thread_id": "th",
            "turn_index": 0,
            "state": "complete",
            "started_at": "2026-12-02T00:00:00+08:00",
            "finished_at": "2026-12-02T00:00:01+08:00",
            "duration_ms": 1000,
            "ttft_ms": null,
            "model": model,
            "user_message_preview": "",
            "assistant_text_preview": "",
            "reasoning_preview": "",
            "queue_wait_ms": null,
            "cache_hit": false,
            "error": null,
            "usage": {
                "prompt_tokens": prompt,
                "completion_tokens": 0,
                "total_tokens": prompt,
                "cache_read_tokens": read,
                "cache_creation_tokens": 0
            },
            "llm_rounds": [{
                "round": 0,
                "provider": provider,
                "model": model,
                "started_at": "2026-12-02T00:00:00+08:00",
                "duration_ms": 500,
                "ttft_ms": null,
                "usage": {
                    "prompt_tokens": prompt,
                    "completion_tokens": 0,
                    "total_tokens": prompt,
                    "cache_read_tokens": read,
                    "cache_creation_tokens": 0
                },
                "estimated_prompt_tokens": null,
                "finish_reason": "stop",
                "error": null,
                "input": null,
                "output": null
            }],
            "tool_calls": []
        })
    }

    #[test]
    fn cache_metric_lines_carry_overall_provider_and_model_ratios() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let turn_dir = tmp.path().join(&today).join("turn-1");
        std::fs::create_dir_all(&turn_dir).expect("mkdir");
        let record = record_with_cache(100, 40, "deepseek", "deepseek-chat");
        std::fs::write(
            turn_dir.join("summary.json"),
            serde_json::to_string(&record).expect("serialize"),
        )
        .expect("write summary");

        let lines = render_cache_metric_lines_for(tmp.path());
        let text = lines.join("\n");
        assert!(text.contains("syscity_cache_read_ratio 0.4000"), "overall ratio: {text}");
        assert!(
            text.contains("syscity_provider_cache_read_ratio{provider=\"deepseek\"} 0.4000"),
            "provider ratio: {text}"
        );
        assert!(
            text.contains("syscity_model_cache_read_ratio{model=\"deepseek-chat\"} 0.4000"),
            "model ratio: {text}"
        );
    }

    #[test]
    fn an_empty_store_emits_no_cache_lines() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(render_cache_metric_lines_for(tmp.path()).is_empty());
    }
}
