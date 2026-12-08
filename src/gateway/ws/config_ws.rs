//! config.get / config.set over WebSocket.

use super::*;
use crate::gateway::apply_config::apply_config_path;
pub(super) async fn handle_config_get(req: &WsRequest, state: &Arc<GatewayState>) -> WsResponse {
    let config = state.config.read().await;
    let heartbeat = &config.heartbeat;
    let revision = crate::gateway::config_revision(&config);
    WsResponse::ok(
        &req.id,
        serde_json::json!({
            "revision": revision,
            "model": config.model,
            "model_provider": config.model_provider,
            "agent_models": config.agent_models,
            "default_agent": {
                "temperature": config.default_agent.temperature,
                "max_tokens": config.default_agent.max_tokens,
                "max_turns": config.default_agent.max_turns,
                "max_tools_per_round": config.default_agent.max_tools_per_round,
                "max_context_tokens": config.default_agent.max_context_tokens,
                "system_prompt": config.default_agent.system_prompt,
                "workspace_only": config.default_agent.workspace_only,
            },
            "agent_overrides": config.agent_overrides,
            "heartbeat": {
                "enabled": heartbeat.enabled,
                "interval_seconds": heartbeat.interval_seconds,
                "active_hours_start": heartbeat.active_hours_start,
                "active_hours_end": heartbeat.active_hours_end,
                "max_consecutive_idle": heartbeat.max_consecutive_idle,
            },
            "channels": config.channels.iter().map(|(k, v)| {
                serde_json::json!({
                    "name": k,
                    "channel_type": format!("{:?}", v.channel_type).to_lowercase(),
                    "enabled": v.enabled,
                    "agent_id": v.agent_id,
                    "dm_policy": format!("{:?}", v.dm_policy).to_lowercase(),
                    "require_mention": v.require_mention,
                    "has_credentials": !v.credentials.is_empty(),
                })
            }).collect::<Vec<_>>(),
            "auth_mode": config.security.auth_mode,
            "tui": {
                "theme": config.tui.theme,
                "notify": config.tui.notify,
            },
            "permissions": {
                "mode": config.permissions.mode,
                "allow_bypass": config.permissions.allow_bypass,
                "allow": config.permissions.allow,
                "deny": config.permissions.deny,
                "ask": config.permissions.ask,
            },
            "computer": {
                "enabled": config.computer.enabled,
                // The per-app boundary as configured. Read from the config, not
                // from the shared handle, so `config.get` and `config.set` are
                // about the same value rather than about two lifetimes.
                "allow_apps": config.computer.allow_apps,
                // Which recognition model reads text, and whether the local
                // rung will find it. Reported as the presence of the
                // configured preset's own files rather than "OCR is
                // installed", because a machine holding only the english pair
                // cannot read a Chinese screen.
                "vision": {
                    "mode": config.computer.vision.mode,
                    "model_dir": config.computer.vision.model_dir,
                    "ocr": config.computer.vision.ocr,
                    "ocr_presets": crate::computer::vision::model_download::OcrPreset::all()
                        .iter()
                        .map(|p| serde_json::json!({ "key": p.key(), "label": p.label() }))
                        .collect::<Vec<_>>(),
                    "ocr_installed": ocr_installed(&config.computer.vision),
                    "provider": config.computer.vision.provider,
                    "model": config.computer.vision.model,
                    "timeout_secs": config.computer.vision.timeout_secs,
                },
            },
            "search": {
                "provider": config.search.provider,
                "providers": config.search.providers,
                "has_api_key": !config.search.api_key.is_empty(),
                "keys": {
                    "tavily": (!config.search.keys.get("tavily").is_none_or(|k| k.is_empty())).to_string(),
                    "deepseek": (!config.search.keys.get("deepseek").is_none_or(|k| k.is_empty())).to_string(),
                    "serpapi": (!config.search.keys.get("serpapi").is_none_or(|k| k.is_empty())).to_string(),
                    "exa": (!config.search.keys.get("exa").is_none_or(|k| k.is_empty())).to_string(),
                    "firecrawl": (!config.search.keys.get("firecrawl").is_none_or(|k| k.is_empty())).to_string(),
                    "serper": (!config.search.keys.get("serper").is_none_or(|k| k.is_empty())).to_string(),
                    "bocha": (!config.search.keys.get("bocha").is_none_or(|k| k.is_empty())).to_string(),
                    "brave": (!config.search.keys.get("brave").is_none_or(|k| k.is_empty())).to_string(),
                },
            },
        }),
    )
}

/// Whether the configured recognition preset's files are on this machine.
///
/// A `stat`, never a download: `config.get` is asked before a run starts, and
/// answering it must not become an 88 MB fetch. `false` is not an error — it
/// is the answer the settings page needs in order to say "not installed yet".
fn ocr_installed(config: &crate::config::VisionConfig) -> bool {
    if !cfg!(feature = "vision") {
        return false;
    }
    // An unknown spelling is refused at write time, and if one arrives anyway
    // the loader reads the default; report what the loader would do.
    let preset = crate::computer::vision::model_download::OcrPreset::parse(&config.ocr)
        .unwrap_or(crate::computer::vision::model_download::DEFAULT_OCR_PRESET);
    crate::computer::vision::model_download::ocr_model_paths_for(&config.model_dir, preset)
        .is_some()
}

