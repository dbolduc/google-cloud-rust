// Copyright 2026 Google LLC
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

use crate::errors::CredentialsError;
use crate::token::Token;
use google_cloud_gax::backoff_policy::BackoffPolicyArg;
use google_cloud_gax::error::Error as GaxError;
use google_cloud_gax::exponential_backoff::ExponentialBackoff;
use google_cloud_gax::retry_loop_internal::retry_loop;
use google_cloud_gax::retry_policy::{NeverRetry, RetryPolicyArg};
use google_cloud_gax::retry_throttler::{
    AdaptiveThrottler, RetryThrottlerArg, SharedRetryThrottler,
};
use reqwest::{Client as ReqwestClient, RequestBuilder};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

/// A client for GCP Compute Engine Metadata Service (MDS).
#[derive(Clone, Debug)]
pub(crate) struct Client {
    endpoint: String,
    /// True if the endpoint was NOT overridden by env var or constructor arg.
    pub(crate) is_default_endpoint: bool,
    retry_config: RetryConfig,
    http_client: ReqwestClient,
}

#[derive(Clone, Debug, PartialEq, serde::Deserialize, serde::Serialize)]
pub(crate) struct MDSTokenResponse {
    pub(crate) access_token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) expires_in: Option<u64>,
    pub(crate) token_type: String,
}

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const INVALID_METADATA_FLAVOR_MSG: &str =
    "response missing or invalid Metadata-Flavor: Google header";

impl Client {
    /// Creates a new client for the Metadata Service.
    pub(crate) fn new(endpoint_override: Option<String>) -> Self {
        Self::new_with_timeouts(
            endpoint_override,
            DEFAULT_CONNECT_TIMEOUT,
            DEFAULT_REQUEST_TIMEOUT,
        )
    }

    fn new_with_timeouts(
        endpoint_override: Option<String>,
        connect_timeout: Duration,
        request_timeout: Duration,
    ) -> Self {
        let (endpoint, is_default_endpoint) = Self::resolve_endpoint(endpoint_override);
        let endpoint = endpoint.trim_end_matches('/').to_string();
        // Reuse a single HTTP client configured to bypass environment proxies (so link-local
        // metadata traffic is never routed through HTTP_PROXY/ALL_PROXY), disable redirects,
        // and bound connect/request durations so stalled endpoints do not hang indefinitely.
        let http_client = ReqwestClient::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(connect_timeout)
            .timeout(request_timeout)
            .build()
            .expect("statically configured MDS HTTP client builder should not fail");

        Self {
            endpoint,
            is_default_endpoint,
            retry_config: Default::default(),
            http_client,
        }
    }

    /// Determine the endpoint and whether it was overridden
    fn resolve_endpoint(endpoint_override: Option<String>) -> (String, bool) {
        if let Ok(host) = std::env::var(super::GCE_METADATA_HOST_ENV_VAR) {
            // Check GCE_METADATA_HOST environment variable first
            (format!("http://{host}"), false)
        } else if let Some(e) = endpoint_override {
            // Else, check if an endpoint was provided to the mds::Builder
            (e, false)
        } else {
            // Else, use the default metadata root
            (super::METADATA_ROOT.to_string(), true)
        }
    }

    /// Creates a GET request to the MDS service with the correct headers.
    fn get(&self, path: &str) -> RequestBuilder {
        let url = format!("{}{}", self.endpoint, path);
        self.http_client
            .get(url)
            .header(super::METADATA_FLAVOR, super::METADATA_FLAVOR_VALUE)
    }

    /// Fetches an access token for the default service account.
    pub(crate) fn access_token(&self, scopes: Option<Vec<String>>) -> AccessTokenRequest {
        AccessTokenRequest {
            client: self.clone(),
            scopes,
        }
    }

    /// Fetches an ID token for the default service account.
    /// Used by idtoken feature.
    #[cfg(feature = "idtoken")]
    pub(crate) fn id_token(
        &self,
        target_audience: &str,
        format: Option<String>,
        licenses: Option<String>,
    ) -> IdTokenRequest {
        IdTokenRequest {
            client: self.clone(),
            target_audience: target_audience.to_string(),
            format,
            licenses,
        }
    }

    /// Fetches the email address of the service account from the Metadata Service.
    pub(crate) fn email(&self) -> EmailRequest {
        EmailRequest {
            client: self.clone(),
        }
    }

