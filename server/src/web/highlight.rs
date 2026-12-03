//! A small syntax highlighter for the dashboard's code snippets.
//!
//! It only has to cope with the snippets we write ourselves (TypeScript and
//! shell), so it is a single-pass tokenizer, not a parser. Output is HTML with
//! `<span class="tok-…">` around each token; everything else is escaped.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    TypeScript,
    Shell,
}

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
    "else",
    "export",
    "extends",
    "false",
    "finally",
    "for",
    "from",
    "function",
    "if",
    "import",
    "in",
    "interface",
    "let",
    "new",
    "null",
    "of",
    "return",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "type",
    "typeof",
    "undefined",
    "var",
    "while",
];

pub fn highlight(code: &str, lang: Lang) -> String {
    let mut out = String::with_capacity(code.len() * 2);
    let chars: Vec<char> = code.chars().collect();
    match lang {
        Lang::TypeScript => typescript(&chars, &mut out),
        Lang::Shell => shell(&chars, &mut out),
    }
    out
}

fn typescript(c: &[char], out: &mut String) {
    let mut i = 0;
    // The last non-space character emitted, to tell `.prop` from `ident`.
    let mut prev = '\0';
    while i < c.len() {
        let ch = c[i];
        let start = i;
        if ch == '/' && c.get(i + 1) == Some(&'/') {
            i = until(c, i, |ch| ch == '\n');
            span(out, "com", &c[start..i]);
        } else if ch == '/' && c.get(i + 1) == Some(&'*') {
            i = find(c, i + 2, "*/").map_or(c.len(), |e| e + 2);
            span(out, "com", &c[start..i]);
        } else if matches!(ch, '"' | '\'' | '`') {
            i = string_end(c, i, true);
            span(out, "str", &c[start..i]);
        } else if ch.is_ascii_digit() {
            i = until(c, i, |ch| {
                !(ch.is_ascii_alphanumeric() || ch == '.' || ch == '_')
            });
            span(out, "num", &c[start..i]);
        } else if ch.is_alphabetic() || ch == '_' || ch == '$' {
            i = until(c, i, |ch| !(ch.is_alphanumeric() || ch == '_' || ch == '$'));
            let word: String = c[start..i].iter().collect();
            let next = c[i..].iter().find(|ch| !ch.is_whitespace() || **ch == '\n');
            let class = if prev != '.' && TS_KEYWORDS.contains(&word.as_str()) {
                Some("kw")
            } else if next == Some(&'(') {
                Some("fn")
            } else if prev != '.' && word.starts_with(char::is_uppercase) {
                Some("ty")
            } else {
                None
            };
            match class {
                Some(class) => span(out, class, &c[start..i]),
                None => escape_into(out, &c[start..i]),
            }
        } else {
            i += 1;
            escape_into(out, &c[start..i]);
        }
        let comment = ch == '/' && matches!(c.get(start + 1), Some('/' | '*'));
        if comment {
            prev = '\0';
        } else if let Some(last) = c[start..i].iter().rev().find(|ch| !ch.is_whitespace()) {
            prev = *last;
        }
    }
}

fn shell(c: &[char], out: &mut String) {
    let mut i = 0;
    // At the start of a command: the next word is the program name.
    let mut command_start = true;
    while i < c.len() {
        let ch = c[i];
        let start = i;
        let word_start = i == 0 || c[i - 1].is_whitespace();
        if ch == '#' && word_start {
            i = until(c, i, |ch| ch == '\n');
            span(out, "com", &c[start..i]);
        } else if ch == '\'' || ch == '"' {
            i = string_end(c, i, ch == '"');
            span(out, "str", &c[start..i]);
            command_start = false;
        } else if ch == '$' && c.get(i + 1).is_some_and(|n| n.is_alphabetic() || *n == '_') {
            i = until(c, i + 1, |ch| !(ch.is_alphanumeric() || ch == '_'));
            span(out, "var", &c[start..i]);
            command_start = false;
        } else if ch == '\\' && c.get(i + 1) == Some(&'\n') {
            // Line continuation: the command goes on.
            i += 2;
            escape_into(out, &c[start..i]);
        } else if ch == '\n' {
            i += 1;
            out.push('\n');
            command_start = true;
        } else if ch.is_whitespace() {
            i += 1;
            out.push(ch);
        } else {
            i = until(c, i, |ch| ch.is_whitespace() || matches!(ch, '\'' | '"'));
            let class = if command_start {
                Some("fn")
            } else if word_start && ch == '-' {
                Some("kw")
            } else {
                None
            };
            match class {
                Some(class) => span(out, class, &c[start..i]),
                None => escape_into(out, &c[start..i]),
            }
            command_start = false;
        }
    }
}

