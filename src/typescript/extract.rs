use crate::symbols::Symbol;

use super::lexer::Kind;
use super::parser::{Callable, Parser, TypeEnd};

impl<'a> Parser<'a> {
    /// Skip an entire statement, not merely braces: unbraced control bodies
    /// must not turn their function/const declarations into file-level entries.
    pub(super) fn statement_end(&self, start: usize, limit: usize) -> usize {
        self.statement_end_inner(start, limit, 0)
    }

    fn statement_end_inner(&self, start: usize, limit: usize, depth: usize) -> usize {
        if start >= limit || depth >= 64 {
            return limit;
        }
        let keyword = self.text(start);
        if keyword == "{" {
            return self.after_group(start, limit);
        }
        let function = start + usize::from(keyword == "async");
        if self.text(function) == "function"
            && let Some((_, end)) = self.function_header(function, limit)
        {
            return end;
        }
        if matches!(keyword, "if" | "for" | "while" | "with" | "switch") {
            let mut condition = start + 1;
            if self.text(condition) == "await" {
                condition += 1;
            }
            if self.text(condition) == "(" {
                let body = self.after_group(condition, limit);
                let mut end = self.statement_end_inner(body, limit, depth + 1);
                if keyword == "if" && self.text(end) == "else" {
                    end = self.statement_end_inner(end + 1, limit, depth + 1);
                }
                return end;
            }
        }
        if keyword == "do" {
            let end = self.statement_end_inner(start + 1, limit, depth + 1);
            if self.text(end) == "while" && self.text(end + 1) == "(" {
                let after = self.after_group(end + 1, limit);
                return after + usize::from(self.text(after) == ";");
            }
            return end;
        }
        if keyword == "try" {
            let mut end = self.statement_end_inner(start + 1, limit, depth + 1);
            if self.text(end) == "catch" {
                end += 1;
                if self.text(end) == "(" {
                    end = self.after_group(end, limit);
                }
                end = self.statement_end_inner(end, limit, depth + 1);
            }
            if self.text(end) == "finally" {
                end = self.statement_end_inner(end + 1, limit, depth + 1);
            }
            return end;
        }
        if self.word(start) && self.text(start + 1) == ":" {
            return self.statement_end_inner(start + 2, limit, depth + 1);
        }
        let mut i = start;
        while i < limit {
            if i > start && self.new_statement(i) {
                return i;
            }
            match self.text(i) {
                ";" => return i + 1,
                "(" | "[" | "{" => {
                    i = self.after_group(i, limit);
                    if i < limit && self.text(i - 1) == "}" && self.declaration_start(i) {
                        return i;
                    }
                }
                "<" => i = self.angle_end(i, limit).unwrap_or(i + 1),
                _ => i += 1,
            }
        }
        limit
    }

    pub(super) fn assignment(&self, mut i: usize, limit: usize) -> Option<usize> {
        while i < limit {
            match self.text(i) {
                "=" => return Some(i),
                "(" | "[" | "{" => i = self.after_group(i, limit),
                "<" => i = self.angle_end(i, limit).unwrap_or(i + 1),
                _ => i += 1,
            }
        }
        None
    }

    fn comma_end(&self, mut i: usize, limit: usize) -> usize {
        while i < limit {
            match self.text(i) {
                "," | ";" => return i,
                "(" | "[" | "{" => i = self.after_group(i, limit),
                "<" => i = self.angle_end(i, limit).unwrap_or(i + 1),
                _ => i += 1,
            }
        }
        limit
    }

    pub(super) fn const_bindings(
        &self,
        prefix: usize,
        declaration: usize,
        limit: usize,
        out: &mut Vec<Symbol>,
    ) {
        let mut binding = declaration + 1;
        while binding < limit {
            let end = self.comma_end(binding, limit);
            if self.word(binding)
                && let Some(eq) = self.assignment(binding + 1, end)
                && let Some(callable) = self.callable(eq + 1, end, 0)
            {
                let suffix = Self::callable_suffix(&callable);
                let mut symbol = if binding == declaration + 1 {
                    self.symbol(
                        (declaration, prefix, callable.end, end),
                        self.text(binding).into(),
                        true,
                    )
                } else {
                    let mut symbol = self.symbol(
                        (binding, binding, callable.end, end),
                        self.text(binding).into(),
                        true,
                    );
                    let prefix_text = self.render(prefix, declaration + 1);
                    symbol.display = format!("{prefix_text} {}", symbol.display);
                    symbol
                };
                symbol.display.push_str(&suffix);
                out.push(symbol);
            }
            if self.text(end) != "," {
                break;
            }
            binding = end + 1;
        }
    }

