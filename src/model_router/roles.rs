//! Named model roles for the non-conversational calls the agent makes.
//!
//! The turn loop asks the *default* model for the reply; around it the runtime
//! makes several other LLM calls — title the session, summarise the context,
//! judge an evaluation — and those do not need the default model. Sending them
//! to it is why a six-word session title can cost the same as a full Opus
//! turn.
//!
//! A role is a stable string key into [`crate::model_router::ModelRouterConfig::role_models`].
//! A role with no entry resolves to the default model, so an unconfigured
//! deployment behaves exactly as before; a deployment that wants a cheap
//! side-model only writes one line:
//!
//! ```toml
//! [model_roles]
//! session_title = "claude-haiku-5-5"
//! compaction = "claude-haiku-5-5"
//! ```
//!
//! Deliberately a plain string, not an enum: the gateways, providers, and
//! model ids a deployment can use are open-ended, and a role table that needed
//! a rebuild to gain a role would be a worse copy of the config it reads from.

/// Session-title generation (a one-shot, six-word summary of the first
/// message).
pub const ROLE_SESSION_TITLE: &str = "session_title";

/// Context compaction — summarising the middle of a long conversation.
pub const ROLE_COMPACTION: &str = "compaction";

/// Offline / online evaluation judging.
pub const ROLE_JUDGE: &str = "judge";

/// Every role the runtime knows about, so a config surface can list them and
/// an unknown key can be reported rather than silently ignored.
pub const KNOWN_ROLES: &[&str] = &[ROLE_SESSION_TITLE, ROLE_COMPACTION, ROLE_JUDGE];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_names_are_unique_and_listed() {
        assert!(KNOWN_ROLES.contains(&ROLE_SESSION_TITLE));
        assert!(KNOWN_ROLES.contains(&ROLE_COMPACTION));
        assert!(KNOWN_ROLES.contains(&ROLE_JUDGE));
        let mut seen = std::collections::HashSet::new();
        for role in KNOWN_ROLES {
            assert!(seen.insert(*role), "duplicate role {role}");
        }
    }
}
