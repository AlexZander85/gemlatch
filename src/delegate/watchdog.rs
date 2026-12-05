use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};

use crate::cdp::{CdpClient, list_targets};
use crate::gemini_dom::{
    DomSelectors, ensure_ui_mode, ensure_web_model_candidates, parse_sentinel, probe_page,
    read_last_reply, send_prompt, ui_mode_matches, web_model_matches,
};
use crate::local_http::{get_json, post_json};
use crate::sandbox::strip_verbatim_prefix;
use crate::task_bus::{McpHeartbeat, ReportStatus, TaskStatus};

use super::report::{
    DelegateReport, ReportAssemblyInput, ReportContext, assemble_and_persist_reports,
    build_final_report, build_human_report, compute_git_diff_stat, update_persisted_full_report,
};
use super::review::run_cross_review;
use super::session::{
    DelegateSession, FinalizeRemoteInput, HealthResponse, SubmitResponse, TaskEnvelope,
    WebSessionMeta, cancel_remote, classify_dom_error, classify_http_error, finalize_remote,
    is_specific_gemini_chat_url, load_session, maybe_update_session_chat_url,
    refresh_final_chat_url, save_session, select_or_open_tab,
};
use super::{DelegateError, DelegateErrorKind, DelegateOptions, EXIT_REVIEW_REJECTED};

struct WatchdogContext<'a> {
    opts: &'a DelegateOptions,
    cdp: &'a CdpClient,
    selectors: &'a DomSelectors,
    task_id: &'a str,
    last_seq: &'a mut u64,
    baseline_replies: usize,
    current_url: String,
    session: &'a mut DelegateSession,
    last_saved_url: &'a mut String,
    web_meta: &'a WebSessionMeta,
    workspace_root: Option<&'a Path>,
    started: Instant,
}

struct FinishFallbackInput<'a> {
    opts: &'a DelegateOptions,
    task_id: &'a str,
    started: Instant,
    chat_url: Option<String>,
    web_meta: &'a WebSessionMeta,
    reply_text: &'a str,
    envelope: Option<&'a TaskEnvelope>,
    workspace_root: Option<&'a Path>,
}

