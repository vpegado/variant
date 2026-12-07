//! Syntax highlighting for the code samples in the docs, done on the server so
//! the pages need no JavaScript.
//!
//! A small tokenizer per language marks up the tokens with the classes the
//! stylesheet colours: `k` keyword, `t` type, `f` function or command, `s`
//! string, `n` number or literal, `p` property or key, `a` attribute, macro
//! or flag, and `c` comment. It covers the samples on this site, not every
//! corner of each language; anything it does not recognise stays plain text.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lang {
    Rust,
    TypeScript,
    Shell,
    Toml,
    Json,
    Plain,
}

impl Lang {
    /// Picks the language from a code block's caption: a language name or a
    /// file name.
    pub fn from_label(label: &str) -> Lang {
        let label = label.to_ascii_lowercase();
        let first = label.split_whitespace().next().unwrap_or("");
        match first {
            "rust" => Lang::Rust,
            "typescript" | "tsx" => Lang::TypeScript,
            "shell" => Lang::Shell,
            "request" | "response" | "json" => Lang::Json,
            _ if first.ends_with(".rs") => Lang::Rust,
            _ if first.ends_with(".ts") || first.ends_with(".tsx") => Lang::TypeScript,
            _ if first.ends_with(".toml") => Lang::Toml,
            _ if first.ends_with(".json") => Lang::Json,
            _ if first.ends_with(".sh") => Lang::Shell,
            _ => Lang::Plain,
        }
    }
}

const RUST_KEYWORDS: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern",
    "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref",
    "return", "self", "Self", "static", "struct", "super", "trait", "type", "unsafe", "use",
    "where", "while",
];
const RUST_LITERALS: &[&str] = &["true", "false"];
const RUST_TYPES: &[&str] = &[
    "bool", "char", "str", "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64",
    "i128", "isize", "f32", "f64",
];

const TS_KEYWORDS: &[&str] = &[
    "as",
    "async",
    "await",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "default",
    "delete",
    "do",
    "else",
    "export",
    "extends",
    "finally",
    "for",
    "from",
    "function",
    "if",
    "implements",
    "import",
    "in",
    "instanceof",
    "interface",
    "keyof",
    "let",
    "new",
    "of",
    "readonly",
    "return",
    "satisfies",
    "static",
    "switch",
    "this",
    "throw",
    "try",
    "type",
    "typeof",
    "var",
    "void",
    "while",
    "yield",
];
const TS_LITERALS: &[&str] = &["true", "false", "null", "undefined"];
const TS_TYPES: &[&str] = &[
    "any", "bigint", "boolean", "never", "number", "object", "string", "symbol", "unknown",
];

/// Returns `text` as HTML with its tokens wrapped in `<span class="…">`.
pub fn highlight(lang: Lang, text: &str) -> String {
    let mut out = Out(String::with_capacity(text.len() * 2));
    match lang {
        Lang::Rust | Lang::TypeScript => code(lang, text, &mut out),
        Lang::Shell => shell(text, &mut out),
        Lang::Toml => toml(text, &mut out),
        Lang::Json => json(text, &mut out),
        Lang::Plain => out.plain(text),
    }
    out.0
}

struct Out(String);

impl Out {
    fn plain(&mut self, s: &str) {
        for ch in s.chars() {
            match ch {
                '&' => self.0.push_str("&amp;"),
                '<' => self.0.push_str("&lt;"),
                '>' => self.0.push_str("&gt;"),
                '"' => self.0.push_str("&quot;"),
                c => self.0.push(c),
            }
        }
    }

    fn span(&mut self, class: &str, s: &str) {
        self.0.push_str("<span class=\"");
        self.0.push_str(class);
        self.0.push_str("\">");
        self.plain(s);
        self.0.push_str("</span>");
    }
}

fn is_ident_start(c: char) -> bool {
    c.is_alphabetic() || c == '_' || c == '$'
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// The byte length of the identifier at the start of `s`.
fn ident_len(s: &str) -> usize {
    s.char_indices()
        .find(|&(_, c)| !is_ident(c))
        .map_or(s.len(), |(i, _)| i)
}

/// The byte length of the number at the start of `s`: digits, `_`, `.`
/// between digits, and a type suffix.
fn number_len(s: &str) -> usize {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let digit_after = b.get(i + 1).is_some_and(u8::is_ascii_digit);
        if c.is_ascii_alphanumeric() || c == b'_' || (c == b'.' && digit_after) {
            i += 1;
        } else {
            break;
        }
    }
    i
}

