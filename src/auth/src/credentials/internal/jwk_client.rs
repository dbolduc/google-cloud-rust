// Copyright 2025 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::Result;
use crate::errors::CredentialsError;
use http::StatusCode;
use jsonwebtoken::{
    Algorithm, AlgorithmFamily, DecodingKey,
    jwk::{Jwk, JwkSet, KeyAlgorithm, PublicKeyUse},
};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{
    sync::{OnceCell, RwLock},
    time::Instant,
};

const IAP_JWK_URL: &str = "https://www.gstatic.com/iap/verify/public_key-jwk";
const OAUTH2_JWK_URL: &str = "https://www.googleapis.com/oauth2/v3/certs";
const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(3600);
const MAX_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const DEFAULT_UNKNOWN_KID_COOLDOWN: Duration = Duration::from_secs(60);
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_RETRY_ATTEMPTS: u32 = 3;
const DEFAULT_RETRY_DELAY: Duration = Duration::from_millis(200);

#[derive(Clone, Debug)]
struct CachedKey {
    key: DecodingKey,
    alg: Option<KeyAlgorithm>,
}

impl CachedKey {
    fn decoding_key(&self, alg: Algorithm) -> Result<DecodingKey> {
        if let Some(key_alg) = self.alg
            && key_alg != KeyAlgorithm::from(alg)
        {
            return Err(CredentialsError::from_msg(
                false,
                format!("JWK algorithm `{key_alg:?}` does not match token algorithm `{alg:?}`"),
            ));
        }
        Ok(self.key.clone())
    }
}

#[derive(Clone, Debug)]
struct CachedJwkSet {
    keys: HashMap<String, CachedKey>,
    expires_at: Instant,
    fetched_at: Instant,
}

#[derive(Clone, Debug)]
pub struct JwkClient {
    cache: Arc<RwLock<HashMap<String, CachedJwkSet>>>,
    http_client: Arc<OnceCell<reqwest::Client>>,
    ttl: Duration,
    unknown_kid_cooldown: Duration,
    request_timeout: Duration,
    retry_delay: Duration,
}

impl JwkClient {
    pub fn new() -> Self {
        Self {
            cache: Arc::new(RwLock::new(HashMap::new())),
            http_client: Arc::new(OnceCell::new()),
            ttl: DEFAULT_CACHE_TTL,
            unknown_kid_cooldown: DEFAULT_UNKNOWN_KID_COOLDOWN,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            retry_delay: DEFAULT_RETRY_DELAY,
        }
    }

    pub async fn get_or_load_cert(
        &self,
        key_id: String,
        alg: Algorithm,
        jwks_url: Option<String>,
    ) -> Result<DecodingKey> {
        let jwks_url = self.resolve_jwks_url(alg, jwks_url)?;
        let key_id_str = key_id.as_str();

        // A read lock is shared, so concurrent lookups of cached keys don't wait for each other.
        if let Some(entry) = self.cache.read().await.get(&jwks_url)
            && let Some(res) = lookup_cache_entry(
                entry,
                key_id_str,
                alg,
                Instant::now(),
                self.unknown_kid_cooldown,
            )
        {
            return res;
        }

        // Fetch without holding the lock, so a slow fetch doesn't block lookups of cached keys.
        let (jwk_set, ttl) = self.fetch_certs(&jwks_url).await?;
        let now = Instant::now();
        let keys: HashMap<String, CachedKey> = jwk_set
            .keys
            .iter()
            .rev()
            .filter_map(|jwk| Some((jwk.common.key_id.clone()?, parse_jwk(jwk).ok()?)))
            .collect();
        let result = match keys.get(key_id_str) {
            Some(cached) => cached.decoding_key(alg),
            None => match jwk_set.find(key_id_str) {
                Some(jwk) => parse_jwk(jwk).and_then(|c| c.decoding_key(alg)),
                None => Err(CredentialsError::from_msg(
                    false,
                    "JWKS did not contain a matching `kid`",
                )),
            },
        };

        let entry = CachedJwkSet {
            keys,
            expires_at: now.checked_add(ttl.min(MAX_CACHE_TTL)).unwrap_or(now),
            fetched_at: now,
        };
        self.cache.write().await.insert(jwks_url, entry);

        result
    }

