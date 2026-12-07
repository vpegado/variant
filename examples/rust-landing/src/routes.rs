//! Every page of the site, in navigation order. The setup binary includes this
//! file too, so each page is declared as a journey route.

pub struct Page {
    pub path: &'static str,
    /// Title in navigation and the page heading.
    pub title: &'static str,
    /// One line, for cards, sidebars and the meta description.
    pub summary: &'static str,
}

const fn page(path: &'static str, title: &'static str, summary: &'static str) -> Page {
    Page {
        path,
        title,
        summary,
    }
}

/// The product tour: one page per capability.
pub const FEATURES: &[Page] = &[
    page(
        "/features/experiments",
        "Experiments and typed payloads",
        "Variants carry fields you define, so a new variant needs no deploy.",
    ),
    page(
        "/features/bucketing",
        "Bucketing and targeting",
        "Deterministic, sticky assignment with targeting, traffic share and QA overrides.",
    ),
    page(
        "/features/statistics",
        "Statistics you can trust",
        "Rates, uplift, a z-test and the sample size a difference still needs.",
    ),
    page(
        "/features/journeys",
        "User journeys and funnels",
        "Anonymous funnels and paths, split by variant, with no cookies or ids.",
    ),
    page(
        "/features/agents",
        "Agents, MCP and the API",
        "Coding agents draft experiments; launching stays a human decision.",
    ),
    page(
        "/features/edge",
        "The Cloudflare edge",
        "Resolve at the edge with the same decisions, delivered back exactly once.",
    ),
    page(
        "/features/self-hosting",
        "Self-hosting and teams",
        "One binary, one SQLite file, organizations, roles and single sign-on.",
    ),
];

/// A group of the manual: a title and its pages, the first being its start.
pub struct Manual {
    pub title: &'static str,
    pub pages: &'static [Page],
}

pub const RUST_DOCS: Manual = Manual {
    title: "Rust client",
    pages: &[
        page(
            "/docs/rust",
            "Getting started",
            "Install variant-client, resolve a variant and track a conversion.",
        ),
        page(
            "/docs/rust/resolving",
            "Resolving variants",
            "Contexts, fallbacks, typed payloads, several variations and reasons.",
        ),
        page(
            "/docs/rust/events",
            "Impressions and conversions",
            "Batching, deferred impressions, flushing and shutdown.",
        ),
        page(
            "/docs/rust/journeys",
            "Journeys",
            "Per-request journeys, session keys, context and exposures.",
        ),
        page(
            "/docs/rust/configuration",
            "Configuration and errors",
            "The builder, timeouts, the error hook and what never fails.",
        ),
        page(
            "/docs/rust/reference",
            "API reference",
            "Every public type and method of the crate.",
        ),
    ],
};

pub const TS_DOCS: Manual = Manual {
    title: "TypeScript client",
    pages: &[
        page(
            "/docs/typescript",
            "Getting started",
            "Install @vpegado/variant-client, resolve a variant and track a conversion.",
        ),
        page(
            "/docs/typescript/types",
            "Generated types",
            "variant-types: typed variation keys, payloads and journey events.",
        ),
        page(
            "/docs/typescript/resolving",
            "Resolving variants",
            "Contexts, fallbacks, schema checks, several variations and reasons.",
        ),
        page(
            "/docs/typescript/events",
            "Impressions and conversions",
            "Batching, deferred impressions, flushing and serverless handlers.",
        ),
        page(
            "/docs/typescript/journeys",
            "Journeys",
            "Browser and server journeys, single-page apps and outcomes.",
        ),
        page(
            "/docs/typescript/reference",
            "API reference",
            "Client options, methods, types and the agent skills.",
        ),
    ],
};

pub const API_DOCS: Manual = Manual {
    title: "HTTP API",
    pages: &[page(
        "/docs/http",
        "App-facing endpoints",
        "resolve, events, variations and journeys, for any language.",
    )],
};

pub const MANUALS: [&Manual; 3] = [&RUST_DOCS, &TS_DOCS, &API_DOCS];

pub const HOME: Page = page(
    "/",
    "Variant",
    "The landing page, with the hero experiment.",
);
pub const FEATURES_INDEX: Page = page(
    "/features",
    "Features",
    "What Variant does, one capability at a time.",
);
pub const DOCS_INDEX: Page = page(
    "/docs",
    "Documentation",
    "Manuals for the Rust and TypeScript clients, and the HTTP API.",
);

/// Every page of the manual, in reading order.
pub fn manual_pages() -> impl Iterator<Item = &'static Page> {
    MANUALS.into_iter().flat_map(|m| m.pages)
}

/// Every route a journey can navigate to.
#[allow(dead_code)] // used by the setup binary
pub fn all() -> impl Iterator<Item = &'static Page> {
    [&HOME, &FEATURES_INDEX, &DOCS_INDEX]
        .into_iter()
        .chain(FEATURES)
        .chain(manual_pages())
}