    /// Fetches the universe domain from the Metadata Service.
    pub(crate) fn universe_domain(&self) -> UniverseDomainRequest {
        UniverseDomainRequest {
            client: self.clone(),
        }
    }

    async fn send(
        self,
        request: reqwest::RequestBuilder,
        error_message: &'static str,
    ) -> crate::Result<reqwest::Response> {
        let sleep = async |d| tokio::time::sleep(d).await;

        let error_message_str = error_message.to_string().clone();
        let response = retry_loop(
            async move |_| {
                let req = request
                    .try_clone()
                    .expect("client libraries only create builders where `try_clone()` succeeds");
                let response = req.send().await.map_err(Self::map_send_error)?;

                let response =
                    Self::check_response_status(response, error_message_str.clone()).await?;

                Ok(response)
            },
            sleep,
            true, // GET requests are idempotent
            self.retry_config.retry_throttler,
            self.retry_config.retry_policy.into(),
            self.retry_config.backoff_policy.into(),
        )
        .await
        .map_err(|e| crate::errors::from_gax_error(e, error_message))?;

        if !has_google_metadata_flavor(response.headers()) {
            return Err(CredentialsError::from_msg(
                false,
                format!("{error_message}: {INVALID_METADATA_FLAVOR_MSG}"),
            ));
        }

        Ok(response)
    }

    fn map_send_error(err: reqwest::Error) -> GaxError {
        if err.is_connect() {
            GaxError::connect(err)
        } else if err.is_timeout() {
            GaxError::timeout(err)
        } else {
            GaxError::io(err)
        }
    }

    async fn check_response_status(
        response: reqwest::Response,
        error_message: String,
    ) -> Result<reqwest::Response, GaxError> {
        let status = response.status();
        if !status.is_success() {
            let err_headers = response.headers().clone();
            let err_payload = response.bytes().await.map_err(Self::map_send_error)?;
            return Err(GaxError::http(
                status.as_u16(),
                err_headers,
                format!("{error_message} :{err_payload:?}").into(),
            ));
        }
        Ok(response)
    }
}

#[derive(Clone, Debug)]
struct RetryConfig {
    retry_policy: RetryPolicyArg,
    backoff_policy: BackoffPolicyArg,
    retry_throttler: SharedRetryThrottler,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            retry_policy: NeverRetry.into(),
            backoff_policy: ExponentialBackoff::default().into(),
            retry_throttler: Arc::new(Mutex::new(AdaptiveThrottler::default())),
        }
    }
}

impl RetryConfig {
    fn with_retry_policy(mut self, retry_policy: RetryPolicyArg) -> Self {
        self.retry_policy = retry_policy;
        self
    }

    fn with_backoff_policy(mut self, backoff_policy: BackoffPolicyArg) -> Self {
        self.backoff_policy = backoff_policy;
        self
    }

    fn with_retry_throttler(mut self, retry_throttler: RetryThrottlerArg) -> Self {
        self.retry_throttler = retry_throttler.into();
        self
    }
}

#[derive(Clone)]
pub(crate) struct AccessTokenRequest {
    client: Client,
    scopes: Option<Vec<String>>,
}

impl AccessTokenRequest {
    pub(crate) async fn send(self) -> crate::Result<Token> {
        let path = format!("{}/token", super::MDS_DEFAULT_URI);
        let request = self.client.get(&path);

        // Use the `scopes` option if set, otherwise let the MDS use the default
        // scopes.
        let scopes = self.scopes.as_ref().map(|v| v.join(","));
        let request = scopes
            .into_iter()
            .fold(request, |r, s| r.query(&[("scopes", s)]));

        let error_message = "failed to fetch access token";

        // If the connection to MDS was not successful, it is useful to retry when really
        // running on MDS environments and not useful if there is no MDS. We will mark the error
        // as retryable and let the retry policy determine whether to retry or not. Whenever we
        // define a default retry policy, we can skip retrying this case.
        let response = self.client.send(request, error_message).await?;

        let response = response.json::<MDSTokenResponse>().await.map_err(|e| {
            // Decoding errors are not transient. Typically they indicate a badly
            // configured MDS endpoint, or DNS redirecting the request to a random
            // server, e.g., ISPs that redirect unknown services to HTTP.
            CredentialsError::from_source(is_transient_body_error(&e), e)
        })?;

        Ok(Token {
            token: response.access_token,
            token_type: response.token_type,
            expires_at: response
                .expires_in
                .map(|d| Instant::now() + Duration::from_secs(d)),
            metadata: None,
        })
    }
}