    fn resolve_jwks_url(&self, alg: Algorithm, jwks_url: Option<String>) -> Result<String> {
        let default_url = match alg {
            Algorithm::RS256 => OAUTH2_JWK_URL,
            Algorithm::ES256 => IAP_JWK_URL,
            _ => {
                return Err(CredentialsError::from_msg(
                    false,
                    format!(
                        "unexpected signing algorithm: expected either RS256 or ES256: found {alg:?}"
                    ),
                ));
            }
        };
        Ok(jwks_url.unwrap_or_else(|| default_url.to_string()))
    }

    async fn fetch_certs(&self, jwks_url: &str) -> Result<(JwkSet, Duration)> {
        let client = self
            .http_client
            .get_or_try_init(|| async {
                reqwest::Client::builder()
                    .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
                    .timeout(self.request_timeout)
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .map_err(|e| crate::errors::from_http_error(e, "failed to build HTTP client"))
            })
            .await?;

        let mut attempt = 0;
        loop {
            attempt += 1;
            match self.fetch_certs_once(client, jwks_url).await {
                Ok(res) => return Ok(res),
                Err(err) if err.is_transient() && attempt < DEFAULT_RETRY_ATTEMPTS => {
                    tokio::time::sleep(self.retry_delay * (1 << (attempt - 1))).await;
                }
                Err(err) => return Err(err),
            }
        }
    }

    async fn fetch_certs_once(
        &self,
        client: &reqwest::Client,
        jwks_url: &str,
    ) -> Result<(JwkSet, Duration)> {
        let response = client
            .get(jwks_url)
            .send()
            .await
            .map_err(|e| crate::errors::from_http_error(e, "failed to fetch JWK set"))?;

        let status = response.status();
        if !status.is_success() {
            // Avoid `errors::from_http_response` because `error_for_status_ref()` returns `Ok`
            // on 3xx responses when redirects are disabled.
            let transient = matches!(
                status,
                StatusCode::REQUEST_TIMEOUT
                    | StatusCode::TOO_MANY_REQUESTS
                    | StatusCode::BAD_GATEWAY
                    | StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::GATEWAY_TIMEOUT
            );
            let body = response.text().await.unwrap_or_default();
            return Err(CredentialsError::from_msg(
                transient,
                format!("failed to fetch JWK set: HTTP {status}, body=<{body}>"),
            ));
        }

        let headers = response.headers().clone();
        let body = response
            .bytes()
            .await
            .map_err(|e| crate::errors::from_http_error(e, "failed to fetch JWK set"))?;
        let jwk_set: JwkSet = serde_json::from_slice(&body)
            .map_err(|e| CredentialsError::new(false, "failed to parse JWK set", e))?;
        Ok((jwk_set, parse_cache_ttl(&headers, self.ttl)))
    }
}

fn lookup_cache_entry(
    entry: &CachedJwkSet,
    key_id: &str,
    alg: Algorithm,
    now: Instant,
    unknown_kid_cooldown: Duration,
) -> Option<Result<DecodingKey>> {
    match entry.keys.get(key_id) {
        Some(cached) if entry.expires_at > now => Some(cached.decoding_key(alg)),
        Some(_) => None,
        // Evaluate unknown-kid cooldown before expiry so `no-cache` / `max-age=0` cannot
        // defeat unknown-kid fetch throttling.
        None if now.saturating_duration_since(entry.fetched_at) < unknown_kid_cooldown => {
            Some(Err(CredentialsError::from_msg(
                false,
                "JWKS did not contain a matching `kid`",
            )))
        }
        None => None,
    }
}

