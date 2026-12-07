//! The frame every page shares: head, navigation, footer, and the layout of
//! the feature and documentation pages.

use maud::{DOCTYPE, Markup, PreEscaped, html};

use crate::highlight;
use crate::routes::{FEATURES, MANUALS, Manual, Page, RUST_DOCS, TS_DOCS};

/// What the visitor's variant of `landing-hero` sets on every page.
pub struct Chrome<'a> {
    pub accent: &'a str,
    pub cta_label: &'a str,
    pub dashboard_url: &'a str,
}

/// The top-level section a page belongs to, for the navigation's highlight.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Nav {
    Home,
    Features,
    Docs,
}

/// One part of a long page: a heading in the article and an entry in its
/// "On this page" list.
pub struct Section {
    pub id: &'static str,
    pub title: &'static str,
    pub body: Markup,
}

pub fn section(id: &'static str, title: &'static str, body: Markup) -> Section {
    Section { id, title, body }
}

/// A code block. Text is escaped; `label` names the language or file.
pub fn code(label: &str, text: &str) -> Markup {
    html! {
        figure.codeblock {
            figcaption { (label) }
            pre.code { code { (PreEscaped(highlight::highlight(highlight::Lang::from_label(label), text))) } }
        }
    }
}

/// A highlighted aside.
pub fn note(body: Markup) -> Markup {
    html! { div.note role="note" { (body) } }
}

/// Only accept `#rrggbb` from the payload before it goes into a style attribute.
fn safe_color(c: &str) -> &str {
    let ok = c.len() == 7 && c.starts_with('#') && c[1..].bytes().all(|b| b.is_ascii_hexdigit());
    if ok { c } else { "#2563eb" }
}

pub fn shell(chrome: &Chrome, title: &str, description: &str, nav: Nav, main: Markup) -> Markup {
    let current = |n: Nav| if n == nav { Some("page") } else { None };
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { (title) " · Variant" }
                meta name="description" content=(description);
                link rel="icon" href="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 16 16'%3E%3Ccircle cx='8' cy='8' r='7' fill='%232563eb'/%3E%3Cpath d='M8 1a7 7 0 0 1 0 14z' fill='%23fff'/%3E%3C/svg%3E";
                link rel="stylesheet" href="/assets/site.css";
                script src="/assets/htmx-4.0.2.min.js" {}
            }
            body style={ "--accent: " (safe_color(chrome.accent)) } {
                a.skip href="#content" { "Skip to content" }
                header.nav {
                    div.wrap {
                        a.brand href="/" { span.logo aria-hidden="true" { "◐" } "Variant" }
                        nav aria-label="Main" {
                            a href="/features" aria-current=[current(Nav::Features)] { "Features" }
                            a href="/docs" aria-current=[current(Nav::Docs)] { "Docs" }
                            a.wide href=(RUST_DOCS.pages[0].path) { "Rust" }
                            a.wide href=(TS_DOCS.pages[0].path) { "TypeScript" }
                            a.button.small href="/#signup" { (chrome.cta_label) }
                        }
                    }
                }
                main #content { (main) }
                footer {
                    div.wrap {
                        div.footer-cols {
                            div {
                                p.brand { span.logo aria-hidden="true" { "◐" } "Variant" }
                                p.muted.small {
                                    "Self-hosted A/B testing. This site runs on Variant: "
                                    a href=(chrome.dashboard_url) { "open the dashboard" } "."
                                }
                            }
                            div {
                                h2 { a href="/features" { "Features" } }
                                ul { @for p in FEATURES { li { a href=(p.path) { (p.title) } } } }
                            }
                            @for m in MANUALS {
                                div {
                                    h2 { a href=(m.pages[0].path) { (m.title) } }
                                    ul { @for p in m.pages { li { a href=(p.path) { (p.title) } } } }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// A feature or manual page: breadcrumbs, a sidebar of its siblings, the
/// article with its sections, "On this page", and links to the pages before
/// and after it.
pub struct Article<'a> {
    pub page: &'a Page,
    pub crumbs: &'a [(&'a str, &'a str)],
    pub sidebar: Markup,
    pub lede: Markup,
    pub sections: Vec<Section>,
    pub prev: Option<&'a Page>,
    pub next: Option<&'a Page>,
}

pub fn article(a: Article) -> Markup {
    html! {
        div.wrap.doc {
            aside.sidebar aria-label="Section" { (a.sidebar) }
            article.prose {
                nav.crumbs aria-label="Breadcrumb" {
                    ol {
                        @for (href, label) in a.crumbs { li { a href=(href) { (label) } } }
                        li aria-current="page" { (a.page.title) }
                    }
                }
                h1 { (a.page.title) }
                div.lede { (a.lede) }
                @for s in &a.sections {
                    section id=(s.id) {
                        h2 { a.anchor href={ "#" (s.id) } { (s.title) } }
                        (s.body)
                    }
                }
                nav.pager aria-label="Pages" {
                    @if let Some(p) = a.prev {
                        a.prev href=(p.path) { span.small.muted { "← Previous" } span { (p.title) } }
                    } @else { span {} }
                    @if let Some(n) = a.next {
                        a.next href=(n.path) { span.small.muted { "Next →" } span { (n.title) } }
                    }
                }
            }
            @if a.sections.len() > 1 {
                aside.toc aria-label="On this page" {
                    p.toc-title { "On this page" }
                    ul { @for s in &a.sections { li { a href={ "#" (s.id) } { (s.title) } } } }
                }
            }
        }
    }
}

/// The sidebar of the product tour.
pub fn features_sidebar(current: &str) -> Markup {
    html! {
        p.side-title { a href="/features" { "Features" } }
        ul { @for p in FEATURES { (side_link(p, current)) } }
        p.side-title { "Next" }
        ul {
            li { a href="/docs" { "Documentation" } }
            li { a href="/#signup" { "Get started" } }
        }
    }
}

/// The sidebar of the manual: every group, the current page marked.
pub fn docs_sidebar(current: &str) -> Markup {
    html! {
        p.side-title { a href="/docs" aria-current=[(current == "/docs").then_some("page")] { "Documentation" } }
        @for m in MANUALS { (manual_links(m, current)) }
    }
}

fn manual_links(m: &Manual, current: &str) -> Markup {
    html! {
        p.side-title { (m.title) }
        ul { @for p in m.pages { (side_link(p, current)) } }
    }
}

fn side_link(p: &Page, current: &str) -> Markup {
    html! {
        li { a href=(p.path) aria-current=[(p.path == current).then_some("page")] { (p.title) } }
    }
}

/// A grid of cards that link to pages.
pub fn cards(pages: &[Page]) -> Markup {
    html! {
        div.grid {
            @for p in pages {
                a.feature.card href=(p.path) {
                    h3 { (p.title) }
                    p { (p.summary) }
                    span.more { "Read more →" }
                }
            }
        }
    }
}

/// The signup call to action at the end of every page but the home page.
pub fn signup_band(form: Markup) -> Markup {
    html! {
        section.signup #signup {
            div.wrap {
                h2 { "Try Variant on your own servers" }
                p { "Leave your email to hear about releases. Submitting counts as a conversion in this site's own experiment." }
                (form)
            }
        }
    }
}
