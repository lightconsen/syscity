//! Splitting one round's tool calls into runs that may execute beside each
//! other.
//!
//! A round is the batch of calls one assistant message proposed. It is an
//! ordered program — "read this, then write that" — so the planner never
//! reorders it. It splits it: a maximal run of at least two calls that every
//! one of them declared safe to run together becomes one concurrent segment;
//! everything else stays a sequential segment, and segments run in the order
//! the model wrote them. A batch with one writer in it is therefore never
//! reordered relative to that writer — the writer is its own segment and both
//! neighbouring runs sit on either side of it.
//!
//! A call is admitted to a concurrent segment only when it is
//! [`read_only`](crate::tools::sdk::ToolCapabilities::read_only), opts in with
//! [`may_run_concurrently`](crate::tools::sdk::ToolCapabilities::may_run_concurrently),
//! needs no approval and does not stream. The opt-in is separate from
//! `read_only` because the two answer different questions: one is "does this
//! mutate anything", the other is "does running two at once change what either
//! sees" — an inbox that is read-and-consume is read-only and still has to stay
//! sequential. An approval prompt is a conversation with one human and a stream
//! is a progress channel keyed by tool name; neither has a second slot.
//!
//! Deliberately absent: path-overlap admission. Hermes lets a non-conflicting
//! writer join a parallel run by canonicalising the paths it names; Syscity
//! keeps every non-read-only tool sequential instead. That forgoes a little
//! overlap in exchange for not having to guess a tool's path scope, which is
//! exactly the guess that is wrong for `shell`, `patch` and anything that
//! computes a path at run time.

use crate::providers::ToolCall;
use crate::tools::ToolRegistry;

/// One planned segment: whether its calls may overlap, and their indices into
/// the batch (in the order the model wrote them).
pub(crate) type Segment = (bool, Vec<usize>);

/// Split `calls` into ordered segments that preserve the batch's order.
///
/// Adjacent sequential calls are merged into one sequential segment so the
/// executor does not pay a plan entry per call in the common all-write case.
pub(crate) fn plan(tools: &ToolRegistry, calls: &[ToolCall]) -> Vec<Segment> {
    let mut segments: Vec<Segment> = Vec::new();
    let mut run: Vec<usize> = Vec::new();

    fn close(segments: &mut Vec<Segment>, run: &mut Vec<usize>) {
        match run.len() {
            0 => {}
            // A single call has nothing to overlap with; folding it into the
            // sequential side keeps the executor's two cases honest.
            1 => {
                let index = run[0];
                match segments.last_mut() {
                    Some((false, seq)) => seq.push(index),
                    _ => segments.push((false, vec![index])),
                }
            }
            _ => segments.push((true, std::mem::take(run))),
        }
        run.clear();
    }

    for (index, call) in calls.iter().enumerate() {
        if may_run_beside_siblings(tools, call) {
            run.push(index);
        } else {
            close(&mut segments, &mut run);
            match segments.last_mut() {
                Some((false, seq)) => seq.push(index),
                _ => segments.push((false, vec![index])),
            }
        }
    }
    close(&mut segments, &mut run);

    segments
}

