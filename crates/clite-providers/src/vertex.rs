//! Google Vertex's OpenAI-compatible endpoint with a service-account credential (mirrors the
//! `vertex` model-provider plugin). The service-account JSON comes from
//! `GOOGLE_SERVICE_ACCOUNT_JSON` (or `model.api_key_env`), never from an SDK credential chain
//! or a key file; an RS256-signed JWT is traded for a scoped access token at Google's token
//! endpoint (the JWT-bearer grant), and the token is reused until shortly before it expires.

use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde_json::{Value, json};

use clite_core::{CancellationToken, ProviderError};

pub const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
const GRANT: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
/// A token this close to expiry is replaced before use.
const LEEWAY: Duration = Duration::from_secs(60);

/// The one message for any failed exchange: the key, the assertion or a server's echo of
/// either never reaches an error.
pub const EXCHANGE_FAILED: &str =
    "Service-account token exchange failed. Check the credential and network, then retry.";

#[derive(Debug, Clone)]
pub struct ServiceAccount {
    pub client_email: String,
    pub private_key: String,
    pub private_key_id: String,
}

/// Parse and check the service-account JSON; the error never repeats any of it.
pub fn parse_account(raw: &str) -> Result<ServiceAccount, String> {
    let refuse = || {
        "Set GOOGLE_SERVICE_ACCOUNT_JSON to a service-account JSON with the standard OAuth token_uri."
            .to_string()
    };
    let value: Value = serde_json::from_str(raw).map_err(|_| refuse())?;
    let field = |k: &str| value.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    if value.get("type").and_then(Value::as_str) != Some("service_account")
        || value.get("token_uri").and_then(Value::as_str) != Some(TOKEN_URL)
    {
        return Err(refuse());
    }
    let (Some(client_email), Some(private_key)) = (field("client_email"), field("private_key")) else {
        return Err(refuse());
    };
    Ok(ServiceAccount {
        client_email,
        private_key,
        private_key_id: field("private_key_id").unwrap_or_default(),
    })
}

/// A Vertex regional OpenAI-compatible endpoint
/// (`https://REGION-aiplatform.googleapis.com/v1/projects/P/locations/L/endpoints/E`).
pub fn validate_endpoint(url: &str) -> Result<(), String> {
    static HOST: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| {
        regex::Regex::new(r"^(?:[a-z0-9-]+-)?aiplatform\.googleapis\.com$").unwrap()
    });
    static PATH: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| {
        regex::Regex::new(r"^/v1(?:beta1)?/projects/[^/]+/locations/[^/]+/endpoints/[^/]+$").unwrap()
    });
    let refuse = || {
        "Use a Vertex regional OpenAI-compatible endpoint; a different endpoint requires explicit service-account JSON (model.api_key_env).".to_string()
    };
    let u = reqwest::Url::parse(url).map_err(|_| refuse())?;
    let ok = u.scheme() == "https"
        && u.port().is_none_or(|p| p == 443)
        && u.username().is_empty()
        && u.password().is_none()
        && u.query().is_none()
        && u.fragment().is_none()
        && HOST.is_match(u.host_str().unwrap_or(""))
        && PATH.is_match(u.path());
    if ok { Ok(()) } else { Err(refuse()) }
}

fn der_of_pem(pem: &str) -> Option<Vec<u8>> {
    let body: String = pem
        .lines()
        .map(str::trim)
        .skip_while(|l| *l != "-----BEGIN PRIVATE KEY-----")
        .skip(1)
        .take_while(|l| *l != "-----END PRIVATE KEY-----")
        .collect();
    STANDARD.decode(body).ok().filter(|d| !d.is_empty())
}