pub(super) async fn handle_config_set(req: &WsRequest, state: &Arc<GatewayState>) -> WsResponse {
    #[derive(Debug, Deserialize)]
    struct SetParams {
        path: String,
        value: serde_json::Value,
        #[serde(default)]
        base_revision: Option<String>,
    }

    let params: SetParams = match parse_params(req) {
        Ok(p) => p,
        Err(res) => return res,
    };

    // Empty base_revision is treated as "not supplied" (clients may default
    // the field to "").
    let base_revision = params.base_revision.as_deref().filter(|r| !r.is_empty());

    // Optimistic-lock fast-fail, run *before* the model-router side effect so a
    // stale `path="model"` write cannot switch the router before the conflict
    // is caught. The authoritative check under the write lock follows below.
    if let Some(expected) = base_revision {
        let current = {
            let cfg = state.config.read().await;
            crate::gateway::config_revision(&cfg)
        };
        if expected != current {
            return revision_conflict(req, expected, &current);
        }
    }

    // Handle model switching and agent model bindings outside the config write
    // lock so the lock is not held across an async model-router operation.
    let model_update = if params.path == "model" {
        if let Some(v) = params.value.as_str() {
            match state.infra.model_router.switch_default_model(v).await {
                Ok(()) => Some(v.to_string()),
                Err(e) => {
                    return WsResponse::err(
                        &req.id,
                        "CONFIG_ERROR",
                        format!("Failed to switch model: {}", e),
                    );
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    let agent_model_update = if params.path.starts_with("agent_models.") {
        let agent_id = params.path["agent_models.".len()..].to_string();
        match params.value.as_str().filter(|s| !s.is_empty()) {
            Some(v) => {
                // Accepts bare ids and provider-qualified cloud refs.
                if state
                    .infra
                    .model_router
                    .provider_for_model(v)
                    .await
                    .is_none()
                {
                    return WsResponse::err(
                        &req.id,
                        "MODEL_NOT_FOUND",
                        format!("Unknown model: {v}"),
                    );
                }
                Some((agent_id, v.to_string()))
            }
            // null / empty clears the binding; no validation needed.
            None => Some((agent_id, String::new())),
        }
    } else {
        None
    };

    let mut config_guard = state.config.write().await;
    // Taken before the match mutates anything: the persist below writes only
    // what changed between this and the result, so the user's own comments and
    // layout in the file survive a one-key change.
    let before = config_guard.clone();

    // Authoritative CAS: under the write lock no other writer can slip between
    // this check and the mutation below.
    if let Some(expected) = base_revision {
        let current = crate::gateway::config_revision(&config_guard);
        if expected != current {
            return revision_conflict(req, expected, &current);
        }
    }

    let config = Arc::make_mut(&mut config_guard);

    // Agents whose running instance must receive an UpdateConfig push after
    // the write lock is dropped (the push re-reads state.config).
    let mut push_override_agent: Option<String> = None;
    let push_default_agent = params.path.starts_with("default_agent.");
    // Set by the `computer.allow_apps` arm; the shared handle is refreshed
    // after the write lock is dropped, so a session already running sees it.
    let mut allow_apps_changed = false;
    // Set by a `computer.vision.*` arm; the process-wide settings handle is
    // refreshed after the write lock is dropped, so the tools that read it —
    // `screen_ocr`, the image tool, a step's read-back — see the new preset or
    // directory rather than only the next process.
    let mut vision_changed = false;

    match params.path.as_str() {
        // Scalar `default_agent.*` paths share the same pure application logic
        // as the harness optimizer (single source of truth).
        p if apply_config_path(config, p, &params.value) => {}
        "model" => {
            if let Some(v) = model_update {
                config.model = v;
            }
        }
        "model_provider" => {
            if let Some(v) = params.value.as_str() {
                config.model_provider = v.to_string();
            }
        }
        p if p.starts_with("agent_models.") => {
            if let Some((agent_id, v)) = agent_model_update.clone() {
                if v.is_empty() {
                    config.agent_models.remove(&agent_id);
                } else {
                    config.agent_models.insert(agent_id, v);
                }
            }
        }
        "computer.allow_apps" => {
            let Some(items) = params.value.as_array() else {
                return WsResponse::err(
                    &req.id,
                    "INVALID_PARAMS",
                    "computer.allow_apps takes an array of app names",
                );
            };
            let mut apps = Vec::with_capacity(items.len());
            for item in items {
                let Some(name) = item.as_str() else {
                    return WsResponse::err(
                        &req.id,
                        "INVALID_PARAMS",
                        "computer.allow_apps takes an array of app names",
                    );
                };
                apps.push(name.to_string());
            }
            // `AppAllowlist::replace` trims and drops blanks, so an entry that
            // is only whitespace does not silently become a boundary nothing
            // can match.
            config.computer.allow_apps = apps;
            allow_apps_changed = true;
        }
        // `[computer.vision]` — one path per field, so a client can change the
        // recognition model without restating the mode and directory.
        "computer.vision.ocr" => {
            let Some(raw) = params.value.as_str() else {
                return WsResponse::err(
                    &req.id,
                    "INVALID_PARAMS",
                    "computer.vision.ocr takes a preset name",
                );
            };
            let Some(preset) = crate::computer::vision::model_download::OcrPreset::parse(raw)
                .filter(|_| !raw.trim().is_empty())
            else {
                // Refused rather than stored-and-ignored: an unknown name is
                // one keystroke from the default, and quietly reading english
                // after a user asked for chinese is the failure this names.
                let choices = crate::computer::vision::model_download::OcrPreset::all()
                    .iter()
                    .map(|p| format!("\"{}\" ({})", p.key(), p.label()))
                    .collect::<Vec<_>>()
                    .join(", ");
                return WsResponse::err(
                    &req.id,
                    "INVALID_PARAMS",
                    format!("Unknown OCR preset \"{}\"; expected one of {choices}", raw.trim()),
                );
            };
            config.computer.vision.ocr = preset.key().to_string();
            vision_changed = true;
        }
        "computer.vision.mode" => {
            let Some(raw) = params.value.as_str() else {
                return WsResponse::err(
                    &req.id,
                    "INVALID_PARAMS",
                    "computer.vision.mode takes \"auto\", \"local\", \"api\" or \"off\"",
                );
            };
            let normalised = raw.trim().to_ascii_lowercase();
            if !matches!(normalised.as_str(), "auto" | "local" | "api" | "off") {
                return WsResponse::err(
                    &req.id,
                    "INVALID_PARAMS",
                    format!(
                        "Unknown vision mode \"{}\"; expected \"auto\", \"local\", \"api\" or \"off\"",
                        raw.trim()
                    ),
                );
            }
            config.computer.vision.mode = normalised;
            vision_changed = true;
        }
        "computer.vision.model_dir" => {
            let Some(raw) = params.value.as_str() else {
                return WsResponse::err(
                    &req.id,
                    "INVALID_PARAMS",
                    "computer.vision.model_dir takes a path (empty for the default)",
                );
            };
            config.computer.vision.model_dir = raw.trim().to_string();
            vision_changed = true;
        }
        // The API rung. `provider` and `model` are only read when `mode` is
        // `"api"`, or is `"auto"` and no local model is installed — so they are
        // stored as given and an empty string clears the rung entirely.
        // [`VisionResolver::has_api`] requires both, which is why clearing one
        // is enough to turn the rung off.
        "computer.vision.provider" => {
            let Some(raw) = params.value.as_str() else {
                return WsResponse::err(
                    &req.id,
                    "INVALID_PARAMS",
                    "computer.vision.provider takes a provider id (empty to clear)",
                );
            };
            let trimmed = raw.trim();
            config.computer.vision.provider = (!trimmed.is_empty()).then(|| trimmed.to_string());
            vision_changed = true;
        }
        "computer.vision.model" => {
            let Some(raw) = params.value.as_str() else {
                return WsResponse::err(
                    &req.id,
                    "INVALID_PARAMS",
                    "computer.vision.model takes a model id (empty to clear)",
                );
            };
            let trimmed = raw.trim();
            config.computer.vision.model = (!trimmed.is_empty()).then(|| trimmed.to_string());
            vision_changed = true;
        }
        "computer.vision.timeout_secs" => match params.value.as_u64() {
            // Zero would make every lookup fail instantly; the resolver floors
            // it anyway, and accepting it would store a setting that reads as
            // "on" while answering nothing.
            Some(v) if v > 0 => {
                config.computer.vision.timeout_secs = v;
                vision_changed = true;
            }
            _ => {
                return WsResponse::err(
                    &req.id,
                    "INVALID_PARAMS",
                    "computer.vision.timeout_secs takes a positive number of seconds",
                )
            }
        },
        "heartbeat.enabled" => {
            if let Some(v) = params.value.as_bool() {
                config.heartbeat.enabled = v;
            }
        }
        "heartbeat.interval_seconds" => {
            if let Some(v) = params.value.as_u64() {
                config.heartbeat.interval_seconds = v;
            }
        }
        "heartbeat.active_hours_start" => {
            if let Some(v) = params.value.as_str() {
                config.heartbeat.active_hours_start = v.to_string();
            }
        }
        "heartbeat.active_hours_end" => {
            if let Some(v) = params.value.as_str() {
                config.heartbeat.active_hours_end = v.to_string();
            }
        }
        "heartbeat.max_consecutive_idle" => {
            if let Some(v) = params.value.as_u64() {
                config.heartbeat.max_consecutive_idle = v as u32;
            }
        }
        "channels.add" => {
            #[derive(Debug, Deserialize)]
            struct ChannelAddPayload {
                name: String,
                channel_type: String,
                enabled: Option<bool>,
                agent_id: Option<String>,
                credentials: Option<HashMap<String, String>>,
            }
            let payload: ChannelAddPayload = match serde_json::from_value(params.value) {
                Ok(p) => p,
                Err(e) => return WsResponse::err(&req.id, "INVALID_PARAMS", e.to_string()),
            };
            let channel_type = match payload.channel_type.as_str() {
                "telegram" => crate::channels::ChannelType::Telegram,
                "discord" => crate::channels::ChannelType::Discord,
                "slack" => crate::channels::ChannelType::Slack,
                "whatsapp" => crate::channels::ChannelType::Whatsapp,
                "qq" => crate::channels::ChannelType::Qq,
                "feishu" => crate::channels::ChannelType::Feishu,
                "signal" => crate::channels::ChannelType::Signal,
                "imessage" => crate::channels::ChannelType::Imessage,
                "webchat" => crate::channels::ChannelType::Webchat,
                "websocket" => crate::channels::ChannelType::Websocket,
                "web_terminal" => crate::channels::ChannelType::WebTerminal,
                other => {
                    return WsResponse::err(
                        &req.id,
                        "INVALID_CHANNEL_TYPE",
                        format!("Unknown channel type: {}", other),
                    )
                }
            };
            let mut ch = crate::gateway::ChannelConfig::new(channel_type);
            if let Some(v) = payload.enabled {
                ch.enabled = v;
            }
            if let Some(v) = payload.agent_id {
                ch.agent_id = Some(v);
            }
            if let Some(v) = payload.credentials {
                ch.credentials = v;
            }
            config.channels.insert(payload.name.clone(), ch);
        }
        "channels.update" => {
            #[derive(Debug, Deserialize)]
            struct ChannelUpdatePayload {
                name: String,
                enabled: Option<bool>,
                agent_id: Option<String>,
                credentials: Option<HashMap<String, String>>,
            }
            let payload: ChannelUpdatePayload = match serde_json::from_value(params.value) {
                Ok(p) => p,
                Err(e) => return WsResponse::err(&req.id, "INVALID_PARAMS", e.to_string()),
            };
            match config.channels.get_mut(&payload.name) {
                Some(ch) => {
                    if let Some(v) = payload.enabled {
                        ch.enabled = v;
                    }
                    if let Some(v) = payload.agent_id {
                        ch.agent_id = Some(v);
                    }
                    if let Some(v) = payload.credentials {
                        ch.credentials = v;
                    }
                }
                None => {
                    return WsResponse::err(
                        &req.id,
                        "CHANNEL_NOT_FOUND",
                        format!("Channel '{}' not found", payload.name),
                    )
                }
            }
        }
        "channels.remove" => {
            if let Some(name) = params.value.as_str() {
                config.channels.remove(name);
            } else {
                return WsResponse::err(&req.id, "INVALID_PARAMS", "Expected channel name string");
            }
        }
        "channels.set_enabled" => {
            #[derive(Debug, Deserialize)]
            struct SetEnabledPayload {
                name: String,
                enabled: bool,
            }
            let payload: SetEnabledPayload = match serde_json::from_value(params.value) {
                Ok(p) => p,
                Err(e) => return WsResponse::err(&req.id, "INVALID_PARAMS", e.to_string()),
            };
            match config.channels.get_mut(&payload.name) {
                Some(ch) => ch.enabled = payload.enabled,
                None => {
                    return WsResponse::err(
                        &req.id,
                        "CHANNEL_NOT_FOUND",
                        format!("Channel '{}' not found", payload.name),
                    )
                }
            }
        }
        "tui.theme" => {
            match serde_json::from_value::<crate::gateway::ThemeSetting>(params.value.clone()) {
                Ok(setting) => config.tui.theme = setting,
                Err(e) => {
                    return WsResponse::err(
                        &req.id,
                        "INVALID_PARAMS",
                        format!("Expected \"dark\", \"light\" or \"auto\": {e}"),
                    )
                }
            }
        }
        "tui.notify" => match params.value.as_bool() {
            Some(on) => config.tui.notify = on,
            None => {
                return WsResponse::err(
                    &req.id,
                    "INVALID_PARAMS",
                    "Expected a boolean: true rings the terminal when a prompt blocks the turn"
                        .to_string(),
                )
            }
        },
        "permissions.mode" => {
            match crate::tools::PermissionMode::parse(params.value.as_str().unwrap_or_default()) {
                Some(mode) => config.permissions.mode = mode,
                None => {
                    return WsResponse::err(
                        &req.id,
                        "INVALID_PARAMS",
                        "Expected one of \"default\", \"accept_edits\", \"plan\" or \"bypass\"",
                    )
                }
            }
        }
        "permissions.allow_bypass" => match params.value.as_bool() {
            Some(flag) => config.permissions.allow_bypass = flag,
            None => return WsResponse::err(&req.id, "INVALID_PARAMS", "Expected a boolean"),
        },
        "permissions.allow" | "permissions.deny" | "permissions.ask" => {
            let list = match &params.value {
                serde_json::Value::Array(items) => items,
                _ => {
                    return WsResponse::err(
                        &req.id,
                        "INVALID_PARAMS",
                        "Expected an array of rules, each \"tool\" or \"tool:glob\"",
                    )
                }
            };
            let mut rules = Vec::with_capacity(list.len());
            for item in list {
                let Some(rule) = item.as_str() else {
                    return WsResponse::err(
                        &req.id,
                        "INVALID_PARAMS",
                        "Every rule must be a string: \"tool\" or \"tool:glob\"",
                    );
                };
                let trimmed = rule.trim();
                let valid = !trimmed.is_empty()
                    && trimmed
                        .split_once(':')
                        .map(|(name, glob)| !name.is_empty() && !glob.is_empty())
                        .unwrap_or(true);
                if !valid {
                    return WsResponse::err(
                        &req.id,
                        "INVALID_PARAMS",
                        format!("Malformed rule \"{trimmed}\": use \"tool\" or \"tool:glob\""),
                    );
                }
                rules.push(trimmed.to_string());
            }
            match params.path.as_str() {
                "permissions.allow" => config.permissions.allow = rules,
                "permissions.deny" => config.permissions.deny = rules,
                _ => config.permissions.ask = rules,
            }
        }
        "search.provider" => {
            if let Some(v) = params.value.as_str() {
                config.search.provider = v.to_string();
            }
        }
        "search.providers" => {
            if let Some(arr) = params.value.as_array() {
                config.search.providers = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect();
            }
        }
        _ if params.path.starts_with("search.keys.") => {
            let key_name = params.path.strip_prefix("search.keys.").unwrap_or("");
            if !key_name.is_empty() {
                match &params.value {
                    serde_json::Value::String(v) if !v.is_empty() => {
                        config.search.keys.insert(key_name.to_string(), v.clone());
                    }
                    _ => {
                        config.search.keys.remove(key_name);
                    }
                }
            }
        }
        p if p.starts_with("agent_overrides.") => {
            let rest = &p["agent_overrides.".len()..];
            let Some((agent_id, field)) = rest.rsplit_once('.') else {
                return WsResponse::err(
                    &req.id,
                    "INVALID_PARAMS",
                    "Expected path agent_overrides.<agent_id>.<field>",
                );
            };
            match config.apply_agent_override_field(agent_id, field, &params.value) {
                Ok(true) => push_override_agent = Some(agent_id.to_string()),
                Ok(false) => {}
                Err(e) => return WsResponse::err(&req.id, "INVALID_PARAMS", e.to_string()),
            }
        }
        _ => {
            return WsResponse::err(
                &req.id,
                "UNKNOWN_CONFIG_PATH",
                format!("Unknown config path: {}", params.path),
            );
        }
    }

    // Mirror sensitive channel credentials into the secret store so a store
    // copy always exists (the plaintext credentials map stays for backward
    // compatibility until `secrets migrate` strips it).
    for (id, channel_config) in config.channels.iter() {
        if let Err(e) = state
            .secrets
            .persist_channel_secrets(id, &channel_config.credentials)
            .await
        {
            tracing::warn!("Failed to persist channel secrets for '{}': {}", id, e);
        }
    }

    // Persist config to disk so changes survive restarts and trigger hot-reload.
    // Keep the write lock held across persistence so concurrent writers cannot
    // overwrite our update before it is serialized.
    if let Some(config_path) = state.config_path.clone() {
        if let Err(e) = persist_config_atomic(&config_guard, &config_path, Some(&before)).await {
            return WsResponse::err(
                &req.id,
                "PERSIST_FAILED",
                format!("Config updated in memory but failed to persist: {}", e),
            );
        }
    }
    let new_revision = crate::gateway::config_revision(&config_guard);
    let permissions_changed = params.path.starts_with("permissions.");
    let updated_permissions = if permissions_changed {
        Some(config_guard.permissions.clone())
    } else {
        None
    };
    let updated_allow_apps = allow_apps_changed.then(|| config_guard.computer.allow_apps.clone());
    let updated_vision = vision_changed.then(|| config_guard.computer.vision.clone());
    drop(config_guard);

    // Push the recomputed effective config to running agents so the change
    // takes effect from their next turn instead of only on respawn.
    if let Some(agent_id) = push_override_agent {
        push_agent_param_update(state, &agent_id).await;
        // A cost cap set over WS must reach the running guard, not only the
        // config file: the agent it is meant to restrain is the running one.
        let (daily, hourly) = state.config.read().await.agent_cost_limits(&agent_id);
        state
            .agents
            .cost_guard
            .set_agent_limits(&agent_id, daily, hourly);
        // Same for who may use the agent: the router is the gate, and it reads
        // its own copy rather than the config.
        let allowed = state
            .config
            .read()
            .await
            .agent_overrides
            .get(&agent_id)
            .and_then(|o| o.allowed_users.clone())
            .unwrap_or_default();
        state
            .agents
            .router
            .set_agent_principals(&agent_id, allowed)
            .await;
    }
    if push_default_agent {
        push_default_agent_update(state).await;
    }
    // The permission gate reads the shared runtime, not the config snapshot —
    // make the change effective on the very next tool call.
    if let Some(permissions) = updated_permissions {
        state.tools.registry.permissions().reload(&permissions);
    }
    // The per-app boundary is read through a handle shared with every desktop
    // session — a run started before this write keeps running, so the change
    // has to reach it rather than only the config snapshot.
    if let Some(apps) = updated_allow_apps {
        state.tools.computer_allow_apps.replace(apps);
    }
    // The model directory and recognition preset are read by tools that were
    // built at startup and have no config in hand — publishing the edit is what
    // makes "switch to Chinese" take effect on the next frame instead of on the
    // next launch.
    if let Some(vision) = updated_vision {
        crate::computer::vision::model_download::install_settings(&vision);
    }

    WsResponse::ok(
        &req.id,
        serde_json::json!({
            "status": "updated",
            "path": params.path,
            "revision": new_revision,
        }),
    )
}

/// Optimistic-lock conflict response: the config changed since `expected` was
/// read. Built as a literal because `WsResponse::err` always drops the payload,
/// and the client needs the current revision to retry.
/// First 12 hex chars of a hash, for a readable error message.
fn short_hash(hash: &str) -> &str {
    &hash[..hash.len().min(12)]
}

fn revision_conflict(req: &WsRequest, expected: &str, current: &str) -> WsResponse {
    WsResponse {
        frame_type: "res",
        id: req.id.clone(),
        ok: false,
        payload: Some(serde_json::json!({
            "current_revision": current,
            "expected_revision": expected,
        })),
        error: Some(WsError {
            code: "REVISION_CONFLICT".to_string(),
            message: format!(
                "Config changed since revision {} was read (current {}). \
                 Re-run config.get and retry.",
                short_hash(expected),
                short_hash(current)
            ),
        }),
    }
}

/// Recompute `agent_id`'s effective config (`base_config + agent_overrides`)
/// and push it to the running instance. No-op when the agent is not running —
/// the persisted override is merged at next spawn.
async fn push_agent_param_update(state: &Arc<GatewayState>, agent_id: &str) {
    let handle = {
        let agents = state.agents.agents.read().await;
        agents.get(agent_id).cloned()
    };
    let Some(handle) = handle else {
        debug!("Agent '{}' is not running; override applies on next spawn", agent_id);
        return;
    };
    let mut effective = handle.base_config.clone();
    {
        let config = state.config.read().await;
        config.apply_agent_overrides(agent_id, &mut effective);
    }
    if let Err(e) = handle
        .tx
        .send(crate::gateway::AgentCommand::UpdateConfig(effective))
        .await
    {
        warn!("Failed to push config update to agent '{}': {}", agent_id, e);
    }
}

/// Push the current `default_agent` config to the running `default` agent,
/// re-applying the spawn-time identity augmentation to the system prompt.
///
/// `pub(crate)` so the harness scalar optimizer can hot-update a running
/// default agent with the same push the `config.set` handler uses.
pub(crate) async fn push_default_agent_update(state: &Arc<GatewayState>) {
    let handle = {
        let agents = state.agents.agents.read().await;
        agents.get("default").cloned()
    };
    let Some(handle) = handle else {
        debug!("Default agent is not running; change applies on next spawn");
        return;
    };
    let effective = {
        let config = state.config.read().await;
        let mut effective =
            crate::gateway::augment_default_agent_config(&config.default_agent, &state.paths);
        effective.agent_id = Some("default".to_string());
        config.apply_agent_overrides("default", &mut effective);
        effective
    };
    if let Err(e) = handle
        .tx
        .send(crate::gateway::AgentCommand::UpdateConfig(effective))
        .await
    {
        warn!("Failed to push config update to default agent: {}", e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::state_tests::make_test_state;
    use crate::gateway::GatewayConfig;
    use crate::model_router::{ProviderConfig, ProviderType};

    fn req(id: &str, method: &str, params: serde_json::Value) -> WsRequest {
        WsRequest {
            frame_type: "req".to_string(),
            id: id.to_string(),
            method: method.to_string(),
            params: Some(params),
        }
    }

    async fn register_provider(state: &GatewayState, name: &str, models: &[&str]) {
        let config = ProviderConfig {
            provider_type: ProviderType::OpenAi,
            models: models.iter().map(|s| s.to_string()).collect(),
            default_model: models.first().map(|s| s.to_string()).unwrap_or_default(),
            api_key: "test-key".to_string().into(),
            api_keys: vec![],
            auth_profile: None,
            oauth: None,
            base_url: None,
            timeout: std::time::Duration::from_secs(30),
            max_retries: 3,
            retry_delay_ms: 1000,
            cache_ttl: None,
        };
        state
            .infra
            .model_router
            .add_provider(name, config)
            .await
            .expect("register provider");
    }

    async fn set_and_ok(
        state: &Arc<GatewayState>,
        path: &str,
        value: serde_json::Value,
    ) -> WsResponse {
        handle_config_set(
            &req("r", "config.set", serde_json::json!({ "path": path, "value": value })),
            state,
        )
        .await
    }

    #[tokio::test]
    async fn config_get_reports_all_sections() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        let res = handle_config_get(&req("g", "config.get", serde_json::json!({})), &state).await;
        assert!(res.ok);
        let p = res.payload.expect("payload");
        assert!(p["model"].as_str().is_some());
        assert!(p["model_provider"].as_str().is_some());
        assert!(p["agent_models"].is_object());
        assert!(p["heartbeat"]["enabled"].is_boolean());
        assert!(p["channels"].is_array());
        assert!(p["auth_mode"].as_str().is_some());
        assert!(p["tui"]["theme"].as_str().is_some());
        assert!(p["search"]["provider"].as_str().is_some());
        assert!(p["permissions"]["mode"].as_str().is_some());
        assert!(p["permissions"]["allow"].is_array());
        assert!(p["permissions"]["allow_bypass"].is_boolean());
        assert!(p["computer"]["allow_apps"].is_array());
        assert!(p["computer"]["enabled"].is_boolean());
    }

    #[tokio::test]
    async fn config_set_permissions_mode_roundtrip_and_rejects_junk() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);

        let res = set_and_ok(&state, "permissions.mode", serde_json::json!("plan")).await;
        assert!(res.ok, "plan must set: {:?}", res.error);
        assert_eq!(state.config.read().await.permissions.mode, crate::tools::PermissionMode::Plan);
        // The shared runtime sees it too — the gate is effective immediately.
        assert_eq!(
            state
                .tools
                .registry
                .permissions()
                .effective_mode("any-session"),
            crate::tools::PermissionMode::Plan
        );

        let res = handle_config_get(&req("g", "config.get", serde_json::json!({})), &state).await;
        assert_eq!(res.payload.expect("payload")["permissions"]["mode"].as_str(), Some("plan"));

        // Junk is rejected with the four values named, prior value intact.
        let res = set_and_ok(&state, "permissions.mode", serde_json::json!("neon")).await;
        assert!(!res.ok);
        assert_eq!(res.error.as_ref().map(|e| e.code.as_str()), Some("INVALID_PARAMS"));
        assert!(res
            .error
            .as_ref()
            .map(|e| e.message.contains("bypass"))
            .unwrap_or(false));
        assert_eq!(
            state.config.read().await.permissions.mode,
            crate::tools::PermissionMode::Plan,
            "the reject must leave the previous value intact"
        );
    }

    #[tokio::test]
    async fn config_set_permissions_rules_replace_and_validate() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);

        let res = set_and_ok(
            &state,
            "permissions.allow",
            serde_json::json!(["grep", "shell:git status*"]),
        )
        .await;
        assert!(res.ok, "rules must set: {:?}", res.error);
        assert_eq!(
            state.config.read().await.permissions.allow,
            vec!["grep".to_string(), "shell:git status*".to_string()]
        );
        assert_eq!(
            state.tools.registry.permissions().config_projection().allow,
            vec!["grep".to_string(), "shell:git status*".to_string()],
            "the runtime must reload after the write"
        );

        // Malformed rules are refused whole, not applied partially.
        let res =
            set_and_ok(&state, "permissions.deny", serde_json::json!(["shell", "shell:"])).await;
        assert!(!res.ok);
        assert_eq!(res.error.as_ref().map(|e| e.code.as_str()), Some("INVALID_PARAMS"));
        assert!(state.config.read().await.permissions.deny.is_empty());
    }

    #[tokio::test]
    async fn config_set_permissions_allow_bypass_is_a_bool() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        let res = set_and_ok(&state, "permissions.allow_bypass", serde_json::json!(true)).await;
        assert!(res.ok);
        assert!(state.config.read().await.permissions.allow_bypass);
        assert!(state.tools.registry.permissions().allow_bypass());

        let res = set_and_ok(&state, "permissions.allow_bypass", serde_json::json!("yes")).await;
        assert!(!res.ok);
        assert_eq!(res.error.as_ref().map(|e| e.code.as_str()), Some("INVALID_PARAMS"));
        assert!(state.config.read().await.permissions.allow_bypass);
    }

    #[tokio::test]
    async fn config_set_computer_allow_apps_reaches_running_sessions() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);

        let res = set_and_ok(
            &state,
            "computer.allow_apps",
            serde_json::json!(["Safari", " Google Chrome* "]),
        )
        .await;
        assert!(res.ok, "the list must set: {:?}", res.error);
        assert_eq!(
            state.config.read().await.computer.allow_apps,
            vec!["Safari".to_string(), " Google Chrome* ".to_string()],
            "the config keeps what was written"
        );
        // A session built before the write holds the same handle, so the
        // boundary must already read the new list — and trim the blanks.
        assert_eq!(
            state.tools.computer_allow_apps.entries(),
            vec!["Safari".to_string(), "Google Chrome*".to_string()]
        );
        assert!(state
            .tools
            .computer_allow_apps
            .refusal(Some("1Password"))
            .is_some());
        assert!(state
            .tools
            .computer_allow_apps
            .refusal(Some("google chrome"))
            .is_none());

        // A string instead of a list is refused, and the previous list stands.
        let res = set_and_ok(&state, "computer.allow_apps", serde_json::json!("Safari")).await;
        assert!(!res.ok);
        assert_eq!(res.error.as_ref().map(|e| e.code.as_str()), Some("INVALID_PARAMS"));
        assert_eq!(state.tools.computer_allow_apps.entries().len(), 2);
    }

    #[tokio::test]
    async fn config_set_tui_theme_roundtrip() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);

        let res = set_and_ok(&state, "tui.theme", serde_json::json!("light")).await;
        assert!(res.ok, "light must set: {:?}", res.error);
        assert_eq!(state.config.read().await.tui.theme, crate::gateway::ThemeSetting::Light);

        let res = handle_config_get(&req("g", "config.get", serde_json::json!({})), &state).await;
        let p = res.payload.expect("payload");
        assert_eq!(p["tui"]["theme"].as_str(), Some("light"));

        // A value the enum does not know is rejected, not silently ignored.
        let res = set_and_ok(&state, "tui.theme", serde_json::json!("neon")).await;
        assert!(!res.ok);
        assert_eq!(res.error.as_ref().map(|e| e.code.as_str()), Some("INVALID_PARAMS"));
        assert_eq!(
            state.config.read().await.tui.theme,
            crate::gateway::ThemeSetting::Light,
            "the reject must leave the previous value intact"
        );
    }

    /// The two `[tui]` preferences are separate paths: setting one must leave
    /// the other standing, or someone who silenced notifications would get them
    /// back the next time they changed the theme.
    #[tokio::test]
    async fn config_set_tui_notify_leaves_the_theme_alone() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        set_and_ok(&state, "tui.theme", serde_json::json!("light")).await;

        let res = set_and_ok(&state, "tui.notify", serde_json::json!(false)).await;
        assert!(res.ok, "silencing must set: {:?}", res.error);
        {
            let cfg = state.config.read().await;
            assert!(!cfg.tui.notify);
            assert_eq!(cfg.tui.theme, crate::gateway::ThemeSetting::Light, "the neighbour holds");
        }

        let res = handle_config_get(&req("g", "config.get", serde_json::json!({})), &state).await;
        let p = res.payload.expect("payload");
        assert_eq!(p["tui"]["notify"].as_bool(), Some(false));

        // A non-bool is rejected, not coerced — and the reject is inert.
        let res = set_and_ok(&state, "tui.notify", serde_json::json!("no")).await;
        assert!(!res.ok);
        assert!(!state.config.read().await.tui.notify);
    }

    #[tokio::test]
    async fn config_set_agent_models_binds_and_clears() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        register_provider(&state, "openai", &["gpt-4o"]).await;
        let res = set_and_ok(&state, "agent_models.default", serde_json::json!("gpt-4o")).await;
        assert!(res.ok);
        assert_eq!(
            state
                .config
                .read()
                .await
                .agent_models
                .get("default")
                .cloned(),
            Some("gpt-4o".into())
        );

        // Null clears the binding.
        let res = set_and_ok(&state, "agent_models.default", serde_json::Value::Null).await;
        assert!(res.ok);
        assert!(!state
            .config
            .read()
            .await
            .agent_models
            .contains_key("default"));
    }

    #[tokio::test]
    async fn config_set_agent_models_rejects_unknown_model() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        let res = set_and_ok(&state, "agent_models.default", serde_json::json!("nope")).await;
        assert!(!res.ok);
        assert_eq!(res.error.as_ref().map(|e| e.code.as_str()), Some("MODEL_NOT_FOUND"));
        assert!(!state
            .config
            .read()
            .await
            .agent_models
            .contains_key("default"));
    }

    /// A provider-qualified cloud ref is a valid agent binding; a `cloud/` ref
    /// for an unserved id is not.
    #[tokio::test]
    async fn config_set_agent_models_accepts_qualified_cloud_ref() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        register_provider(&state, "cloud", &["deepseek-v4-pro"]).await;

        let res =
            set_and_ok(&state, "agent_models.default", serde_json::json!("cloud/deepseek-v4-pro"))
                .await;
        assert!(res.ok, "qualified cloud ref should bind: {:?}", res.error);
        assert_eq!(
            state
                .config
                .read()
                .await
                .agent_models
                .get("default")
                .cloned(),
            Some("cloud/deepseek-v4-pro".into())
        );

        let res = set_and_ok(&state, "agent_models.other", serde_json::json!("cloud/ghost")).await;
        assert!(!res.ok);
        assert_eq!(res.error.as_ref().map(|e| e.code.as_str()), Some("MODEL_NOT_FOUND"));
    }

    #[tokio::test]
    async fn config_set_model_switches_router_and_config() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        register_provider(&state, "openai", &["gpt-4o"]).await;
        let res = set_and_ok(&state, "model", serde_json::json!("gpt-4o")).await;
        assert!(res.ok);
        assert_eq!(state.infra.model_router.get_default_model().await, "gpt-4o");
        assert_eq!(state.config.read().await.model, "gpt-4o");
    }

    #[tokio::test]
    async fn config_set_unknown_path_errors() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        let res = set_and_ok(&state, "no.such.path", serde_json::json!(1)).await;
        assert!(!res.ok);
        assert_eq!(res.error.as_ref().map(|e| e.code.as_str()), Some("UNKNOWN_CONFIG_PATH"));
    }

    #[tokio::test]
    async fn config_set_default_agent_roundtrip() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        assert!(
            set_and_ok(&state, "default_agent.temperature", serde_json::json!(0.7))
                .await
                .ok
        );
        assert!(
            set_and_ok(&state, "default_agent.max_tokens", serde_json::json!(2048))
                .await
                .ok
        );
        assert!(
            set_and_ok(&state, "default_agent.max_turns", serde_json::json!(5))
                .await
                .ok
        );
        assert!(
            set_and_ok(&state, "default_agent.workspace_only", serde_json::json!(true))
                .await
                .ok
        );

        let res = handle_config_get(&req("g", "config.get", serde_json::json!({})), &state).await;
        let p = res.payload.expect("payload");
        // Temperature is stored as f32, so the f64 readback is inexact.
        let t = p["default_agent"]["temperature"]
            .as_f64()
            .expect("temperature");
        assert!((t - 0.7).abs() < 1e-6, "temperature {t} should be ~0.7");
        assert_eq!(p["default_agent"]["max_tokens"].as_u64(), Some(2048));
        assert_eq!(p["default_agent"]["max_turns"].as_u64(), Some(5));
        assert_eq!(p["default_agent"]["workspace_only"].as_bool(), Some(true));
    }

    #[tokio::test]
    async fn config_set_heartbeat_roundtrip() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        assert!(
            set_and_ok(&state, "heartbeat.enabled", serde_json::json!(true))
                .await
                .ok
        );
        assert!(
            set_and_ok(&state, "heartbeat.interval_seconds", serde_json::json!(42))
                .await
                .ok
        );
        assert!(
            set_and_ok(&state, "heartbeat.active_hours_start", serde_json::json!("09:00"))
                .await
                .ok
        );

        let res = handle_config_get(&req("g", "config.get", serde_json::json!({})), &state).await;
        let p = res.payload.expect("payload");
        assert_eq!(p["heartbeat"]["enabled"].as_bool(), Some(true));
        assert_eq!(p["heartbeat"]["interval_seconds"].as_u64(), Some(42));
        assert_eq!(p["heartbeat"]["active_hours_start"].as_str(), Some("09:00"));
    }

    /// Switching the recognition model is a config write, and an unknown name
    /// must be refused rather than stored: a user who asked for Chinese and got
    /// english silently is the failure this path exists to prevent.
    ///
    /// The process-wide settings handle is global, so this test restores the
    /// default preset before returning rather than leaving a Chinese default
    /// behind for whatever else reads a screen in this binary. `serial`
    /// because the other vision test publishes to the same handle.
    #[serial_test::serial]
    #[tokio::test]
    async fn config_set_vision_ocr_roundtrips_and_refuses_junk() {
        use crate::computer::vision::model_download::{shared_settings, OcrPreset};

        let state = Arc::new(make_test_state(GatewayConfig::default()).await);

        let res = set_and_ok(&state, "computer.vision.ocr", serde_json::json!("ppocrv3-ch")).await;
        assert!(res.ok, "the preset must set: {:?}", res.error);
        assert_eq!(state.config.read().await.computer.vision.ocr, "ppocrv3-ch");
        // Published, not only stored: the tools that read a screen have no
        // config in hand and ask the shared handle.
        assert_eq!(shared_settings().ocr_preset(), "ppocrv3-ch");

        let res = handle_config_get(&req("g", "config.get", serde_json::json!({})), &state).await;
        let p = res.payload.expect("payload");
        assert_eq!(p["computer"]["vision"]["ocr"].as_str(), Some("ppocrv3-ch"));
        assert!(p["computer"]["vision"]["ocr_installed"].is_boolean());
        let presets = p["computer"]["vision"]["ocr_presets"]
            .as_array()
            .expect("the choices are reported");
        assert_eq!(presets.len(), OcrPreset::all().len());
        assert!(presets.iter().any(|v| v["key"] == "ppocrv3-ch"));
        assert!(presets.iter().all(|v| v["label"].as_str().is_some()));

        // A name no preset has is refused, and the reject is inert.
        let res = set_and_ok(&state, "computer.vision.ocr", serde_json::json!("ppocrv4")).await;
        assert!(!res.ok);
        assert_eq!(res.error.as_ref().map(|e| e.code.as_str()), Some("INVALID_PARAMS"));
        assert!(
            res.error
                .as_ref()
                .is_some_and(|e| e.message.contains("ppocrv3-ch")),
            "the refusal must name the choices: {:?}",
            res.error
        );
        assert_eq!(
            state.config.read().await.computer.vision.ocr,
            "ppocrv3-ch",
            "the reject must leave the previous preset intact"
        );

        // A non-string, too — not coerced into the default.
        let res = set_and_ok(&state, "computer.vision.ocr", serde_json::json!(3)).await;
        assert!(!res.ok);
        assert_eq!(state.config.read().await.computer.vision.ocr, "ppocrv3-ch");

        // Leave the process on the default preset for the rest of the binary.
        let _ = set_and_ok(&state, "computer.vision.ocr", serde_json::json!("ppocrv3-en")).await;
    }

    /// The mode decides whether pixels are consulted at all; junk must not
    /// become "auto" by omission, and the neighbour fields must survive.
    #[serial_test::serial]
    #[tokio::test]
    async fn config_set_vision_mode_normalises_and_refuses_junk() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);

        let res = set_and_ok(&state, "computer.vision.mode", serde_json::json!(" LOCAL ")).await;
        assert!(res.ok, "the mode must set: {:?}", res.error);
        assert_eq!(state.config.read().await.computer.vision.mode, "local");

        let res = set_and_ok(&state, "computer.vision.mode", serde_json::json!("sometimes")).await;
        assert!(!res.ok);
        assert_eq!(res.error.as_ref().map(|e| e.code.as_str()), Some("INVALID_PARAMS"));
        assert_eq!(
            state.config.read().await.computer.vision.mode,
            "local",
            "the reject must leave the previous mode intact"
        );

        // Each field is its own path: setting the directory must not reset the
        // mode or the preset.
        let _ = set_and_ok(&state, "computer.vision.ocr", serde_json::json!("ppocrv3-ch")).await;
        let res =
            set_and_ok(&state, "computer.vision.model_dir", serde_json::json!(" /tmp/models "))
                .await;
        assert!(res.ok, "the directory must set: {:?}", res.error);
        {
            let cfg = state.config.read().await;
            assert_eq!(cfg.computer.vision.model_dir, "/tmp/models", "stored trimmed");
            assert_eq!(cfg.computer.vision.mode, "local", "the neighbour holds");
            assert_eq!(cfg.computer.vision.ocr, "ppocrv3-ch", "the neighbour holds");
        }

        // Zero seconds would make every lookup fail instantly.
        let res = set_and_ok(&state, "computer.vision.timeout_secs", serde_json::json!(0)).await;
        assert!(!res.ok);
        assert_eq!(res.error.as_ref().map(|e| e.code.as_str()), Some("INVALID_PARAMS"));
        assert!(
            state.config.read().await.computer.vision.timeout_secs > 0,
            "the reject must leave the previous timeout intact"
        );

        let _ = set_and_ok(&state, "computer.vision.ocr", serde_json::json!("ppocrv3-en")).await;
    }

    /// The API rung is two paths, and it only exists when both are set. An
    /// empty string has to *clear* rather than store `Some("")` — otherwise
    /// `has_api()` sees a provider and a blank model, calls it configured, and
    /// the resolver hands back a source that cannot answer.
    #[serial_test::serial]
    #[tokio::test]
    async fn config_set_vision_api_rung_stores_and_clears() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);

        let res =
            set_and_ok(&state, "computer.vision.provider", serde_json::json!(" anthropic ")).await;
        assert!(res.ok, "the provider must set: {:?}", res.error);
        let res = set_and_ok(&state, "computer.vision.model", serde_json::json!("claude-x")).await;
        assert!(res.ok, "the model must set: {:?}", res.error);
        {
            let cfg = state.config.read().await;
            assert_eq!(cfg.computer.vision.provider.as_deref(), Some("anthropic"), "trimmed");
            assert_eq!(cfg.computer.vision.model.as_deref(), Some("claude-x"));
            // Both halves present is what makes the rung exist.
            let resolver = crate::computer::vision::resolver::VisionResolver::from_config(
                &cfg.computer.vision,
                crate::computer::vision::model_download::LocalModels::default(),
            );
            assert!(resolver.has_api(), "both halves set means the rung answers");
        }

        // Clearing one half turns the rung off rather than leaving a blank.
        let res = set_and_ok(&state, "computer.vision.provider", serde_json::json!("   ")).await;
        assert!(res.ok);
        {
            let cfg = state.config.read().await;
            assert_eq!(cfg.computer.vision.provider, None, "blank clears, not Some(\"\")");
            assert_eq!(
                cfg.computer.vision.model.as_deref(),
                Some("claude-x"),
                "the other half is its own path"
            );
            let resolver = crate::computer::vision::resolver::VisionResolver::from_config(
                &cfg.computer.vision,
                crate::computer::vision::model_download::LocalModels::default(),
            );
            assert!(!resolver.has_api(), "one half cleared means no rung");
        }

        // Junk is refused, not coerced — a number is not a provider id.
        let res = set_and_ok(&state, "computer.vision.provider", serde_json::json!(7)).await;
        assert!(!res.ok);
        assert_eq!(res.error.as_ref().map(|e| e.code.as_str()), Some("INVALID_PARAMS"));
        assert_eq!(state.config.read().await.computer.vision.provider, None);
    }

    #[tokio::test]
    async fn config_set_channels_add_update_remove() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        let add = set_and_ok(
            &state,
            "channels.add",
            serde_json::json!({
                "name": "tg",
                "channel_type": "telegram",
                "enabled": true,
            }),
        )
        .await;
        assert!(add.ok);
        let added = state.config.read().await.channels.get("tg").cloned();
        assert!(added.is_some(), "channel should be added to config");
        assert_eq!(added.unwrap().enabled, true);

        // Update flips enabled off.
        let upd = set_and_ok(
            &state,
            "channels.update",
            serde_json::json!({ "name": "tg", "enabled": false }),
        )
        .await;
        assert!(upd.ok);
        assert_eq!(
            state
                .config
                .read()
                .await
                .channels
                .get("tg")
                .unwrap()
                .enabled,
            false
        );

        // Remove deletes the channel.
        let rm = set_and_ok(&state, "channels.remove", serde_json::json!("tg")).await;
        assert!(rm.ok);
        assert!(state.config.read().await.channels.get("tg").is_none());
    }

    #[tokio::test]
    async fn config_set_agent_overrides_roundtrip() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        let res =
            set_and_ok(&state, "agent_overrides.alice.temperature", serde_json::json!(0.3)).await;
        assert!(res.ok);

        let res = handle_config_get(&req("g", "config.get", serde_json::json!({})), &state).await;
        let p = res.payload.expect("payload");
        let t = p["agent_overrides"]["alice"]["temperature"]
            .as_f64()
            .expect("temperature override");
        assert!((t - 0.3).abs() < 1e-6, "temperature {t} should be ~0.3");

        // Null clears the override; the now-empty entry is dropped.
        let res =
            set_and_ok(&state, "agent_overrides.alice.temperature", serde_json::Value::Null).await;
        assert!(res.ok);
        let res = handle_config_get(&req("g2", "config.get", serde_json::json!({})), &state).await;
        let p = res.payload.expect("payload");
        assert!(p["agent_overrides"]["alice"].is_null());
    }

    #[tokio::test]
    async fn config_set_agent_overrides_rejects_unknown_field() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        let res = set_and_ok(&state, "agent_overrides.alice.nope", serde_json::json!(1)).await;
        assert!(!res.ok);
        assert_eq!(res.error.as_ref().map(|e| e.code.as_str()), Some("INVALID_PARAMS"));
    }

    #[tokio::test]
    async fn config_set_agent_overrides_pushes_to_running_agent() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);

        // Insert a fake running agent with a known base config.
        let provider: Arc<dyn crate::providers::Provider> =
            Arc::new(crate::providers::mock::MockProvider::new());
        let tools = Arc::new(crate::tools::ToolRegistry::new());
        let base = crate::agent::AgentConfig {
            temperature: 0.8,
            ..Default::default()
        };
        let agent = Arc::new(crate::agent::Agent::new(base.clone(), provider, tools));
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let (query_tx, _query_rx) = tokio::sync::mpsc::channel(1);
        let handle = crate::gateway::AgentHandle {
            id: "alice".to_string(),
            config: base.clone(),
            base_config: base,
            tx,
            query_tx,
            busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            agent,
        };
        state
            .agents
            .agents
            .write()
            .await
            .insert("alice".to_string(), handle);

        let res =
            set_and_ok(&state, "agent_overrides.alice.temperature", serde_json::json!(0.3)).await;
        assert!(res.ok);

        // The push sends UpdateConfig(base + overrides) on the command channel.
        let cmd = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("push should send a command")
            .expect("channel open");
        match cmd {
            crate::gateway::AgentCommand::UpdateConfig(cfg) => {
                assert!(
                    (cfg.temperature - 0.3).abs() < 1e-6,
                    "pushed temperature {} should be ~0.3",
                    cfg.temperature
                );
            }
            other => panic!("expected UpdateConfig, got {:?}", other),
        }
    }

    async fn set_with_base(
        state: &Arc<GatewayState>,
        path: &str,
        value: serde_json::Value,
        base_revision: Option<&str>,
    ) -> WsResponse {
        let mut params = serde_json::json!({ "path": path, "value": value });
        if let Some(br) = base_revision {
            params["base_revision"] = serde_json::Value::String(br.to_string());
        }
        handle_config_set(&req("r", "config.set", params), state).await
    }

    #[tokio::test]
    async fn config_get_includes_revision() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        let res = handle_config_get(&req("g", "config.get", serde_json::json!({})), &state).await;
        assert!(res.ok);
        let p = res.payload.expect("payload");
        let revision = p["revision"].as_str().expect("revision");
        assert_eq!(revision.len(), 64, "sha256 hex should be 64 chars");
    }

    #[tokio::test]
    async fn config_set_with_matching_base_revision_succeeds() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        let get = handle_config_get(&req("g", "config.get", serde_json::json!({})), &state).await;
        let revision = get.payload.unwrap()["revision"]
            .as_str()
            .unwrap()
            .to_string();

        let res = set_with_base(
            &state,
            "default_agent.temperature",
            serde_json::json!(0.9),
            Some(&revision),
        )
        .await;
        assert!(res.ok, "matching base_revision should succeed");
        let payload = res.payload.unwrap();
        let new_rev = payload["revision"].as_str().unwrap();
        assert_ne!(new_rev, revision, "revision must change after a write");
    }

    #[tokio::test]
    async fn config_set_with_stale_base_revision_conflicts() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        let get = handle_config_get(&req("g", "config.get", serde_json::json!({})), &state).await;
        let get_payload = get.payload.unwrap();
        let stale = get_payload["revision"].as_str().unwrap().to_string();

        // Another writer changes the config, invalidating `stale`.
        let other = set_and_ok(&state, "default_agent.temperature", serde_json::json!(0.9)).await;
        assert!(other.ok);

        let pre_max_tokens = state.config.read().await.default_agent.max_tokens;
        let res = set_with_base(
            &state,
            "default_agent.max_tokens",
            serde_json::json!(2048),
            Some(&stale),
        )
        .await;
        assert!(!res.ok);
        assert_eq!(res.error.as_ref().unwrap().code, "REVISION_CONFLICT");
        let payload = res.payload.expect("conflict payload");
        assert!(payload["current_revision"].as_str().is_some());
        assert_eq!(payload["expected_revision"], serde_json::json!(stale));
        // The target field must NOT have been mutated.
        assert_eq!(state.config.read().await.default_agent.max_tokens, pre_max_tokens);
    }

    #[tokio::test]
    async fn config_set_stale_base_does_not_switch_router() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        register_provider(&state, "openai", &["gpt-4o"]).await;

        // A bogus base_revision must fail fast — before the model-router side
        // effect — so the default model is not switched.
        let res =
            set_with_base(&state, "model", serde_json::json!("gpt-4o"), Some("deadbeef")).await;
        assert!(!res.ok);
        assert_eq!(res.error.as_ref().unwrap().code, "REVISION_CONFLICT");
        assert_ne!(
            state.infra.model_router.get_default_model().await,
            "gpt-4o",
            "router must not switch when CAS fails"
        );
    }

    #[tokio::test]
    async fn config_set_empty_base_revision_treated_as_absent() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        let res =
            set_with_base(&state, "default_agent.temperature", serde_json::json!(0.5), Some(""))
                .await;
        assert!(res.ok, "empty base_revision must be ignored");
    }

    #[tokio::test]
    async fn config_set_success_returns_new_revision() {
        let state = Arc::new(make_test_state(GatewayConfig::default()).await);
        let res = set_and_ok(&state, "heartbeat.enabled", serde_json::json!(true)).await;
        assert!(res.ok);
        let payload = res.payload.unwrap();
        let returned = payload["revision"].as_str().unwrap().to_string();
        let config = state.config.read().await;
        let current = crate::gateway::config_revision(&config);
        assert_eq!(returned, current);
    }
}