/// Whether this call may share a segment with another call.
pub(crate) fn may_run_beside_siblings(tools: &ToolRegistry, call: &ToolCall) -> bool {
    let caps = tools.get_capabilities(&call.function.name);
    // An unregistered name gets `ToolCapabilities::default()`, whose
    // `read_only` is `false`: an unknown tool is never treated as safe.
    caps.read_only && caps.may_run_concurrently && !caps.requires_approval && !caps.streaming
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{FunctionCall, ToolCall};
    use crate::tools::sdk::ToolCapabilities;
    use crate::tools::{Tool, ToolContext, ToolExecutionResult};
    use async_trait::async_trait;

    struct CapsTool {
        name: &'static str,
        caps: ToolCapabilities,
    }

    #[async_trait]
    impl Tool for CapsTool {
        fn name(&self) -> &str {
            self.name
        }

        fn description(&self) -> &str {
            "a tool that only advertises capabilities"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({ "type": "object" })
        }

        fn capabilities(&self) -> ToolCapabilities {
            self.caps.clone()
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
            _ctx: &ToolContext,
        ) -> crate::Result<ToolExecutionResult> {
            Ok(ToolExecutionResult::success("ok"))
        }
    }

    fn read_only() -> ToolCapabilities {
        ToolCapabilities {
            read_only: true,
            may_run_concurrently: true,
            ..Default::default()
        }
    }

    fn writer() -> ToolCapabilities {
        ToolCapabilities {
            read_only: false,
            ..Default::default()
        }
    }

    fn registry() -> ToolRegistry {
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(CapsTool {
            name: "read_a",
            caps: read_only(),
        }));
        registry.register(Box::new(CapsTool {
            name: "read_b",
            caps: read_only(),
        }));
        registry.register(Box::new(CapsTool { name: "write", caps: writer() }));
        registry.register(Box::new(CapsTool {
            name: "read_no_opt_in",
            caps: ToolCapabilities {
                read_only: true,
                ..Default::default()
            },
        }));
        registry
    }

    fn call(name: &str) -> ToolCall {
        ToolCall {
            id: format!("c_{name}"),
            call_type: "function".to_string(),
            function: FunctionCall {
                name: name.to_string(),
                arguments: "{}".to_string(),
            },
            index: None,
            result: None,
        }
    }

    fn batch(names: &[&str]) -> Vec<ToolCall> {
        names.iter().map(|name| call(name)).collect()
    }

    /// The case this exists for: a research turn that asks for two searches
    /// in one message waits on them one after the other today.
    #[test]
    fn two_opted_in_reads_share_one_segment() {
        let plan = plan(&registry(), &batch(&["read_a", "read_b"]));
        assert_eq!(plan, vec![(true, vec![0, 1])]);
    }

    /// A writer splits the batch, and the order of the halves is preserved:
    /// the reads before it land before it, the reads after it after.
    #[test]
    fn a_writer_splits_the_batch_without_reordering_it() {
        let plan = plan(&registry(), &batch(&["read_a", "write", "read_b", "read_a"]));
        assert_eq!(plan, vec![(false, vec![0, 1]), (true, vec![2, 3])]);
    }

    /// A lonesome read between writers stays sequential: folding it in is
    /// what keeps the executor from treating a single call as a batch, and a
    /// reordered lone read would be a program change for no gain.
    #[test]
    fn reads_between_writers_stay_sequential() {
        let plan = plan(&registry(), &batch(&["write", "read_a", "write"]));
        assert_eq!(plan, vec![(false, vec![0, 1, 2])]);
    }

    /// `read_only` alone is not enough: a read that consumes what it reads
    /// depends on the world its own siblings change, so it must not pair up.
    #[test]
    fn read_only_without_the_opt_in_stays_sequential() {
        let plan = plan(&registry(), &batch(&["read_a", "read_no_opt_in", "read_b"]));
        // The un-opted read is a barrier; the two one-call runs around it fold
        // into the same sequential segment, which the executor then runs in
        // index order.
        assert_eq!(plan, vec![(false, vec![0, 1, 2])]);
    }

    #[test]
    fn an_unknown_tool_is_never_admitted() {
        assert!(!may_run_beside_siblings(&registry(), &call("not_registered")));
    }

    #[test]
    fn approval_or_streaming_keeps_a_read_sequential() {
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(CapsTool {
            name: "needs_approval",
            caps: ToolCapabilities {
                requires_approval: true,
                ..read_only()
            },
        }));
        registry.register(Box::new(CapsTool {
            name: "streams",
            caps: ToolCapabilities { streaming: true, ..read_only() },
        }));
        assert!(!may_run_beside_siblings(&registry, &call("needs_approval")));
        assert!(!may_run_beside_siblings(&registry, &call("streams")));
    }

    #[test]
    fn an_empty_batch_plans_nothing() {
        assert!(plan(&registry(), &[]).is_empty());
    }
}