/// The byte length of the quoted string at the start of `s`, honouring
/// backslash escapes. An unterminated string runs to the end of the line.
fn quoted_len(s: &str, quote: char) -> usize {
    let mut chars = s.char_indices().skip(1);
    while let Some((i, c)) = chars.next() {
        if c == '\\' {
            chars.next();
        } else if c == quote {
            return i + c.len_utf8();
        } else if c == '\n' && quote != '`' {
            return i;
        }
    }
    s.len()
}

/// The next character after any spaces in `s`.
fn next_non_space(s: &str) -> Option<char> {
    s.chars().find(|c| *c != ' ' && *c != '\t')
}

/// Rust and TypeScript share one tokenizer: C-style comments, quoted strings,
/// numbers, and identifiers classified by keyword list, case and what follows.
fn code(lang: Lang, text: &str, out: &mut Out) {
    let rust = lang == Lang::Rust;
    let (keywords, literals, types) = if rust {
        (RUST_KEYWORDS, RUST_LITERALS, RUST_TYPES)
    } else {
        (TS_KEYWORDS, TS_LITERALS, TS_TYPES)
    };
    let mut rest = text;
    // The previous token, to tell a property access (`.track`) from a type.
    let mut after_dot = false;
    while let Some(c) = rest.chars().next() {
        let len = if rest.starts_with("//") {
            let len = rest.find('\n').unwrap_or(rest.len());
            out.span("c", &rest[..len]);
            len
        } else if rest.starts_with("/*") {
            let len = rest.find("*/").map_or(rest.len(), |i| i + 2);
            out.span("c", &rest[..len]);
            len
        } else if rust && rest.starts_with("#[") || rust && rest.starts_with("#![") {
            let len = rest.find(']').map_or(rest.len(), |i| i + 1);
            out.span("a", &rest[..len]);
            len
        } else if rust && (rest.starts_with("r#\"") || rest.starts_with("r\"")) {
            let hashes = rest[1..].chars().take_while(|c| *c == '#').count();
            let close = format!("\"{}", "#".repeat(hashes));
            let body = 2 + hashes;
            let len = rest[body..]
                .find(&close)
                .map_or(rest.len(), |i| body + i + close.len());
            out.span("s", &rest[..len]);
            len
        } else if c == '"' || (!rust && (c == '\'' || c == '`')) {
            let len = quoted_len(rest, c);
            out.span("s", &rest[..len]);
            len
        } else if rust && c == '\'' {
            // A char literal ('a', '\n') or a lifetime ('a, 'static).
            let lit = quoted_len(rest, '\'');
            let ident = 1 + ident_len(&rest[1..]);
            if lit <= 4 && rest[..lit].ends_with('\'') && lit > 2 {
                out.span("s", &rest[..lit]);
                lit
            } else {
                out.span("t", &rest[..ident]);
                ident
            }
        } else if c.is_ascii_digit() {
            let len = number_len(rest);
            out.span("n", &rest[..len]);
            len
        } else if is_ident_start(c) {
            let len = ident_len(rest);
            let word = &rest[..len];
            let after = &rest[len..];
            let class = if keywords.contains(&word) && !after_dot {
                Some("k")
            } else if literals.contains(&word) {
                Some("n")
            } else if types.contains(&word) {
                Some("t")
            } else if rust && after.starts_with('!') && !after.starts_with("!=") {
                Some("a")
            } else if after.starts_with('(') || (rust && after.starts_with("::<")) {
                Some("f")
            } else if word.starts_with(|c: char| c.is_ascii_uppercase()) && !after_dot {
                Some("t")
            } else {
                None
            };
            match class {
                // A macro's `!` belongs to its name.
                Some("a") => {
                    out.span("a", &rest[..len + 1]);
                    after_dot = false;
                    rest = &rest[len + 1..];
                    continue;
                }
                Some(class) => out.span(class, word),
                None => out.plain(word),
            }
            len
        } else {
            let len = c.len_utf8();
            out.plain(&rest[..len]);
            len
        };
        if !c.is_whitespace() {
            after_dot = c == '.' && len == 1;
        }
        rest = &rest[len..];
    }
}