pub(super) async fn execute_delegate_internal(
    opts: DelegateOptions,
) -> Result<DelegateReport, DelegateError> {
    let started = Instant::now();
    let selectors = DomSelectors::load_optional(opts.selectors_path.as_deref())
        .map_err(|err| DelegateError::new(DelegateErrorKind::LocalError, err.to_string()))?;

    let health =
        match get_json::<HealthResponse>(opts.port, "/health", Duration::from_secs(3)).await {
            Ok(h) if h.status == "ok" => h,
            Ok(_) => {
                return Err(DelegateError::new(
                    DelegateErrorKind::GatewayUnreachable,
                    format!("gateway on port {} is not healthy", opts.port),
                ));
            }
            Err(err) => {
                return Err(DelegateError::new(
                    DelegateErrorKind::GatewayUnreachable,
                    format!("cannot reach gateway on 127.0.0.1:{}: {err}", opts.port),
                ));
            }
        };
    if !health.delegate.unwrap_or(false) {
        return Err(DelegateError::new(
            DelegateErrorKind::GatewayUnreachable,
            format!(
                "gateway on port {} has delegate disabled; restart with --enable-delegate",
                opts.port
            ),
        ));
    }
    let mut workspace_root = health.root.map(PathBuf::from);
    if let Some(target_ws) = &opts.workspace {
        let canonical_target = match fs::canonicalize(target_ws) {
            Ok(p) if p.is_dir() => strip_verbatim_prefix(p),
            Ok(p) => {
                return Err(DelegateError::new(
                    DelegateErrorKind::LocalError,
                    format!("--workspace is not a directory: {}", p.display()),
                ));
            }
            Err(err) => {
                return Err(DelegateError::new(
                    DelegateErrorKind::LocalError,
                    format!("invalid --workspace {}: {err}", target_ws.display()),
                ));
            }
        };
        let current_norm = workspace_root
            .as_deref()
            .and_then(|p| fs::canonicalize(p).ok())
            .map(strip_verbatim_prefix);
        let same = current_norm.as_ref().is_some_and(|cur| {
            if cfg!(windows) {
                cur.to_string_lossy()
                    .eq_ignore_ascii_case(&canonical_target.to_string_lossy())
            } else {
                cur == &canonical_target
            }
        });
        if !same {
            match post_json::<Value>(
                opts.port,
                "/local/workspace",
                &json!({ "root": canonical_target.display().to_string() }),
                Duration::from_secs(5),
            )
            .await
            {
                Ok(resp) => {
                    let new_root = resp
                        .get("root")
                        .and_then(Value::as_str)
                        .map(PathBuf::from)
                        .unwrap_or(canonical_target);
                    workspace_root = Some(new_root);
                }
                Err(err) => {
                    return Err(classify_http_error(
                        &err,
                        &format!(
                            "failed to switch workspace to {}",
                            canonical_target.display()
                        ),
                    ));
                }
            }
        }
    }

    let targets = list_targets(opts.cdp_port, Duration::from_secs(3))
        .await
        .map_err(|err| {
            DelegateError::new(
                DelegateErrorKind::CdpUnavailable,
                format!(
                    "Chrome CDP on 127.0.0.1:{} unavailable ({err}). Launch Chrome with --remote-debugging-port={}",
                    opts.cdp_port, opts.cdp_port
                ),
            )
        })?;

    let mode = if opts.continue_chat {
        "continue"
    } else {
        "new"
    };
    let submitted = post_json::<SubmitResponse>(
        opts.port,
        "/local/tasks",
        &json!({
            "prompt": opts.prompt,
            "mode": mode,
            "constraints": opts.constraints,
            "acceptance_criteria": opts.acceptance_criteria,
            "acceptance_commands": opts.acceptance_commands,
            "acceptance_cwd": opts.acceptance_cwd,
            "acceptance_timeout_sec": opts.acceptance_timeout_sec,
            "max_acceptance_retries": opts.max_acceptance_retries,
            "template": opts.template,
            "context_files": opts.context_files,
            "review_feedback": opts.review_feedback,
            "batch_id": opts.batch_id,
            "batch_index": opts.batch_index,
            "force": opts.force,
        }),
        Duration::from_secs(5),
    )
    .await
    .map_err(|err| classify_http_error(&err, "failed to submit task"))?;
    let task_id = submitted.task_id;
    let mut last_seq = submitted.seq;

    let session = if opts.continue_chat {
        workspace_root.as_deref().and_then(load_session)
    } else {
        None
    };
    let (target, skip_mention) = match select_or_open_tab(
        opts.cdp_port,
        &targets,
        session.as_ref(),
        opts.continue_chat,
    )
    .await
    {
        Ok(pair) => pair,
        Err(err) => {
            let _ = cancel_remote(opts.port, &task_id, false).await;
            return Err(DelegateError::new(DelegateErrorKind::CdpUnavailable, err));
        }
    };
    let Some(ws_url) = target.web_socket_debugger_url.as_deref() else {
        let _ = cancel_remote(opts.port, &task_id, false).await;
        return Err(DelegateError::new(
            DelegateErrorKind::CdpUnavailable,
            "selected Chrome tab has no webSocketDebuggerUrl",
        ));
    };
    let cdp = match CdpClient::connect(ws_url, Duration::from_secs(5)).await {
        Ok(c) => c,
        Err(err) => {
            let _ = cancel_remote(opts.port, &task_id, false).await;
            return Err(DelegateError::new(
                DelegateErrorKind::CdpUnavailable,
                format!("CDP connect failed: {err}"),
            ));
        }
    };

    let mut baseline_replies;
    let mut current_url = target.url.clone();
    let mut web_meta = WebSessionMeta::default();
    let ready_deadline = Instant::now() + Duration::from_secs(25);
    loop {
        if let Ok(probe) = probe_page(&cdp, &selectors).await {
            if !probe.url.is_empty() {
                current_url = probe.url.clone();
            }
            if probe.login_redirect || probe.captcha_or_rate_limit {
                let reason = if probe.login_redirect {
                    "Chrome redirected to Google login; please sign in to gemini.google.com and retry."
                } else {
                    "Gemini Web displayed a captcha or rate-limit prompt; please resolve it in Chrome."
                };
                let _ = finalize_remote(
                    opts.port,
                    &task_id,
                    FinalizeRemoteInput {
                        status: TaskStatus::NeedsHuman,
                        summary: Some(reason),
                        changed_files: &[],
                        verification: None,
                        blockers: &[reason.to_owned()],
                        questions: &[],
                        abort_inflight: false,
                    },
                )
                .await;
                let report = build_human_report(
                    &ReportContext {
                        task_id: &task_id,
                        started,
                        chat_url: Some(current_url),
                        web_meta: &web_meta,
                        requested_models: &opts.web_model_candidates,
                        envelope: None,
                        workspace_root: workspace_root.as_deref(),
                        report_path_override: opts.report_path.as_deref(),
                    },
                    reason,
                );
                return Ok(report);
            }
            let page_loaded = probe.ready_state.is_empty() || probe.ready_state == "complete";
            let fresh_chat_ok =
                opts.continue_chat || (probe.reply_count == 0 && !probe.url.starts_with("about:"));
            if probe.input_ready && page_loaded && fresh_chat_ok {
                baseline_replies = probe.reply_count;
                web_meta.ui_mode = probe.ui_mode;
                web_meta.web_model = probe.web_model;
                break;
            }
        }
        if Instant::now() >= ready_deadline {
            let _ = cancel_remote(opts.port, &task_id, false).await;
            return Err(DelegateError::new(
                DelegateErrorKind::CdpUnavailable,
                "Gemini Web input box did not become ready within 25s",
            ));
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    // Hard fail-closed gate for UI mode (e.g. "task") and Web model candidates.
    if let Some(req_mode) = opts.ui_mode.as_deref() {
        if opts.continue_chat && web_meta.ui_mode.is_none() {
            let saved_mode = session.as_ref().and_then(|s| s.ui_mode.as_deref());
            if ui_mode_matches(saved_mode, req_mode) {
                web_meta.ui_mode = saved_mode.map(str::to_owned);
            } else {
                let _ = cancel_remote(opts.port, &task_id, false).await;
                return Err(DelegateError::new(
                    DelegateErrorKind::GateMismatch,
                    format!(
                        "cannot verify required --ui-mode '{req_mode}' on --continue tab (saved session ui_mode: {saved_mode:?}); start a fresh tab with --new-chat"
                    ),
                ));
            }
        } else {
            match ensure_ui_mode(&cdp, &selectors, req_mode).await {
                Ok(observed) => web_meta.ui_mode = Some(observed),
                Err(err) => {
                    let _ = cancel_remote(opts.port, &task_id, false).await;
                    return Err(classify_dom_error(err));
                }
            }
        }
    }

    if !opts.web_model_candidates.is_empty() {
        match ensure_web_model_candidates(&cdp, &selectors, &opts.web_model_candidates).await {
            Ok(observed) => web_meta.web_model = Some(observed),
            Err(err) => {
                let _ = cancel_remote(opts.port, &task_id, false).await;
                return Err(classify_dom_error(err));
            }
        }
    }

    if opts.ui_mode.is_some() || !opts.web_model_candidates.is_empty() {
        match probe_page(&cdp, &selectors).await {
            Ok(verify) => {
                if let Some(req_mode) = opts.ui_mode.as_deref()
                    && (!opts.continue_chat || verify.ui_mode.is_some())
                    && !ui_mode_matches(verify.ui_mode.as_deref(), req_mode)
                {
                    let _ = cancel_remote(opts.port, &task_id, false).await;
                    return Err(DelegateError::new(
                        DelegateErrorKind::GateMismatch,
                        format!(
                            "pre-send verification failed for --ui-mode '{req_mode}' (observed: {:?})",
                            verify.ui_mode
                        ),
                    ));
                }
                if !opts.web_model_candidates.is_empty()
                    && !opts
                        .web_model_candidates
                        .iter()
                        .any(|c| web_model_matches(verify.web_model.as_deref(), c))
                {
                    let _ = cancel_remote(opts.port, &task_id, false).await;
                    return Err(DelegateError::new(
                        DelegateErrorKind::GateMismatch,
                        format!(
                            "pre-send verification failed for --web-model {:?} (observed: {:?})",
                            opts.web_model_candidates, verify.web_model
                        ),
                    ));
                }
                if verify.ui_mode.is_some() {
                    web_meta.ui_mode = verify.ui_mode;
                }
                if verify.web_model.is_some() {
                    web_meta.web_model = verify.web_model;
                }
                baseline_replies = verify.reply_count;
            }
            Err(err) => {
                let _ = cancel_remote(opts.port, &task_id, false).await;
                return Err(DelegateError::new(
                    DelegateErrorKind::CdpUnavailable,
                    format!("pre-send verification probe failed: {err}"),
                ));
            }
        }
    }

    let mention_to_use = if skip_mention {
        None
    } else {
        opts.mention.as_deref()
    };
    let trigger = if opts.allow_text_sentinel {
        format!(
            "Please call gemlatch tool `get_pending_task` with task_id=\"{task_id}\" to read the full specification, complete the task using gemlatch tools (batch edits into minimal safe_patch calls with verification), and call `report_task_done` with task_id=\"{task_id}\" when finished. If report_task_done is unavailable, end your final message with a single line: GEMLATCH_DONE: {{\"task_id\":\"{task_id}\",\"status\":\"completed\",\"summary\":\"...\"}}"
        )
    } else {
        format!(
            "Please call gemlatch tool `get_pending_task` with task_id=\"{task_id}\" to read the full specification, complete the task using gemlatch tools (batch edits into minimal safe_patch calls with verification), and call `report_task_done` with task_id=\"{task_id}\" when finished."
        )
    };
    if let Err(err) = send_prompt(&cdp, &selectors, mention_to_use, &trigger).await {
        let _ = cancel_remote(opts.port, &task_id, false).await;
        return Err(DelegateError::new(
            DelegateErrorKind::CdpUnavailable,
            format!("failed to send trigger prompt: {err}"),
        ));
    }
    if let Ok(probe) = probe_page(&cdp, &selectors).await
        && !probe.url.is_empty()
    {
        current_url = probe.url;
    }
    let mut session_state = DelegateSession {
        target_id: target.id.clone(),
        chat_url: current_url.clone(),
        mentioned_app: opts.mention.clone(),
        ui_mode: web_meta.ui_mode.clone(),
        web_model: web_meta.web_model.clone(),
        updated_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    };
    let mut last_saved_url = if is_specific_gemini_chat_url(&session_state.chat_url) {
        session_state.chat_url.clone()
    } else {
        String::new()
    };
    if opts.persist_session
        && let Some(root) = workspace_root.as_deref()
    {
        let _ = save_session(root, &session_state);
    }

    let mut report = watchdog_loop(WatchdogContext {
        opts: &opts,
        cdp: &cdp,
        selectors: &selectors,
        task_id: &task_id,
        last_seq: &mut last_seq,
        baseline_replies,
        current_url,
        session: &mut session_state,
        last_saved_url: &mut last_saved_url,
        web_meta: &web_meta,
        workspace_root: workspace_root.as_deref(),
        started,
    })
    .await;

    if opts.cross_review && report.status == TaskStatus::Completed {
        let review = run_cross_review(&opts, &report, workspace_root.as_deref()).await;
        let rejected = opts.fail_on_review_blocker
            && (review.blocker_count > 0 || review.verdict.as_deref() == Some("CHANGES_REQUESTED"));
        report.review = Some(review);
        if rejected {
            report.exit_code = EXIT_REVIEW_REJECTED;
            report.exit_reason = "review_rejected".to_owned();
        }
        update_persisted_full_report(
            workspace_root.as_deref(),
            opts.report_path.as_deref(),
            &report,
        );
    }

    Ok(report)
}

fn approval_card_appeared(approval_notified: &mut bool, visible: bool) -> bool {
    let was_notified = std::mem::replace(approval_notified, visible);
    visible && !was_notified
}

#[cfg(any(test, windows, target_os = "macos", target_os = "linux"))]
fn desktop_notify_disabled(value: Option<&str>) -> bool {
    value.is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
}

fn notify_approval_required() {
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    {
        use std::process::{Command, Stdio};

        if cfg!(test)
            || desktop_notify_disabled(std::env::var("GEMLATCH_NO_NOTIFY").ok().as_deref())
        {
            return;
        }

        #[cfg(windows)]
        let mut command = {
            use std::os::windows::process::CommandExt;

            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let script = r"
try {
    Add-Type -AssemblyName System.Windows.Forms
    Add-Type -AssemblyName System.Drawing
    $icon = New-Object System.Windows.Forms.NotifyIcon
    try {
        $icon.Icon = [System.Drawing.SystemIcons]::Information
        $icon.BalloonTipTitle = 'GemLatch - Approval Required'
        $icon.BalloonTipText = 'Gemini Web is waiting for your Allow / Deny decision in Chrome.'
        $icon.BalloonTipIcon = [System.Windows.Forms.ToolTipIcon]::Info
        $icon.Visible = $true
        $icon.ShowBalloonTip(8000)
        Start-Sleep -Seconds 9
    } finally {
        $icon.Dispose()
    }
} catch {}
";
            let mut command = Command::new("powershell.exe");
            command.creation_flags(CREATE_NO_WINDOW).args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                script,
            ]);
            command
        };

        #[cfg(target_os = "macos")]
        let mut command = {
            let mut command = Command::new("osascript");
            command.args([
                "-e",
                r#"display notification "Gemini Web is waiting for your Allow / Deny decision in Chrome." with title "GemLatch - Approval Required""#,
            ]);
            command
        };

        #[cfg(target_os = "linux")]
        let mut command = {
            let mut command = Command::new("notify-send");
            command.args([
                "GemLatch - Approval Required",
                "Gemini Web is waiting for your Allow / Deny decision in Chrome.",
            ]);
            command
        };

        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Dropping the child keeps the notification running and lets Tokio reap it.
        let _ = tokio::process::Command::from(command).spawn();
    }
}

