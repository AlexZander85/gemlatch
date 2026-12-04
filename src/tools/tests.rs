#[cfg(test)]
mod mcp_tests {
    use crate::guard::{ExecutionGuard, HARD_TIMEOUT_MS};
    use crate::tools::{
        AgentTools, CodeSearchArgs, McpServer, acceptance_guard_timeout_ms, tool_definitions,
    };
    use rmcp::ServerHandler;
    use rmcp::model::*;
    use std::fs;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    use tempfile::{TempDir, tempdir};
    use tokio_util::sync::CancellationToken;

    fn server() -> (TempDir, McpServer) {
        let directory = tempdir().unwrap();
        // The allowlist must live outside --root; the sandbox root is a subdirectory.
        let root = directory.path().join("root");
        fs::create_dir(&root).unwrap();
        let allowlist = directory.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
        let core = AgentTools::new(&root, allowlist).unwrap();
        (directory, McpServer::new(core, ExecutionGuard::new()))
    }

    fn server_with_shell() -> (TempDir, McpServer) {
        let directory = tempdir().unwrap();
        let root = directory.path().join("root");
        fs::create_dir(&root).unwrap();
        let allowlist = directory.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
        let core = AgentTools::new(&root, allowlist)
            .unwrap()
            .with_shell_exec(true);
        (directory, McpServer::new(core, ExecutionGuard::new()))
    }

    #[test]
    fn safe_mode_hides_shell_exec_and_full_mode_exposes_it() {
        let (_directory, safe) = server();
        assert!(!safe.allow_shell_exec());
        let safe_info = safe.get_info();
        assert_eq!(safe_info.protocol_version, ProtocolVersion::V_2025_11_25);
        assert!(
            safe_info
                .instructions
                .as_deref()
                .unwrap()
                .contains("safe mode")
        );
        assert_eq!(safe.supported_protocol_versions().len(), 2);
        let safe_defs = tool_definitions(false);
        assert_eq!(safe_defs.len(), 8);
        assert_eq!(
            safe_defs
                .iter()
                .map(|t| t.name.as_ref())
                .collect::<Vec<_>>(),
            [
                "workspace_snapshot",
                "code_outline",
                "code_search",
                "batch_read",
                "git_diff",
                "safe_patch",
                "scoped_exec",
                "rollback_last",
            ]
        );
        assert!(safe.get_tool("shell_exec").is_none());

        let (_directory, full) = server_with_shell();
        assert!(full.allow_shell_exec());
        assert!(
            full.get_info()
                .instructions
                .as_deref()
                .unwrap()
                .contains("full mode")
        );
        let full_defs = tool_definitions(true);
        assert_eq!(full_defs.len(), 9);
        assert_eq!(
            full_defs
                .iter()
                .map(|t| t.name.as_ref())
                .collect::<Vec<_>>(),
            [
                "workspace_snapshot",
                "code_outline",
                "code_search",
                "batch_read",
                "git_diff",
                "safe_patch",
                "scoped_exec",
                "shell_exec",
                "rollback_last",
            ]
        );
        assert!(full.get_tool("shell_exec").is_some());

        for (index, tool) in full_defs.iter().enumerate() {
            let wire = serde_json::to_value(tool).unwrap();
            assert_eq!(wire["annotations"]["readOnlyHint"], index < 5);
            assert_eq!(wire["annotations"]["destructiveHint"], index >= 5);
            assert_eq!(wire["inputSchema"]["type"], "object");
            assert_eq!(wire["inputSchema"]["additionalProperties"], false);
        }
    }

    #[tokio::test]
    async fn safe_mode_rejects_direct_shell_exec_without_executing() {
        let (_directory, server) = server();
        let request = CallToolRequestParams::new("shell_exec");
        let error = server
            .guarded_call(request, CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::METHOD_NOT_FOUND);
        assert!(
            error.message.contains("shell_exec is disabled"),
            "{error:?}"
        );
        assert_eq!(server.guard.cancel_all(), 0);
    }