#[cfg(feature = "idtoken")]
#[derive(Clone)]
pub(crate) struct IdTokenRequest {
    client: Client,
    target_audience: String,
    format: Option<String>,
    licenses: Option<String>,
}

#[cfg(feature = "idtoken")]
impl IdTokenRequest {
    pub(crate) async fn send(self) -> crate::Result<String> {
        let path = format!("{}/identity", super::MDS_DEFAULT_URI);
        let request = self
            .client
            .get(&path)
            .query(&[("audience", &self.target_audience)]);
        let request = self.format.iter().fold(request, |builder, format| {
            builder.query(&[("format", format)])
        });
        let request = self.licenses.iter().fold(request, |builder, licenses| {
            builder.query(&[("licenses", licenses)])
        });

        let error_message = "failed to fetch id token";
        let response = self.client.send(request, error_message).await?;

        let token = response
            .text()
            .await
            .map_err(|e| CredentialsError::from_source(is_transient_body_error(&e), e))?;

        Ok(token)
    }
}

#[derive(Clone)]
pub(crate) struct EmailRequest {
    client: Client,
}

impl EmailRequest {
    pub(crate) async fn send(self) -> crate::Result<String> {
        let path = format!("{}/email", super::MDS_DEFAULT_URI);
        let request = self.client.get(&path);
        let error_message = "failed to fetch email";

        let response = self.client.send(request, error_message).await?;

        let email = response
            .text()
            .await
            .map_err(|e| CredentialsError::from_source(is_transient_body_error(&e), e))?;

        Ok(email)
    }
}

#[derive(Clone)]
pub(crate) struct UniverseDomainRequest {
    client: Client,
}

impl UniverseDomainRequest {
    pub(crate) fn with_retry_policy(mut self, retry_policy: RetryPolicyArg) -> Self {
        self.client.retry_config = self.client.retry_config.with_retry_policy(retry_policy);
        self
    }

    pub(crate) fn with_backoff_policy(mut self, backoff_policy: BackoffPolicyArg) -> Self {
        self.client.retry_config = self.client.retry_config.with_backoff_policy(backoff_policy);
        self
    }

    pub(crate) fn with_retry_throttler(mut self, retry_throttler: RetryThrottlerArg) -> Self {
        self.client.retry_config = self
            .client
            .retry_config
            .with_retry_throttler(retry_throttler);
        self
    }

    pub(crate) async fn send(self) -> crate::Result<String> {
        let path = super::MDS_UNIVERSE_DOMAIN_URI;
        let request = self.client.get(path);
        let error_message = "failed to fetch universe domain";

        let response = match self.client.send(request, error_message).await {
            Ok(response) => response,
            Err(e) if is_not_found(&e) => {
                if has_google_metadata_flavor_error(&e) {
                    return Ok(crate::constants::DEFAULT_UNIVERSE_DOMAIN.to_string());
                }
                return Err(CredentialsError::new(
                    false,
                    format!("{error_message}: {INVALID_METADATA_FLAVOR_MSG}"),
                    e,
                ));
            }
            Err(e) => return Err(e),
        };

        let universe_domain = response
            .text()
            .await
            .map_err(|e| CredentialsError::from_source(is_transient_body_error(&e), e))?;

        let universe_domain = universe_domain.trim();
        if universe_domain.is_empty() {
            return Err(CredentialsError::from_msg(
                false,
                "failed to fetch universe domain: metadata server returned empty response",
            ));
        }

        Ok(universe_domain.to_string())
    }
}

fn is_transient_body_error(err: &reqwest::Error) -> bool {
    use std::error::Error as _;
    if err.is_timeout() || !err.is_decode() {
        return true;
    }
    // reqwest wraps body transport errors (such as timeouts or dropped connections)
    // in a decode error whose source is a `reqwest::Error` with `is_body() == true`.
    err.source()
        .and_then(|s| s.downcast_ref::<reqwest::Error>())
        .is_some_and(|e| e.is_body())
}

