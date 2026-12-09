//! Anthropic prompt-cache breakpoints.
//!
//! Syscity keeps its request prefix byte-stable on purpose — the skill index is
//! names-only, the current time is a trailing transient message instead of part
//! of the system prompt — but stability alone buys nothing: Anthropic only
//! caches up to an explicit `cache_control` marker, and until now this client
//! sent none. It read `cache_read_input_tokens` back and nothing ever asked for
//! a write.
//!
//! Three rules, borrowed from Hermes' `agent/prompt_caching.py`:
//!
//! 1. **Markers are a rolling window, never an accumulation.** Anthropic honours
//!    at most four, and a request that exceeds that is rejected. The budget here
//!    is fixed: the static system prompt, the tool block, and the last two
//!    messages — exactly `MAX_BREAKPOINTS`, recomputed per request rather than
//!    grown per request.
//! 2. **A one-shot request gets no marker.** A cache write costs more than a
//!    plain read (1.25x at the 5m TTL), so marking a request that nothing will
//!    ever read the prefix back from is a pure loss — a single-turn call with no
//!    tools, or a title/summary request. Those are skipped.
//! 3. **Content is never rewritten.** Markers are attached to blocks that
//!    already exist; no text is split, moved or re-generated here. The one
//!    exception is structural: the system prompt becomes a one-element text
//!    block array instead of a bare string, because a marker can only sit on a
//!    block.
//!
//! Markers are applied to the serialized request body, after `merge_extra`, so
//! provider-specific overrides cannot silently drop them and the request structs
//! stay a faithful description of the wire format.
//!
//! Deliberately absent, relative to Hermes: TTL tiers (`auto`/`1h` routing), a
//! cache-warmer, prefix sharing between sibling subagents, and cost accounting
//! per breakpoint. Those need a session lifecycle Syscity does not have yet, and
//! the smallest thing that pays for itself is a stable prefix with explicit
//! boundaries.

/// The Anthropic limit on `cache_control` markers per request.
///
/// Not a tuning knob: a request carrying a fifth marker is rejected outright.
/// The planner below allocates exactly this budget — the marker test below
/// asserts it and the doc-example above refers to it.
const MAX_BREAKPOINTS: usize = 4;

/// One `cache_control` directive. Serializes to
/// `{"type": "ephemeral", "ttl": "1h"}`, or `{"type": "ephemeral"}` for the
/// default 5-minute tier.
///
/// The tier is chosen per provider by `ProviderConfig.cache_ttl`. The
/// five-minute tier writes at 1.25× input and is the default because it pays
/// for itself without an idle-gap measurement; the one-hour tier writes at 2×
/// and pays off only when turns are genuinely minutes apart, so a deployment
/// opts into it explicitly. An unrecognised value falls back to five minutes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CacheTtl {
    /// The default five-minute tier: writes at 1.25x input.
    FiveMinutes,
    /// The one-hour tier: writes at 2x input, so it only pays off when turns are
    /// minutes apart.
    OneHour,
}

impl CacheTtl {
    /// Parse a configured tier string. `"1h"` / `"hour"` selects the one-hour
    /// tier; anything else (including empty/absent) is the five-minute default,
    /// which is the safe direction: a typo must not turn on the 2× write cost.
    pub(crate) fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "1h" | "hour" | "one_hour" | "onehour" => CacheTtl::OneHour,
            _ => CacheTtl::FiveMinutes,
        }
    }

    fn as_json(self) -> serde_json::Value {
        match self {
            CacheTtl::FiveMinutes => serde_json::json!({"type": "ephemeral"}),
            CacheTtl::OneHour => serde_json::json!({"type": "ephemeral", "ttl": "1h"}),
        }
    }
}

/// The request shape that decides whether a marker is worth a cache write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RequestShape {
    /// Whether the request carries tool definitions.
    pub has_tools: bool,
    /// Number of conversational (non-system) messages.
    pub message_count: usize,
}

impl RequestShape {
    /// Whether any later request can read this prefix back.
    ///
    /// A marker on a request with no tools and at most one user message buys a
    /// cache write that nothing ever reads; Hermes calls this a "one-shot
    /// request" and skips it. The test is deliberately about the *shape of the
    /// request*, not about the model's intent: a conversation that has had at
    /// least one assistant or tool turn is one whose prefix the next turn will
    /// replay.
    pub fn may_benefit(self) -> bool {
        self.has_tools || self.message_count > 1
    }
}

