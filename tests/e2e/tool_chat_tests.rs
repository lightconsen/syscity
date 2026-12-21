use super::*;

#[tokio::test]
#[serial]
async fn tool_shell_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the shell tool. Run: 'echo hello-from-shell-test' and report the exact output. \
         Do not use any other tool.",
        "shell",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_file_invoked_via_chat() {
    // Fresh target: the write guard would otherwise reject overwriting a
    // leftover from a previous run.
    let _ = std::fs::remove_file("/tmp/syscity-e2e-test.txt");
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the file_write tool. Create /tmp/syscity-e2e-test.txt with content \
         'syscity-e2e-file-test'. Do NOT call file_read or any other tool. Only call file_write \
         once.",
        "file_write",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_todo_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the todo tool. Add a task 'e2e-todo-item' and list all todos. Do not use any \
         other tool.",
        "todo",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_code_exec_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the execute_code tool. Run Python: print('syscity-code-exec-ok'). Report the \
         output. Do not use any other tool.",
        "execute_code",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_web_fetch_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the web_fetch tool. Fetch https://example.com and tell me the page title. Do \
         not use any other tool.",
        "web_fetch",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_memory_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the memory tool. Call action=store, content='Syscity is an AI agent framework'. \
         Do not use any other tool.",
        "memory",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_glob_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Call ONLY the glob tool. Do NOT use shell. Pass pattern='src/**/*.rs' to list all .rs \
         files.",
        "glob",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_grep_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Call ONLY the grep tool. Do NOT use shell. Pass pattern='pub fn', path='src' to search \
         inside files.",
        "grep",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_process_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the process tool. List running processes. Do not use any other tool.",
        "process",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_nodes_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the nodes tool. List available nodes. Do not use any other tool.",
        "nodes",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_web_search_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Use the web_search tool to search for Rust programming language. Do NOT use web_fetch.",
        "web_search",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_update_plan_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the update_plan tool. Create a plan titled 'Test Plan' with steps 'Step 1' and \
         'Step 2'. Do not use any other tool.",
        "update_plan",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_canvas_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the canvas tool. Present a canvas for session 'test-session-canvas' with a text \
         component 'Hello Canvas'. Do not use any other tool.",
        "canvas",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_pdf_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the pdf tool. Generate a PDF with content 'Hello PDF' and save it to \
         /tmp/syscity-e2e-test.pdf. Do not use any other tool.",
        "pdf",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_image_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the image tool. Get info about /tmp/syscity-test.png. Do not use any other tool.",
        "image",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_tts_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the tts tool. Convert 'Hello' to speech. Do not use any other tool.",
        "tts",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_memory_search_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the memory_search tool. Search for 'Syscity'. Do not use any other tool.",
        "memory_search",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_memory_get_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the memory_get tool. List all stored memories. Do not use any other tool.",
        "memory_get",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_cron_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the cron tool. List all cron jobs. Do not use any other tool.",
        "cron",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_file_edit_invoked_via_chat() {
    // The write guard requires read-before-edit: arrange a target file and
    // drive the read → edit flow (file_edit without a prior file_read is
    // rejected by design).
    let dir = tempfile::tempdir().expect("edit fixture dir");
    let target = dir.path().join("syscity-e2e-edit.txt");
    std::fs::write(&target, "old text").expect("seed edit target");
    let target_text = target.to_string_lossy().to_string();
    let port = free_port();

    /// Mock: read the target first, then edit it — the flow the write guard
    /// enforces.
    fn read_then_edit_mock(target: String) -> MockProvider {
        let read_args = serde_json::json!({ "path": &target }).to_string();
        let edit_args = serde_json::json!({
            "path": &target,
            "old_string": "old text",
            "new_string": "new text"
        })
        .to_string();
        MockProvider::new().with_callback(move |messages| {
            if messages.len() == 1 && messages[0].content.contains("NOCACHE") {
                return ProviderMessage::assistant("NOCACHE");
            }
            let tool_results = messages.iter().filter(|m| m.role == Role::Tool).count();
            match tool_results {
                0 => ProviderMessage::assistant("Reading the file first.").with_tool_calls(vec![
                    ToolCall {
                        id: "call_read".to_string(),
                        call_type: "function".to_string(),
                        function: FunctionCall {
                            name: "file_read".to_string(),
                            arguments: read_args.clone(),
                        },
                        index: None,
                        result: None,
                    },
                ]),
                1 => ProviderMessage::assistant("Now editing.").with_tool_calls(vec![ToolCall {
                    id: "call_edit".to_string(),
                    call_type: "function".to_string(),
                    function: FunctionCall {
                        name: "file_edit".to_string(),
                        arguments: edit_args.clone(),
                    },
                    index: None,
                    result: None,
                }]),
                _ => ProviderMessage::assistant("Done."),
            }
        })
    }

    if pick_test_provider().is_some() {
        start_test_gateway(port, true).await;
    } else {
        start_test_gateway_with_mock(port, read_then_edit_mock(target_text.clone())).await;
    }
    let mut client = FrontendSimulator::connect(port).await;

    let sid = client.create_session().await;
    client.subscribe(vec![sid.clone()]).await;

    client
        .send_chat(
            &sid,
            &format!(
                "First read {} with file_read, then use file_edit to replace 'old text' with \
                 'new text'.",
                target.display()
            ),
        )
        .await;

    let result = timeout(Duration::from_secs(120), async {
        let mut tools_called: Vec<String> = Vec::new();
        let mut chat_final = None;
        while let Some(msg) = client.read.next().await {
            let msg = msg.unwrap();
            if let Message::Text(text) = msg {
                if let Ok(event) = serde_json::from_str::<serde_json::Value>(&text) {
                    if event.get("type").and_then(|v| v.as_str()) == Some("event") {
                        match event.get("event").and_then(|v| v.as_str()) {
                            Some("tool.calling") => {
                                if let Some(name) = event
                                    .get("payload")
                                    .and_then(|p| p.get("tool_name"))
                                    .and_then(|v| v.as_str())
                                {
                                    tools_called.push(name.to_string());
                                }
                            }
                            Some("chat.final") => {
                                chat_final = event.get("payload").cloned();
                                break;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        (tools_called, chat_final)
    })
    .await;

    let (tools_called, chat_final) = result.expect("Timed out waiting for chat.final event");
    assert!(chat_final.is_some(), "Expected chat.final event");
    assert!(
        tools_called
            .windows(2)
            .any(|w| w == ["file_read", "file_edit"]),
        "expected file_read followed by file_edit, got: {:?}",
        tools_called
    );
    let content = std::fs::read_to_string(&target).unwrap();
    assert_eq!(content, "new text");
}

#[tokio::test]
#[serial]
async fn tool_acp_spawn_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the acp_spawn tool. Spawn a subagent with task='say hello', mode='run'. Do not \
         use any other tool.",
        "acp_spawn",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_acp_session_invoked_via_chat() {
    // A port the OS hands out rather than a fixed one: a transient bind failure
    // here failed CI once and passed on rerun, which is exactly what a hardcoded
    // port invites. `free_port()` also stays outside the range the hand-written
    // tests use, so this cannot collide with a sibling.
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the acp_session tool. List active ACP sessions with action=list. Do not use any \
         other tool.",
        "acp_session",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_acp_session_kill_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the acp_session tool. Kill subagent 'test-subagent' with action=kill. Do not \
         use any other tool.",
        "acp_session",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_sessions_list_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the sessions_list tool. List all active sessions. Do not use any other tool.",
        "sessions_list",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_sessions_history_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the sessions_history tool. Get history for session_id='test-session'. Do not \
         use any other tool.",
        "sessions_history",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_sessions_send_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the sessions_send tool. Send 'ping' to session_id='test-session', \
         subagent_id='test-subagent'. Do not use any other tool.",
        "sessions_send",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_sessions_yield_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the sessions_yield tool. Yield subagent 'test-subagent'. Do not use any other \
         tool.",
        "sessions_yield",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_session_status_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the session_status tool. Get status for session_id='test-session'. Do not use \
         any other tool.",
        "session_status",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_apply_patch_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Call ONLY the apply_patch tool. Do NOT use glob or any other tool. Pass patch='--- \
         a.txt\\n+++ b.txt\\n@@ -1 +1 @@\\n-old\\n+new\\n'",
        "apply_patch",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_delegate_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the delegate tool. List delegated agents with action=list. Do not use any other \
         tool.",
        "delegate",
    )
    .await;
}

#[tokio::test]
#[serial]
async fn tool_mcp_connection_invoked_via_chat() {
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the mcp_connection tool. List all connected MCP servers. Do not use any other \
         tool.",
        "mcp_connection",
    )
    .await;
}
