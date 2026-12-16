//! AWS Signature Version 4 for Bedrock's OpenAI-compatible runtime endpoint (mirrors the
//! `bedrock` model-provider plugin, which signs with botocore's `SigV4Auth`; here the signer is
//! written out so no AWS SDK or credential chain is involved).
//!
//! Credentials travel as the route's "key": a JSON object with `access_key`, `secret_key`,
//! `region` and an optional `session_token`, built from `AWS_ACCESS_KEY_ID`,
//! `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN` or given whole through `model.api_key_env`.

use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::http::HttpRequest;

pub const SERVICE: &str = "bedrock";
const ALGORITHM: &str = "AWS4-HMAC-SHA256";
/// Headers botocore never signs (proxies and clients may change them).
const UNSIGNED: &[&str] = &["authorization", "user-agent", "expect", "x-amzn-trace-id", "content-length"];

#[derive(Debug, Clone, PartialEq)]
pub struct AwsCredentials {
    pub access_key: String,
    pub secret_key: String,
    pub region: String,
    pub session_token: Option<String>,
}

const CREDENTIAL_HINT: &str =
    "Provide credential JSON with access_key, secret_key, region and optional session_token.";

impl AwsCredentials {
    /// Parse the credential JSON; the error never repeats any of it.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let value: Value = serde_json::from_str(raw).map_err(|_| CREDENTIAL_HINT.to_string())?;
        let field =
            |k: &str| value.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
        let (Some(access_key), Some(secret_key), Some(region)) =
            (field("access_key"), field("secret_key"), field("region"))
        else {
            return Err(CREDENTIAL_HINT.to_string());
        };
        if !region.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
            return Err(CREDENTIAL_HINT.to_string());
        }
        let session_token = match value.get("session_token") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()).filter(|s| !s.is_empty()),
            Some(_) => return Err(CREDENTIAL_HINT.to_string()),
        };
        Ok(AwsCredentials { access_key, secret_key, region, session_token })
    }

    pub fn to_json(&self) -> String {
        serde_json::json!({
            "access_key": self.access_key,
            "secret_key": self.secret_key,
            "region": self.region,
            "session_token": self.session_token.clone().unwrap_or_default(),
        })
        .to_string()
    }
}