/// The signed JWT assertion for one exchange.
/// `None` when the key cannot sign (the reason could echo the key, so none is given).
pub fn assertion(account: &ServiceAccount, now_unix: u64) -> Option<String> {
    let der = der_of_pem(&account.private_key)?;
    let key = ring::signature::RsaKeyPair::from_pkcs8(&der).ok()?;
    let mut header = json!({"alg": "RS256", "typ": "JWT"});
    if !account.private_key_id.is_empty() {
        header["kid"] = json!(account.private_key_id);
    }
    let claims = json!({
        "iss": account.client_email,
        "scope": SCOPE,
        "aud": TOKEN_URL,
        "iat": now_unix,
        "exp": now_unix + 3600,
    });
    let input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(claims.to_string())
    );
    let mut signature = vec![0; key.public().modulus_len()];
    key.sign(
        &ring::signature::RSA_PKCS1_SHA256,
        &ring::rand::SystemRandom::new(),
        input.as_bytes(),
        &mut signature,
    )
    .ok()?;
    Some(format!("{input}.{}", URL_SAFE_NO_PAD.encode(signature)))
}

/// A token and when to stop using it.
#[derive(Debug, Clone)]
pub struct CachedToken {
    pub token: String,
    pub until: Instant,
}

/// Trade a fresh assertion for an access token at `token_url` (Google's, except in tests).
pub async fn exchange(
    client: &reqwest::Client,
    token_url: &str,
    credential: &str,
    cancel: &CancellationToken,
) -> Result<CachedToken, ProviderError> {
    let failed = || ProviderError::Config(EXCHANGE_FAILED.to_string());
    let account = parse_account(credential).map_err(ProviderError::Config)?;
    let now =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_err(|_| failed())?.as_secs();
    let assertion = assertion(&account, now).ok_or_else(failed)?;
    let send = client
        .post(token_url)
        .header("Accept", "application/json")
        .form(&[("grant_type", GRANT), ("assertion", assertion.as_str())])
        .timeout(Duration::from_secs(60))
        .send();
    let response = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
        r = send => r.map_err(|_| failed())?,
    };
    if !response.status().is_success() {
        return Err(failed());
    }
    let body: Value = response.json().await.map_err(|_| failed())?;
    let token = body
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty() && !t.contains(['\r', '\n']))
        .ok_or_else(failed)?
        .to_string();
    let lifetime = body.get("expires_in").and_then(Value::as_u64).unwrap_or(3600);
    let until = Instant::now() + Duration::from_secs(lifetime).saturating_sub(LEEWAY);
    Ok(CachedToken { token, until })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accounts_and_endpoints_are_checked() {
        let good = json!({
            "type": "service_account",
            "client_email": "bot@example.iam.gserviceaccount.com",
            "private_key": "fake-test-key-not-real",
            "token_uri": TOKEN_URL,
        });
        assert_eq!(
            parse_account(&good.to_string()).unwrap().client_email,
            "bot@example.iam.gserviceaccount.com"
        );
        for (k, v) in [
            ("type", json!("user")),
            ("token_uri", json!("https://evil.example/token")),
            ("private_key", json!("")),
        ] {
            let mut bad = good.clone();
            bad[k] = v;
            let err = parse_account(&bad.to_string()).unwrap_err();
            assert!(err.starts_with("Set GOOGLE_SERVICE_ACCOUNT_JSON"), "{k}");
            assert!(!err.contains("fake-test-key"));
        }
        assert!(parse_account("not json").is_err());
        for ok in [
            "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/us-central1/endpoints/openapi",
            "https://aiplatform.googleapis.com/v1beta1/projects/p/locations/global/endpoints/openapi",
        ] {
            assert!(validate_endpoint(ok).is_ok(), "{ok}");
        }
        for bad in [
            "http://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/l/endpoints/e",
            "https://us-central1-aiplatform.googleapis.com/v2/projects/p/locations/l/endpoints/e",
            "https://aiplatform.googleapis.com.evil.example/v1/projects/p/locations/l/endpoints/e",
            "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/l/endpoints/e?x=1",
        ] {
            assert!(validate_endpoint(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_broken_key_fails_without_leaking_it() {
        let account = ServiceAccount {
            client_email: "bot@example.iam.gserviceaccount.com".into(),
            private_key:
                "-----BEGIN PRIVATE KEY-----\nZmFrZS10ZXN0LWtleS1ub3QtcmVhbA==\n-----END PRIVATE KEY-----\n"
                    .into(),
            private_key_id: String::new(),
        };
        assert!(assertion(&account, 0).is_none());
    }
}