/// Whether this endpoint is Anthropic's own, rather than a compatible proxy.
///
/// `cache_control` is an Anthropic extension. Anthropic's own API honours it;
/// other vendors speaking the same wire protocol — Kimi and Qwen both ship an
/// `/anthropic` endpoint — are only guaranteed to honour what their docs say
/// they do, and a proxy that re-encodes message parts can turn a marker into a
/// non-retryable 400. The comparison is on the host, so a custom base URL that
/// still points at `api.anthropic.com` (a regional or self-hosted gateway) keeps
/// the breakpoints and a Moonshot/Qwen/DashScope host does not receive them.
pub(crate) fn endpoint_honours_cache_control(base_url: &str) -> bool {
    url::Url::parse(base_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|host| host == "api.anthropic.com" || host.ends_with(".anthropic.com"))
}

/// Rewrite `body` (a serialized `AnthropicRequest`) in place to carry
/// `cache_control` breakpoints, unless the request has nothing to cache.
///
/// Returns the number of markers written, which is never more than
/// [`MAX_BREAKPOINTS`]. A `merge_extra` that replaced `messages` or `system`
/// with something unrecognised removes those breakpoints rather than sending a
/// malformed body: this function only ever adds a field inside an object it
/// already understood.
pub(crate) fn apply_cache_control(body: &mut serde_json::Value, ttl: CacheTtl) -> usize {
    let Some(request) = body.as_object_mut() else {
        return 0;
    };

    // A request no later call can read back from is a pure cache write.
    let shape = RequestShape {
        has_tools: request
            .get("tools")
            .and_then(|t| t.as_array())
            .is_some_and(|t| !t.is_empty()),
        message_count: request
            .get("messages")
            .and_then(|m| m.as_array())
            .map(|m| m.len())
            .unwrap_or(0),
    };
    if !shape.may_benefit() {
        return 0;
    }

    let mut written = 0;

    // 1. `system`: a bare string becomes a one-element block array so it can
    //    carry a marker. That is the same text on the wire; Anthropic accepts
    //    both forms.
    match request.get_mut("system") {
        Some(serde_json::Value::String(text)) => {
            let block = serde_json::json!([{
                "type": "text",
                "text": text,
                "cache_control": ttl.as_json(),
            }]);
            request.insert("system".to_string(), block);
            written += 1;
        }
        Some(serde_json::Value::Array(blocks)) => {
            written += usize::from(mark_last_text_block(blocks, ttl));
        }
        _ => {}
    }

    // 2. The tool block: a marker on the last tool caches every tool definition
    //    before it, since Anthropic caches the whole prefix up to the marker.
    if let Some(serde_json::Value::Array(tools)) = request.get_mut("tools") {
        if let Some(last) = tools.last_mut().and_then(|t| t.as_object_mut()) {
            last.insert("cache_control".to_string(), ttl.as_json());
            written += 1;
        }
    }

    // 3. The last two messages: a rolling window. Marking the newest message is
    //    what makes the *previous* request's prefix reusable, and marking two
    //    keeps a short turn from losing the boundary when one message is
    //    appended. The window is bounded by the remaining budget, not by a
    //    literal: whatever the two earlier steps spent, this one fills the rest.
    let remaining = MAX_BREAKPOINTS.saturating_sub(written);
    if let Some(serde_json::Value::Array(messages)) = request.get_mut("messages") {
        let mut marked = 0;
        for message in messages.iter_mut().rev() {
            if marked == remaining {
                break;
            }
            if let Some(obj) = message.as_object_mut() {
                if mark_message(obj, ttl) {
                    marked += 1;
                    written += 1;
                }
            }
        }
    }

    debug_assert!(
        written <= MAX_BREAKPOINTS,
        "a request with {} cache_control markers is rejected by Anthropic (limit {})",
        written,
        MAX_BREAKPOINTS
    );
    written
}

