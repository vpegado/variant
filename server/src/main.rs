use anyhow::Context;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;
use variant_server::{AppState, app, db, journeys, seed, web};

#[derive(Parser)]
#[command(name = "variant", version, about = "Self-hosted A/B testing service")]
struct Cli {
    /// SQLite database URL.
    #[arg(
        long,
        env = "VARIANT_DATABASE_URL",
        default_value = "sqlite://variant.db",
        global = true
    )]
    database_url: String,
    #[command(flatten)]
    serve: ServeArgs,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(clap::Args)]
struct ServeArgs {
    #[arg(long, env = "VARIANT_BIND", default_value = "0.0.0.0:8080")]
    bind: String,
    /// Public base URL, used in integration snippets.
    #[arg(
        long,
        env = "VARIANT_PUBLIC_URL",
        default_value = "http://localhost:8080"
    )]
    public_url: String,
    /// Mark the session cookie Secure (when served over HTTPS).
    #[arg(long, env = "VARIANT_SECURE_COOKIES", default_value_t = false)]
    secure_cookies: bool,
    /// Create this admin user on startup if no users exist.
    #[arg(long, env = "VARIANT_ADMIN_EMAIL")]
    admin_email: Option<String>,
    #[arg(long, env = "VARIANT_ADMIN_PASSWORD", hide_env_values = true)]
    admin_password: Option<String>,
    /// Shared secret for the Cloudflare edge (edge/), at least 32 characters.
    /// Enables the /api/v1/edge endpoints.
    #[arg(long, env = "VARIANT_EDGE_SECRET", hide_env_values = true)]
    edge_secret: Option<String>,
    /// Cloudflare Access team for dashboard sign-in: a name ("acme" for
    /// acme.cloudflareaccess.com), domain or URL. Needs --cf-access-aud.
    #[arg(long, env = "VARIANT_CF_ACCESS_TEAM", requires = "cf_access_aud")]
    cf_access_team: Option<String>,
    /// Audience (AUD) tag of the Access application in front of the dashboard.
    #[arg(long, env = "VARIANT_CF_ACCESS_AUD", requires = "cf_access_team")]
    cf_access_aud: Option<String>,
    /// Create a dashboard user the first time someone Access lets in signs in.
    #[arg(long, env = "VARIANT_CF_ACCESS_CREATE_USERS", default_value_t = false)]
    cf_access_create_users: bool,
    /// Allow signing in with email and password (turn off to use only Cloudflare Access).
    #[arg(long, env = "VARIANT_PASSWORD_LOGIN", default_value_t = true, action = clap::ArgAction::Set)]
    password_login: bool,
    /// The proxy in front of the server, whose headers give the client's
    /// address for journey sessions: none (the TCP peer), cloudflare
    /// (CF-Connecting-IP, and CF-IPCountry for the country) or forwarded
    /// (X-Forwarded-For). The address is hashed and never stored.
    #[arg(long, env = "VARIANT_TRUSTED_PROXY", default_value = "none", value_parser = parse_proxy)]
    trusted_proxy: journeys::TrustedProxy,
}

fn parse_proxy(s: &str) -> Result<journeys::TrustedProxy, String> {
    journeys::TrustedProxy::parse(s).ok_or_else(|| "expected none, cloudflare or forwarded".into())
}

