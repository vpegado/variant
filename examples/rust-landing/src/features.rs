//! The product tour: what each part of Variant does, in more depth than the
//! home page.

use maud::{Markup, html};

use crate::layout::{Section, code, note, section};

/// The lede and sections of a feature page, by path.
pub fn content(path: &str) -> Option<(Markup, Vec<Section>)> {
    Some(match path {
        "/features/experiments" => experiments(),
        "/features/bucketing" => bucketing(),
        "/features/statistics" => statistics(),
        "/features/journeys" => journeys(),
        "/features/agents" => agents(),
        "/features/edge" => edge(),
        "/features/self-hosting" => self_hosting(),
        _ => return None,
    })
}

fn experiments() -> (Markup, Vec<Section>) {
    let lede = html! {
        p { "An experiment in Variant is a " em { "variation" } ": a control, one or more treatments, and the fields every one of them sets. Your app asks which variant a visitor gets and renders its payload, so changing copy, colors or limits is a dashboard edit, not a release." }
    };
    let hierarchy = "Organization ─┬─ Team ─┬─ Service ─┬─ API keys
              │        │           ├─ Context parameters (country, device, plan…)
              │        │           └─ Variation (one A/B test) ─┬─ Payload schema
              │        │                                         ├─ Variants (weight + payload)
              │        │                                         ├─ Targeting (traffic %, conditions)
              │        │                                         └─ Overrides (force a variant for QA)";
    let sections = vec![
        section(
            "model",
            "How it is organized",
            html! {
                p { "Everything lives in an organization, split into teams. A team owns " em { "services" } ": one per app or site, each with its own API keys, the context parameters its apps send, and its variations." }
                (code("Hierarchy", hierarchy))
                p { "This site is the service " code { "acme/web/landing" } ", and its hero is the variation " code { "landing-hero" } " with two variants: a feature-led " code { "control" } " and an outcome-led " code { "outcome" } "." }
            },
        ),
        section(
            "payloads",
            "Typed payloads",
            html! {
                p { "A variation's " strong { "payload schema" } " lists the fields every variant has. Each field has a name, a type, whether it is required, an optional default and a description." }
                table {
                    thead { tr { th { "Type" } th { "Holds" } th { "Edited as" } } }
                    tbody {
                        tr { td { code { "string" } } td { "Text: headlines, labels, URLs" } td { "A text cell" } }
                        tr { td { code { "number" } } td { "Prices, limits, percentages" } td { "A number cell" } }
                        tr { td { code { "boolean" } } td { "Feature switches" } td { "A checkbox" } }
                        tr { td { code { "color" } } td { "A " code { "#rrggbb" } " string" } td { "A color picker" } }
                        tr { td { code { "json" } } td { "Anything structured" } td { "JSON text" } }
                    }
                }
                p { "Resolving returns every field in schema order, with defaults filled in, so a field that is required or has a default is always there. The clients decode payloads into your own types: a serde struct in Rust, a generated interface in TypeScript." }
            },
        ),
        section(
            "editing",
            "Editing variants",
            html! {
                p { "In the dashboard a variation's variants are one table: a row per variant, with its name, weight and a column per field. Changes save as you leave a cell." }
                ul {
                    li { strong { "Fields" } " are added with " strong { "+" } " after the last heading, and changed or removed from their heading. Renaming a field moves its values; changing its type converts the values that can be converted." }
                    li { strong { "Problems" } " are highlighted: a required value that is missing, or a value of the wrong type. An experiment cannot start until every row is valid." }
                    li { strong { "Old variations" } " without a schema keep free-form JSON. \"Infer from current payloads\" builds a schema from them." }
                }
            },
        ),
        section(
            "lifecycle",
            "From draft to winner",
            html! {
                p { "A variation moves through four states:" }
                dl {
                    dt { "Draft" } dd { "Everyone gets the control and nothing is measured. Edit freely." }
                    dt { "Running" } dd { "Visitors are bucketed and measured. Payloads, fields and the set of variants are locked, so results never mix two versions of a variant." }
                    dt { "Paused" } dd { "Everyone gets the control again; you can edit, then resume." }
                    dt { "Completed" } dd { "Every visitor gets the winner you picked, until the code catches up." }
                }
                (note(html! { "Starting, pausing and completing take the " strong { "maintainer" } " role. Editors can prepare drafts, and agents can too, but a person decides when real users see a change." }))
            },
        ),
        section(
            "overrides",
            "Overrides for QA",
            html! {
                p { "An override forces a variant for a unit id, such as " code { "unitId = qa-anna → outcome" } ". It wins over everything else, works in any state, and is never counted in the results, so testers can check every variant before launch." }
            },
        ),
    ];
    (lede, sections)
}

