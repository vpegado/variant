//! Signing in to the dashboard with Cloudflare Access.
//!
//! When the dashboard sits behind a Cloudflare Access application, Cloudflare
//! signs people in and adds a JWT to every request it lets through, in the
//! `Cf-Access-Jwt-Assertion` header. This checks that token against the
//! team's public keys, the application's audience tag and the issuer, and
//! returns the email it was issued to.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use serde::Deserialize;
use tokio::sync::RwLock;

pub const HEADER: &str = "cf-access-jwt-assertion";

/// How long fetched keys are used before fetching them again. Cloudflare
/// rotates them every few weeks; an unknown key id triggers an earlier fetch.
const KEYS_TTL: Duration = Duration::from_secs(3600);
/// At most one early fetch per this long, so bad tokens cannot flood Cloudflare.
const MIN_REFETCH: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
pub enum AccessError {
    /// The request carries no Access token.
    #[error("no Cloudflare Access token")]
    Missing,
    /// A token that does not verify: wrong signature, audience, issuer, or expired.
    #[error("invalid Cloudflare Access token: {0}")]
    Invalid(String),
    /// The team's public keys could not be fetched.
    #[error("cannot fetch Cloudflare Access keys: {0}")]
    Keys(String),
}

#[derive(Debug, Clone)]
pub struct CfAccessConfig {
    /// e.g. https://pegado.cloudflareaccess.com
    pub team_url: String,
    /// The Access application's audience (AUD) tag.
    pub audience: String,
    /// Create a dashboard user for an email Access lets in that has none yet.
    pub create_users: bool,
}

impl CfAccessConfig {
    /// `team` is a team name ("pegado"), domain ("pegado.cloudflareaccess.com") or URL.
    pub fn new(team: &str, audience: &str, create_users: bool) -> Self {
        let team = team.trim().trim_end_matches('/');
        let team_url = if team.starts_with("https://") || team.starts_with("http://") {
            team.to_owned()
        } else if team.contains('.') {
            format!("https://{team}")
        } else {
            format!("https://{team}.cloudflareaccess.com")
        };
        Self {
            team_url,
            audience: audience.trim().to_owned(),
            create_users,
        }
    }
}

struct Keys {
    set: JwkSet,
    fetched: Instant,
}

/// Verifies Access tokens, with the team's keys cached.
pub struct CfAccess {
    pub config: CfAccessConfig,
    http: reqwest::Client,
    keys: RwLock<Option<Keys>>,
}

#[derive(Deserialize)]
struct Claims {
    email: Option<String>,
}

impl CfAccess {
    /// Fails when no HTTPS client can be built, e.g. without CA certificates.
    pub fn new(config: CfAccessConfig) -> anyhow::Result<Arc<Self>> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|e| {
                anyhow::anyhow!(
                    "Cloudflare Access needs HTTPS to fetch its keys, but no HTTPS client could be made \
                     (are CA certificates installed, e.g. the ca-certificates package?): {e:?}"
                )
            })?;
        Ok(Arc::new(Self {
            config,
            http,
            keys: RwLock::new(None),
        }))
    }

    /// The email of the person Access signed in, from the request's token.
    pub async fn email(&self, headers: &HeaderMap) -> Result<String, AccessError> {
        let token = headers
            .get(HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .ok_or(AccessError::Missing)?;
        self.verify(token).await
    }

    pub async fn verify(&self, token: &str) -> Result<String, AccessError> {
        let header = decode_header(token).map_err(|e| AccessError::Invalid(e.to_string()))?;
        if header.alg != Algorithm::RS256 {
            return Err(AccessError::Invalid(format!(
                "unexpected algorithm {:?}",
                header.alg
            )));
        }
        let kid = header
            .kid
            .ok_or_else(|| AccessError::Invalid("token has no key id".into()))?;
        let key = self.key(&kid).await?;
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_audience(&[&self.config.audience]);
        validation.set_issuer(&[&self.config.team_url]);
        validation.set_required_spec_claims(&["exp", "aud", "iss"]);
        let data = decode::<Claims>(token, &key, &validation)
            .map_err(|e| AccessError::Invalid(e.to_string()))?;
        data.claims
            .email
            .map(|e| e.trim().to_owned())
            .filter(|e| !e.is_empty())
            .ok_or_else(|| AccessError::Invalid("token has no email (a service token?)".into()))
    }

    async fn key(&self, kid: &str) -> Result<DecodingKey, AccessError> {
        {
            let keys = self.keys.read().await;
            if let Some(k) = keys.as_ref() {
                let fresh = k.fetched.elapsed() < KEYS_TTL;
                if let Some(jwk) = k.set.find(kid)
                    && fresh
                {
                    return DecodingKey::from_jwk(jwk)
                        .map_err(|e| AccessError::Keys(e.to_string()));
                }
                if fresh && k.fetched.elapsed() < MIN_REFETCH {
                    return Err(AccessError::Invalid(format!("unknown key id {kid}")));
                }
            }
        }
        let mut keys = self.keys.write().await;
        // Another request may have fetched them meanwhile.
        let stale = keys
            .as_ref()
            .is_none_or(|k| k.fetched.elapsed() >= MIN_REFETCH);
        if stale {
            let url = format!("{}/cdn-cgi/access/certs", self.config.team_url);
            let set: JwkSet = self
                .http
                .get(&url)
                .send()
                .await
                .and_then(reqwest::Response::error_for_status)
                .map_err(|e| AccessError::Keys(format!("{url}: {e}")))?
                .json()
                .await
                .map_err(|e| AccessError::Keys(format!("{url}: {e}")))?;
            *keys = Some(Keys {
                set,
                fetched: Instant::now(),
            });
        }
        let jwk = keys
            .as_ref()
            .and_then(|k| k.set.find(kid))
            .ok_or_else(|| AccessError::Invalid(format!("unknown key id {kid}")))?;
        DecodingKey::from_jwk(jwk).map_err(|e| AccessError::Keys(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn team_names_become_urls() {
        let url = |t| CfAccessConfig::new(t, "aud", false).team_url;
        assert_eq!(url("pegado"), "https://pegado.cloudflareaccess.com");
        assert_eq!(
            url("pegado.cloudflareaccess.com"),
            "https://pegado.cloudflareaccess.com"
        );
        assert_eq!(
            url("https://pegado.cloudflareaccess.com/"),
            "https://pegado.cloudflareaccess.com"
        );
    }
}