#[derive(Subcommand)]
enum Command {
    /// Run the API and dashboard (the default when no command is given).
    Serve,
    /// Create a dashboard user, or reset the password of an existing one.
    CreateUser {
        #[arg(long)]
        email: String,
        #[arg(long, env = "VARIANT_PASSWORD", hide_env_values = true)]
        password: String,
        /// Make the user an instance admin: creates organizations and can
        /// manage all of them. The first user always is one.
        #[arg(long)]
        admin: bool,
    },
    /// Create a demo organization, team, service and variations for the reference app.
    SeedDemo {
        /// API key to register for the demo service (generated if omitted).
        #[arg(long, env = "VARIANT_DEMO_API_KEY", hide_env_values = true)]
        api_key: Option<String>,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,sqlx=warn")),
        )
        .init();
    let cli = Cli::parse();
    let pool = db::connect(&cli.database_url)
        .await
        .context("opening database")?;

    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => {
            let ServeArgs {
                bind,
                public_url,
                secure_cookies,
                admin_email,
                admin_password,
                edge_secret,
                cf_access_team,
                cf_access_aud,
                cf_access_create_users,
                password_login,
                trusted_proxy,
            } = cli.serve;
            let cf_access = match (cf_access_team, cf_access_aud) {
                (Some(team), Some(aud)) if !team.trim().is_empty() && !aud.trim().is_empty() => {
                    let config =
                        web::cf_access::CfAccessConfig::new(&team, &aud, cf_access_create_users);
                    tracing::info!(team = %config.team_url, "dashboard sign-in through Cloudflare Access enabled");
                    Some(web::cf_access::CfAccess::new(config)?)
                }
                _ => None,
            };
            anyhow::ensure!(
                password_login || cf_access.is_some(),
                "VARIANT_PASSWORD_LOGIN=false needs Cloudflare Access (VARIANT_CF_ACCESS_TEAM and VARIANT_CF_ACCESS_AUD), or nobody could sign in"
            );
            let edge_secret = edge_secret.filter(|s| !s.trim().is_empty());
            if let Some(s) = &edge_secret {
                anyhow::ensure!(
                    s.trim().len() >= variant_server::edge::MIN_SECRET_LEN,
                    "VARIANT_EDGE_SECRET must be at least {} characters",
                    variant_server::edge::MIN_SECRET_LEN
                );
                tracing::info!("edge endpoints enabled");
            }
            if db::count_users(&pool).await? == 0 {
                match (admin_email, admin_password) {
                    (Some(email), Some(password)) => {
                        db::upsert_user(&pool, email.trim(), &web::auth::hash_password(&password)?)
                            .await?;
                        tracing::info!(%email, "created admin user");
                    }
                    _ => tracing::warn!(
                        "no dashboard users exist: set VARIANT_ADMIN_EMAIL and VARIANT_ADMIN_PASSWORD, or run `variant create-user`"
                    ),
                }
            }
            let state = AppState {
                db: pool,
                secure_cookies,
                public_url: public_url.trim_end_matches('/').to_owned(),
                edge_secret: edge_secret.map(|s| s.trim().to_owned()),
                cf_access,
                password_login,
                configs: Default::default(),
                writer: Default::default(),
                journeys: std::sync::Arc::new(journeys::JourneyState::new(trusted_proxy)),
            };
            let (db, writer) = (state.db.clone(), state.writer.clone());
            writer.start(&db);
            variant_server::rollups::spawn(db.clone(), writer.clone());
            let listener = tokio::net::TcpListener::bind(&bind)
                .await
                .with_context(|| format!("binding {bind}"))?;
            tracing::info!("Variant listening on http://{}", listener.local_addr()?);
            axum::serve(
                listener,
                app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .with_graceful_shutdown(shutdown())
            .await?;
            // Requests have finished; write the impressions still queued.
            writer.flush(&db).await?;
            tracing::info!("stopped");
        }
        Command::CreateUser {
            email,
            password,
            admin,
        } => {
            anyhow::ensure!(
                password.len() >= 8,
                "password must be at least 8 characters"
            );
            let email = email.trim();
            db::upsert_user(&pool, email, &web::auth::hash_password(&password)?).await?;
            if admin {
                db::set_user_admin(&pool, email, true).await?;
            }
            let invited = match db::find_user_by_email(&pool, email).await? {
                Some(user) => db::accept_invites(&pool, &user).await?.len(),
                None => 0,
            };
            println!(
                "User {email} saved{}{}.",
                if admin { " as instance admin" } else { "" },
                match invited {
                    0 => String::new(),
                    n => format!("; {n} pending invite(s) applied"),
                }
            );
        }
        Command::SeedDemo { api_key } => {
            let out = seed::seed_demo(&pool, api_key.as_deref()).await?;
            println!("Demo service ready (service id {}).", out.service_id);
            match out.api_key {
                Some(key) => println!("API key: {key}"),
                None => println!("API key already registered."),
            }
        }
    }
    Ok(())
}

async fn shutdown() {
    let ctrl_c = async { tokio::signal::ctrl_c().await.ok() };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
}