/// Shell: comments, quoted strings, `NAME=` assignments, the command word at
/// the start of each command, and `-flags`.
fn shell(text: &str, out: &mut Out) {
    let mut rest = text;
    // True where the next word is a command: line start, after `|`, `&&`, `;`.
    let mut command = true;
    // True right after whitespace or at line start, where `#` starts a comment.
    let mut word_start = true;
    while let Some(c) = rest.chars().next() {
        let len = if c == '#' && word_start {
            let len = rest.find('\n').unwrap_or(rest.len());
            out.span("c", &rest[..len]);
            len
        } else if c == '"' || c == '\'' {
            let len = quoted_len(rest, c);
            out.span("s", &rest[..len]);
            command = false;
            len
        } else if c == '\\' && rest[1..].starts_with('\n') {
            // A line continuation: the next line carries on the same command.
            out.plain("\\\n");
            rest = &rest[2..];
            word_start = true;
            continue;
        } else if c == '\n' || c == ';' || c == '|' || c == '&' {
            out.plain(&rest[..1]);
            command = true;
            1
        } else if c.is_whitespace() {
            out.plain(&rest[..c.len_utf8()]);
            c.len_utf8()
        } else {
            let len = rest
                .find(|c: char| c.is_whitespace() || matches!(c, ';' | '|' | '&' | '"' | '\''))
                .unwrap_or(rest.len());
            let word = &rest[..len];
            if let Some(eq) = word.find('=').filter(|_| command && is_ident_start(c)) {
                // `NAME=value` before a command sets its environment.
                out.span("p", &word[..eq]);
                out.plain(&word[eq..]);
            } else if command {
                out.span("f", word);
                command = false;
            } else if word.starts_with('-') {
                out.span("a", word);
            } else {
                out.plain(word);
            }
            len
        };
        word_start = c.is_whitespace() || c == ';' || c == '|' || c == '&';
        rest = &rest[len..];
    }
}

/// JSON: keys, string values, numbers and `true`/`false`/`null`.
fn json(text: &str, out: &mut Out) {
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let len = if c == '"' {
            let len = quoted_len(rest, '"');
            let key = next_non_space(&rest[len..]) == Some(':');
            out.span(if key { "p" } else { "s" }, &rest[..len]);
            len
        } else if c.is_ascii_digit()
            || (c == '-' && rest[1..].starts_with(|c: char| c.is_ascii_digit()))
        {
            let len = 1 + number_len(&rest[1..]);
            out.span("n", &rest[..len]);
            len
        } else if c.is_ascii_alphabetic() {
            let len = ident_len(rest);
            let word = &rest[..len];
            if matches!(word, "true" | "false" | "null") {
                out.span("n", word);
            } else {
                out.plain(word);
            }
            len
        } else {
            out.plain(&rest[..c.len_utf8()]);
            c.len_utf8()
        };
        rest = &rest[len..];
    }
}

