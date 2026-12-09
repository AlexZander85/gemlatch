use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::git_diff::git;
use crate::process::{CaptureMode, run_with_capture};
use crate::redact::{Redactor, text_kind_for_path};
use crate::sandbox::SandboxPath;

const MANIFEST_LIMIT: u64 = 128 * 1024;

pub(crate) async fn summarize(
    path: &Path,
    include_git: bool,
    sandbox: &SandboxPath,
    redactor: &Redactor,
    cancel: &CancellationToken,
) -> String {
    let cwd = if path.is_file() {
        path.parent().unwrap_or(path)
    } else {
        path
    };
    let mut result = String::from("\n[PREFLIGHT]\n");
    if include_git && cwd.ancestors().any(|parent| parent.join(".git").exists()) {
        let (branch, head, status) = tokio::join!(
            git_text(cwd, &["rev-parse", "--abbrev-ref", "HEAD"], cancel),
            git_text(cwd, &["rev-parse", "--short", "HEAD"], cancel),
            git_text(
                cwd,
                &[
                    "-c",
                    "core.fsmonitor=false",
                    "status",
                    "--porcelain=v1",
                    "-z",
                    "--no-renames",
                    "--untracked-files=all",
                    "--",
                    "."
                ],
                cancel
            )
        );
        match (branch, head) {
            (Ok(branch), Ok(head)) => result.push_str(&format!(
                "git: branch={} head={} detached={}\n",
                branch.trim(),
                head.trim(),
                branch.trim() == "HEAD"
            )),
            _ => warning(&mut result, "git HEAD", "unavailable or unborn"),
        }
        match status {
            Ok(status) => {
                let mut modified = 0;
                let mut untracked = 0;
                for record in status.split('\0').filter(|record| !record.is_empty()) {
                    if record.starts_with("?? ") {
                        untracked += 1;
                    } else {
                        modified += 1;
                    }
                }
                result.push_str(&format!(
                    "git status: modified={modified} untracked={untracked}\n"
                ));
            }
            Err(error) => warning(&mut result, "git status", error),
        }
    }
    for (name, check) in [
        ("Rust", cargo(cwd, sandbox, redactor)),
        ("Node", node(cwd, sandbox, redactor)),
        ("Python", python(cwd, sandbox, redactor)),
        ("Go", go(cwd, sandbox, redactor)),
        ("CI", workflows(cwd, sandbox, redactor)),
    ] {
        match check {
            Ok(Some(line)) => result.push_str(&line),
            Ok(None) => {}
            Err(error) => warning(&mut result, name, error),
        }
    }
    if result == "\n[PREFLIGHT]\n" {
        result.push_str("(no repository checks detected)\n");
    }
    crate::guard::truncate_utf8(&result, 8192, "\n[preflight output limited]")
}

async fn git_text(root: &Path, args: &[&str], cancel: &CancellationToken) -> io::Result<String> {
    let mut cmd = git(root);
    cmd.args(args);
    let result =
        run_with_capture(cmd, 2000, 128 * 1024, CaptureMode::Prefix, cancel.clone()).await?;
    if result.stdout_truncated || result.exit_code != Some(0) {
        return Err(io::Error::other("unavailable or exceeded the check budget"));
    }
    Ok(result.stdout)
}

fn warning(output: &mut String, check: &str, error: impl std::fmt::Display) {
    output.push_str(&format!("[preflight warning] {check}: {error}\n"));
}

fn check_path(
    path: PathBuf,
    sandbox: &SandboxPath,
    redactor: &Redactor,
) -> io::Result<Option<PathBuf>> {
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
        Ok(_) => {}
    }
    let resolved = sandbox
        .resolve_existing_readable(path)
        .map_err(io::Error::other)?
        .path;
    if redactor.is_sensitive_file(&resolved) {
        return Err(io::Error::other(
            "manifest is blocked by the sensitive-filename policy",
        ));
    }
    Ok(Some(resolved))
}

fn manifest(
    root: &Path,
    name: &str,
    sandbox: &SandboxPath,
    redactor: &Redactor,
) -> io::Result<Option<String>> {
    let Some(path) = check_path(root.join(name), sandbox, redactor)? else {
        return Ok(None);
    };
    if !path.is_file() {
        return Err(io::Error::other("manifest must be a regular file"));
    }
    let mut text = String::new();
    File::open(&path)?
        .take(MANIFEST_LIMIT + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > MANIFEST_LIMIT {
        return Err(io::Error::other("manifest exceeds 128 KiB preflight limit"));
    }
    // Parse original syntax below. Report fields are individually filtered before rendering.
    Ok(Some(text))
}

fn safe(redactor: &Redactor, name: &str, value: &str) -> String {
    let value = redactor.redact(text_kind_for_path(Path::new(name)), value);
    crate::guard::truncate_utf8(&value.replace(['\n', '\r'], " "), 200, "…")
}

fn cargo(root: &Path, sandbox: &SandboxPath, redactor: &Redactor) -> io::Result<Option<String>> {
    let name = "Cargo.toml";
    let Some(text) = manifest(root, name, sandbox, redactor)? else {
        return Ok(None);
    };
    let doc: toml::Table = text
        .parse()
        .map_err(|_| io::Error::other("invalid Cargo.toml"))?;
    let package = doc.get("package").and_then(toml::Value::as_table);
    let workspace = doc.get("workspace").and_then(toml::Value::as_table);
    let license = package
        .and_then(|p| p.get("license"))
        .and_then(toml::Value::as_str)
        .or_else(|| {
            workspace
                .and_then(|w| w.get("package"))
                .and_then(|p| p.get("license"))
                .and_then(toml::Value::as_str)
        });
    let members = workspace
        .and_then(|w| w.get("members"))
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_str)
        .collect::<Vec<_>>();
    let lock =
        check_path(root.join("Cargo.lock"), sandbox, redactor)?.is_some_and(|file| file.is_file());
    let names = members
        .iter()
        .take(12)
        .map(|name_item| safe(redactor, name, name_item))
        .collect::<Vec<_>>()
        .join(", ");
    Ok(Some(format!(
        "Rust: Cargo.toml Cargo.lock={} SPDX license={} workspace members={} [{}]\n",
        if lock { "present" } else { "missing" },
        safe(redactor, name, license.unwrap_or("unspecified")),
        members.len(),
        names
    )))
}