    fn callable_suffix(callable: &Callable) -> String {
        let mut suffix = if callable.elided {
            " …".to_owned()
        } else {
            String::new()
        };
        for _ in 0..callable.closings {
            suffix.push(')');
        }
        suffix
    }

    fn callable(&self, start: usize, limit: usize, depth: usize) -> Option<Callable> {
        if start >= limit || depth >= 64 {
            return None;
        }
        // Parentheses enclosing the initializer (optionally followed by a
        // type assertion) are transparent, but an invoked IIFE is not.
        if self.text(start) == "("
            && self.mates[start] < limit
            && (self.mates[start] + 1 == limit
                || matches!(self.text(self.mates[start] + 1), "as" | "satisfies"))
        {
            let mut inner = self.callable(start + 1, self.mates[start], depth + 1)?;
            inner.closings += 1;
            inner.elided = true;
            return Some(inner);
        }
        let mut i = start;
        if self.text(i) == "async" {
            i += 1;
        }
        if self.text(i) == "function" {
            let (end, _) = self.function_header(i, limit)?;
            return Some(Callable {
                end,
                closings: 0,
                elided: false,
            });
        }
        let mut arrow = i;
        if self.text(arrow) == "<" {
            arrow = self.angle_end(arrow, limit)?;
        }
        if self.text(arrow) == "(" {
            arrow = self.after_group(arrow, limit);
        } else if self.word(arrow) {
            arrow += 1;
        }
        if self.text(arrow) == ":" {
            arrow = self.type_end(arrow + 1, limit, TypeEnd::Arrow, false);
        }
        if self.text(arrow) == "=>" {
            return Some(Callable {
                end: arrow + 1,
                closings: 0,
                elided: false,
            });
        }
        // React.memo / React.forwardRef and their unqualified imports. Do not
        // classify arbitrary calls (or callbacks passed to them) as components.
        i = start;
        if !self.word(i) {
            return None;
        }
        let mut name = self.text(i);
        i += 1;
        while self.text(i) == "." && self.word(i + 1) {
            name = self.text(i + 1);
            i += 2;
        }
        if !matches!(name, "memo" | "forwardRef") {
            return None;
        }
        if self.text(i) == "<" {
            i = self.angle_end(i, limit)?;
        }
        if self.text(i) != "(" || self.mates[i] >= limit {
            return None;
        }
        let arg_end = self.comma_end(i + 1, self.mates[i]);
        if let Some(mut inner) = self.callable(i + 1, arg_end, depth + 1) {
            inner.closings += 1;
            inner.elided = true;
            Some(inner)
        } else if arg_end > i + 1 {
            // memo(ExistingComponent): retain its first argument, not a custom
            // comparator callback (which can contain arbitrary declarations).
            Some(Callable {
                end: arg_end,
                closings: 1,
                elided: false,
            })
        } else {
            None
        }
    }

    fn member_name(&self, mut i: usize, limit: usize) -> Option<(usize, usize)> {
        i = self.decorators_end(i, limit);
        // A modifier can itself be a method name: static(), get(), async(), …
        while matches!(
            self.text(i),
            "public"
                | "private"
                | "protected"
                | "static"
                | "abstract"
                | "declare"
                | "override"
                | "readonly"
                | "accessor"
                | "async"
                | "get"
                | "set"
        ) && !matches!(self.text(i + 1), "(" | "<" | "?" | "=" | ":" | ";")
        {
            i += 1;
        }
        if self.text(i) == "*" {
            i += 1;
        }
        let name = i;
        if self.text(i) == "#" {
            i += 1;
        }
        if self.word(i) || self.tokens.get(i).is_some_and(|t| t.kind == Kind::Literal) {
            i += 1;
        } else if self.text(i) == "[" {
            i = self.after_group(i, limit);
        } else {
            return None;
        }
        if matches!(self.text(i), "?" | "!") {
            i += 1;
        }
        Some((name, i))
    }

    pub(super) fn member_start(&self, start: usize, limit: usize) -> bool {
        if self.text(start) == "@" {
            return true;
        }
        self.member_name(start, limit).is_some_and(|(_, end)| {
            matches!(self.text(end), "(" | "<" | ":" | "=" | ";")
                || end == limit
                || self.later_line(end)
        })
    }

    fn member_end(&self, start: usize, limit: usize) -> usize {
        let mut i = start;
        while i < limit {
            if i > start && self.later_line(i) && self.can_end(i - 1) && self.member_start(i, limit)
            {
                return i;
            }
            match self.text(i) {
                ";" => return i + 1,
                "(" | "[" | "{" => i = self.after_group(i, limit),
                "<" => i = self.angle_end(i, limit).unwrap_or(i + 1),
                _ => i += 1,
            }
        }
        limit
    }

