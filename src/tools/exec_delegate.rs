use tokio_util::sync::CancellationToken;

use super::args::{GetPendingTaskArgs, ReportTaskDoneArgs, ScopedExecArgs, ShellExecArgs};
use super::helpers::{bounded, poisoned, problem, tail_utf8};
use super::{AgentTools, ToolResult};
use crate::shell::Shell;
use crate::state::CommandRecord;
use crate::task_bus::{
    AcceptanceCommandResult, AcceptanceRecordInput, ReportStatus, ReportSubmission, TaskStatus,
    TaskTemplate, result_delimiters,
};

impl AgentTools {
    pub fn get_pending_task(&self, args: GetPendingTaskArgs) -> String {
        if !self.enable_delegate {
            return "[ERROR] delegate tools are disabled; restart with --enable-delegate or set enable_delegate = true".to_owned();
        }
        self.bounded_read(self.get_pending_task_inner(args))
    }

    pub(super) fn get_pending_task_inner(&self, args: GetPendingTaskArgs) -> ToolResult<String> {
        let bus = self
            .task_bus
            .as_ref()
            .ok_or_else(|| problem("delegate task bus is not enabled"))?;
        let Some(task) = bus.claim_pending_task(args.task_id.as_deref())? else {
            return Ok(serde_json::json!({
                "has_task": false,
                "message": "No pending delegated task."
            })
            .to_string());
        };
        let read_only = task.template.is_some_and(TaskTemplate::is_read_only);
        let mut template_instructions = task.template.map(|t| t.instructions().to_owned());
        if let (Some(instructions), Some(nonce)) = (&mut template_instructions, &task.nonce) {
            let (open, close) = result_delimiters(nonce);
            instructions.push_str(&format!(
                "\nWrap the structured result in your final assistant message with the exact delimiters below. Put each delimiter on its own line.\n{open}\n{close}"
            ));
        }
        let mut protocol_parts = vec![if read_only {
            "Use only read-only tools and return the result in your final assistant message."
                .to_owned()
        } else {
            "Explore with read-only tools first, batch edits into minimal safe_patch calls with verify, and call report_task_done when finished.".to_owned()
        }];
        if let Some(instr) = &template_instructions {
            protocol_parts.push(instr.clone());
        }
        let acceptance_gate_notice = if !read_only && !task.acceptance_commands.is_empty() {
            let notice = "ACCEPTANCE GATE: When you call report_task_done(status=\"completed\"), the gateway will automatically execute acceptance_commands on the server. If any command fails, the task remains Running and will be returned to you with failure details to fix.".to_owned();
            protocol_parts.push(notice.clone());
            Some(notice)
        } else {
            None
        };
        let mut payload = serde_json::json!({
            "has_task": true,
            "task_id": task.task_id,
            "mode": task.mode,
            "template": task.template,
            "template_instructions": template_instructions,
            "prompt": task.prompt,
            "constraints": task.constraints,
            "acceptance_criteria": task.acceptance_criteria,
            "acceptance_commands": task.acceptance_commands,
            "acceptance_cwd": task.acceptance_cwd,
            "acceptance_timeout_sec": task.acceptance_timeout_sec,
            "max_acceptance_retries": task.max_acceptance_retries,
            "acceptance_gate_notice": acceptance_gate_notice,
            "context_files": task.context_files,
            "review_feedback": task.review_feedback,
            "base_head": task.base_head,
            "protocol_reminder": protocol_parts.join("\n")
        });
        if let Some(nonce) = task.nonce {
            payload["nonce"] = serde_json::Value::String(nonce);
        }
        Ok(payload.to_string())
    }

    pub async fn report_task_done(
        &self,
        args: ReportTaskDoneArgs,
        cancel: CancellationToken,
    ) -> String {
        if !self.enable_delegate {
            return "[ERROR] delegate tools are disabled; restart with --enable-delegate or set enable_delegate = true".to_owned();
        }
        bounded(self.report_task_done_inner(args, cancel).await)
    }