    #[tokio::test]
    async fn abort_cancels_guarded_calls_and_cleans_registry() {
        let (_directory, server) = server();
        let core = server.core();
        let lock = core.mutation.lock().await;
        let running = server.clone();
        let call = tokio::spawn(async move {
            running
                .guarded_call(
                    CallToolRequestParams::new("workspace_snapshot"),
                    CancellationToken::new(),
                )
                .await
        });
        while server.guard.cancel_all() == 0 {
            tokio::task::yield_now().await;
        }
        let output =
            serde_json::to_value(ServerResult::from(call.await.unwrap().unwrap())).unwrap();
        assert_eq!(output["isError"], true);
        assert!(
            output["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("cancelled")
        );
        assert_eq!(server.guard.cancel_all(), 0);
        drop(lock);
    }

    #[tokio::test]
    async fn dropped_handler_does_not_leak_guard_registration() {
        let (_directory, server) = server();
        let core = server.core();
        let lock = core.mutation.lock().await;
        let running = server.clone();
        let call = tokio::spawn(async move {
            running
                .guarded_call(
                    CallToolRequestParams::new("workspace_snapshot"),
                    CancellationToken::new(),
                )
                .await
        });
        while server.next_call.load(Ordering::Relaxed) == 1 {
            tokio::task::yield_now().await;
        }
        tokio::task::yield_now().await;
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
        assert_eq!(server.guard.cancel_all(), 0);
        drop(lock);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn shell_mcp_call_can_run_longer_than_the_ordinary_twenty_second_guard() {
        let (_directory, server) = server_with_shell();
        let mut request = CallToolRequestParams::new("shell_exec");
        request.arguments = Some(
            serde_json::from_value(serde_json::json!({
                "command": "Start-Sleep -Seconds 21; [Console]::Write('completed after 20s')",
                "timeout_ms": 25_000,
            }))
            .unwrap(),
        );
        let result = server
            .guarded_call(request, CancellationToken::new())
            .await
            .unwrap();
        let wire = serde_json::to_value(ServerResult::from(result)).unwrap();
        assert_ne!(wire["isError"], true, "{wire}");
        let text = wire["content"][0]["text"].as_str().unwrap();
        let result: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(result["timed_out"], false, "{text}");
        assert_eq!(result["exit_code"], 0, "{text}");
        assert!(
            result["stdout"]
                .as_str()
                .unwrap()
                .contains("completed after 20s")
        );
        assert_eq!(server.guard.cancel_all(), 0);
    }

    #[tokio::test]
    async fn queued_tool_really_times_out_at_twenty_seconds() {
        let (_directory, server) = server();
        let core = server.core();
        let lock = core.mutation.lock().await;
        let start = Instant::now();
        let output = tokio::time::timeout(
            Duration::from_secs(25),
            server.guarded_call(
                CallToolRequestParams::new("workspace_snapshot"),
                CancellationToken::new(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(start.elapsed() >= Duration::from_millis(HARD_TIMEOUT_MS));
        let wire = serde_json::to_value(ServerResult::from(output)).unwrap();
        assert_eq!(wire["isError"], true);
        assert!(
            wire["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("20000")
        );
        assert_eq!(server.guard.cancel_all(), 0);
        drop(lock);
    }

    #[test]
    fn acceptance_guard_timeout_scales_across_multiple_commands_up_to_one_hour() {
        assert_eq!(acceptance_guard_timeout_ms(180, 1), 210_000);
        assert_eq!(acceptance_guard_timeout_ms(300, 3), 930_000);
        assert_eq!(acceptance_guard_timeout_ms(600, 10), 3_600_000);
    }

    #[test]
    fn code_search_unrestricted_applies_relative_glob_outside_sandbox_root() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("root");
        let external = directory.path().join("external");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(external.join("nested")).unwrap();
        fs::write(
            external.join("nested/hit.rs"),
            "const TARGET_TOKEN: i32 = 42;\n",
        )
        .unwrap();
        fs::write(
            external.join("nested/skip.txt"),
            "const TARGET_TOKEN: i32 = 99;\n",
        )
        .unwrap();

        let allowlist = directory.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
        let core = AgentTools::new_with_options(&root, allowlist, true, Vec::new()).unwrap();

        let output = core.code_search(CodeSearchArgs {
            pattern: "TARGET_TOKEN".into(),
            subpath: Some(external.to_string_lossy().into_owned()),
            glob: Some("*.rs".into()),
            context: Some(0),
            max_hits: Some(10),
        });
        assert!(output.contains("hit.rs"), "expected hit.rs in: {output}");
        assert!(
            !output.contains("skip.txt"),
            "unexpected skip.txt in: {output}"
        );
    }
}