fn bucketing() -> (Markup, Vec<Section>) {
    let lede = html! {
        p { "Your app sends a " em { "context" } ": a stable unit id and the attributes you target on. Variant answers with a variant, its payload, whether the unit is counted, and why. The same unit always gets the same answer." }
    };
    let sections = vec![
        section(
            "order",
            "How a variant is chosen",
            html! {
                p { "For each variation, in order:" }
                ol {
                    li { strong { "Override." } " A matching override serves its variant. The unit is not counted." }
                    li { strong { "Status." } " Drafts and paused experiments serve the control; completed ones serve the winner. Not counted." }
                    li { strong { "Targeting." } " Every condition must match the context. Otherwise the unit gets the control and is not counted." }
                    li { strong { "Sticky assignment." } " A unit that was assigned before keeps its variant, even when weights change." }
                    li { strong { "Traffic." } " " code { "sha256(salt:traffic:unitId)" } " decides whether the unit falls inside the experiment's share of traffic." }
                    li { strong { "Bucketing." } " " code { "sha256(salt:variant:unitId)" } " picks a variant by weight." }
                }
                p { "Only units that reach step 4 or later are " em { "in the experiment" } ": they produce impressions, and their conversions are attributed." }
            },
        ),
        section(
            "targeting",
            "Targeting",
            html! {
                p { "A service declares the " strong { "context parameters" } " its apps send, each with a type: country, device, plan, a signup date. Conditions on a variation compare them:" }
                p.ops {
                    @for op in ["=", "≠", "in", "not in", "contains", "starts with", ">", "≥", "<", "≤", "is set", "is not set"] { code { (op) } " " }
                }
                p { "This site sends " code { "device" } " (desktop or mobile). An attribute whose type does not match its declaration comes back as a warning, so a typo shows up in your logs instead of quietly matching nothing." }
            },
        ),
        section(
            "reasons",
            "Every answer says why",
            html! {
                p { "The " code { "reason" } " field tells you how the unit got its variant; the card at the top of this site's home page shows yours." }
                table {
                    thead { tr { th { "Reason" } th { "Meaning" } th { "Counted" } } }
                    tbody {
                        tr { td { code { "bucketed" } } td { "Assigned just now by the hash" } td { "Yes" } }
                        tr { td { code { "sticky" } } td { "Assigned on an earlier visit" } td { "Yes" } }
                        tr { td { code { "override" } } td { "Forced for QA" } td { "No" } }
                        tr { td { code { "not_running" } } td { "Draft or paused: the control" } td { "No" } }
                        tr { td { code { "completed" } } td { "Over: the winner" } td { "No" } }
                        tr { td { code { "targeting_mismatch" } } td { "Outside the targeting: the control" } td { "No" } }
                        tr { td { code { "traffic_excluded" } } td { "Outside the traffic share: the control" } td { "No" } }
                        tr { td { code { "no_variants" } } td { "The variation has no variants" } td { "No" } }
                        tr { td { code { "error" } } td { "Set by the clients: Variant was unreachable and your fallback was served" } td { "No" } }
                    }
                }
            },
        ),
        section(
            "units",
            "Choosing a unit id",
            html! {
                p { "The unit is what you randomize: usually a signed-in user's id, or an anonymous id in a cookie for visitors. This site keeps a random id in a year-long cookie; " strong { "Be someone else" } " on the home page replaces it, so you can watch yourself land in another variant." }
                p { "Use the same id wherever the person converts: a conversion is attributed to the variants that unit was assigned while the experiment was running or paused." }
            },
        ),
    ];
    (lede, sections)
}