/// Attach a marker to a message's last content block (or its string content).
///
/// Returns `false` for a message that cannot carry one — an empty content
/// string, or content of an unexpected shape — so the caller can move on to an
/// older message instead of spending a breakpoint on nothing.
fn mark_message(message: &mut serde_json::Map<String, serde_json::Value>, ttl: CacheTtl) -> bool {
    match message.get_mut("content") {
        Some(serde_json::Value::String(text)) if !text.is_empty() => {
            let block = serde_json::json!([{
                "type": "text",
                "text": std::mem::take(text),
                "cache_control": ttl.as_json(),
            }]);
            message.insert("content".to_string(), block);
            true
        }
        Some(serde_json::Value::Array(blocks)) => mark_last_text_block(blocks, ttl),
        _ => false,
    }
}

/// Mark the last `text` block of an already-arrayed content list.
///
/// A `tool_result` block is skipped: Anthropic requires `cache_control` on the
/// message-level parts it understands, and a marker on a `tool_result` is
/// ignored at best and a 400 at worst on some proxies. Returns `false` when no
/// text block is present.
fn mark_last_text_block(blocks: &mut [serde_json::Value], ttl: CacheTtl) -> bool {
    for block in blocks.iter_mut().rev() {
        if let Some(obj) = block.as_object_mut() {
            if obj.get("type").and_then(|t| t.as_str()) == Some("text") {
                obj.insert("cache_control".to_string(), ttl.as_json());
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ttl_parses_the_hour_tier_and_falls_back_to_five_minutes() {
        assert_eq!(CacheTtl::parse("1h"), CacheTtl::OneHour);
        assert_eq!(CacheTtl::parse(" HOUR "), CacheTtl::OneHour);
        assert_eq!(CacheTtl::parse("5m"), CacheTtl::FiveMinutes);
        // A typo must not turn on the 2x write cost.
        assert_eq!(CacheTtl::parse("soon"), CacheTtl::FiveMinutes);
        assert_eq!(CacheTtl::parse(""), CacheTtl::FiveMinutes);
    }

    fn body(system: Option<&str>, tools: bool, messages: &[(&str, &str)]) -> serde_json::Value {
        let messages: Vec<serde_json::Value> = messages
            .iter()
            .map(|(role, text)| serde_json::json!({"role": role, "content": text}))
            .collect();
        let mut body = serde_json::json!({ "messages": messages });
        if let Some(system) = system {
            body["system"] = serde_json::Value::String(system.to_string());
        }
        if tools {
            body["tools"] = serde_json::json!([
                {"name": "file_read", "description": "read", "input_schema": {}},
                {"name": "grep", "description": "grep", "input_schema": {}},
            ]);
        }
        body
    }

    fn markers(body: &serde_json::Value) -> usize {
        fn walk(value: &serde_json::Value) -> usize {
            match value {
                serde_json::Value::Object(map) => {
                    usize::from(map.contains_key("cache_control"))
                        + map.values().map(walk).sum::<usize>()
                }
                serde_json::Value::Array(items) => items.iter().map(walk).sum(),
                _ => 0,
            }
        }
        walk(body)
    }

    #[test]
    fn a_system_prompt_becomes_a_marked_text_block() {
        let mut body = body(Some("You are Syscity"), true, &[("user", "hi")]);
        apply_cache_control(&mut body, CacheTtl::FiveMinutes);

        let system = body["system"]
            .as_array()
            .expect("system is now a block array");
        assert_eq!(system.len(), 1);
        assert_eq!(system[0]["type"], "text");
        assert_eq!(system[0]["text"], "You are Syscity");
        assert_eq!(system[0]["cache_control"], serde_json::json!({"type": "ephemeral"}));
    }

    #[test]
    fn the_tool_block_is_marked_on_its_last_entry_only() {
        let mut body = body(Some("sys"), true, &[("user", "hi")]);
        apply_cache_control(&mut body, CacheTtl::FiveMinutes);

        let tools = body["tools"].as_array().unwrap();
        assert!(tools[0].get("cache_control").is_none(), "only the last tool carries it");
        assert!(tools[1].get("cache_control").is_some());
    }

    #[test]
    fn the_last_two_messages_are_marked() {
        let mut body =
            body(Some("sys"), true, &[("user", "one"), ("assistant", "two"), ("user", "three")]);
        apply_cache_control(&mut body, CacheTtl::FiveMinutes);

        let messages = body["messages"].as_array().unwrap();
        assert!(
            messages[0]["content"][0].get("cache_control").is_none(),
            "older message untouched"
        );
        assert!(messages[1]["content"][0].get("cache_control").is_some());
        assert!(messages[2]["content"][0].get("cache_control").is_some());
    }

    #[test]
    fn never_more_than_four_markers() {
        let mut body = body(
            Some("sys"),
            true,
            &[
                ("user", "a"),
                ("assistant", "b"),
                ("user", "c"),
                ("assistant", "d"),
                ("user", "e"),
            ],
        );
        apply_cache_control(&mut body, CacheTtl::FiveMinutes);

        assert_eq!(markers(&body), MAX_BREAKPOINTS);
    }

    #[test]
    fn a_one_shot_request_is_left_alone() {
        // Shape: no tools, a single user message — nothing will read the prefix.
        let shape = RequestShape {
            has_tools: false,
            message_count: 1,
        };
        assert!(!shape.may_benefit());
        assert!(RequestShape {
            has_tools: true,
            message_count: 1
        }
        .may_benefit());
        assert!(RequestShape {
            has_tools: false,
            message_count: 2
        }
        .may_benefit());

        // And the planner honours it: a one-shot body carries zero markers.
        let mut one_shot = body(Some("sys"), false, &[("user", "hi")]);
        assert_eq!(apply_cache_control(&mut one_shot, CacheTtl::FiveMinutes), 0);
        assert_eq!(markers(&one_shot), 0);
    }

    #[test]
    fn the_one_hour_tier_is_spelled_out() {
        let mut body = body(Some("sys"), true, &[("user", "hi")]);
        apply_cache_control(&mut body, CacheTtl::OneHour);
        assert_eq!(
            body["system"][0]["cache_control"],
            serde_json::json!({"type": "ephemeral", "ttl": "1h"})
        );
    }

    #[test]
    fn an_empty_message_does_not_spend_a_breakpoint() {
        let mut body = body(Some("sys"), false, &[("assistant", "kept"), ("assistant", "")]);
        apply_cache_control(&mut body, CacheTtl::FiveMinutes);

        let messages = body["messages"].as_array().unwrap();
        assert!(
            messages[0]["content"][0].get("cache_control").is_some(),
            "the older non-empty message takes the marker the empty one wasted"
        );
        assert_eq!(messages[1]["content"], "");
    }

    #[test]
    fn a_tool_result_does_not_take_the_message_marker() {
        // Two messages so the request is benefit-eligible; the marker logic for
        // the block is what is under test, not the one-shot skip.
        let mut body = serde_json::json!({
            "system": "sys",
            "messages": [
                {"role": "user", "content": "run it"},
                {
                    "role": "user",
                    "content": [
                        {"type": "tool_result", "tool_use_id": "c1", "content": "ok"},
                        {"type": "text", "text": "after the tool"}
                    ]
                }
            ]
        });
        apply_cache_control(&mut body, CacheTtl::FiveMinutes);

        let blocks = body["messages"][1]["content"].as_array().unwrap();
        assert!(blocks[0].get("cache_control").is_none(), "tool_result is skipped");
        assert!(blocks[1].get("cache_control").is_some(), "the text block carries it");
    }

    #[test]
    fn only_anthropic_owned_hosts_get_markers() {
        assert!(endpoint_honours_cache_control("https://api.anthropic.com"));
        assert!(endpoint_honours_cache_control("https://api.anthropic.com/"));
        assert!(endpoint_honours_cache_control("https://API.anthropic.com/v1"));
        assert!(!endpoint_honours_cache_control("https://api.moonshot.cn/anthropic"));
        assert!(!endpoint_honours_cache_control("https://dashscope.aliyuncs.com/apps/anthropic"));
        // A look-alike host is not anthropic.com.
        assert!(!endpoint_honours_cache_control("https://anthropic.com.evil.example"));
        assert!(!endpoint_honours_cache_control("not a url"));
        assert!(!endpoint_honours_cache_control(""));
    }

    #[test]
    fn a_body_that_is_not_an_object_is_ignored() {
        let mut body = serde_json::json!("not a request");
        apply_cache_control(&mut body, CacheTtl::FiveMinutes);
        assert_eq!(body, serde_json::json!("not a request"));
    }
}