fn parse_jwk(jwk: &Jwk) -> Result<CachedKey> {
    if let Some(ref key_use) = jwk.common.public_key_use
        && *key_use != PublicKeyUse::Signature
    {
        return Err(CredentialsError::from_msg(
            false,
            format!("unsupported JWK public key use: {key_use:?}"),
        ));
    }
    let key = DecodingKey::from_jwk(jwk)
        .map_err(|e| CredentialsError::new(false, "failed to parse JWK", e))?;
    if !matches!(key.family(), AlgorithmFamily::Rsa | AlgorithmFamily::Ec) {
        return Err(CredentialsError::from_msg(
            false,
            format!("unsupported JWK key family: {:?}", key.family()),
        ));
    }
    Ok(CachedKey {
        key,
        alg: jwk.common.key_algorithm,
    })
}

fn parse_cache_ttl(headers: &http::HeaderMap, default_ttl: Duration) -> Duration {
    let mut max_age: Option<u64> = None;
    for dir in headers
        .get_all(reqwest::header::CACHE_CONTROL)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .map(str::trim)
    {
        if dir.eq_ignore_ascii_case("no-store") || dir.eq_ignore_ascii_case("no-cache") {
            return Duration::ZERO;
        }
        if let Some((k, v)) = dir.split_once('=')
            && k.trim().eq_ignore_ascii_case("max-age")
            && let Ok(secs) = v.trim().trim_matches('"').parse::<u64>()
        {
            max_age = Some(max_age.map_or(secs, |prev| prev.min(secs)));
        }
    }
    let Some(max_age) = max_age else {
        return default_ttl;
    };
    let age = headers
        .get(reqwest::header::AGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(0);
    Duration::from_secs(max_age.saturating_sub(age)).min(MAX_CACHE_TTL)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use base64::Engine;
    use httptest::cycle;
    use httptest::matchers::{all_of, request};
    use httptest::responders::{json_encoded, status_code};
    use httptest::{Expectation, Server};
    use jsonwebtoken::Algorithm;
    use p256::elliptic_curve::sec1::ToSec1Point;
    use rsa::traits::PublicKeyParts;
    use serial_test::parallel;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use test_case::test_case;

    type TestResult = anyhow::Result<()>;

    impl JwkClient {
        fn with_ttl(ttl: Duration) -> Self {
            Self { ttl, ..Self::new() }
        }

        fn with_fast_retries(mut self) -> Self {
            self.retry_delay = Duration::ZERO;
            self
        }
    }

    const TEST_KEY_ID: &str = "test-key-id";

    fn create_rsa256_jwk_set_with_kids(kids: &[&str]) -> serde_json::Value {
        let pub_cert = crate::credentials::tests::RSA_PRIVATE_KEY.to_public_key();
        let e = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(pub_cert.e().to_bytes_be());
        let n = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(pub_cert.n().to_bytes_be());
        let keys: Vec<_> = kids
            .iter()
            .map(|kid| {
                serde_json::json!({
                    "e": e, "kid": kid, "use": "sig", "kty": "RSA", "n": n, "alg": "RS256"
                })
            })
            .collect();
        serde_json::json!({ "keys": keys })
    }

    pub(crate) fn create_rsa256_jwk_set_response() -> serde_json::Value {
        create_rsa256_jwk_set_with_kids(&[TEST_KEY_ID])
    }

    pub(crate) fn create_es256_jwk_set_response() -> serde_json::Value {
        let pk = crate::credentials::tests::ES256_PRIVATE_KEY.public_key();
        let encoded_point = pk.to_sec1_point(false);
        serde_json::json!({
            "keys": [
                {
                    "kid": TEST_KEY_ID,
                    "use": "sig",
                    "kty": "EC",
                    "crv": "P-256",
                    "x": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(encoded_point.x().unwrap()),
                    "y": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(encoded_point.y().unwrap()),
                    "alg": "ES256"
                }
            ]
        })
    }

    #[tokio::test]
    #[parallel]
    async fn test_get_or_load_cert_success() -> TestResult {
        let server = Server::run();
        let response = create_rsa256_jwk_set_response();
        server.expect(
            Expectation::matching(all_of![request::path("/certs"),])
                .times(1)
                .respond_with(json_encoded(response.clone())),
        );

        let client = JwkClient::new();
        let jwks_url = format!("http://{}/certs", server.addr());

        // First call, should fetch from URL
        let _key = client
            .get_or_load_cert(
                TEST_KEY_ID.to_string(),
                Algorithm::RS256,
                Some(jwks_url.clone()),
            )
            .await?;

        // Second call, should use cache
        let _key = client
            .get_or_load_cert(
                TEST_KEY_ID.to_string(),
                Algorithm::RS256,
                Some(jwks_url.clone()),
            )
            .await?;

        // Cached RS256 JWK must reject a mismatched token algorithm.
        let err = client
            .get_or_load_cert(TEST_KEY_ID.to_string(), Algorithm::ES256, Some(jwks_url))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("does not match token algorithm"),
            "{err:?}"
        );

        Ok(())
    }

    #[tokio::test]
    #[parallel]
    async fn test_get_or_load_cert_concurrent_loads() -> TestResult {
        let server = Server::run();
        let response = create_rsa256_jwk_set_response();
        // The delay keeps the first fetch in flight while the second call runs. Each call may
        // fetch: neither finds the key cached when it starts.
        server.expect(
            Expectation::matching(all_of![request::path("/certs"),])
                .times(1..=2)
                .respond_with(httptest::responders::delay_and_then(
                    Duration::from_millis(100),
                    json_encoded(response),
                )),
        );

        let client = JwkClient::new();
        let jwks_url = format!("http://{}/certs", server.addr());

        let (first, second) = tokio::join!(
            client.get_or_load_cert(
                TEST_KEY_ID.to_string(),
                Algorithm::RS256,
                Some(jwks_url.clone()),
            ),
            client.get_or_load_cert(TEST_KEY_ID.to_string(), Algorithm::RS256, Some(jwks_url)),
        );
        first?;
        second?;

        Ok(())
    }

    #[tokio::test]
    #[parallel]
    async fn test_get_or_load_cert_kid_not_found() -> TestResult {
        let server = Server::run();
        let response = create_rsa256_jwk_set_response();
        server.expect(
            Expectation::matching(all_of![request::path("/certs"),])
                .times(1)
                .respond_with(json_encoded(response.clone())),
        );

        let client = JwkClient::new();
        let jwks_url = format!("http://{}/certs", server.addr());

        let result = client
            .get_or_load_cert("unknown-kid".to_string(), Algorithm::RS256, Some(jwks_url))
            .await;

        assert!(result.is_err(), "{result:?}");
        let err = result.unwrap_err();
        assert!(
            err.to_string()
                .contains("JWKS did not contain a matching `kid`")
        );

        Ok(())
    }

    #[tokio::test]
    #[parallel]
    async fn test_get_or_load_cert_fetch_error() -> TestResult {
        let server = Server::run();
        server.expect(
            Expectation::matching(all_of![request::path("/certs"),])
                .times(1)
                .respond_with(httptest::responders::status_code(500)),
        );

        let client = JwkClient::new();
        let jwks_url = format!("http://{}/certs", server.addr());

        let result = client
            .get_or_load_cert(TEST_KEY_ID.to_string(), Algorithm::RS256, Some(jwks_url))
            .await;

        assert!(result.is_err(), "{result:?}");
        let err = result.unwrap_err();
        assert!(err.to_string().contains("failed to fetch JWK set"));

        Ok(())
    }

    #[test]
    #[parallel]
    fn test_resolve_jwks_url() -> TestResult {
        let client = JwkClient::new();

        // Custom URL
        let url = "https://example.com/jwks".to_string();
        assert_eq!(
            client
                .resolve_jwks_url(Algorithm::RS256, Some(url.clone()))
                .unwrap(),
            url
        );
        assert_eq!(
            client
                .resolve_jwks_url(Algorithm::ES256, Some(url.clone()))
                .unwrap(),
            url
        );

        // Default for RS256
        assert_eq!(
            client.resolve_jwks_url(Algorithm::RS256, None).unwrap(),
            OAUTH2_JWK_URL
        );

        // Default for ES256
        assert_eq!(
            client.resolve_jwks_url(Algorithm::ES256, None).unwrap(),
            IAP_JWK_URL
        );

        // Unsupported algorithm (with or without custom URL)
        let result = client.resolve_jwks_url(Algorithm::HS256, None);
        assert!(result.is_err(), "{result:?}");
        let result = client.resolve_jwks_url(Algorithm::HS256, Some(url));
        assert!(result.is_err(), "{result:?}");

        Ok(())
    }

    #[test]
    #[parallel]
    fn test_parse_jwk_validation() -> TestResult {
        let pub_cert = crate::credentials::tests::RSA_PRIVATE_KEY.to_public_key();
        let e = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(pub_cert.e().to_bytes_be());
        let n = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(pub_cert.n().to_bytes_be());

        // Symmetric HMAC key rejected.
        let sym: Jwk = serde_json::from_value(serde_json::json!({
            "kid": "sym", "kty": "oct", "alg": "HS256",
            "k": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"secret"),
        }))?;
        assert!(
            parse_jwk(&sym)
                .unwrap_err()
                .to_string()
                .contains("key family")
        );

        // Explicit non-signature `use` rejected.
        let enc: Jwk = serde_json::from_value(serde_json::json!({
            "kid": "enc", "kty": "RSA", "use": "enc", "alg": "RS256", "e": e, "n": n,
        }))?;
        assert!(
            parse_jwk(&enc)
                .unwrap_err()
                .to_string()
                .contains("public key use")
        );

        // Mismatched `alg` rejected on decoding_key().
        let rs384: Jwk = serde_json::from_value(serde_json::json!({
            "kid": "rs384", "kty": "RSA", "use": "sig", "alg": "RS384", "e": e, "n": n,
        }))?;
        let err = parse_jwk(&rs384)?
            .decoding_key(Algorithm::RS256)
            .unwrap_err();
        assert!(
            err.to_string().contains("does not match token algorithm"),
            "{err:?}"
        );

        // Omitted `use` accepted.
        let no_use: Jwk = serde_json::from_value(serde_json::json!({
            "kid": "ok", "kty": "RSA", "alg": "RS256", "e": e, "n": n,
        }))?;
        parse_jwk(&no_use)?.decoding_key(Algorithm::RS256)?;

        Ok(())
    }

    #[tokio::test]
    #[parallel]
    async fn test_get_or_load_cert_cache_expiration() -> TestResult {
        let server = Server::run();
        let response = create_rsa256_jwk_set_response();
        server.expect(
            Expectation::matching(all_of![request::path("/certs"),])
                .times(2)
                .respond_with(json_encoded(response.clone())),
        );

        let client = JwkClient::with_ttl(Duration::from_millis(150));
        let jwks_url = format!("http://{}/certs", server.addr());

        // First call fetches and initializes the shared HTTP client.
        let _key = client
            .get_or_load_cert(
                TEST_KEY_ID.to_string(),
                Algorithm::RS256,
                Some(jwks_url.clone()),
            )
            .await?;
        let first_client = client.http_client.get().unwrap() as *const reqwest::Client;

        // Second call uses cache.
        let _key = client
            .get_or_load_cert(
                TEST_KEY_ID.to_string(),
                Algorithm::RS256,
                Some(jwks_url.clone()),
            )
            .await?;

        // Wait for cache expiry; next call refetches using the same reqwest::Client.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let _key = client
            .get_or_load_cert(TEST_KEY_ID.to_string(), Algorithm::RS256, Some(jwks_url))
            .await?;
        assert_eq!(
            first_client,
            client.http_client.get().unwrap() as *const reqwest::Client
        );

        Ok(())
    }

    #[tokio::test]
    #[parallel]
    async fn test_get_or_load_cert_es256_success() -> TestResult {
        let server = Server::run();
        let response = create_es256_jwk_set_response();
        server.expect(
            Expectation::matching(all_of![request::path("/certs"),])
                .times(1)
                .respond_with(json_encoded(response.clone())),
        );

        let client = JwkClient::new();
        let jwks_url = format!("http://{}/certs", server.addr());

        // First call, should fetch from URL
        let _key = client
            .get_or_load_cert(
                TEST_KEY_ID.to_string(),
                Algorithm::ES256,
                Some(jwks_url.clone()),
            )
            .await?;

        // Second call, should use cache
        let _key = client
            .get_or_load_cert(TEST_KEY_ID.to_string(), Algorithm::ES256, Some(jwks_url))
            .await?;

        Ok(())
    }

    #[tokio::test]
    #[parallel]
    async fn test_get_or_load_cert_redirect_and_retry() -> TestResult {
        let trap = Server::run();
        trap.expect(
            Expectation::matching(request::path("/trap"))
                .times(0)
                .respond_with(status_code(200)),
        );
        let server = Server::run();
        server.expect(
            Expectation::matching(request::path("/redirect"))
                .times(1)
                .respond_with(
                    status_code(302)
                        .insert_header("Location", format!("http://{}/trap", trap.addr())),
                ),
        );
        server.expect(
            Expectation::matching(request::path("/flaky"))
                .times(3)
                .respond_with(cycle![
                    status_code(503),
                    status_code(429),
                    json_encoded(create_rsa256_jwk_set_response()),
                ]),
        );
        server.expect(
            Expectation::matching(request::path("/down"))
                .times(3)
                .respond_with(status_code(503)),
        );

        let client = JwkClient::new().with_fast_retries();
        let get = |path| {
            let u = format!("http://{}/{path}", server.addr());
            let c = client.clone();
            async move {
                c.get_or_load_cert(TEST_KEY_ID.to_string(), Algorithm::RS256, Some(u))
                    .await
            }
        };

        assert!(!get("redirect").await.unwrap_err().is_transient());
        get("flaky").await?;
        assert!(get("down").await.unwrap_err().is_transient());
        Ok(())
    }

    #[test_case(None; "stalled headers")]
    #[test_case(Some(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{\"keys\":["); "stalled body")]
    #[tokio::test]
    async fn test_get_or_load_cert_timeout_retries(partial: Option<&'static [u8]>) -> TestResult {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/certs", listener.local_addr()?);
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = attempts.clone();
        let task = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                if let Some(bytes) = partial {
                    let mut buf = [0u8; 1024];
                    if stream.readable().await.is_ok() {
                        let _ = stream.try_read(&mut buf);
                    }
                    if stream.writable().await.is_ok() {
                        let _ = stream.try_write(bytes);
                    }
                }
                held.push(stream);
            }
        });

        let mut client = JwkClient::new().with_fast_retries();
        client.request_timeout = Duration::from_millis(100);
        let err = client
            .get_or_load_cert(TEST_KEY_ID.to_string(), Algorithm::RS256, Some(url))
            .await
            .unwrap_err();
        task.abort();

        assert!(err.is_transient(), "{err:?}");
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            DEFAULT_RETRY_ATTEMPTS as usize
        );
        Ok(())
    }

    #[test_case(&[], None, Duration::from_secs(3600); "default")]
    #[test_case(&["public, max-age=22471, must-revalidate"], None, Duration::from_secs(22471); "max-age")]
    #[test_case(&["public, s-maxage=600, max-age=300"], None, Duration::from_secs(300); "ignores s-maxage")]
    #[test_case(&["MAX-AGE=\"120\""], None, Duration::from_secs(120); "quoted")]
    #[test_case(&["no-store, max-age=3600"], None, Duration::ZERO; "no-store")]
    #[test_case(&["max-age=3600, no-cache"], None, Duration::ZERO; "no-cache")]
    #[test_case(&["max-age=100"], Some("40"), Duration::from_secs(60); "subtracts age")]
    #[test_case(&["max-age=18446744073709551615"], None, MAX_CACHE_TTL; "clamps max")]
    #[test_case(&["max-age=invalid"], None, Duration::from_secs(3600); "invalid")]
    #[parallel]
    fn test_parse_cache_ttl(values: &[&str], age: Option<&str>, expected: Duration) {
        let mut headers = http::HeaderMap::new();
        for v in values {
            headers.append(reqwest::header::CACHE_CONTROL, v.parse().unwrap());
        }
        if let Some(a) = age {
            headers.insert(reqwest::header::AGE, a.parse().unwrap());
        }
        assert_eq!(
            parse_cache_ttl(&headers, Duration::from_secs(3600)),
            expected
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_unknown_kid_cooldown_paused_time() -> TestResult {
        let jwk_set: JwkSet = serde_json::from_value(create_rsa256_jwk_set_response())?;
        let keys = jwk_set
            .keys
            .iter()
            .filter_map(|j| Some((j.common.key_id.clone()?, parse_jwk(j).ok()?)))
            .collect();
        let now = Instant::now();
        let entry = CachedJwkSet {
            keys,
            expires_at: now, // `no-cache` / `max-age=0`
            fetched_at: now,
        };
        let lookup = |kid| {
            lookup_cache_entry(
                &entry,
                kid,
                Algorithm::RS256,
                Instant::now(),
                DEFAULT_UNKNOWN_KID_COOLDOWN,
            )
        };
        assert!(lookup(TEST_KEY_ID).is_none());
        assert!(lookup("unknown").is_some_and(|r| r.is_err()));
        tokio::time::advance(Duration::from_secs(59)).await;
        assert!(lookup("unknown").is_some_and(|r| r.is_err()));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(lookup("unknown").is_none());
        Ok(())
    }

    #[tokio::test]
    #[parallel]
    async fn test_cache_control_unknown_kid_throttle_and_rotation() -> TestResult {
        let server = Server::run();
        let initial = serde_json::to_string(&create_rsa256_jwk_set_with_kids(&[TEST_KEY_ID]))?;
        let rotated = serde_json::to_string(&create_rsa256_jwk_set_with_kids(&[
            TEST_KEY_ID,
            "rotated-kid",
        ]))?;
        let no_cache = |body: String| {
            status_code(200)
                .insert_header("Content-Type", "application/json")
                .insert_header("Cache-Control", "no-cache")
                .body(body)
        };
        server.expect(
            Expectation::matching(request::path("/certs"))
                .times(3)
                .respond_with(cycle![
                    no_cache(initial.clone()),
                    no_cache(initial),
                    no_cache(rotated)
                ]),
        );

        let mut client = JwkClient::new();
        client.unknown_kid_cooldown = Duration::from_millis(150);
        let url = format!("http://{}/certs", server.addr());

        // Fetch #1 populates cache with `no-cache` (ttl == 0); unknown kids stay throttled.
        client
            .get_or_load_cert(TEST_KEY_ID.to_string(), Algorithm::RS256, Some(url.clone()))
            .await?;
        for kid in ["unknown-1", "unknown-2"] {
            let err = client
                .get_or_load_cert(kid.to_string(), Algorithm::RS256, Some(url.clone()))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("matching `kid`"), "{err:?}");
        }
        // Known kid still revalidates (Fetch #2); rotated kid succeeds after cooldown (Fetch #3).
        client
            .get_or_load_cert(TEST_KEY_ID.to_string(), Algorithm::RS256, Some(url.clone()))
            .await?;
        tokio::time::sleep(Duration::from_millis(200)).await;
        client
            .get_or_load_cert("rotated-kid".to_string(), Algorithm::RS256, Some(url))
            .await?;
        Ok(())
    }
}