fn statistics() -> (Markup, Vec<Section>) {
    let lede = html! {
        p { "Variant counts who saw each variant and who reached the goal, then tells you whether the difference is real or still noise, and how much more traffic it would take to know." }
    };
    let sections = vec![
        section(
            "metrics",
            "What is measured",
            html! {
                dl {
                    dt { "Impressions" } dd { "Each time a unit in the experiment was shown its variant." }
                    dt { "Exposed units" } dd { "Distinct units with at least one impression." }
                    dt { "Conversions and converted units" } dd { "Goal events, and the distinct units that sent one." }
                    dt { "Conversion rate" } dd { "Converted units ÷ exposed units." }
                    dt { "Value per unit" } dd { "When conversions carry a value, such as revenue." }
                    dt { "Uplift" } dd { "Each variant's rate against the control's." }
                }
            },
        ),
        section(
            "significance",
            "Is the difference real?",
            html! {
                p { "Each treatment is compared with the control by a two-sided, two-proportion z-test, significant at p < 0.05. Results show the p-value next to the uplift, and a plain verdict: a winner, a loser, or not yet." }
                p { "When the verdict is \"not yet\", it says how many more exposed units a difference of the observed size still needs. That answers the question people actually ask: wait, or stop?" }
                (note(html! { "Agents read the same verdict through " code { "get_results" } ", and are told not to declare a winner it does not support." }))
            },
        ),
        section(
            "goals",
            "Goals and attribution",
            html! {
                p { "A conversion names a goal, such as " code { "signup" } " or " code { "purchase" } ". A variation has a primary goal, and the dashboard filters by any goal your apps send." }
                ul {
                    li { "A conversion is recorded once for every variation the unit is in, unless you limit it to some." }
                    li { "Only assignments made while the experiment was running or paused count." }
                    li { "Conversions can be sent up to 7 days late, with their own timestamp." }
                }
            },
        ),
        section(
            "dashboard",
            "In the dashboard",
            html! {
                p { "Each variation's results show the table above, a cumulative conversion-rate chart and the verdict, refreshed every 10 seconds. Its journeys link splits the service's funnels by its variants, to see " em { "how" } " a variant changes behavior on the way to the goal." }
            },
        ),
    ];
    (lede, sections)
}

fn journeys() -> (Markup, Vec<Section>) {
    let lede = html! {
        p { "Experiments tell you " em { "which" } " version wins. Journeys tell you " em { "where" } " people get stuck: the screens they reach, what they do there, and whether their tasks succeed, without cookies, user ids or IP addresses." }
    };
    let sections = vec![
        section(
            "events",
            "Four kinds of event",
            html! {
                table {
                    thead { tr { th { "Event" } th { "Example" } th { "Carries" } } }
                    tbody {
                        tr { td { "Navigation" } td { code { "/products/:id" } } td { "A route template, never a URL or query string" } }
                        tr { td { "Interaction" } td { code { "code_tab" } } td { "Declared properties only, such as " code { "lang=rust" } } }
                        tr { td { "Outcome" } td { code { "signup → error" } } td { "Success, error or abandoned, and a declared error code" } }
                        tr { td { "Exposure" } td { code { "landing-hero → outcome" } } td { "The variant the session saw; added by the client" } }
                    }
                }
                p { "This site records every page you open as a navigation, the code tab you pick as an interaction, and the signup form as an outcome with the code " code { "invalid_email" } " when the address is wrong." }
            },
        ),
        section(
            "catalog",
            "An allow-list, not a block-list",
            html! {
                p { "Each service has a " strong { "catalog" } " of the routes, interactions, outcomes, properties and error codes its apps may send. Properties are enums, booleans or numbers stored as buckets, never free text." }
                ul {
                    li { "A name that isn't declared is kept without properties and listed as undeclared, so you see what to add." }
                    li { "Every free string passes a guard: anything that looks like an email address, phone or card number, IP address, UUID, token or URL with a query string is refused." }
                    li { "Refusals are counted per reason, so a leaking integration shows up in the dashboard." }
                }
            },
        ),
        section(
            "sessions",
            "Sessions without browser storage",
            html! {
                p { "A batch finds its session in one of three ways:" }
                ol {
                    li { strong { "A session key" } " from a server-rendered app: an HMAC of its own per-visit session id, keyed with the API key. This site does this." }
                    li { strong { "An in-memory id" } " kept by the page, gone with the tab." }
                    li { strong { "A derived hash" } " of the day's salt, the service, the address and the browser. The salt changes every day and the old one is deleted, so nothing links days." }
                }
                p { "A session ends after 30 minutes without events or 4 hours after it began." }
            },
        ),
        section(
            "funnels",
            "Funnels",
            html! {
                p { "A funnel is 2–10 steps from the catalog, in order or in any order, optionally within a time limit between steps. Results show how many sessions reached each step, the share of those who started and of the step before, and the median time to the next step." }
                (code("Funnel steps, one per line", "/\n/docs\noutcome signup success"))
                p { "Split a funnel by any context field (device, campaign, landing route), by a kept context attribute, or by the variant of an experiment, " code { "variation:landing-hero" } ", to compare finishing rates with the same z-test experiments use." }
            },
        ),
        section(
            "paths",
            "Paths and the overview",
            html! {
                p { strong { "Paths" } " show what people do after a step, or what they did before it, up to three steps deep, with " code { "(exit)" } " and " code { "(entry)" } " marking where sessions ended or began." }
                p { "The " strong { "overview" } " shows sessions per day, top landing and exit routes, outcomes with daily success rates, and the most common error codes, for up to a year." }
            },
        ),
        section(
            "privacy",
            "Small groups stay hidden",
            html! {
                p { "Any count drawn from fewer sessions than the service's minimum group size (" em { "k" } ", 10 by default, at least 5) is hidden, along with everything computed from it. Small groups in a breakdown merge into \"Other\"." }
                ul {
                    li { strong { "Retention:" } " raw sessions are deleted after 30 days by default (1–400). Daily rollups keep the overview's counts, with nothing per session." }
                    li { strong { "Sampling:" } " record a share of sessions, decided per session so funnels stay correct." }
                    li { strong { "Off until enabled:" } " " code { "utm_term" } ", " code { "utm_content" } " and context attributes." }
                }
            },
        ),
    ];
    (lede, sections)
}