/// The index just past the string literal that starts at `i`.
fn string_end(c: &[char], i: usize, escapes: bool) -> usize {
    let quote = c[i];
    let mut j = i + 1;
    while j < c.len() {
        match c[j] {
            '\\' if escapes => j += 2,
            ch if ch == quote => return j + 1,
            _ => j += 1,
        }
    }
    c.len()
}

/// The first index at or after `i` where `stop` holds (or the end).
fn until(c: &[char], i: usize, stop: impl Fn(char) -> bool) -> usize {
    c[i..]
        .iter()
        .position(|ch| stop(*ch))
        .map_or(c.len(), |p| i + p)
}

fn find(c: &[char], i: usize, needle: &str) -> Option<usize> {
    let needle: Vec<char> = needle.chars().collect();
    c.get(i..)?
        .windows(needle.len())
        .position(|w| w == needle.as_slice())
        .map(|p| i + p)
}

fn span(out: &mut String, class: &str, text: &[char]) {
    out.push_str("<span class=\"tok-");
    out.push_str(class);
    out.push_str("\">");
    escape_into(out, text);
    out.push_str("</span>");
}

fn escape_into(out: &mut String, text: &[char]) {
    for ch in text {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(*ch),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typescript_tokens() {
        let html = highlight(
            "const hero = await variant.getVariant(\"a<b\", { n: 2 }); // note\nnew VariantClient(x);\n<Hero />",
            Lang::TypeScript,
        );
        assert!(html.starts_with("<span class=\"tok-kw\">const</span> hero = <span class=\"tok-kw\">await</span> variant."));
        assert!(html.contains("<span class=\"tok-fn\">getVariant</span>("));
        assert!(html.contains("<span class=\"tok-str\">&quot;a&lt;b&quot;</span>"));
        assert!(html.contains("<span class=\"tok-num\">2</span>"));
        assert!(html.contains("<span class=\"tok-com\">// note</span>\n"));
        assert!(html.contains("<span class=\"tok-fn\">VariantClient</span>(x)"));
        assert!(html.ends_with("&lt;<span class=\"tok-ty\">Hero</span> /&gt;"));
    }

    #[test]
    fn property_named_like_a_keyword_is_not_one() {
        assert_eq!(highlight("a.default", Lang::TypeScript), "a.default");
        assert!(
            highlight("// a.\nconst x", Lang::TypeScript)
                .ends_with("<span class=\"tok-kw\">const</span> x")
        );
    }

    #[test]
    fn shell_tokens() {
        let html = highlight(
            "curl -X POST http://x/api \\\n  -H \"Authorization: Bearer $KEY\" \\\n  -d '{\"a\":1}'\n# done",
            Lang::Shell,
        );
        assert!(html.starts_with("<span class=\"tok-fn\">curl</span> <span class=\"tok-kw\">-X</span> POST http://x/api \\\n"));
        assert!(
            html.contains("<span class=\"tok-str\">&quot;Authorization: Bearer $KEY&quot;</span>")
        );
        assert!(html.contains("<span class=\"tok-str\">'{&quot;a&quot;:1}'</span>"));
        assert!(html.ends_with("<span class=\"tok-com\"># done</span>"));
        assert_eq!(
            highlight("echo $HOME", Lang::Shell),
            "<span class=\"tok-fn\">echo</span> <span class=\"tok-var\">$HOME</span>"
        );
    }
}
