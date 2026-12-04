use std::io;
use std::sync::LazyLock;

use grep_regex::RegexMatcher;
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkMatch};
use ignore::overrides::OverrideBuilder;
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::{ToTokens, quote};
use regex::Regex;
use tokio_util::sync::CancellationToken;

use super::args::{BatchReadArgs, CodeOutlineArgs, CodeSearchArgs, WorkspaceSnapshotArgs};
use super::helpers::{clip_chars, poisoned, problem, read_text, walk};
use super::{AgentTools, GitDiffArgs, MAX_FILE_BYTES, TRUNCATED, ToolResult};
use crate::guard::truncate_utf8;

impl AgentTools {
    pub async fn workspace_snapshot(&self, args: WorkspaceSnapshotArgs) -> String {
        self.bounded_read(
            self.workspace_snapshot_inner(args, &CancellationToken::new())
                .await,
        )
    }

    pub(super) async fn workspace_snapshot_inner(
        &self,
        args: WorkspaceSnapshotArgs,
        cancel: &CancellationToken,
    ) -> ToolResult<String> {
        let _operation = self.mutation.lock().await;
        let path = self.resolve_path(args.subpath.as_deref().unwrap_or("."))?;
        let depth = usize::from(args.depth.unwrap_or(3));
        let max_entries = args.max_entries.unwrap_or(500);
        let mut builder = walk(&path, &self.sandbox);
        builder.max_depth(Some(depth));
        let mut tree = format!("[WORKSPACE TREE] {}\n", self.relative(&path));
        let mut count = 0;
        let mut folded = false;
        for entry in builder.build() {
            if cancel.is_cancelled() {
                return Err(problem("execution was cancelled"));
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    tree.push_str(&format!("[walk warning] {error}\n"));
                    continue;
                }
            };
            if entry.depth() == 0 {
                if path.is_file() {
                    tree.push_str(&format!("{}\n", entry.file_name().to_string_lossy()));
                }
                continue;
            }
            if count >= max_entries || tree.len() >= 19 * 1024 {
                folded = true;
                break;
            }
            let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
            tree.push_str(&format!(
                "{}{}{}{}\n",
                "  ".repeat(entry.depth().saturating_sub(1)),
                entry.file_name().to_string_lossy(),
                if is_dir { "/" } else { "" },
                if is_dir && entry.depth() == depth {
                    " … [depth folded]"
                } else {
                    ""
                },
            ));
            count += 1;
        }
        if depth == 0 && path.is_dir() {
            folded = true;
        }
        if folded {
            tree.push_str("[entries folded; narrow subpath or increase depth/max_entries]\n");
        }
        let tree = truncate_utf8(&tree, 20 * 1024, "\n[tree folded; narrow subpath]");
        let git_target = if self.sandbox.is_unrestricted() {
            if path.is_dir() {
                path.as_path()
            } else {
                path.parent().unwrap_or(self.sandbox.root())
            }
        } else {
            self.sandbox.root()
        };
        let mut git = String::new();
        // A workspace can be a subdirectory of a repository. The pathspec
        // below always limits status/diff to this workspace, not its siblings.
        if git_target
            .ancestors()
            .any(|path| path.join(".git").exists())
        {
            for (label, args) in [
                ("git status --short", vec!["status", "--short", "--", "."]),
                ("git diff --stat", vec!["diff", "--stat", "--", "."]),
            ] {
                let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
                git.push_str(&format!("\n[{label}]\n"));
                let output = match self.executor.validate_readonly("git_readonly", &args) {
                    Ok(()) => {
                        if git_target == self.sandbox.root() {
                            match self
                                .executor
                                .execute("git_readonly", &args, Some(2000), cancel.clone())
                                .await
                            {
                                Ok(result) if result.passed() => result.output,
                                Ok(result) => format!("[git unavailable] {}", result.render()),
                                Err(error) => format!("[git unavailable] {error}"),
                            }
                        } else {
                            let mut cmd = tokio::process::Command::new("git");
                            cmd.current_dir(crate::sandbox::strip_verbatim_prefix(git_target))
                                .args(&args)
                                .env("GIT_PAGER", "")
                                .env("GIT_TERMINAL_PROMPT", "0")
                                .env("GIT_OPTIONAL_LOCKS", "0");
                            match crate::process::run_with_capture(
                                cmd,
                                2000,
                                4800,
                                crate::process::CaptureMode::Prefix,
                                cancel.clone(),
                            )
                            .await
                            {
                                Ok(r) if r.exit_code == Some(0) && !r.timed_out && !r.cancelled => {
                                    format!("{}{}", r.stdout, r.stderr)
                                }
                                Ok(r) => format!(
                                    "[git unavailable] exit={:?}: {}",
                                    r.exit_code, r.stderr
                                ),
                                Err(error) => format!("[git unavailable] {error}"),
                            }
                        }
                    }
                    Err(error) => format!("[git unavailable] {error}"),
                };
                git.push_str(&truncate_utf8(&output, 4800, "\n[git output truncated]"));
                git.push('\n');
            }
        }
        let summary = self.ledger.lock().map_err(poisoned)?.render_summary();
        // Explicitly reserve the tail for the ledger, even on a huge tree/diff.
        Ok(format!("{tree}{git}\n{summary}"))
    }

    pub fn code_outline(&self, args: CodeOutlineArgs) -> String {
        self.bounded_read(self.code_outline_inner(args, &CancellationToken::new()))
    }

    pub(super) fn code_outline_inner(
        &self,
        args: CodeOutlineArgs,
        cancel: &CancellationToken,
    ) -> ToolResult<String> {
        let path = self.resolve_path(args.subpath.as_deref().unwrap_or("."))?;
        let max_files = args.max_files.unwrap_or(40);
        let mut output = String::new();
        let mut count = 0;
        for entry in walk(&path, &self.sandbox).build() {
            if cancel.is_cancelled() {
                return Err(problem("execution was cancelled"));
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    output.push_str(&format!("[walk warning] {error}\n"));
                    continue;
                }
            };
            if !entry.file_type().is_some_and(|kind| kind.is_file())
                || entry
                    .path()
                    .extension()
                    .is_none_or(|ext| !matches!(ext.to_str(), Some("rs" | "ts" | "tsx")))
                || entry.path().to_string_lossy().ends_with(".d.ts")
                || entry
                    .path()
                    .strip_prefix(self.sandbox.root())
                    .unwrap_or(entry.path())
                    .components()
                    .any(|part| {
                        part.as_os_str()
                            .to_string_lossy()
                            .eq_ignore_ascii_case("dist")
                    })
            {
                continue;
            }
            if count >= max_files || output.len() >= self.response_bytes {
                output.push_str("[files folded; narrow subpath or increase max_files]\n");
                break;
            }
            let safe_path = self.sandbox.resolve_existing(entry.path())?;
            let relative = self.relative(&safe_path);
            let source = match read_text(&safe_path) {
                Ok(text) => text,
                Err(error) => {
                    output.push_str(&format!("{relative}: [read warning] {error}\n"));
                    continue;
                }
            };
            let mut signatures = Vec::new();
            if safe_path.extension().is_some_and(|ext| ext == "rs") {
                match syn::parse_file(&source) {
                    Ok(ast) => outline_items(&ast.items, &mut signatures),
                    Err(error) => {
                        signatures.push(format!(
                            "[syntax-fallback] {}",
                            clip_chars(&error.to_string(), 120)
                        ));
                        outline_fallback(&source, &mut signatures);
                    }
                }
            } else {
                signatures = crate::typescript::outline(&source);
            }
            output.push_str(&format!("{relative}: {}\n", signatures.join(" | ")));
            count += 1;
        }
        if count == 0 && output.is_empty() {
            output.push_str("(no Rust/TypeScript/TSX files)\n");
        }
        Ok(output)
    }

    pub fn code_search(&self, args: CodeSearchArgs) -> String {
        self.bounded_read(self.code_search_inner(args, &CancellationToken::new()))
    }

    pub(super) fn code_search_inner(
        &self,
        args: CodeSearchArgs,
        cancel: &CancellationToken,
    ) -> ToolResult<String> {
        let path = self.resolve_path(args.subpath.as_deref().unwrap_or("."))?;
        let matcher = RegexMatcher::new(&args.pattern)?;
        let context = usize::from(args.context.unwrap_or(2));
        let max_hits = args.max_hits.unwrap_or(60);
        let filter = if let Some(glob) = &args.glob {
            if glob.starts_with('!') || glob.is_empty() {
                return Err(problem("glob must be a nonempty positive glob"));
            }
            let override_root =
                if self.sandbox.is_unrestricted() && !path.starts_with(self.sandbox.root()) {
                    if path.is_file() {
                        path.parent().unwrap_or(path.as_path())
                    } else {
                        path.as_path()
                    }
                } else {
                    self.sandbox.root()
                };
            let mut builder = OverrideBuilder::new(override_root);
            builder.add(glob)?;
            Some(builder.build()?)
        } else {
            None
        };
        let mut output = String::new();
        let mut hits = 0;
        let mut limited = max_hits == 0;
        for entry in walk(&path, &self.sandbox).build() {
            if cancel.is_cancelled() {
                return Err(problem("execution was cancelled"));
            }
            if hits >= max_hits || output.len() >= self.response_bytes {
                limited = true;
                break;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    output.push_str(&format!("[walk warning] {error}\n"));
                    continue;
                }
            };
            if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                continue;
            }
            if filter
                .as_ref()
                .is_some_and(|filter| !filter.matched(entry.path(), false).is_whitelist())
            {
                continue;
            }
            let safe_path = self.sandbox.resolve_existing(entry.path())?;
            let mut sink = SearchSink::new(max_hits - hits, context, self.response_bytes);
            let result = SearcherBuilder::new()
                .line_number(true)
                .before_context(context)
                .after_context(context)
                .binary_detection(BinaryDetection::quit(b'\0'))
                .heap_limit(Some(MAX_FILE_BYTES as usize))
                .build()
                .search_path(&matcher, &safe_path, &mut sink);
            if let Err(error) = result {
                output.push_str(&format!(
                    "{}: [search warning] {error}\n",
                    self.relative(&safe_path)
                ));
                continue;
            }
            if sink.binary {
                continue;
            }
            let relative = self.relative(&safe_path);
            for (line, text) in sink.rows {
                output.push_str(&format!("{relative}:{line}: {text}\n"));
                if output.len() >= self.response_bytes {
                    limited = true;
                    break;
                }
            }
            hits += sink.hits;
            limited |= sink.limited;
        }
        if limited {
            output.push_str("[hits/output limited; narrow pattern or subpath]\n");
        }
        if hits == 0 && output.is_empty() {
            output.push_str("(no matches)\n");
        }
        Ok(output)
    }

    pub fn batch_read(&self, args: BatchReadArgs) -> String {
        self.bounded_read(self.batch_read_inner(args, &CancellationToken::new()))
    }

    pub(super) fn batch_read_inner(
        &self,
        args: BatchReadArgs,
        cancel: &CancellationToken,
    ) -> ToolResult<String> {
        if args.items.len() > 8 {
            return Err(problem("batch_read accepts at most 8 fragments"));
        }
        let mut fragments = Vec::new();
        for item in args.items {
            if cancel.is_cancelled() {
                return Err(problem("execution was cancelled"));
            }
            let path = self.resolve_path(&item.path)?;
            let text = read_text(&path)?;
            let total = text.lines().count();
            let start = item.start_line.unwrap_or(1);
            if start == 0 || item.end_line.is_some_and(|end| end < start) {
                return Err(problem(
                    "line ranges must be 1-based with end_line >= start_line",
                ));
            }
            let end = item.end_line.unwrap_or(total).min(total);
            fragments.push(crate::read_output::Fragment {
                path: self.relative(&path),
                text,
                start,
                end,
            });
        }
        Ok(crate::read_output::render(
            &fragments,
            self.response_bytes,
            cancel,
        )?)
    }

    pub async fn git_diff(&self, args: GitDiffArgs, cancel: CancellationToken) -> String {
        // git_diff applies its own per-call limit and structured footer; do not
        // re-truncate it through the generic read-only output wrapper.
        let _operation = self.mutation.lock().await;
        let max_bytes = args.max_bytes.unwrap_or(self.response_bytes);
        crate::git_diff::diff(&self.sandbox, args, self.response_bytes, cancel)
            .await
            .unwrap_or_else(|error| {
                truncate_utf8(&format!("[ERROR] {error}"), max_bytes.max(256), TRUNCATED)
            })
    }
}

