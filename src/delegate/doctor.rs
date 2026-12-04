use std::path::PathBuf;
use std::time::Duration;

use serde::Serialize;

use crate::local_http::get_json;

use super::session::HealthResponse;
use super::{CdpProbeResult, probe_cdp_status};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DoctorFormat {
    Text,
    Json,
}

#[derive(Clone, Debug)]
pub struct DoctorOptions {
    pub port: u16,
    pub cdp_port: u16,
    pub selectors_path: Option<PathBuf>,
    pub format: DoctorFormat,
    pub skip_cdp: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DoctorCheckStatus {
    Pass,
    Warn,
    Fail,
    Skip,
}

impl DoctorCheckStatus {
    fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
            Self::Skip => "SKIP",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct DoctorCheck {
    pub name: String,
    pub status: DoctorCheckStatus,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
struct DoctorReport {
    ok: bool,
    port: u16,
    cdp_port: u16,
    skip_cdp: bool,
    gateway: Option<HealthResponse>,
    cdp: Option<CdpProbeResult>,
    checks: Vec<DoctorCheck>,
    next_steps: Vec<String>,
}

fn cdp_launch_hint(cdp_port: u16) -> String {
    format!(
        "Chrome 136+ requires a dedicated --user-data-dir. Launch Chrome in PowerShell: \
$chrome = @(\"$env:ProgramFiles\\Google\\Chrome\\Application\\chrome.exe\", \"${{env:ProgramFiles(x86)}}\\Google\\Chrome\\Application\\chrome.exe\", \"$env:LOCALAPPDATA\\Google\\Chrome\\Application\\chrome.exe\") | Where-Object {{ Test-Path $_ }} | Select-Object -First 1; & $chrome --remote-debugging-port={cdp_port} --user-data-dir=\"$env:LOCALAPPDATA\\gemlatch-chrome-profile\" (macOS: open -na \"Google Chrome\" --args --remote-debugging-port={cdp_port} --user-data-dir=\"$HOME/.gemlatch-chrome-profile\"; Linux: google-chrome --remote-debugging-port={cdp_port} --user-data-dir=\"$HOME/.gemlatch-chrome-profile\")"
    )
}

fn build_doctor_report(
    opts: &DoctorOptions,
    health_res: Result<HealthResponse, String>,
    cdp_res: Option<Result<CdpProbeResult, String>>,
) -> DoctorReport {
    let mut checks = Vec::new();
    let mut gateway_info: Option<HealthResponse> = None;
    let mut gateway_ok = false;

    match health_res {
        Ok(h) if h.status == "ok" => {
            let ver = h.version.as_deref().unwrap_or("unknown");
            let root = h.root.as_deref().unwrap_or("unknown");
            let fs_mode = h.fs_mode.as_deref().unwrap_or("unknown");
            let tools = h
                .tools
                .map_or_else(|| "unknown".to_owned(), |t| t.to_string());
            checks.push(DoctorCheck {
                name: "gateway".into(),
                status: DoctorCheckStatus::Pass,
                detail: format!(
                    "reachable on 127.0.0.1:{} (version={ver}, tools={tools}, fs_mode={fs_mode}, root={root})",
                    opts.port
                ),
                hint: None,
            });
            gateway_ok = true;
            gateway_info = Some(h);
        }
        Ok(h) => {
            checks.push(DoctorCheck {
                name: "gateway".into(),
                status: DoctorCheckStatus::Fail,
                detail: format!(
                    "gateway returned status='{}' on 127.0.0.1:{}",
                    h.status, opts.port
                ),
                hint: Some(format!(
                    "Restart gemlatch gateway on port {} (e.g. .\\scripts\\start.ps1 -Workspace <dir> -EnableDelegate).",
                    opts.port
                )),
            });
            gateway_info = Some(h);
        }
        Err(err) => {
            checks.push(DoctorCheck {
                name: "gateway".into(),
                status: DoctorCheckStatus::Fail,
                detail: format!("unreachable on 127.0.0.1:{}: {err}", opts.port),
                hint: Some(format!(
                    "Start the gateway first: .\\scripts\\start.ps1 -Workspace <dir> -EnableDelegate (or gemlatch --root <dir> --port {} --enable-delegate).",
                    opts.port
                )),
            });
        }
    }

    if opts.skip_cdp {
        checks.push(DoctorCheck {
            name: "delegate_mode".into(),
            status: DoctorCheckStatus::Skip,
            detail: "skipped (--skip-cdp)".into(),
            hint: None,
        });
        for name in [
            "cdp_connection",
            "gemini_tab",
            "gemini_login",
            "gemini_input",
        ] {
            checks.push(DoctorCheck {
                name: name.into(),
                status: DoctorCheckStatus::Skip,
                detail: "skipped (--skip-cdp)".into(),
                hint: None,
            });
        }
    } else {
        if !gateway_ok {
            checks.push(DoctorCheck {
                name: "delegate_mode".into(),
                status: DoctorCheckStatus::Skip,
                detail: "skipped because gateway check failed".into(),
                hint: None,
            });
        } else if gateway_info.as_ref().and_then(|h| h.delegate) == Some(true) {
            checks.push(DoctorCheck {
                name: "delegate_mode".into(),
                status: DoctorCheckStatus::Pass,
                detail: "enable_delegate=true (get_pending_task & report_task_done active)".into(),
                hint: None,
            });
        } else {
            checks.push(DoctorCheck {
                name: "delegate_mode".into(),
                status: DoctorCheckStatus::Fail,
                detail: "delegate mode is disabled on the running gateway".into(),
                hint: Some(
                    "Restart the gateway with --enable-delegate (or set enable_delegate = true in allowlist.toml), or pass --skip-cdp to check Mode 1 only.".into(),
                ),
            });
        }

        match &cdp_res {
            Some(Ok(cdp)) if cdp.error.is_none() || cdp.page_tabs > 0 || cdp.gemini_tab_found => {
                checks.push(DoctorCheck {
                    name: "cdp_connection".into(),
                    status: DoctorCheckStatus::Pass,
                    detail: format!(
                        "connected to 127.0.0.1:{} ({} page tab(s))",
                        opts.cdp_port, cdp.page_tabs
                    ),
                    hint: None,
                });

                if !cdp.gemini_tab_found {
                    checks.push(DoctorCheck {
                        name: "gemini_tab".into(),
                        status: DoctorCheckStatus::Fail,
                        detail: "no gemini.google.com page tab found".into(),
                        hint: Some(
                            "Open https://gemini.google.com/app in the debug Chrome window.".into(),
                        ),
                    });
                    for name in ["gemini_login", "gemini_input"] {
                        checks.push(DoctorCheck {
                            name: name.into(),
                            status: DoctorCheckStatus::Skip,
                            detail: "skipped because gemini.google.com tab was not found".into(),
                            hint: None,
                        });
                    }
                } else {
                    let tab_desc = cdp.gemini_tab.as_ref().map_or_else(
                        || "found".to_owned(),
                        |t| format!("found '{}' ({})", t.title, t.url),
                    );
                    checks.push(DoctorCheck {
                        name: "gemini_tab".into(),
                        status: DoctorCheckStatus::Pass,
                        detail: tab_desc,
                        hint: None,
                    });

                    if let Some(err) = &cdp.error {
                        checks.push(DoctorCheck {
                            name: "gemini_login".into(),
                            status: DoctorCheckStatus::Fail,
                            detail: format!("failed to probe Gemini tab: {err}"),
                            hint: Some(
                                "Reload https://gemini.google.com/app in Chrome and retry.".into(),
                            ),
                        });
                        checks.push(DoctorCheck {
                            name: "gemini_input".into(),
                            status: DoctorCheckStatus::Skip,
                            detail: "skipped because DOM probe failed".into(),
                            hint: None,
                        });
                    } else if let Some(probe) = &cdp.probe {
                        let login_ok = probe.logged_in
                            && !probe.login_redirect
                            && !probe.captcha_or_rate_limit;
                        if login_ok {
                            checks.push(DoctorCheck {
                                name: "gemini_login".into(),
                                status: DoctorCheckStatus::Pass,
                                detail: format!("logged in (ready_state={})", probe.ready_state),
                                hint: None,
                            });
                        } else if probe.captcha_or_rate_limit {
                            checks.push(DoctorCheck {
                                name: "gemini_login".into(),
                                status: DoctorCheckStatus::Fail,
                                detail: "CAPTCHA or rate-limit prompt detected".into(),
                                hint: Some(
                                    "Complete the verification challenge in the debug Chrome window and retry.".into(),
                                ),
                            });
                        } else {
                            checks.push(DoctorCheck {
                                name: "gemini_login".into(),
                                status: DoctorCheckStatus::Fail,
                                detail: format!(
                                    "not signed in (logged_in={}, login_redirect={})",
                                    probe.logged_in, probe.login_redirect
                                ),
                                hint: Some(
                                    "Sign in to your personal Google account at https://gemini.google.com/app in the debug Chrome profile.".into(),
                                ),
                            });
                        }

                        if !login_ok {
                            checks.push(DoctorCheck {
                                name: "gemini_input".into(),
                                status: DoctorCheckStatus::Skip,
                                detail: "skipped because Gemini login check failed".into(),
                                hint: None,
                            });
                        } else if probe.input_ready {
                            let ui_mode = probe.ui_mode.as_deref().unwrap_or("unknown");
                            let web_model = probe.web_model.as_deref().unwrap_or("unknown");
                            checks.push(DoctorCheck {
                                name: "gemini_input".into(),
                                status: DoctorCheckStatus::Pass,
                                detail: format!(
                                    "input_ready=true, ui_mode={ui_mode}, web_model={web_model}, url={}",
                                    probe.url
                                ),
                                hint: None,
                            });
                        } else {
                            checks.push(DoctorCheck {
                                name: "gemini_input".into(),
                                status: DoctorCheckStatus::Fail,
                                detail: format!("input box not ready at {}", probe.url),
                                hint: Some(
                                    "Refresh https://gemini.google.com/app or pass --selectors <path> if Gemini Web DOM changed.".into(),
                                ),
                            });
                        }
                    }
                }
            }
            Some(Ok(cdp)) => {
                let err_msg = cdp
                    .error
                    .clone()
                    .unwrap_or_else(|| "CDP unavailable".into());
                checks.push(DoctorCheck {
                    name: "cdp_connection".into(),
                    status: DoctorCheckStatus::Fail,
                    detail: format!("cannot connect to 127.0.0.1:{}: {err_msg}", opts.cdp_port),
                    hint: Some(
                        cdp.hint
                            .clone()
                            .unwrap_or_else(|| cdp_launch_hint(opts.cdp_port)),
                    ),
                });
                for name in ["gemini_tab", "gemini_login", "gemini_input"] {
                    checks.push(DoctorCheck {
                        name: name.into(),
                        status: DoctorCheckStatus::Skip,
                        detail: "skipped because CDP connection failed".into(),
                        hint: None,
                    });
                }
            }
            Some(Err(err)) => {
                checks.push(DoctorCheck {
                    name: "cdp_connection".into(),
                    status: DoctorCheckStatus::Fail,
                    detail: format!("CDP probe failed: {err}"),
                    hint: Some(cdp_launch_hint(opts.cdp_port)),
                });
                for name in ["gemini_tab", "gemini_login", "gemini_input"] {
                    checks.push(DoctorCheck {
                        name: name.into(),
                        status: DoctorCheckStatus::Skip,
                        detail: "skipped because CDP probe failed".into(),
                        hint: None,
                    });
                }
            }
            None => {}
        }
    }

    let ok = !checks.iter().any(|c| c.status == DoctorCheckStatus::Fail);
    let next_steps: Vec<String> = checks
        .iter()
        .filter(|c| c.status == DoctorCheckStatus::Fail || c.status == DoctorCheckStatus::Warn)
        .filter_map(|c| c.hint.clone())
        .collect();

    let cdp_report = match &cdp_res {
        Some(Ok(c)) => Some(c.clone()),
        _ => None,
    };

    DoctorReport {
        ok,
        port: opts.port,
        cdp_port: opts.cdp_port,
        skip_cdp: opts.skip_cdp,
        gateway: gateway_info,
        cdp: cdp_report,
        checks,
        next_steps,
    }
}

pub async fn run_doctor(opts: DoctorOptions) -> i32 {
    let health_res = get_json::<HealthResponse>(opts.port, "/health", Duration::from_secs(2))
        .await
        .map_err(|e| e.to_string());
    let cdp_res = if opts.skip_cdp {
        None
    } else {
        Some(probe_cdp_status(opts.cdp_port, opts.selectors_path.as_deref()).await)
    };

    let report = build_doctor_report(&opts, health_res, cdp_res);

    match opts.format {
        DoctorFormat::Json => {
            println!(
                "{}",
                serde_json::to_string_pretty(&report).unwrap_or_default()
            );
        }
        DoctorFormat::Text => {
            for check in &report.checks {
                println!(
                    "[{}] {}: {}",
                    check.status.label(),
                    check.name,
                    check.detail
                );
                if let Some(hint) = &check.hint {
                    println!("  Hint: {hint}");
                }
            }
            if report.ok {
                println!(
                    "Summary: all active checks passed (port={}, cdp_port={}, skip_cdp={}).",
                    report.port, report.cdp_port, report.skip_cdp
                );
            } else {
                println!(
                    "Summary: {} check(s) failed; resolve the Hint(s) above and re-run `gemlatch doctor`.",
                    report
                        .checks
                        .iter()
                        .filter(|c| c.status == DoctorCheckStatus::Fail)
                        .count()
                );
            }
        }
    }

    if report.ok { 0 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gemini_dom::PageProbe;

    fn default_opts(skip_cdp: bool) -> DoctorOptions {
        DoctorOptions {
            port: 3006,
            cdp_port: 9222,
            selectors_path: None,
            format: DoctorFormat::Json,
            skip_cdp,
        }
    }

    #[test]
    fn doctor_skips_cdp_when_requested() {
        let health = HealthResponse {
            status: "ok".into(),
            version: Some("0.4.0".into()),
            tools: Some(8),
            delegate: Some(false),
            root: Some("D:\\repo".into()),
            fs_mode: Some("sandbox".into()),
        };
        let report = build_doctor_report(&default_opts(true), Ok(health), None);
        assert!(report.ok);
        assert_eq!(report.checks[0].status, DoctorCheckStatus::Pass);
        assert!(
            report.checks[1..]
                .iter()
                .all(|c| c.status == DoctorCheckStatus::Skip)
        );
    }

    #[test]
    fn doctor_reports_chrome136_hint_when_cdp_unreachable() {
        let health = HealthResponse {
            status: "ok".into(),
            version: Some("0.4.0".into()),
            tools: Some(10),
            delegate: Some(true),
            root: Some("D:\\repo".into()),
            fs_mode: Some("sandbox".into()),
        };
        let cdp = CdpProbeResult {
            ok: false,
            cdp_port: 9222,
            page_tabs: 0,
            gemini_tab_found: false,
            gemini_tab: None,
            probe: None,
            error: Some("connection refused".into()),
            hint: None,
        };
        let report = build_doctor_report(&default_opts(false), Ok(health), Some(Ok(cdp)));
        assert!(!report.ok);
        let cdp_check = report
            .checks
            .iter()
            .find(|c| c.name == "cdp_connection")
            .unwrap();
        assert_eq!(cdp_check.status, DoctorCheckStatus::Fail);
        assert!(
            cdp_check
                .hint
                .as_deref()
                .unwrap_or("")
                .contains("--user-data-dir")
        );
    }

    #[test]
    fn doctor_includes_ui_mode_and_web_model_when_ready() {
        let health = HealthResponse {
            status: "ok".into(),
            version: Some("0.4.0".into()),
            tools: Some(10),
            delegate: Some(true),
            root: Some("D:\\repo".into()),
            fs_mode: Some("sandbox".into()),
        };
        let cdp = CdpProbeResult {
            ok: true,
            cdp_port: 9222,
            page_tabs: 1,
            gemini_tab_found: true,
            gemini_tab: None,
            probe: Some(PageProbe {
                url: "https://gemini.google.com/app/abc".into(),
                ready_state: "complete".into(),
                logged_in: true,
                input_ready: true,
                ui_mode: Some("task".into()),
                web_model: Some("Hydrogen".into()),
                ..Default::default()
            }),
            error: None,
            hint: None,
        };
        let report = build_doctor_report(&default_opts(false), Ok(health), Some(Ok(cdp)));
        assert!(report.ok);
        let input_check = report
            .checks
            .iter()
            .find(|c| c.name == "gemini_input")
            .unwrap();
        assert_eq!(input_check.status, DoctorCheckStatus::Pass);
        assert!(input_check.detail.contains("ui_mode=task"));
        assert!(input_check.detail.contains("web_model=Hydrogen"));
    }
}