    pub(super) fn class_members(
        &self,
        mut i: usize,
        limit: usize,
        (owner, exported): (&str, bool),
        out: &mut Vec<Symbol>,
    ) {
        while i < limit {
            if self.text(i) == ";" {
                i += 1;
                continue;
            }
            let prefix = self.decorators_end(i, limit);
            if self.text(prefix) == "static" && self.text(prefix + 1) == "{" {
                i = self.after_group(prefix + 1, limit);
                continue;
            }
            let Some((name, mut after)) = self.member_name(prefix, limit) else {
                i = self.member_end(i, limit).max(i + 1);
                continue;
            };
            let key = format!("{owner}.{}", self.render(name, after));
            let exposed = exported
                && self.text(name) != "#"
                && !(prefix..name).any(|at| matches!(self.text(at), "private" | "protected"));
            if self.text(after) == "<" {
                after = self.angle_end(after, limit).unwrap_or(after);
            }
            if self.text(after) == "(" {
                let params = self.after_group(after, limit);
                let end = if self.text(params) == ":" {
                    self.type_end(params + 1, limit, TypeEnd::Body, true)
                } else {
                    params
                };
                i = if self.text(end) == "{" {
                    self.after_group(end, limit)
                } else if self.text(end) == ";" {
                    end + 1
                } else {
                    end
                };
                let mut symbol = self.symbol((name, prefix, end, i), key, exposed);
                symbol.overload = Some(self.token_hash(after, params));
                out.push(symbol);
            } else {
                let end = self.member_end(after, limit);
                let expr_end = if self.text(end.saturating_sub(1)) == ";" {
                    end - 1
                } else {
                    end
                };
                if let Some(eq) = self.assignment(after, expr_end)
                    && let Some(callable) = self.callable(eq + 1, expr_end, 0)
                {
                    let mut symbol = self.symbol((name, prefix, callable.end, end), key, exposed);
                    symbol.display.push_str(&Self::callable_suffix(&callable));
                    out.push(symbol);
                }
                i = end.max(i + 1);
            }
        }
    }

    fn render(&self, start: usize, end: usize) -> String {
        let mut result = String::new();
        let mut prev = "";
        for i in start..end.min(self.tokens.len()) {
            let text = self.text(i);
            let attached =
                i > start && (self.word(i - 1) || matches!(prev, ")" | "]" | ">" | "?."));
            let tight_left = matches!(
                text,
                "," | ";" | ")" | "]" | ">" | "." | "?." | ":" | "?" | "!"
            ) || (matches!(text, "(" | "[" | "<") && attached && prev != "async")
                || (text == "*" && prev == "function");
            let tight_right = matches!(prev, "(" | "[" | "<" | "." | "?." | "#")
                || (prev == "*" && i >= 2 && self.text(i - 2) != "function");
            if !result.is_empty() && !tight_left && !tight_right {
                result.push(' ');
            }
            // An entry must stay on one line, even with multiline defaults.
            for (n, part) in text.split_whitespace().enumerate() {
                if n > 0 {
                    result.push(' ');
                }
                result.push_str(part);
            }
            prev = text;
            if result.chars().count() > 500 {
                break;
            }
        }
        result
    }

    pub(super) fn token_hash(&self, start: usize, end: usize) -> [u8; 32] {
        use sha2::{Digest, Sha256};

        let mut digest = Sha256::new();
        for i in start..end.min(self.tokens.len()) {
            let token = self.text(i);
            digest.update((token.len() as u64).to_le_bytes());
            digest.update(token.as_bytes());
        }
        digest.finalize().into()
    }

    pub(super) fn symbol(
        &self,
        (line_at, start, signature_end, end): (usize, usize, usize, usize),
        name: String,
        public: bool,
    ) -> Symbol {
        let first = self.tokens[line_at].line;
        let last = self.tokens[end.saturating_sub(1).min(self.tokens.len() - 1)];
        let mut last_line = last.line;
        for (offset, ch) in self.source[last.start..last.end].char_indices() {
            if ch == '\n'
                || matches!(ch, '\u{2028}' | '\u{2029}')
                || (ch == '\r'
                    && self.source.as_bytes().get(last.start + offset + 1) != Some(&b'\n'))
            {
                last_line += 1;
            }
        }
        Symbol {
            name,
            public,
            display: self.render(start, signature_end),
            lines: (first, last_line.max(first)),
            overload: None,
            signature_hash: self.token_hash(start, signature_end),
            full_hash: self.token_hash(start, end),
        }
    }
}