fn signature(line: usize, tokens: TokenStream, output: &mut Vec<String>) {
    output.push(format!("L{line} {}", clip_chars(&tokens.to_string(), 500)));
}

fn without_empty_body(tokens: TokenStream) -> TokenStream {
    let mut tokens = tokens.into_iter().collect::<Vec<_>>();
    if matches!(tokens.last(), Some(TokenTree::Group(group)) if group.delimiter() == Delimiter::Brace && group.stream().is_empty())
    {
        tokens.pop();
    }
    tokens.into_iter().collect()
}

fn outline_items(items: &[syn::Item], output: &mut Vec<String>) {
    for item in items {
        match item {
            syn::Item::Mod(item) => {
                let (vis, ident) = (&item.vis, &item.ident);
                signature(
                    item.mod_token.span.start().line,
                    quote!(#vis mod #ident),
                    output,
                );
                if let Some((_, items)) = &item.content {
                    outline_items(items, output);
                }
            }
            syn::Item::Struct(item) => {
                let (vis, ident, generics, clause) = (
                    &item.vis,
                    &item.ident,
                    &item.generics,
                    &item.generics.where_clause,
                );
                signature(
                    item.struct_token.span.start().line,
                    quote!(#vis struct #ident #generics #clause),
                    output,
                );
            }
            syn::Item::Enum(item) => {
                let (vis, ident, generics, clause) = (
                    &item.vis,
                    &item.ident,
                    &item.generics,
                    &item.generics.where_clause,
                );
                signature(
                    item.enum_token.span.start().line,
                    quote!(#vis enum #ident #generics #clause),
                    output,
                );
            }
            syn::Item::Trait(item) => {
                let mut header = item.clone();
                header.attrs.clear();
                header.items.clear();
                signature(
                    item.trait_token.span.start().line,
                    without_empty_body(header.to_token_stream()),
                    output,
                );
                for member in &item.items {
                    if let syn::TraitItem::Fn(member) = member {
                        signature(
                            member.sig.fn_token.span.start().line,
                            member.sig.to_token_stream(),
                            output,
                        );
                    }
                }
            }
            syn::Item::Impl(item) => {
                let mut header = item.clone();
                header.attrs.clear();
                header.items.clear();
                signature(
                    item.impl_token.span.start().line,
                    without_empty_body(header.to_token_stream()),
                    output,
                );
                for member in &item.items {
                    if let syn::ImplItem::Fn(member) = member {
                        let (vis, sig) = (&member.vis, &member.sig);
                        signature(sig.fn_token.span.start().line, quote!(#vis #sig), output);
                    }
                }
            }
            syn::Item::Fn(item) => {
                let (vis, sig) = (&item.vis, &item.sig);
                signature(sig.fn_token.span.start().line, quote!(#vis #sig), output);
            }
            _ => {}
        }
    }
}

fn outline_fallback(source: &str, output: &mut Vec<String>) {
    static DECLARATION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r#"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:(?:async|unsafe|safe|const|default|auto)\s+|extern(?:\s+\"[^\"]*\")?\s+)*(?:mod|struct|enum|trait|impl|fn)\b"#
    ).expect("static outline expression")
    });
    for (index, line) in source.lines().enumerate() {
        if DECLARATION.is_match(line) {
            let header = line.split(['{', ';']).next().unwrap_or(line).trim();
            output.push(format!("L{} {}", index + 1, clip_chars(header, 500)));
        }
    }
}

struct SearchSink {
    rows: Vec<(u64, String)>,
    hits: usize,
    max_hits: usize,
    context: usize,
    last_hit: u64,
    binary: bool,
    limited: bool,
    bytes: usize,
    max_bytes: usize,
}

impl SearchSink {
    fn new(max_hits: usize, context: usize, max_bytes: usize) -> Self {
        Self {
            rows: Vec::new(),
            hits: 0,
            max_hits,
            context,
            last_hit: 0,
            binary: false,
            limited: false,
            bytes: 0,
            max_bytes,
        }
    }

    fn push(&mut self, line: u64, bytes: &[u8]) -> bool {
        if self.rows.last().is_some_and(|(last, _)| *last == line) {
            return true;
        }
        if self.bytes >= self.max_bytes {
            self.limited = true;
            return false;
        }
        let text = clip_chars(
            String::from_utf8_lossy(bytes).trim_end_matches(['\n', '\r']),
            200,
        );
        self.bytes += text.len() + 32;
        self.rows.push((line, text));
        true
    }
}

impl Sink for SearchSink {
    type Error = io::Error;

    fn matched(&mut self, _: &Searcher, found: &SinkMatch<'_>) -> io::Result<bool> {
        let line = found.line_number().unwrap_or(1);
        if self.hits >= self.max_hits {
            self.limited = true;
            if line > self.last_hit.saturating_add(self.context as u64) {
                return Ok(false);
            }
        } else {
            self.hits += 1;
            self.last_hit = line;
        }
        Ok(self.push(line, found.bytes()))
    }

    fn context(&mut self, _: &Searcher, context: &SinkContext<'_>) -> io::Result<bool> {
        let line = context.line_number().unwrap_or(1);
        if self.hits >= self.max_hits && line > self.last_hit.saturating_add(self.context as u64) {
            self.limited = true;
            return Ok(false);
        }
        Ok(self.push(line, context.bytes()))
    }

    fn binary_data(&mut self, _: &Searcher, _: u64) -> io::Result<bool> {
        self.binary = true;
        Ok(false)
    }
}