fn agents() -> (Markup, Vec<Section>) {
    let lede = html! {
        p { "Coding agents can set up services, draft experiments with a hypothesis and typed fields, generate your app's types and read results. They work as a person, through a token, so they can never do more than that person, and starting an experiment can be kept for humans." }
    };
    let sections = vec![
        section(
            "tokens",
            "Personal access tokens",
            html! {
                p { "A token (" code { "vpat_…" } ") is created under " strong { "Access tokens" } " in the dashboard. It acts as its user, limited by its scopes:" }
                table {
                    thead { tr { th { "Scope" } th { "Allows" } } }
                    tbody {
                        tr { td { code { "read" } } td { "Listing services, variations, results and activity; generating types. Always included." } }
                        tr { td { code { "write" } } td { "Creating teams, services, keys and draft variations; editing variations and the journey catalog." } }
                        tr { td { code { "launch" } } td { "Starting, pausing, completing and reopening experiments, which affects real users." } }
                    }
                }
                p { "Service API keys (" code { "vk_…" } ") can't change anything, because they may end up in browsers." }
            },
        ),
        section(
            "mcp",
            "The MCP server",
            html! {
                p { code { "/mcp" } " is a Model Context Protocol server over Streamable HTTP. Connect Claude Code, or any MCP client:" }
                (code("Shell", "claude mcp add --transport http variant https://variant.example.com/mcp \\\n  --header \"Authorization: Bearer vpat_…\""))
                p { "Its tools cover the hierarchy, variations, status, results, generated types, the journey catalog, funnels and paths. " code { "upsert_variation" } " is declarative and idempotent: it brings a variation to the state you describe and explains any problem in words an agent can act on." }
            },
        ),
        section(
            "api",
            "The REST management API",
            html! {
                p { "The same operations live under " code { "/api/v1/manage" } ", with an OpenAPI description, for scripts and CI. This site's " code { "setup" } " program uses it to create its service, experiment, journey catalog and funnels:" }
                (code("Shell", "curl -X PUT https://variant.example.com/api/v1/manage/services/acme%2Fweb%2Flanding/variations/landing-hero \\\n  -H \"Authorization: Bearer $VARIANT_ACCESS_TOKEN\" \\\n  -d '{\"primaryGoal\":\"signup\",\"fields\":[…],\"variants\":[…]}'"))
            },
        ),
        section(
            "oversight",
            "People stay in charge",
            html! {
                ul {
                    li { "Leave " code { "launch" } " off, and an agent prepares a draft while a person presses Start." }
                    li { "Every change made with a token is written to an audit log, shown as " strong { "Agent activity" } " on services and variations." }
                    li { "Variations an agent created carry a \"created by\" badge." }
                }
            },
        ),
        section(
            "skills",
            "Skills for coding agents",
            html! {
                p { "The TypeScript package ships two Agent Skills: one teaches an agent to add Variant to an app (types, unit ids, fallbacks, impressions, conversions), the other to design, launch and read experiments responsibly." }
                p { a href="/docs/typescript/reference#skills" { "Installing the skills →" } }
            },
        ),
    ];
    (lede, sections)
}

