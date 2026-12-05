//! Shared dashboard layout and widgets.

use chrono::{TimeZone, Utc};
use maud::{DOCTYPE, Markup, PreEscaped, html};

pub use super::highlight::Lang;
use super::highlight::highlight;

pub const HTMX_PATH: &str = "/dash/assets/htmx-4.0.2.min.js";
/// Stylesheet URL with a hash of its content, so browsers fetch it again
/// whenever it changes (and can cache it for good otherwise).
pub static CSS_PATH: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    use sha2::{Digest, Sha256};
    let hash = hex::encode(Sha256::digest(super::APP_CSS.as_bytes()));
    format!("/dash/assets/app.css?v={}", &hash[..12])
});

pub struct Crumb {
    pub label: String,
    pub href: Option<String>,
}

impl Crumb {
    pub fn link(label: impl Into<String>, href: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            href: Some(href.into()),
        }
    }
    pub fn here(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            href: None,
        }
    }
}

pub fn page(title: &str, user_email: Option<&str>, crumbs: &[Crumb], body: Markup) -> Markup {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { (title) " · Variant" }
                link rel="icon" href="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 16 16'%3E%3Ccircle cx='8' cy='8' r='7' fill='%232563eb'/%3E%3Cpath d='M8 1a7 7 0 0 1 0 14z' fill='%23fff'/%3E%3C/svg%3E";
                link rel="stylesheet" href=(*CSS_PATH);
                script src=(HTMX_PATH) {}
            }
            body {
                header.topbar {
                    a.brand href="/dash" { span.logo { "◐" } "Variant" }
                    @if !crumbs.is_empty() {
                        nav.crumbs aria-label="Breadcrumb" {
                            @for (i, c) in crumbs.iter().enumerate() {
                                @if i > 0 { span.sep { "/" } }
                                @match &c.href {
                                    Some(href) => a href=(href) { (c.label) },
                                    None => span aria-current="page" { (c.label) },
                                }
                            }
                        }
                    }
                    @if let Some(email) = user_email {
                        div.user {
                            a href="/dash/tokens" { "Access tokens" }
                            span.muted { (email) }
                            button.link hx-post="/dash/logout" { "Sign out" }
                        }
                    }
                }
                main { (body) }
            }
        }
    }
}

pub fn error_box(error: Option<&str>) -> Markup {
    html! {
        @if let Some(e) = error {
            p.error role="alert" { (e) }
        }
    }
}

pub fn status_badge(status: &str) -> Markup {
    html! { span class={ "badge badge-" (status) } { (status) } }
}

pub fn empty(text: &str) -> Markup {
    html! { p.empty { (text) } }
}

pub fn fmt_time(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_default()
}

/// A UTC day, like the conversion chart's: `2026-12-05`.
pub fn fmt_day(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .map(|t| t.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

/// Percent-encode a query-string value.
pub fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

pub fn fmt_int(n: i64) -> String {
    let s = n.abs().to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push('\u{202F}');
        }
        out.push(c);
    }
    if n < 0 { format!("−{out}") } else { out }
}

pub fn fmt_pct(x: Option<f64>, digits: usize) -> String {
    x.map(|v| format!("{:.*} %", digits, v * 100.0))
        .unwrap_or_else(|| "–".into())
}

pub fn fmt_signed_pct(x: f64) -> String {
    let pct = x * 100.0;
    if pct >= 0.0 {
        format!("+{pct:.1} %")
    } else {
        format!("−{:.1} %", pct.abs())
    }
}

/// A syntax-highlighted code block (highlighted on the server) with a Copy button.
pub fn code_block(code: &str, lang: Lang) -> Markup {
    html! {
        div.code-wrap {
            button.copy type="button" onclick=(COPY_CODE) { "Copy" }
            pre.code { code { (PreEscaped(highlight(code, lang))) } }
        }
    }
}

/// Copies the code block next to the button. `navigator.clipboard` needs a
/// secure context, so plain-HTTP dashboards (e.g. on the LAN) fall back to
/// `execCommand("copy")`.
const COPY_CODE: &str = "const b = this, text = b.nextElementSibling.innerText; \
const done = () => { b.textContent = 'Copied'; clearTimeout(b._t); b._t = setTimeout(() => b.textContent = 'Copy', 1500); }; \
if (navigator.clipboard && window.isSecureContext) { navigator.clipboard.writeText(text).then(done); } \
else { const a = document.createElement('textarea'); a.value = text; a.style.position = 'fixed'; a.style.opacity = '0'; \
document.body.append(a); a.select(); document.execCommand('copy'); a.remove(); done(); }";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_numbers() {
        assert_eq!(fmt_int(0), "0");
        assert_eq!(fmt_int(1234567), "1\u{202F}234\u{202F}567");
        assert_eq!(fmt_pct(Some(0.1234), 1), "12.3 %");
        assert_eq!(fmt_signed_pct(-0.05), "−5.0 %");
    }
}