    pub(super) async fn report_task_done_inner(
        &self,
        args: ReportTaskDoneArgs,
        cancel: CancellationToken,
    ) -> ToolResult<String> {
        let bus = self
            .task_bus
            .as_ref()
            .ok_or_else(|| problem("delegate task bus is not enabled"))?;
        let task = bus.get_task(&args.task_id)?.task;
        if task.template.is_some_and(TaskTemplate::is_read_only) {
            return Err(problem(
                "Use the final response format from get_pending_task for this read-only task.",
            ));
        }
        if args.status == ReportStatus::Completed {
            if task.status == TaskStatus::Completed {
                return Ok(serde_json::json!({
                    "recorded": true,
                    "task_id": task.task_id,
                    "status": task.status,
                })
                .to_string());
            }
            if task.status.is_terminal() {
                return Err(problem(format!(
                    "task {} is already finalized with status {:?}",
                    task.task_id, task.status
                )));
            }
            if !task.acceptance_commands.is_empty() {
                let _operation = tokio::select! {
                    _ = cancel.cancelled() => return Err(problem("execution was cancelled")),
                    operation = self.mutation.lock() => operation,
                };
                let cwd = if let Some(ref dir) = task.acceptance_cwd {
                    Some(crate::shell::resolve_cwd_with_sandbox(
                        &self.sandbox,
                        Some(dir),
                    )?)
                } else {
                    None
                };
                let timeout_ms = task
                    .acceptance_timeout_sec
                    .clamp(1, 600)
                    .saturating_mul(1000);
                let gate_started = std::time::Instant::now();
                let mut results = Vec::with_capacity(task.acceptance_commands.len());
                for cmd in &task.acceptance_commands {
                    if cancel.is_cancelled() {
                        return Err(problem("execution was cancelled"));
                    }
                    let cmd_started = std::time::Instant::now();
                    let res = if let Some(preset_spec) = cmd.strip_prefix("preset:") {
                        let mut parts = preset_spec.split_whitespace();
                        let preset_name = parts.next().unwrap_or("");
                        let preset_args: Vec<String> = parts.map(str::to_owned).collect();
                        if preset_name.is_empty() {
                            AcceptanceCommandResult {
                                command: cmd.clone(),
                                passed: false,
                                exit_code: None,
                                timed_out: false,
                                duration_ms: cmd_started.elapsed().as_millis() as u64,
                                output_tail: "empty preset name".to_owned(),
                            }
                        } else {
                            match self
                                .executor
                                .execute_with_override(
                                    preset_name,
                                    &preset_args,
                                    cwd.as_deref(),
                                    timeout_ms,
                                    cancel.clone(),
                                )
                                .await
                            {
                                Ok(exec_res) => AcceptanceCommandResult {
                                    command: cmd.clone(),
                                    passed: exec_res.passed(),
                                    exit_code: exec_res.exit_code,
                                    timed_out: exec_res.status == crate::exec::ExecStatus::TimedOut,
                                    duration_ms: exec_res.elapsed_ms as u64,
                                    output_tail: tail_utf8(&exec_res.output, 4096),
                                },
                                Err(err) => AcceptanceCommandResult {
                                    command: cmd.clone(),
                                    passed: false,
                                    exit_code: None,
                                    timed_out: false,
                                    duration_ms: cmd_started.elapsed().as_millis() as u64,
                                    output_tail: tail_utf8(&err.to_string(), 4096),
                                },
                            }
                        }
                    } else {
                        match crate::shell::execute_with_sandbox_limit(
                            &self.sandbox,
                            cmd,
                            task.acceptance_cwd.as_deref(),
                            Shell::platform_default(),
                            timeout_ms,
                            crate::shell::MAX_ACCEPTANCE_TIMEOUT_MS,
                            cancel.clone(),
                        )
                        .await
                        {
                            Ok(proc_res) => {
                                let mut combined = String::new();
                                if !proc_res.stdout.is_empty() {
                                    combined.push_str(&proc_res.stdout);
                                }
                                if !proc_res.stderr.is_empty() {
                                    if !combined.is_empty() && !combined.ends_with('\n') {
                                        combined.push('\n');
                                    }
                                    combined.push_str(&proc_res.stderr);
                                }
                                AcceptanceCommandResult {
                                    command: cmd.clone(),
                                    passed: !proc_res.timed_out
                                        && !proc_res.cancelled
                                        && proc_res.exit_code == Some(0),
                                    exit_code: proc_res.exit_code,
                                    timed_out: proc_res.timed_out,
                                    duration_ms: proc_res.duration_ms,
                                    output_tail: tail_utf8(&combined, 4096),
                                }
                            }
                            Err(err) => AcceptanceCommandResult {
                                command: cmd.clone(),
                                passed: false,
                                exit_code: None,
                                timed_out: false,
                                duration_ms: cmd_started.elapsed().as_millis() as u64,
                                output_tail: tail_utf8(&err.to_string(), 4096),
                            },
                        }
                    };
                    results.push(res);
                }
                if cancel.is_cancelled() {
                    return Err(problem("execution was cancelled"));
                }
                let total_duration_ms = gate_started.elapsed().as_millis() as u64;
                if results.iter().all(|r| r.passed) {
                    let record = bus.record_acceptance_pass_and_complete(
                        &args.task_id,
                        AcceptanceRecordInput {
                            total_duration_ms,
                            results,
                            summary: args.summary,
                            changed_files: args.changed_files,
                            verification: args.verification,
                            blockers: args.blockers,
                            questions: args.questions,
                            risk_points: args.risk_points,
                        },
                    )?;
                    return Ok(serde_json::json!({
                        "recorded": true,
                        "task_id": record.task_id,
                        "status": record.status,
                        "acceptance_passed": true,
                        "acceptance_attempts": record.acceptance_attempts,
                    })
                    .to_string());
                }
                let failure_details = results
                    .iter()
                    .filter(|r| !r.passed)
                    .map(|r| {
                        format!(
                            "- command: {}\n  exit_code: {:?}, timed_out: {}\n  output_tail:\n{}",
                            r.command, r.exit_code, r.timed_out, r.output_tail
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let (record, exhausted, attempt_num) = bus.record_acceptance_failure(
                    &args.task_id,
                    AcceptanceRecordInput {
                        total_duration_ms,
                        results,
                        summary: args.summary,
                        changed_files: args.changed_files,
                        verification: args.verification,
                        blockers: args.blockers,
                        questions: args.questions,
                        risk_points: args.risk_points,
                    },
                )?;
                if exhausted {
                    return Err(problem(format!(
                        "ACCEPTANCE GATE EXHAUSTED ({attempt_num}/{}):\n{failure_details}",
                        record.max_acceptance_retries
                    )));
                }
                return Err(problem(format!(
                    "ACCEPTANCE GATE FAILED (attempt {attempt_num}/{}). Task is NOT completed yet (status remains Running). Please fix the failures below and call report_task_done(status=\"completed\") again:\n{failure_details}",
                    record.max_acceptance_retries
                )));
            }
        }
        let record = bus.report_task_done(
            &args.task_id,
            ReportSubmission {
                status: args.status,
                summary: args.summary,
                changed_files: args.changed_files,
                verification: args.verification,
                blockers: args.blockers,
                questions: args.questions,
                risk_points: args.risk_points,
                acceptance_passed: None,
            },
        )?;
        Ok(serde_json::json!({
            "recorded": true,
            "task_id": record.task_id,
            "status": record.status,
        })
        .to_string())
    }

    pub async fn scoped_exec(&self, args: ScopedExecArgs, cancel: CancellationToken) -> String {
        bounded(self.scoped_exec_inner(args, cancel).await)
    }

    pub(super) async fn scoped_exec_inner(
        &self,
        args: ScopedExecArgs,
        cancel: CancellationToken,
    ) -> ToolResult<String> {
        let _operation = self.mutation.lock().await;
        // Validation failures are rejected calls, not a failed cargo check.
        self.executor
            .validate(&args.preset, args.args.as_deref().unwrap_or(&[]))?;
        let result = self
            .executor
            .execute(
                &args.preset,
                args.args.as_deref().unwrap_or(&[]),
                args.timeout_ms,
                cancel,
            )
            .await;
        let (passed, text) = match result {
            Ok(result) => (result.passed(), result.render()),
            Err(error) => (false, format!("[execution error] {error}")),
        };
        if args.preset == "cargo_check" {
            self.ledger
                .lock()
                .map_err(poisoned)?
                .record_check(passed, &text)?;
        }
        Ok(text)
    }

    pub async fn shell_exec(&self, args: ShellExecArgs, cancel: CancellationToken) -> String {
        if !self.allow_shell_exec {
            return "[ERROR] shell_exec is disabled in safe mode; restart with --enable-shell-exec or set allow_shell_exec = true".to_owned();
        }
        self.shell_exec_inner(args, cancel)
            .await
            .unwrap_or_else(|error| format!("[ERROR] {error}"))
    }

    pub(super) async fn shell_exec_inner(
        &self,
        args: ShellExecArgs,
        cancel: CancellationToken,
    ) -> ToolResult<String> {
        let _operation = tokio::select! {
            _ = cancel.cancelled() => return Err(problem("execution was cancelled before starting")),
            operation = self.mutation.lock() => operation,
        };
        let shell = args.shell.unwrap_or_else(Shell::platform_default);
        let shell_name = match shell {
            Shell::PowerShell => "powershell",
            Shell::Cmd => "cmd",
            Shell::Sh => "sh",
        };
        let result = crate::shell::execute_with_sandbox(
            &self.sandbox,
            &args.command,
            args.subpath.as_deref(),
            shell,
            args.timeout_ms,
            cancel,
        )
        .await;
        let record = CommandRecord {
            command: args.command,
            subpath: args.subpath.unwrap_or_else(|| ".".into()),
            shell: shell_name.into(),
            timestamp: String::new(),
            duration_ms: result.as_ref().map_or(0, |r| r.duration_ms),
            exit_code: result.as_ref().ok().and_then(|r| r.exit_code),
            timed_out: result.as_ref().is_ok_and(|r| r.timed_out),
            cancelled: result.as_ref().is_ok_and(|r| r.cancelled),
            error: result.as_ref().err().map(ToString::to_string),
        };
        let ledger_error = self
            .ledger
            .lock()
            .map_err(poisoned)?
            .record_command(record)
            .err();
        let mut value = serde_json::to_value(result?)?;
        if let Some(error) = ledger_error {
            value["ledger_error"] = serde_json::Value::String(error.to_string());
        }
        Ok(serde_json::to_string(&value)?)
    }
}