fn has_google_metadata_flavor(headers: &http::HeaderMap) -> bool {
    let mut values = headers.get_all(super::METADATA_FLAVOR).iter();
    values
        .next()
        .is_some_and(|v| v == super::METADATA_FLAVOR_VALUE)
        && values.all(|v| v == super::METADATA_FLAVOR_VALUE)
}

fn gax_error_source(err: &CredentialsError) -> Option<&GaxError> {
    use std::error::Error as _;
    err.source().and_then(|s| s.downcast_ref::<GaxError>())
}

fn is_not_found(err: &CredentialsError) -> bool {
    gax_error_source(err).and_then(|e| e.http_status_code())
        == Some(reqwest::StatusCode::NOT_FOUND.as_u16())
}

fn has_google_metadata_flavor_error(err: &CredentialsError) -> bool {
    gax_error_source(err)
        .and_then(|e| e.http_headers())
        .is_some_and(has_google_metadata_flavor)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::tests::{
        find_source_error, get_mock_auth_retry_policy, get_mock_backoff_policy,
        get_mock_retry_throttler,
    };
    use crate::mds::test_helpers::{mds_json, mds_status};
    use crate::mds::{MDS_DEFAULT_URI, MDS_UNIVERSE_DOMAIN_URI};
    use google_cloud_gax::retry_policy::{Aip194Strict, RetryPolicyExt};
    use httptest::{Expectation, Server, matchers::*, responders::*};
    use scoped_env::ScopedEnv;
    use serial_test::{parallel, serial};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    type TestResult = anyhow::Result<()>;

    #[tokio::test]
    #[parallel]
    async fn test_access_token_success() -> TestResult {
        let server = Server::run();
        let client = Client::new(Some(format!("http://{}", server.addr())));
        let response = MDSTokenResponse {
            access_token: "test-token".to_string(),
            expires_in: Some(3600),
            token_type: "Bearer".to_string(),
        };

        server.expect(
            Expectation::matching(all_of![
                request::method("GET"),
                request::path(format!("{}/token", MDS_DEFAULT_URI)),
                request::headers(contains(("metadata-flavor", "Google"))),
                request::query(url_decoded(contains((
                    "scopes",
                    "scope1,scope2".to_string()
                )))),
            ])
            .respond_with(mds_json(&response)),
        );

        let token = client
            .access_token(Some(vec!["scope1".to_string(), "scope2".to_string()]))
            .send()
            .await?;
        assert_eq!(token.token, "test-token");
        assert_eq!(token.token_type, "Bearer");

        Ok(())
    }

    #[tokio::test]
    #[parallel]
    async fn test_access_token_failure() {
        let server = Server::run();
        let client = Client::new(Some(format!("http://{}", server.addr())));

        server.expect(
            Expectation::matching(all_of![
                request::method("GET"),
                request::path(format!("{}/token", MDS_DEFAULT_URI)),
                request::headers(contains(("metadata-flavor", "Google"))),
            ])
            .respond_with(mds_status(404).body("Not Found")),
        );

        let err = client.access_token(None).send().await.unwrap_err();
        assert!(err.to_string().contains("failed to fetch access token"));
    }

    #[tokio::test]
    #[parallel]
    #[cfg(feature = "idtoken")]
    async fn test_id_token_success() -> TestResult {
        let server = Server::run();
        let client = Client::new(Some(format!("http://{}", server.addr())));

        server.expect(
            Expectation::matching(all_of![
                request::method("GET"),
                request::path(format!("{}/identity", MDS_DEFAULT_URI)),
                request::query(url_decoded(contains(("audience", "test-aud".to_string())))),
                request::query(url_decoded(contains(("format", "full".to_string())))),
                request::query(url_decoded(contains(("licenses", "TRUE".to_string())))),
            ])
            .respond_with(mds_status(200).body("test-id-token")),
        );

        let token = client
            .id_token(
                "test-aud",
                Some("full".to_string()),
                Some("TRUE".to_string()),
            )
            .send()
            .await?;
        assert_eq!(token, "test-id-token");

        Ok(())
    }

    #[tokio::test]
    #[parallel]
    #[cfg(feature = "idtoken")]
    async fn test_id_token_failure() {
        let server = Server::run();
        let client = Client::new(Some(format!("http://{}", server.addr())));

        server.expect(
            Expectation::matching(all_of![
                request::method("GET"),
                request::path(format!("{}/identity", MDS_DEFAULT_URI)),
            ])
            .respond_with(mds_status(404).body("Not Found")),
        );

        let err = client
            .id_token("test-aud", None, None)
            .send()
            .await
            .unwrap_err();
        assert!(err.to_string().contains("failed to fetch id token"));
    }

    #[tokio::test]
    #[parallel]
    async fn test_email_success() -> TestResult {
        let server = Server::run();
        let client = Client::new(Some(format!("http://{}", server.addr())));

        server.expect(
            Expectation::matching(all_of![
                request::method("GET"),
                request::path(format!("{}/email", MDS_DEFAULT_URI)),
            ])
            .respond_with(mds_status(200).body("test@example.com")),
        );

        let email = client.email().send().await?;
        assert_eq!(email, "test@example.com");

        Ok(())
    }

    #[tokio::test]
    #[parallel]
    async fn test_email_failure() {
        let server = Server::run();
        let client = Client::new(Some(format!("http://{}", server.addr())));

        server.expect(
            Expectation::matching(all_of![
                request::method("GET"),
                request::path(format!("{}/email", MDS_DEFAULT_URI)),
            ])
            .respond_with(mds_status(404).body("Not Found")),
        );

        let err = client.email().send().await.unwrap_err();
        assert!(err.to_string().contains("failed to fetch email"));
    }

    #[tokio::test]
    #[parallel]
    async fn test_universe_domain_success() -> TestResult {
        let server = Server::run();
        let client = Client::new(Some(format!("http://{}", server.addr())));

        server.expect(
            Expectation::matching(all_of![
                request::method("GET"),
                request::path(MDS_UNIVERSE_DOMAIN_URI),
            ])
            .respond_with(mds_status(200).body("my-universe-domain.com")),
        );

        let domain = client.universe_domain().send().await?;
        assert_eq!(domain, "my-universe-domain.com");

        Ok(())
    }

    #[tokio::test]
    #[parallel]
    async fn test_universe_domain_not_found() -> TestResult {
        let server = Server::run();
        let client = Client::new(Some(format!("http://{}", server.addr())));

        server.expect(
            Expectation::matching(all_of![
                request::method("GET"),
                request::path(MDS_UNIVERSE_DOMAIN_URI),
            ])
            .respond_with(mds_status(404).body("Not Found")),
        );

        let domain = client.universe_domain().send().await?;
        assert_eq!(domain, crate::constants::DEFAULT_UNIVERSE_DOMAIN);

        Ok(())
    }

    #[tokio::test]
    #[parallel]
    async fn test_universe_domain_failure() {
        for (status, body, expected_transient) in [
            (500, "Internal Server Error", true),
            (403, "Forbidden", false),
            (200, "", false),
            (200, "   \n\t  ", false),
        ] {
            let server = Server::run();
            let client = Client::new(Some(format!("http://{}", server.addr())));

            server.expect(
                Expectation::matching(all_of![
                    request::method("GET"),
                    request::path(MDS_UNIVERSE_DOMAIN_URI),
                ])
                .respond_with(mds_status(status).body(body)),
            );

            let err = client.universe_domain().send().await.unwrap_err();
            assert!(
                err.to_string().contains("failed to fetch universe domain"),
                "status={status}, body={body:?}: {err:?}"
            );
            if status == 200 {
                assert!(
                    err.to_string().contains("empty response"),
                    "status={status}, body={body:?}: {err:?}"
                );
            }
            assert_eq!(
                err.is_transient(),
                expected_transient,
                "status={status}, body={body:?}: {err:?}"
            );
        }
    }

    #[test]
    #[parallel]
    fn test_resolve_endpoint_default() {
        let client = Client::new(None);
        assert_eq!(client.endpoint, "http://metadata.google.internal");
    }

    #[test]
    #[parallel]
    fn test_resolve_endpoint_override() {
        let client = Client::new(Some("http://custom.endpoint".to_string()));
        assert_eq!(client.endpoint, "http://custom.endpoint");
    }

    #[test]
    #[serial]
    fn test_resolve_endpoint_env_var() {
        let _s = ScopedEnv::set(super::super::GCE_METADATA_HOST_ENV_VAR, "env.var.host");
        let client = Client::new(None);
        assert_eq!(client.endpoint, "http://env.var.host");
    }

    #[test]
    #[serial]
    fn test_resolve_endpoint_priority() {
        let _s = ScopedEnv::set(super::super::GCE_METADATA_HOST_ENV_VAR, "env.priority.host");
        // Env var should take precedence over constructor argument
        let client = Client::new(Some("http://custom.endpoint".to_string()));
        assert_eq!(client.endpoint, "http://env.priority.host");
    }

    #[tokio::test]
    #[parallel]
    async fn test_universe_domain_retry_success() -> TestResult {
        let server = Server::run();
        let client = Client::new(Some(format!("http://{}", server.addr())));

        // First request fails, second succeeds
        let responses: Vec<Box<dyn Responder>> = vec![
            Box::new(status_code(500)),
            Box::new(mds_status(200).body("my-universe-domain.com")),
        ];
        server.expect(
            Expectation::matching(all_of![
                request::method("GET"),
                request::path(MDS_UNIVERSE_DOMAIN_URI),
            ])
            .times(2)
            .respond_with(cycle(responses)),
        );

        let domain = client
            .universe_domain()
            .with_retry_policy(get_mock_auth_retry_policy(2).into())
            .with_backoff_policy(get_mock_backoff_policy().into())
            .with_retry_throttler(get_mock_retry_throttler().into())
            .send()
            .await?;

        assert_eq!(domain, "my-universe-domain.com");

        Ok(())
    }

    #[tokio::test]
    #[parallel]
    async fn test_universe_domain_retry_failure() -> TestResult {
        let server = Server::run();
        let client = Client::new(Some(format!("http://{}", server.addr())));

        // All requests fail
        server.expect(
            Expectation::matching(all_of![
                request::method("GET"),
                request::path(MDS_UNIVERSE_DOMAIN_URI),
            ])
            .times(2)
            .respond_with(status_code(500)),
        );

        let err = client
            .universe_domain()
            .with_retry_policy(get_mock_auth_retry_policy(2).into())
            .with_backoff_policy(get_mock_backoff_policy().into())
            .with_retry_throttler(get_mock_retry_throttler().into())
            .send()
            .await
            .unwrap_err();

        assert!(err.to_string().contains("failed to fetch universe domain"));

        Ok(())
    }

    #[tokio::test]
    #[parallel]
    async fn test_does_not_follow_redirects() {
        let server = Server::run();
        let client = Client::new(Some(format!("http://{}", server.addr())));

        server.expect(
            Expectation::matching(all_of![
                request::method("GET"),
                request::path(format!("{}/token", MDS_DEFAULT_URI)),
            ])
            .respond_with(
                status_code(302).insert_header("Location", server.url("/redirected").to_string()),
            ),
        );

        let err = client.access_token(None).send().await.unwrap_err();
        assert!(err.to_string().contains("failed to fetch access token"));
    }

    #[tokio::test]
    #[parallel]
    async fn test_invalid_metadata_flavor_rejected() {
        let cases: &[&[(&str, &str)]] = &[
            &[],
            &[("Metadata-Flavor", "NotGoogle")],
            &[("Metadata-Flavor", "google")],
            &[
                ("Metadata-Flavor", "Google"),
                ("Metadata-Flavor", "NotGoogle"),
            ],
        ];
        for headers in cases {
            let server = Server::run();
            let client = Client::new(Some(format!("http://{}", server.addr())));
            let mut responder = status_code(200).body("test@example.com");
            for &(k, v) in *headers {
                responder = responder.append_header(k, v);
            }
            server.expect(
                Expectation::matching(request::path(format!("{MDS_DEFAULT_URI}/email")))
                    .times(1)
                    .respond_with(responder),
            );

            let err = client.email().send().await.unwrap_err();
            assert!(!err.is_transient(), "headers={headers:?}: {err:?}");
            assert!(
                err.to_string().contains("Metadata-Flavor: Google"),
                "headers={headers:?}: {err}"
            );
        }
    }

    #[tokio::test]
    #[parallel]
    async fn test_universe_domain_404_requires_metadata_flavor() {
        let cases: &[&[(&str, &str)]] = &[&[], &[("Metadata-Flavor", "NotGoogle")]];
        for headers in cases {
            let server = Server::run();
            let client = Client::new(Some(format!("http://{}", server.addr())));
            let mut responder = status_code(404).body("Not Found");
            for &(k, v) in *headers {
                responder = responder.append_header(k, v);
            }
            server.expect(
                Expectation::matching(request::path(MDS_UNIVERSE_DOMAIN_URI))
                    .times(1)
                    .respond_with(responder),
            );

            let err = client
                .universe_domain()
                .with_retry_policy(Aip194Strict.with_attempt_limit(3).into())
                .with_backoff_policy(get_mock_backoff_policy().into())
                .with_retry_throttler(get_mock_retry_throttler().into())
                .send()
                .await
                .unwrap_err();
            assert!(!err.is_transient(), "headers={headers:?}: {err:?}");
            assert!(
                err.to_string().contains("Metadata-Flavor: Google"),
                "headers={headers:?}: {err}"
            );
        }
    }

    #[tokio::test]
    #[parallel]
    async fn test_metadata_flavor_duplicate_google_accepted() -> TestResult {
        let server = Server::run();
        let client = Client::new(Some(format!("http://{}", server.addr())));
        server.expect(
            Expectation::matching(request::path(format!("{MDS_DEFAULT_URI}/email")))
                .times(1)
                .respond_with(
                    status_code(200)
                        .append_header("metadata-flavor", "Google")
                        .append_header("Metadata-Flavor", "Google")
                        .body("test@example.com"),
                ),
        );

        let email = client.email().send().await?;
        assert_eq!(email, "test@example.com");
        Ok(())
    }

    async fn spawn_stalled_server(
        first_prefix: &'static [u8],
        second_body: Option<&'static str>,
    ) -> anyhow::Result<(
        std::net::SocketAddr,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    )> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let mut stalled = None;
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                if !first_prefix.is_empty() {
                    let _ = socket.write_all(first_prefix).await;
                    let _ = socket.flush().await;
                }
                stalled = Some(socket);
            }
            if let Some(body) = second_body
                && let Ok((mut socket, _)) = listener.accept().await
            {
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nMetadata-Flavor: Google\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.flush().await;
            }
            let _ = done_rx.await;
            drop(stalled);
        });

        Ok((addr, done_tx, server))
    }

    #[tokio::test]
    #[parallel]
    async fn test_request_timeout_on_stalled_server() -> TestResult {
        let cases: &[(&[u8], bool)] = &[
            (b"", true),
            (
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 100\r\n\r\n",
                true,
            ),
            (
                b"HTTP/1.1 200 OK\r\nMetadata-Flavor: Google\r\nContent-Length: 100\r\n\r\n",
                false,
            ),
        ];

        for &(prefix, expect_gax_timeout) in cases {
            let (addr, done_tx, server) = spawn_stalled_server(prefix, None).await?;
            let client = Client::new_with_timeouts(
                Some(format!("http://{addr}")),
                Duration::from_millis(250),
                Duration::from_millis(250),
            );
            let err = client.email().send().await.unwrap_err();
            let _ = done_tx.send(());
            let _ = server.await;

            assert!(err.is_transient(), "{err:?}");
            if expect_gax_timeout {
                let gax_err = find_source_error::<GaxError>(&err).expect("should wrap GaxError");
                assert!(gax_err.is_timeout(), "{gax_err:?}");
            }
            let req_err =
                find_source_error::<reqwest::Error>(&err).expect("should wrap reqwest error");
            assert!(req_err.is_timeout(), "{req_err:?}");
        }

        Ok(())
    }

    #[tokio::test]
    #[parallel]
    async fn test_universe_domain_timeout_retries_and_succeeds() -> TestResult {
        let (addr, done_tx, server) =
            spawn_stalled_server(b"", Some("my-universe-domain.com")).await?;
        let client = Client::new_with_timeouts(
            Some(format!("http://{addr}")),
            Duration::from_millis(250),
            Duration::from_millis(250),
        );
        let domain = client
            .universe_domain()
            .with_retry_policy(
                Aip194Strict
                    .continue_on_client_timeout()
                    .with_attempt_limit(2)
                    .into(),
            )
            .with_backoff_policy(get_mock_backoff_policy().into())
            .with_retry_throttler(get_mock_retry_throttler().into())
            .send()
            .await?;
        let _ = done_tx.send(());
        let _ = server.await;

        assert_eq!(domain, "my-universe-domain.com");
        Ok(())
    }
}