/// TOML: `[table]` headers, keys, strings, numbers and booleans.
fn toml(text: &str, out: &mut Out) {
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.plain("\n");
        }
        let trimmed = line.trim_start();
        if trimmed.starts_with('[') {
            out.plain(&line[..line.len() - trimmed.len()]);
            out.span("t", trimmed);
            continue;
        }
        let mut rest = line;
        while let Some(c) = rest.chars().next() {
            let len = if c == '#' {
                out.span("c", rest);
                rest.len()
            } else if c == '"' || c == '\'' {
                let len = quoted_len(rest, c);
                out.span("s", &rest[..len]);
                len
            } else if c.is_ascii_digit() {
                let len = number_len(rest);
                out.span("n", &rest[..len]);
                len
            } else if is_ident_start(c) {
                let len = rest
                    .find(|c: char| !(is_ident(c) || c == '-' || c == '.'))
                    .unwrap_or(rest.len());
                let word = &rest[..len];
                if next_non_space(&rest[len..]) == Some('=') {
                    out.span("p", word);
                } else if matches!(word, "true" | "false") {
                    out.span("n", word);
                } else {
                    out.plain(word);
                }
                len
            } else {
                out.plain(&rest[..c.len_utf8()]);
                c.len_utf8()
            };
            rest = &rest[len..];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_language_from_the_caption() {
        assert_eq!(Lang::from_label("Rust"), Lang::Rust);
        assert_eq!(Lang::from_label("main.rs"), Lang::Rust);
        assert_eq!(Lang::from_label("TSX"), Lang::TypeScript);
        assert_eq!(
            Lang::from_label("src/variant-types.ts (shape)"),
            Lang::TypeScript
        );
        assert_eq!(Lang::from_label("Cargo.toml"), Lang::Toml);
        assert_eq!(Lang::from_label("Request"), Lang::Json);
        assert_eq!(Lang::from_label("Hierarchy"), Lang::Plain);
    }

    #[test]
    fn plain_text_is_only_escaped() {
        assert_eq!(
            highlight(Lang::Plain, "a <b> & \"c\""),
            "a &lt;b&gt; &amp; &quot;c&quot;"
        );
    }

    #[test]
    fn rust() {
        let html = highlight(
            Lang::Rust,
            "#[derive(Debug)]\nlet x: Option<u32> = foo(\"a\\\"b\", 'c', 1_000); // hi\nprintln!(\"{x}\");\nfn f<'a>(s: &'a str) {}",
        );
        assert!(html.contains(r#"<span class="a">#[derive(Debug)]</span>"#));
        assert!(html.contains(r#"<span class="k">let</span>"#));
        assert!(
            html.contains(r#"<span class="t">Option</span>&lt;<span class="t">u32</span>&gt;"#)
        );
        assert!(html.contains(r#"<span class="f">foo</span>("#));
        assert!(html.contains(r#"<span class="s">&quot;a\&quot;b&quot;</span>"#));
        assert!(html.contains(r#"<span class="s">'c'</span>"#));
        assert!(html.contains(r#"<span class="n">1_000</span>"#));
        assert!(html.contains(r#"<span class="c">// hi</span>"#));
        assert!(html.contains(r#"<span class="a">println!</span>"#));
        assert!(html.contains(r#"&amp;<span class="t">'a</span> <span class="t">str</span>"#));
    }

    #[test]
    fn rust_raw_strings() {
        let html = highlight(Lang::Rust, "r#\"{\"a\": 1}\"# + 1");
        assert!(html.starts_with(r#"<span class="s">r#&quot;{&quot;a&quot;: 1}&quot;#</span>"#));
    }

    #[test]
    fn typescript() {
        let html = highlight(
            Lang::TypeScript,
            "import { VariantClient } from \"x\";\nconst v = new VariantClient({ n: 1 });\nv.track(`a`); // done\nv.default",
        );
        assert!(html.contains(r#"<span class="k">import</span> { <span class="t">VariantClient</span> } <span class="k">from</span>"#));
        assert!(
            html.contains(r#"<span class="k">new</span> <span class="f">VariantClient</span>("#)
        );
        assert!(html.contains(r#".<span class="f">track</span>(<span class="s">`a`</span>)"#));
        assert!(html.contains(r#"<span class="c">// done</span>"#));
        // A property named like a keyword stays plain.
        assert!(html.ends_with("v.default"));
    }

    #[test]
    fn shell() {
        let html = highlight(
            Lang::Shell,
            "# setup\nFOO=1 cargo run --release \\\n  -p x | grep \"y\"",
        );
        assert!(html.starts_with(r#"<span class="c"># setup</span>"#));
        assert!(html.contains(r#"<span class="p">FOO</span>=1 <span class="f">cargo</span> run <span class="a">--release</span>"#));
        assert!(html.contains(r#"<span class="a">-p</span> x | <span class="f">grep</span> <span class="s">&quot;y&quot;</span>"#));
    }

    #[test]
    fn json() {
        let html = highlight(Lang::Json, r#"{ "a": "b", "n": -4.5, "ok": true }"#);
        assert!(html.contains(
            r#"<span class="p">&quot;a&quot;</span>: <span class="s">&quot;b&quot;</span>"#
        ));
        assert!(html.contains(r#"<span class="n">-4.5</span>"#));
        assert!(html.contains(r#"<span class="n">true</span>"#));
    }

    #[test]
    fn toml() {
        let html = highlight(
            Lang::Toml,
            "[dependencies]\nserde = { version = \"1\", features = [\"derive\"] }",
        );
        assert!(html.starts_with(r#"<span class="t">[dependencies]</span>"#));
        assert!(html.contains(r#"<span class="p">serde</span> = { <span class="p">version</span> = <span class="s">&quot;1&quot;</span>"#));
    }
}