fn edge() -> (Markup, Vec<Section>) {
    let lede = html! {
        p { "Put the app-facing API on Cloudflare's network, close to your visitors, without moving the dashboard. Clients only need a different base URL." }
    };
    let sections = vec![
        section(
            "what",
            "What runs at the edge",
            html! {
                p { "A Worker serves " code { "resolve" } ", " code { "events" } ", " code { "journeys" } " and " code { "variations" } ", with one SQLite Durable Object per service. The dashboard, management API, MCP server and statistics stay on your Variant server." }
                (code("Architecture", " apps ──► Worker ──► Durable Object for the service (its own SQLite)\n                         │  config, keys ▲          │ assignments and events,\n                         │               │          ▼ delivered in batches\n                         └──────── Variant server (dashboard, statistics)"))
            },
        ),
        section(
            "same",
            "The same decisions",
            html! {
                p { "The edge's engine is a TypeScript port of the server's Rust engine. Both are checked against a shared fixture of hundreds of cases, from bucket hashes to every targeting operator, so a visitor lands in the same variant whichever one answers." }
                p { "On first use, a service's Durable Object imports the assignments the server already made, so sticky visitors stay sticky." }
            },
        ),
        section(
            "delivery",
            "Exactly once",
            html! {
                p { "Everything the edge records goes into an outbox with sequence numbers and is delivered to the server in batches. A retried batch is recognized and recorded once." }
                p { "For journeys, the edge adds the visitor's country and, for clients without a session id, hashes the session with the server's salt for the day. Addresses stay at the edge; the salt is kept in memory only." }
            },
        ),
        section(
            "config",
            "Configuration",
            html! {
                p { "The edge fetches each service's configuration from the server and caches it for 10 seconds, so a change in the dashboard reaches the edge within seconds. This site can run either way: point " code { "VARIANT_URL" } " at the server or at the Worker." }
            },
        ),
    ];
    (lede, sections)
}

fn self_hosting() -> (Markup, Vec<Section>) {
    let lede = html! {
        p { "Variant is a single Rust binary with a SQLite database and a server-rendered dashboard. It runs wherever you run things, and your data never leaves." }
    };
    let sections = vec![
        section(
            "run",
            "Run it",
            html! {
                (code("Shell", "# from source: creates variant.db and the first dashboard user\ncd server\nVARIANT_ADMIN_EMAIL=admin@example.com VARIANT_ADMIN_PASSWORD=changeme123 cargo run\n\n# or with Docker Compose: data in the variant-data volume\nVARIANT_ADMIN_PASSWORD=changeme123 docker compose up -d"))
                p { "The database is created and migrated on start. Back it up like any SQLite file (" code { "sqlite3 variant.db \".backup backup.db\"" } "). There is no cloud account and no per-event pricing." }
                p { "The dashboard is at " code { "/dash" } ". " code { "variant create-user" } " adds users or resets a password, and " code { "variant seed-demo" } " fills in a demo organization to explore." }
            },
        ),
        section(
            "config",
            "Configuration",
            html! {
                table {
                    thead { tr { th { "Variable" } th { "Default" } th { "" } } }
                    tbody {
                        tr { td { code { "VARIANT_DATABASE_URL" } } td { code { "sqlite://variant.db" } } td { "The database" } }
                        tr { td { code { "VARIANT_BIND" } } td { code { "0.0.0.0:8080" } } td { "Listen address" } }
                        tr { td { code { "VARIANT_PUBLIC_URL" } } td { code { "http://localhost:8080" } } td { "Shown in integration snippets" } }
                        tr { td { code { "VARIANT_SECURE_COOKIES" } } td { code { "false" } } td { "Set behind HTTPS" } }
                        tr { td { code { "VARIANT_TRUSTED_PROXY" } } td { code { "none" } } td { "Where client addresses come from: " code { "cloudflare" } " or " code { "forwarded" } } }
                        tr { td { code { "VARIANT_EDGE_SECRET" } } td { "–" } td { "Enables the Cloudflare edge" } }
                    }
                }
            },
        ),
        section(
            "roles",
            "Organizations, teams and roles",
            html! {
                table {
                    thead { tr { th { "Role" } th { "Can" } } }
                    tbody {
                        tr { td { "Viewer" } td { "See services, variations and results" } }
                        tr { td { "Editor" } td { "Also create and edit draft variations" } }
                        tr { td { "Maintainer" } td { "Also launch experiments, edit ones that have run, manage services, keys and journey settings" } }
                        tr { td { "Org admin" } td { "Also manage teams and members" } }
                        tr { td { "Org owner" } td { "Also manage owners and delete the organization" } }
                    }
                }
                p { "Members are added by email; people without an account get an invite that expires after 7 days. Membership changes are in the organization's audit log." }
            },
        ),
        section(
            "sso",
            "Single sign-on",
            html! {
                p { "Sign people in with Cloudflare Access instead of, or next to, passwords, and optionally create users the first time Access lets someone in." }
            },
        ),
    ];
    (lede, sections)
}