async fn watchdog_loop(mut ctx: WatchdogContext<'_>) -> DelegateReport {
    let deadline = Instant::now() + Duration::from_secs(ctx.opts.timeout_sec.max(5));
    let mut idle_samples = 0u8;
    let mut last_idle_sample_at: Option<Instant> = None;
    let mut last_reply_len = 0usize;
    let mut nudged = false;
    let mut nudge_deadline: Option<Instant> = None;
    let mut approval_since: Option<Instant> = None;
    let mut approval_notified = false;
    let mut last_envelope: Option<TaskEnvelope> = None;

    loop {
        let iter_started = Instant::now();
        if Instant::now() >= deadline {
            refresh_final_chat_url(
                ctx.opts.persist_session,
                ctx.cdp,
                &mut ctx.current_url,
                ctx.workspace_root,
                ctx.session,
                ctx.last_saved_url,
            )
            .await;
            let _ = finalize_remote(
                ctx.opts.port,
                ctx.task_id,
                FinalizeRemoteInput {
                    status: TaskStatus::TimedOut,
                    summary: Some("Delegation exceeded --timeout-sec"),
                    changed_files: &[],
                    verification: None,
                    blockers: &["Delegation exceeded --timeout-sec".into()],
                    questions: &[],
                    abort_inflight: true,
                },
            )
            .await;
            return build_final_report(
                &ReportContext {
                    task_id: ctx.task_id,
                    started: ctx.started,
                    chat_url: Some(ctx.current_url),
                    web_meta: ctx.web_meta,
                    requested_models: &ctx.opts.web_model_candidates,
                    envelope: last_envelope.as_ref(),
                    workspace_root: ctx.workspace_root,
                    report_path_override: ctx.opts.report_path.as_deref(),
                },
                TaskStatus::TimedOut,
                None,
                Some("Delegation exceeded --timeout-sec".into()),
            );
        }

        let wait_path = format!(
            "/local/tasks/{}/wait?timeout_ms=2000&after_seq={}",
            ctx.task_id, *ctx.last_seq
        );
        let wait_fut = get_json::<TaskEnvelope>(ctx.opts.port, &wait_path, Duration::from_secs(5));
        let probe_fut = async {
            let result = probe_page(ctx.cdp, ctx.selectors).await;
            // Alert as soon as the probe returns, even while the gateway long poll is pending.
            if let Ok(probe) = &result
                && approval_card_appeared(&mut approval_notified, probe.approval_card_visible)
            {
                eprintln!(
                    "\x07[GemLatch] Action required: Gemini Web is showing an Allow/Deny approval card. Switch to the debug Chrome window to approve or deny."
                );
                notify_approval_required();
            }
            result
        };

        let (wait_res, probe_res) = tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                let _ = cancel_remote(ctx.opts.port, ctx.task_id, true).await;
                return build_final_report(
                    &ReportContext {
                        task_id: ctx.task_id,
                        started: ctx.started,
                        chat_url: Some(ctx.current_url),
                        web_meta: ctx.web_meta,
                        requested_models: &ctx.opts.web_model_candidates,
                        envelope: last_envelope.as_ref(),
                        workspace_root: ctx.workspace_root,
                        report_path_override: ctx.opts.report_path.as_deref(),
                    },
                    TaskStatus::Cancelled,
                    None,
                    Some("Cancelled by Ctrl+C".into()),
                );
            }
            pair = async { tokio::join!(wait_fut, probe_fut) } => pair,
        };

        if let Ok(env) = wait_res {
            *ctx.last_seq = env.seq;
            if env.task.status.is_terminal() {
                refresh_final_chat_url(
                    ctx.opts.persist_session,
                    ctx.cdp,
                    &mut ctx.current_url,
                    ctx.workspace_root,
                    ctx.session,
                    ctx.last_saved_url,
                )
                .await;
                let status = env.task.status;
                return build_final_report(
                    &ReportContext {
                        task_id: ctx.task_id,
                        started: ctx.started,
                        chat_url: Some(ctx.current_url),
                        web_meta: ctx.web_meta,
                        requested_models: &ctx.opts.web_model_candidates,
                        envelope: Some(&env),
                        workspace_root: ctx.workspace_root,
                        report_path_override: ctx.opts.report_path.as_deref(),
                    },
                    status,
                    None,
                    None,
                );
            }
            last_envelope = Some(env);
        }
        let heartbeat_active = last_envelope.as_ref().is_some_and(|env| {
            env.mcp_heartbeat.in_flight_calls > 0
                || recent_activity(&env.mcp_heartbeat, Duration::from_secs(15))
        });

        if let Ok(probe) = probe_res {
            if !probe.url.is_empty() {
                if is_specific_gemini_chat_url(&probe.url)
                    || !is_specific_gemini_chat_url(&ctx.current_url)
                {
                    ctx.current_url = probe.url.clone();
                }
                maybe_update_session_chat_url(
                    ctx.opts.persist_session,
                    ctx.workspace_root,
                    ctx.session,
                    ctx.last_saved_url,
                    &probe.url,
                );
            }
            if probe.login_redirect || probe.captcha_or_rate_limit {
                let reason = if probe.login_redirect {
                    "Session expired: redirected to Google login."
                } else {
                    "Gemini Web hit captcha or rate limit."
                };
                let _ = finalize_remote(
                    ctx.opts.port,
                    ctx.task_id,
                    FinalizeRemoteInput {
                        status: TaskStatus::NeedsHuman,
                        summary: Some(reason),
                        changed_files: &[],
                        verification: None,
                        blockers: &[reason.to_owned()],
                        questions: &[],
                        abort_inflight: false,
                    },
                )
                .await;
                return build_human_report(
                    &ReportContext {
                        task_id: ctx.task_id,
                        started: ctx.started,
                        chat_url: Some(ctx.current_url),
                        web_meta: ctx.web_meta,
                        requested_models: &ctx.opts.web_model_candidates,
                        envelope: last_envelope.as_ref(),
                        workspace_root: ctx.workspace_root,
                        report_path_override: ctx.opts.report_path.as_deref(),
                    },
                    reason,
                );
            }

            let in_flight = last_envelope
                .as_ref()
                .map_or(0, |e| e.mcp_heartbeat.in_flight_calls);
            if probe.approval_card_visible && in_flight == 0 {
                let since = *approval_since.get_or_insert_with(Instant::now);
                if ctx.opts.approval_timeout_sec == 0
                    || since.elapsed() >= Duration::from_secs(ctx.opts.approval_timeout_sec)
                {
                    let reason = "Pending Allow/Deny approval card in Chrome timed out.";
                    let _ = finalize_remote(
                        ctx.opts.port,
                        ctx.task_id,
                        FinalizeRemoteInput {
                            status: TaskStatus::NeedsHuman,
                            summary: Some(reason),
                            changed_files: &[],
                            verification: None,
                            blockers: &[reason.to_owned()],
                            questions: &[],
                            abort_inflight: false,
                        },
                    )
                    .await;
                    return build_human_report(
                        &ReportContext {
                            task_id: ctx.task_id,
                            started: ctx.started,
                            chat_url: Some(ctx.current_url),
                            web_meta: ctx.web_meta,
                            requested_models: &ctx.opts.web_model_candidates,
                            envelope: last_envelope.as_ref(),
                            workspace_root: ctx.workspace_root,
                            report_path_override: ctx.opts.report_path.as_deref(),
                        },
                        reason,
                    );
                }
                idle_samples = 0;
                last_idle_sample_at = None;
                sleep_remainder(iter_started, Duration::from_millis(500)).await;
                continue;
            } else {
                approval_since = None;
            }

            if heartbeat_active || probe.generating {
                idle_samples = 0;
                last_idle_sample_at = None;
                last_reply_len = probe.last_reply_len;
                sleep_remainder(iter_started, Duration::from_millis(500)).await;
                continue;
            }

            let has_new_reply =
                probe.reply_count > ctx.baseline_replies && probe.last_reply_len > 0;
            if has_new_reply && probe.last_reply_len == last_reply_len {
                if last_idle_sample_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(2)) {
                    idle_samples = idle_samples.saturating_add(1);
                    last_idle_sample_at = Some(Instant::now());
                }
            } else {
                idle_samples = 0;
                last_idle_sample_at = None;
                last_reply_len = probe.last_reply_len;
            }

            if idle_samples >= 3 {
                if ctx.opts.nudge_once && !nudged {
                    nudged = true;
                    idle_samples = 0;
                    last_idle_sample_at = None;
                    nudge_deadline = Some(Instant::now() + Duration::from_secs(30));
                    let nudge = format!(
                        "Please call report_task_done for task_id=\"{}\" now.",
                        ctx.task_id
                    );
                    let _ = send_prompt(ctx.cdp, ctx.selectors, None, &nudge).await;
                    continue;
                }
                if nudge_deadline.is_none_or(|d| Instant::now() >= d) {
                    refresh_final_chat_url(
                        ctx.opts.persist_session,
                        ctx.cdp,
                        &mut ctx.current_url,
                        ctx.workspace_root,
                        ctx.session,
                        ctx.last_saved_url,
                    )
                    .await;
                    let reply_text = read_last_reply(ctx.cdp, ctx.selectors)
                        .await
                        .unwrap_or_default();
                    return finish_with_fallback(FinishFallbackInput {
                        opts: ctx.opts,
                        task_id: ctx.task_id,
                        started: ctx.started,
                        chat_url: Some(ctx.current_url),
                        web_meta: ctx.web_meta,
                        reply_text: &reply_text,
                        envelope: last_envelope.as_ref(),
                        workspace_root: ctx.workspace_root,
                    })
                    .await;
                }
            }
        }
        sleep_remainder(iter_started, Duration::from_millis(500)).await;
    }
}
async fn sleep_remainder(started: Instant, min_interval: Duration) {
    let elapsed = started.elapsed();
    if elapsed < min_interval {
        tokio::time::sleep(min_interval - elapsed).await;
    }
}