/// The region of a Bedrock runtime OpenAI endpoint, or why the URL is not one.
pub fn region_of(url: &str) -> Result<String, String> {
    let refuse = || {
        "Use https://bedrock-runtime.REGION.amazonaws.com/openai/v1; a different endpoint requires an explicit credential JSON (model.api_key_env).".to_string()
    };
    let u = reqwest::Url::parse(url).map_err(|_| refuse())?;
    let host = u.host_str().unwrap_or("");
    let region = host
        .strip_prefix("bedrock-runtime.")
        .and_then(|h| h.strip_suffix(".amazonaws.com"))
        .filter(|r| {
            !r.is_empty() && r.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
        .ok_or_else(refuse)?;
    if u.scheme() != "https"
        || u.port().is_some_and(|p| p != 443)
        || !u.username().is_empty()
        || u.password().is_some()
        || u.query().is_some()
        || u.fragment().is_some()
        || u.path().trim_end_matches('/') != "/openai/v1"
    {
        return Err(refuse());
    }
    Ok(region.to_string())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// RFC 3986 encoding: everything but unreserved characters (and `/` when `keep_slash`).
fn uri_encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') || (keep_slash && b == b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn canonical_query(url: &reqwest::Url) -> String {
    let mut pairs: Vec<(String, String)> =
        url.query_pairs().map(|(k, v)| (uri_encode(&k, false), uri_encode(&v, false))).collect();
    pairs.sort();
    pairs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&")
}

fn host_header(url: &reqwest::Url) -> String {
    let host = url.host_str().unwrap_or("");
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    }
}

/// The headers that sign one request: `X-Amz-Date`, `X-Amz-Security-Token` (temporary
/// credentials) and `Authorization`. Every header in `headers` but the unsigned few is
/// signed, together with `host`.
pub fn sign(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: &[u8],
    creds: &AwsCredentials,
    service: &str,
    now: DateTime<Utc>,
) -> Result<Vec<(String, String)>, String> {
    let u = reqwest::Url::parse(url).map_err(|e| format!("bad URL for signing: {e}"))?;
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date = &amz_date[..8];
    let mut added = vec![("X-Amz-Date".to_string(), amz_date.clone())];
    if let Some(token) = &creds.session_token {
        added.push(("X-Amz-Security-Token".to_string(), token.clone()));
    }
    let mut canonical: Vec<(String, String)> = vec![("host".to_string(), host_header(&u))];
    for (k, v) in headers.iter().chain(added.iter()) {
        let name = k.to_ascii_lowercase();
        if UNSIGNED.contains(&name.as_str()) || name == "host" {
            continue;
        }
        let value = v.split_whitespace().collect::<Vec<_>>().join(" ");
        match canonical.iter_mut().find(|(n, _)| *n == name) {
            Some((_, existing)) => {
                existing.push(',');
                existing.push_str(&value);
            }
            None => canonical.push((name, value)),
        }
    }
    canonical.sort();
    let signed_headers = canonical.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(";");
    let header_block: String = canonical.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let path = if u.path().is_empty() { "/" } else { u.path() };
    // The URL keeps its own percent-escapes; decode them before encoding once, as AWS expects.
    let decoded = percent_decode(path);
    let request = format!(
        "{method}\n{}\n{}\n{header_block}\n{signed_headers}\n{}",
        uri_encode(&decoded, true),
        canonical_query(&u),
        hex(&Sha256::digest(body)),
    );
    let scope = format!("{date}/{}/{service}/aws4_request", creds.region);
    let to_sign = format!("{ALGORITHM}\n{amz_date}\n{scope}\n{}", hex(&Sha256::digest(request.as_bytes())));
    let mut key = hmac(format!("AWS4{}", creds.secret_key).as_bytes(), date.as_bytes());
    for part in [creds.region.as_str(), service, "aws4_request"] {
        key = hmac(&key, part.as_bytes());
    }
    let signature = hex(&hmac(&key, to_sign.as_bytes()));
    added.push((
        "Authorization".to_string(),
        format!(
            "{ALGORITHM} Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
            creds.access_key
        ),
    ));
    Ok(added)
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Some(b) =
                std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Sign a POST that `http::send` will make with the JSON body serialised exactly as it is here.
pub fn authenticate(request: &mut HttpRequest, credential: &str, now: DateTime<Utc>) -> Result<(), String> {
    let creds = AwsCredentials::parse(credential)?;
    request.headers.retain(|(k, _)| !k.eq_ignore_ascii_case("authorization"));
    let body = serde_json::to_vec(&request.body).map_err(|e| e.to_string())?;
    let added = sign("POST", &request.url, &request.headers, &body, &creds, SERVICE, now)?;
    for (k, v) in added {
        crate::http::set_header(request, &k, &v);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    /// AWS's documented example credentials (aws-sig-v4-test-suite), split so no scanner
    /// mistakes them for a live pair.
    fn example() -> AwsCredentials {
        AwsCredentials {
            access_key: concat!("AKID", "EXAMPLE").into(),
            secret_key: concat!("wJalrXUtnFEMI/K7MDENG+", "bPxRfiCYEXAMPLEKEY").into(),
            region: "us-east-1".into(),
            session_token: None,
        }
    }

    fn at() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2015, 8, 30, 12, 36, 0).unwrap()
    }

    fn signature(added: &[(String, String)]) -> String {
        let auth = &added.iter().find(|(k, _)| k == "Authorization").unwrap().1;
        auth.rsplit("Signature=").next().unwrap().to_string()
    }

    #[test]
    fn matches_the_aws_test_suite_vanilla_requests() {
        let url = "https://example.amazonaws.com/";
        let get = sign("GET", url, &[], b"", &example(), "service", at()).unwrap();
        assert_eq!(signature(&get), "5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31");
        assert_eq!(
            get.last().unwrap().1,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, \
             SignedHeaders=host;x-amz-date, Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
        assert_eq!(get[0], ("X-Amz-Date".to_string(), "20150830T123600Z".to_string()));
        let post = sign("POST", url, &[], b"", &example(), "service", at()).unwrap();
        assert_eq!(signature(&post), "5da7c1a2acd57cee7505fc6676e4e544621c30862966e37dddb68e92efbe5d6b");
    }

    #[test]
    fn matches_the_documented_iam_list_users_example() {
        let headers = vec![(
            "Content-Type".to_string(),
            "application/x-www-form-urlencoded; charset=utf-8".to_string(),
        )];
        let added = sign(
            "GET",
            "https://iam.amazonaws.com/?Version=2010-05-08&Action=ListUsers",
            &headers,
            b"",
            &example(),
            "iam",
            at(),
        )
        .unwrap();
        assert_eq!(signature(&added), "5d672d79c15b13162d9279b0855cfba6789a8edb4c82c400e06b5924a6f2b5d7");
        assert!(added.last().unwrap().1.contains("SignedHeaders=content-type;host;x-amz-date,"));
    }

    #[test]
    fn temporary_credentials_sign_their_token() {
        let mut creds = example();
        creds.session_token = Some("fake-session-token-not-real".into());
        let added =
            sign("POST", "https://example.amazonaws.com/", &[], b"{}", &creds, "service", at()).unwrap();
        assert_eq!(added[1].1, "fake-session-token-not-real");
        assert!(added[2].1.contains("SignedHeaders=host;x-amz-date;x-amz-security-token,"));
    }

    #[test]
    fn credentials_and_endpoints_are_checked() {
        let json = example().to_json();
        assert_eq!(AwsCredentials::parse(&json).unwrap(), example());
        for bad in [
            "",
            "[]",
            r#"{"access_key":"a","secret_key":"b"}"#,
            r#"{"access_key":"a","secret_key":"b","region":"US EAST"}"#,
        ] {
            let err = AwsCredentials::parse(bad).unwrap_err();
            assert!(err.starts_with("Provide credential JSON"), "{bad}: {err}");
        }
        assert_eq!(
            region_of("https://bedrock-runtime.eu-west-1.amazonaws.com/openai/v1").unwrap(),
            "eu-west-1"
        );
        assert_eq!(
            region_of("https://bedrock-runtime.us-east-1.amazonaws.com/openai/v1/").unwrap(),
            "us-east-1"
        );
        for bad in [
            "http://bedrock-runtime.us-east-1.amazonaws.com/openai/v1",
            "https://bedrock-runtime.us-east-1.amazonaws.com/v1",
            "https://bedrock-runtime.us-east-1.amazonaws.com:8443/openai/v1",
            "https://bedrock-runtime.us-east-1.amazonaws.com/openai/v1?x=1",
            "https://bedrock-runtime.us-east-1.evil.example/openai/v1",
        ] {
            assert!(region_of(bad).is_err(), "{bad}");
        }
    }
}
