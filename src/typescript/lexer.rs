#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Word,
    Literal,
    Punct,
}

#[derive(Clone, Copy)]
pub(super) struct Token {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) line: usize,
    pub(super) kind: Kind,
}

pub(super) struct Scanner<'a> {
    pub(super) source: &'a str,
    pub(super) pos: usize,
}

pub(super) struct LexState {
    expression: bool,
    previous: Option<(usize, usize)>,
    // Delimiter and whether closing it permits a regex/JSX expression.
    groups: Vec<(u8, bool)>,
}

impl Default for LexState {
    fn default() -> Self {
        Self {
            expression: true,
            previous: None,
            groups: Vec::new(),
        }
    }
}

fn ident_start(c: char) -> bool {
    c == '_' || c == '$' || c.is_alphabetic()
}

fn ident_continue(c: char) -> bool {
    ident_start(c) || c.is_numeric() || matches!(c, '\u{200c}' | '\u{200d}')
}

fn newline(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

fn quoted_end(source: &str, start: usize) -> usize {
    let quote = source.as_bytes()[start];
    let mut i = start + 1;
    while i < source.len() {
        match source.as_bytes()[i] {
            b'\\' => {
                i += 1;
                if i < source.len() {
                    i += source[i..].chars().next().unwrap().len_utf8();
                }
            }
            c if c == quote => return i + 1,
            _ => i += source[i..].chars().next().unwrap().len_utf8(),
        }
    }
    source.len()
}

fn regex_end(source: &str, start: usize) -> Option<usize> {
    let mut i = start + 1;
    let mut class = false;
    while i < source.len() {
        let c = source[i..].chars().next()?;
        if newline(c) {
            return None;
        }
        match c {
            '\\' => {
                i += 1;
                let escaped = source[i..].chars().next()?;
                if newline(escaped) {
                    return None;
                }
                i += escaped.len_utf8();
                continue;
            }
            '[' => class = true,
            ']' => class = false,
            '/' if !class => {
                i += 1;
                while let Some(c) = source[i..].chars().next().filter(|c| ident_continue(*c)) {
                    i += c.len_utf8();
                }
                return Some(i);
            }
            _ => {}
        }
        i += c.len_utf8();
    }
    None
}

impl<'a> Scanner<'a> {
    fn trivia(&mut self) {
        loop {
            let rest = &self.source[self.pos..];
            if let Some(c) = rest.chars().next().filter(|c| c.is_whitespace()) {
                self.pos += c.len_utf8();
            } else if rest.starts_with("//") || (self.pos == 0 && rest.starts_with("#!")) {
                self.pos += rest.find(newline).unwrap_or(rest.len());
            } else if let Some(comment) = rest.strip_prefix("/*") {
                self.pos += comment.find("*/").map_or(rest.len(), |n| n + 4);
            } else {
                break;
            }
        }
    }

    pub(super) fn next(&mut self, state: &mut LexState, depth: usize) -> Option<Token> {
        self.trivia();
        let start = self.pos;
        let rest = &self.source[start..];
        let c = rest.chars().next()?;
        let opaque_end = match (c, state.expression) {
            ('/', true) => regex_end(self.source, start),
            ('<', true) => jsx_end(self.source, start, depth),
            _ => None,
        };
        let kind;
        if ident_start(c) {
            kind = Kind::Word;
            self.pos += c.len_utf8();
            while let Some(c) = self.source[self.pos..]
                .chars()
                .next()
                .filter(|c| ident_continue(*c))
            {
                self.pos += c.len_utf8();
            }
        } else if c.is_ascii_digit() {
            kind = Kind::Literal;
            self.pos += 1;
            while let Some(c) = self.source[self.pos..]
                .chars()
                .next()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.'))
            {
                self.pos += c.len_utf8();
            }
        } else if matches!(c, '\'' | '"') {
            kind = Kind::Literal;
            self.pos = quoted_end(self.source, start);
        } else if c == '`' {
            kind = Kind::Literal;
            self.pos = self.template_end(depth);
        } else if let Some(end) = opaque_end {
            kind = Kind::Literal;
            self.pos = end;
        } else {
            kind = Kind::Punct;
            // Keep angle brackets separate, including >> in nested type arguments.
            let width = [
                "...", "===", "!==", "**=", "&&=", "||=", "??=", "=>", "?.", "==", "!=", "++",
                "--", "&&", "||", "??", "**", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=",
            ]
            .iter()
            .find(|op| rest.starts_with(**op))
            .map_or(c.len_utf8(), |op| op.len());
            self.pos += width;
        }
        let token = Token {
            start,
            end: self.pos,
            // Filled in one linear pass by Parser::new, not by rescanning prefixes.
            line: 0,
            kind,
        };
        state.accept(self.source, token);
        Some(token)
    }

    fn template_end(&mut self, depth: usize) -> usize {
        if depth >= 64 {
            return self.source.len();
        }
        self.pos += 1;
        while self.pos < self.source.len() {
            let rest = &self.source[self.pos..];
            if rest.starts_with('\\') {
                self.pos += 1;
                if let Some(c) = self.source[self.pos..].chars().next() {
                    self.pos += c.len_utf8();
                }
            } else if rest.starts_with('`') {
                return self.pos + 1;
            } else if rest.starts_with("${") {
                self.pos = braced_end(self.source, self.pos + 1, depth + 1);
            } else {
                self.pos += rest.chars().next().unwrap().len_utf8();
            }
        }
        self.pos
    }
}

impl LexState {
    fn accept(&mut self, source: &str, token: Token) {
        let text = &source[token.start..token.end];
        let prev = self.previous.map(|(s, e)| &source[s..e]).unwrap_or("");
        if token.kind == Kind::Literal {
            self.expression = false;
        } else if token.kind == Kind::Word {
            self.expression = matches!(
                text,
                "return"
                    | "throw"
                    | "case"
                    | "yield"
                    | "await"
                    | "typeof"
                    | "void"
                    | "delete"
                    | "new"
                    | "in"
                    | "of"
                    | "instanceof"
                    | "else"
                    | "do"
            );
        } else {
            match text {
                "(" => {
                    self.groups.push((
                        b'(',
                        matches!(prev, "if" | "for" | "while" | "with" | "switch" | "catch"),
                    ));
                    self.expression = true;
                }
                "[" => {
                    self.groups.push((b'[', false));
                    self.expression = true;
                }
                "{" => {
                    let block = !self.expression
                        || matches!(
                            prev,
                            "=>" | ")" | ";" | "{" | "else" | "try" | "finally" | "do"
                        );
                    self.groups.push((b'{', block));
                    self.expression = true;
                }
                ")" | "]" | "}" => {
                    let wanted = match text {
                        ")" => b'(',
                        "]" => b'[',
                        _ => b'{',
                    };
                    self.expression = self
                        .groups
                        .pop()
                        .filter(|(open, _)| *open == wanted)
                        .is_some_and(|(_, expression)| expression);
                }
                "." | "?." | "++" | "--" => self.expression = false,
                _ => self.expression = true,
            }
        }
        self.previous = Some((token.start, token.end));
    }
}

/// Start at `{`, skipping all nested code including nested templates and JSX.
fn braced_end(source: &str, start: usize, depth: usize) -> usize {
    if depth >= 64 {
        return source.len();
    }
    let mut scanner = Scanner {
        source,
        pos: start + 1,
    };
    let mut state = LexState::default();
    let mut braces = 1;
    while let Some(token) = scanner.next(&mut state, depth) {
        if token.kind == Kind::Punct {
            match &source[token.start..token.end] {
                "{" => braces += 1,
                "}" => {
                    braces -= 1;
                    if braces == 0 {
                        return token.end;
                    }
                }
                _ => {}
            }
        }
    }
    source.len()
}

fn jsx_name_end(source: &str, mut i: usize) -> usize {
    while let Some(c) = source[i..]
        .chars()
        .next()
        .filter(|c| ident_continue(*c) || matches!(c, '-' | '.' | ':'))
    {
        i += c.len_utf8();
    }
    i
}

/// Accept only a complete JSX element/fragment, not a generic parameter list.
fn jsx_end(source: &str, start: usize, depth: usize) -> Option<usize> {
    if depth >= 64 {
        return Some(source.len());
    }
    let mut i = start + 1;
    let name_start = i;
    let name_end = jsx_name_end(source, i);
    let fragment = source[i..].starts_with('>');
    if name_end == i && !fragment {
        return None;
    }
    let name = &source[name_start..name_end];
    i = name_end;
    if !fragment {
        loop {
            let rest = &source[i..];
            let c = rest.chars().next()?;
            if rest.starts_with("/>") {
                return Some(i + 2);
            }
            match c {
                '>' => break,
                '\'' | '"' => i = quoted_end(source, i),
                '{' => i = braced_end(source, i, depth + 1),
                // These cannot occur unquoted in a JSX opening tag. In
                // particular `<T,>` must remain a generic arrow's type list.
                '<' | ',' | ';' | '(' | ')' | '`' => return None,
                _ => i += c.len_utf8(),
            }
        }
    }
    i += 1; // >
    while i < source.len() {
        let rest = &source[i..];
        if rest.starts_with("</") {
            let end = jsx_name_end(source, i + 2);
            if &source[i + 2..end] != name {
                return None;
            }
            let mut close = end;
            while let Some(c) = source[close..].chars().next().filter(|c| c.is_whitespace()) {
                close += c.len_utf8();
            }
            return source[close..].starts_with('>').then_some(close + 1);
        } else if rest.starts_with('<') {
            i = jsx_end(source, i, depth + 1)?;
        } else if rest.starts_with('{') {
            i = braced_end(source, i, depth + 1);
        } else {
            i += rest.chars().next()?.len_utf8();
        }
    }
    None
}