fn node(root: &Path, sandbox: &SandboxPath, redactor: &Redactor) -> io::Result<Option<String>> {
    let name = "package.json";
    let Some(text) = manifest(root, name, sandbox, redactor)? else {
        return Ok(None);
    };
    let doc: Value =
        serde_json::from_str(&text).map_err(|_| io::Error::other("invalid package.json"))?;
    if !doc.is_object() {
        return Err(io::Error::other("package.json must contain an object"));
    }
    let mut locks = Vec::new();
    for lock in [
        "package-lock.json",
        "npm-shrinkwrap.json",
        "pnpm-lock.yaml",
        "yarn.lock",
        "bun.lock",
        "bun.lockb",
    ] {
        if check_path(root.join(lock), sandbox, redactor)?.is_some_and(|file| file.is_file()) {
            locks.push(lock);
        }
    }
    let mut result = format!(
        "Node/TS: package={} locks=[{}]\n",
        safe(redactor, name, doc["name"].as_str().unwrap_or("unnamed")),
        locks.join(", ")
    );
    match locks.len() {
        0 => warning(&mut result, "Node lockfile", "missing"),
        1 => {}
        _ => warning(&mut result, "Node lockfile", "multiple lockfiles present"),
    }
    Ok(Some(result))
}

fn python(root: &Path, sandbox: &SandboxPath, redactor: &Redactor) -> io::Result<Option<String>> {
    let name = "pyproject.toml";
    let Some(text) = manifest(root, name, sandbox, redactor)? else {
        return Ok(None);
    };
    let doc: toml::Table = text
        .parse()
        .map_err(|_| io::Error::other("invalid pyproject.toml"))?;
    let project = doc
        .get("project")
        .and_then(|p| p.get("name"))
        .and_then(toml::Value::as_str)
        .unwrap_or("unspecified");
    Ok(Some(format!(
        "Python: pyproject.toml project={}\n",
        safe(redactor, name, project)
    )))
}

fn go(root: &Path, sandbox: &SandboxPath, redactor: &Redactor) -> io::Result<Option<String>> {
    let name = "go.mod";
    let Some(text) = manifest(root, name, sandbox, redactor)? else {
        return Ok(None);
    };
    let directive = |key: &str| {
        text.lines().find_map(|line| {
            let mut fields = line.split_whitespace();
            (fields.next() == Some(key))
                .then(|| fields.next())
                .flatten()
        })
    };
    let module = directive("module")
        .ok_or_else(|| io::Error::other("go.mod is missing a module directive"))?;
    Ok(Some(format!(
        "Go: module={} go={}\n",
        safe(redactor, name, module),
        safe(redactor, name, directive("go").unwrap_or("unspecified"))
    )))
}

fn workflows(
    root: &Path,
    sandbox: &SandboxPath,
    redactor: &Redactor,
) -> io::Result<Option<String>> {
    let Some(dir) = check_path(root.join(".github/workflows"), sandbox, redactor)? else {
        return Ok(None);
    };
    let mut files = fs::read_dir(dir)?
        .filter_map(Result::ok)
        .map(|entry| entry.file_name())
        .collect::<Vec<_>>();
    files.retain(|name| {
        matches!(
            Path::new(name).extension().and_then(|s| s.to_str()),
            Some("yaml" | "yml")
        )
    });
    files.sort();
    let mut result = String::from("CI workflows:\n");
    for name in files.iter().take(32) {
        let path = format!(".github/workflows/{}", name.to_string_lossy());
        match manifest(root, &path, sandbox, redactor) {
            Ok(Some(text)) => {
                let events = events(&text).join(", ");
                result.push_str(&format!(
                    "  {} on=[{}]\n",
                    safe(redactor, &path, &name.to_string_lossy()),
                    events
                ));
            }
            Ok(None) => {}
            Err(error) => warning(&mut result, &path, error),
        }
    }
    if files.len() > 32 {
        result.push_str("  [workflow list limited]\n");
    }
    Ok(Some(result))
}

fn events(text: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut block = false;
    let mut child_indent = None;
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim_end();
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            continue;
        }
        let indent = line.len() - trimmed.len();
        let value = if !block {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            if !matches!(key.trim_end_matches(' ').trim_matches(['\'', '"']), "on") {
                continue;
            }
            if value.trim().is_empty() {
                block = true;
                continue;
            }
            value.trim()
        } else if indent == 0 && !trimmed.starts_with('-') {
            break;
        } else if *child_indent.get_or_insert(indent) != indent {
            continue;
        } else {
            trimmed.trim_start_matches('-').trim_start()
        };
        for entry in value.trim_matches(['[', ']', '{', '}']).split(',') {
            let event = entry
                .split(':')
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches(['\'', '"']);
            if !event.is_empty()
                && event.len() <= 40
                && event.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
                && !result.iter().any(|value| value == event)
            {
                result.push(event.to_owned());
            }
        }
        if !block {
            break;
        }
    }
    result
}