fn recent_activity(hb: &McpHeartbeat, window: Duration) -> bool {
    let Some(ts) = hb.last_activity_at.as_deref() else {
        return false;
    };
    let Ok(parsed) = DateTime::parse_from_rfc3339(ts) else {
        return false;
    };
    let elapsed = Utc::now().signed_duration_since(parsed.with_timezone(&Utc));
    elapsed.to_std().is_ok_and(|d| d < window)
}

async fn finish_with_fallback(input: FinishFallbackInput<'_>) -> DelegateReport {
    let git_stat = input
        .workspace_root
        .map(compute_git_diff_stat)
        .unwrap_or_default();
    if input.opts.allow_text_sentinel
        && let Some(sentinel) = parse_sentinel(input.reply_text)
        && sentinel.task_id.as_deref() == Some(input.task_id)
    {
        let has_acceptance = !input.opts.acceptance_commands.is_empty()
            || input
                .envelope
                .is_some_and(|e| !e.task.acceptance_commands.is_empty());
        let mut risk_points = sentinel.risk_points;
        let mut blockers = sentinel.blockers;
        let status = if has_acceptance && sentinel.status == ReportStatus::Completed {
            let reason = "跳过 report_task_done，服务端验收门未执行".to_owned();
            if !risk_points.iter().any(|r| r == &reason) {
                risk_points.push(reason.clone());
            }
            if !blockers.iter().any(|b| b == &reason) {
                blockers.push(reason);
            }
            TaskStatus::CompletedUnreported
        } else {
            sentinel.status.into()
        };
        let _ = finalize_remote(
            input.opts.port,
            input.task_id,
            FinalizeRemoteInput {
                status,
                summary: Some(&sentinel.summary),
                changed_files: &sentinel.changed_files,
                verification: sentinel.verification.as_deref(),
                blockers: &blockers,
                questions: &sentinel.questions,
                abort_inflight: false,
            },
        )
        .await;
        return assemble_and_persist_reports(
            &ReportContext {
                task_id: input.task_id,
                started: input.started,
                chat_url: input.chat_url,
                web_meta: input.web_meta,
                requested_models: &input.opts.web_model_candidates,
                envelope: input.envelope,
                workspace_root: input.workspace_root,
                report_path_override: input.opts.report_path.as_deref(),
            },
            status,
            ReportAssemblyInput {
                summary: sentinel.summary,
                changed_files: sentinel.changed_files,
                verification: sentinel.verification,
                git_stat,
                risk_points,
                questions: sentinel.questions,
                blockers,
                web_reply_excerpt: Some(input.reply_text.to_owned()),
                action_required: None,
                allow_compact_excerpt: false,
            },
        );
    }

    let trimmed = input.reply_text.trim();
    let looks_like_question =
        (trimmed.ends_with('?') || trimmed.ends_with('？')) && git_stat.trim().is_empty();
    let status = if looks_like_question {
        TaskStatus::NeedsInput
    } else {
        TaskStatus::CompletedUnreported
    };
    let fallback_summary = if looks_like_question {
        "Gemini Web asked a clarifying question; see web_reply_excerpt."
    } else {
        "Gemini Web finished without calling report_task_done; see web_reply_excerpt and git_diff_stat."
    };
    let _ = finalize_remote(
        input.opts.port,
        input.task_id,
        FinalizeRemoteInput {
            status,
            summary: Some(fallback_summary),
            changed_files: &[],
            verification: None,
            blockers: &[],
            questions: &[],
            abort_inflight: false,
        },
    )
    .await;
    build_final_report(
        &ReportContext {
            task_id: input.task_id,
            started: input.started,
            chat_url: input.chat_url,
            web_meta: input.web_meta,
            requested_models: &input.opts.web_model_candidates,
            envelope: input.envelope,
            workspace_root: input.workspace_root,
            report_path_override: input.opts.report_path.as_deref(),
        },
        status,
        Some(trimmed.to_owned()),
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::{approval_card_appeared, desktop_notify_disabled};

    #[test]
    fn approval_card_alert_triggers_on_each_rising_edge() {
        let mut notified = false;
        assert!(!approval_card_appeared(&mut notified, false));
        assert!(approval_card_appeared(&mut notified, true));
        assert!(!approval_card_appeared(&mut notified, true));
        assert!(!approval_card_appeared(&mut notified, false));
        assert!(approval_card_appeared(&mut notified, true));
    }

    #[test]
    fn desktop_notify_disabled_parses_env_values() {
        for value in ["1", "true", "TRUE", "TrUe"] {
            assert!(desktop_notify_disabled(Some(value)), "{value}");
        }
        assert!(!desktop_notify_disabled(Some("0")));
        assert!(!desktop_notify_disabled(None));
    }
}
