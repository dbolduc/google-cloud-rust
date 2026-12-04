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

use crate::constants::TRUST_BOUNDARY_HEADER;
use crate::credentials::EntityTag;
use crate::credentials::{
    AccessToken, AccessTokenCredentialsProvider, CacheableResource, CredentialsProvider, dynamic,
};
use crate::errors::CredentialsError;
use crate::mds::client::Client as MDSClient;
use crate::universe_domain::is_default_universe_domain;
use crate::{Result, errors};
use google_cloud_gax::Result as GaxResult;
use google_cloud_gax::backoff_policy::BackoffPolicy;
use google_cloud_gax::error::Error as GaxError;
use google_cloud_gax::exponential_backoff::{ExponentialBackoff, ExponentialBackoffBuilder};
use google_cloud_gax::retry_loop_internal::retry_loop;
use google_cloud_gax::retry_policy::{RetryPolicy, RetryPolicyExt};
use google_cloud_gax::retry_result::RetryResult;
use google_cloud_gax::retry_state::RetryState;
use google_cloud_gax::retry_throttler::{AdaptiveThrottler, SharedRetryThrottler};
use http::header::AUTHORIZATION;
use http::{Extensions, HeaderMap, HeaderValue, StatusCode};
use reqwest::Client;
use std::clone::Clone;
use std::fmt::Debug;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, Weak};
use tokio::sync::{Mutex, watch};
use tokio::time::{Duration, Instant, sleep, sleep_until};

const NO_OP_ENCODED_LOCATIONS: &str = "0x0";

// Hard TTL: 6 hours
const DEFAULT_TTL: Duration = Duration::from_secs(6 * 60 * 60);
// Proactive soft-refresh window: 1 hour before hard expiry (refresh at expireTime - 1h)
const REFRESH_SLACK: Duration = Duration::from_secs(60 * 60);
// Initial cooldown period after a failed lookup: 15 minutes
const INITIAL_COOLDOWN: Duration = Duration::from_secs(15 * 60);
// Maximum cooldown period after consecutive failed lookups: 6 hours
const MAX_COOLDOWN: Duration = Duration::from_secs(6 * 60 * 60);
// Total retry budget for a single lookup, including credential token fetch: 60 seconds
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
// Per-attempt timeout cap within the 60-second budget so stalled attempts can retry
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
struct AccessBoundary {
    /// A channel to keep track of the boundary state.
    /// - `None`: We haven't fetched anything yet (uninitialized).
    /// - `Some(...)`: We successfully talked to the IAM service or have a customer provided override.
    ///   These values come with a TTL so we know how long to keep them around.
    rx_header: watch::Receiver<(Option<BoundaryValue>, EntityTag)>,
    expired_tag: EntityTag,
    refresh_task: Option<tokio::task::AbortHandle>,
}

impl Drop for AccessBoundary {
    fn drop(&mut self) {
        if let Some(handle) = &self.refresh_task {
            handle.abort();
        }
    }
}

#[derive(Debug, Clone)]
struct BoundaryValue {
    /// This is an `Option` because the IAM service can signal that the
    /// given credential has no access boundary. In that case, we save it as `None`
    /// (along with the TTL in `expires_at`) so we don't repeatedly
    /// fetch a non-existent boundary.
    value: Option<String>,
    expires_at: Instant,
}

impl BoundaryValue {
    fn new(value: Option<String>) -> Self {
        Self {
            value,
            expires_at: Instant::now() + DEFAULT_TTL,
        }
    }

    fn is_valid_at(&self, now: Instant) -> bool {
        now < self.expires_at
    }

    fn soft_refresh_at(&self) -> Instant {
        self.expires_at
            .checked_sub(REFRESH_SLACK)
            .unwrap_or(self.expires_at)
    }
}

impl AccessBoundary {
    fn new<T>(provider: T) -> Self
    where
        T: AccessBoundaryProvider + 'static,
    {
        if !Self::is_enabled() {
            return Self::new_no_op();
        }
        Self::new_enabled(provider)
    }

    fn new_enabled<T>(provider: T) -> Self
    where
        T: AccessBoundaryProvider + 'static,
    {
        let (tx_header, rx_header) = watch::channel((None, EntityTag::new()));
        let handle = tokio::spawn(refresh_task(provider, tx_header, CooldownPolicy::default()))
            .abort_handle();
        Self {
            rx_header,
            expired_tag: EntityTag::new(),
            refresh_task: Some(handle),
        }
    }

    pub(crate) fn new_no_op() -> Self {
        let (_, rx_header) = watch::channel((None, EntityTag::new()));
        Self {
            rx_header,
            expired_tag: EntityTag::new(),
            refresh_task: None,
        }
    }
    fn is_enabled() -> bool {
        #[cfg(google_cloud_unstable_trust_boundaries)]
        {
            true
        }
        #[cfg(not(google_cloud_unstable_trust_boundaries))]
        {
            false
        }
    }

    fn latest_header_value_and_entity_tag(&self) -> (Option<String>, EntityTag) {
        let now = Instant::now();
        let (val, tag) = self.rx_header.borrow().clone();
        match val {
            Some(b) if !b.is_valid_at(now) => (None, self.expired_tag.clone()), // fail open if expired
            Some(b) => (b.value.filter(|v| v != NO_OP_ENCODED_LOCATIONS), tag),
            None => (None, tag),
        }
    }
}

/// A decorator for [crate::credentials::AccessTokenCredentialsProvider] with access boundary information.
#[derive(Clone, Debug)]
pub(crate) struct CredentialsWithAccessBoundary<T>
where
    T: dynamic::AccessTokenCredentialsProvider + 'static,
{
    access_boundary: Arc<AccessBoundary>,
    credentials: Arc<T>,
    cache: Arc<Mutex<EntityTagCache>>,
}

/// A cache designed to track cache validity for composite resources.
/// It maps a dynamically requested "outer" `EntityTag` to the "inner" `EntityTag`
/// provided by the underlying credentials layer, alongside a value that represents
/// the current properties injected by the composite layer. This is not generic
/// and is instead tailored to the access boundary use case, but later can be
/// reused.
#[derive(Debug)]
struct EntityTagCache {
    /// The `EntityTag` exposed to callers of this composite provider.
    tag: Option<EntityTag>,

    /// The `EntityTag` representing the state of the underlying inner credentials provider.
    creds_tag: Option<EntityTag>,
    /// The cached headers from the underlying provider.
    creds_data: Option<HeaderMap>,
    /// The `EntityTag` representing the state of the access boundary provider.
    boundary_tag: Option<EntityTag>,
    /// The injected state (in this case the current access boundary) tied to this cache entry.
    boundary_data: Option<Option<String>>,
}

impl EntityTagCache {
    fn new() -> Self {
        Self {
            tag: None,
            creds_data: None,
            creds_tag: None,
            boundary_tag: None,
            boundary_data: None,
        }
    }

    fn update_credentials(
        &mut self,
        tag: EntityTag,
        data: HeaderMap,
    ) -> Result<CacheableResource<HeaderMap>> {
        self.creds_tag = Some(tag);
        self.creds_data = Some(data);
        self.update_resource()
    }

    fn update_boundary(
        &mut self,
        tag: EntityTag,
        data: Option<String>,
    ) -> Result<CacheableResource<HeaderMap>> {
        self.boundary_tag = Some(tag);
        self.boundary_data = Some(data);
        self.update_resource()
    }

    fn update_both(
        &mut self,
        creds_tag: EntityTag,
        creds_data: HeaderMap,
        boundary_tag: EntityTag,
        boundary_data: Option<String>,
    ) -> Result<CacheableResource<HeaderMap>> {
        self.creds_tag = Some(creds_tag);
        self.creds_data = Some(creds_data);
        self.boundary_tag = Some(boundary_tag);
        self.boundary_data = Some(boundary_data);
        self.update_resource()
    }

    fn update_resource(&mut self) -> Result<CacheableResource<HeaderMap>> {
        let new = EntityTag::new();
        self.tag = Some(new.clone());
        Ok(CacheableResource::New {
            entity_tag: new,
            data: self.combine()?,
        })
    }

    fn combine(&self) -> Result<HeaderMap> {
        let mut headers = self
            .creds_data
            .clone()
            .expect("credentials returned NotModified when no data was cached");
        if let Some(Some(value)) = &self.boundary_data {
            headers.insert(
                TRUST_BOUNDARY_HEADER,
                HeaderValue::from_str(value).map_err(errors::non_retryable)?,
            );
        }
        Ok(headers)
    }
}

impl<T> CredentialsWithAccessBoundary<T>
where
    T: dynamic::AccessTokenCredentialsProvider + 'static,
{
    pub(crate) fn new(credentials: T, access_boundary_url: Option<String>) -> Self {
        let credentials = Arc::new(credentials);

        let provider = IAMAccessBoundaryProvider {
            credentials: Arc::downgrade(&credentials),
            url: access_boundary_url,
            http_client: OnceLock::new(),
        };
        let access_boundary = Arc::new(AccessBoundary::new(provider));
        Self {
            credentials,
            access_boundary,
            cache: Arc::new(Mutex::new(EntityTagCache::new())),
        }
    }

    pub(crate) fn new_for_mds(
        credentials: T,
        mds_client: MDSClient,
        iam_endpoint_override: Option<String>,
    ) -> Self {
        let credentials = Arc::new(credentials);
        let provider = MDSAccessBoundaryProvider {
            credentials: Arc::downgrade(&credentials),
            mds_client,
            iam_endpoint_override,
            url: OnceLock::new(),
            http_client: OnceLock::new(),
        };
        let access_boundary = Arc::new(AccessBoundary::new(provider));
        Self {
            credentials,
            access_boundary,
            cache: Arc::new(Mutex::new(EntityTagCache::new())),
        }
    }

    pub(crate) fn new_no_op(credentials: T) -> Self {
        Self {
            credentials: Arc::new(credentials),
            access_boundary: Arc::new(AccessBoundary::new_no_op()),
            cache: Arc::new(Mutex::new(EntityTagCache::new())),
        }
    }

    #[cfg(all(test, google_cloud_unstable_trust_boundaries))]
    pub(crate) async fn wait_for_boundary(&self) {
        let mut rx = self.access_boundary.rx_header.clone();
        if rx.borrow().0.is_some() {
            return;
        }
        let _ = rx.changed().await;
    }
}

impl<T> CredentialsWithAccessBoundary<T>
where
    T: dynamic::AccessTokenCredentialsProvider + 'static,
{
    async fn query_credentials(
        &self,
        inner_tag: &Option<EntityTag>,
        extensions: Extensions,
    ) -> Result<CacheableResource<HeaderMap>> {
        let mut extensions = extensions;
        if let Some(tag) = inner_tag {
            extensions.insert(tag.clone());
        } else {
            extensions.remove::<EntityTag>();
        }

        self.credentials.headers(extensions).await
    }

    fn query_boundary(&self, inner_tag: &Option<EntityTag>) -> CacheableResource<Option<String>> {
        let (boundary_value, boundary_tag) =
            self.access_boundary.latest_header_value_and_entity_tag();
        match inner_tag {
            Some(tag) if tag.eq(&boundary_tag) => CacheableResource::NotModified,
            _ => CacheableResource::New {
                entity_tag: boundary_tag,
                data: boundary_value,
            },
        }
    }
}

/// Decorates Credentials and AccessTokenCredentials with access boundary information.
impl<T> CredentialsProvider for CredentialsWithAccessBoundary<T>
where
    T: dynamic::AccessTokenCredentialsProvider + 'static,
{
    async fn headers(&self, extensions: Extensions) -> Result<CacheableResource<HeaderMap>> {
        if !AccessBoundary::is_enabled() {
            return self.credentials.headers(extensions).await;
        }

        let tag = extensions.get::<EntityTag>();
        let mut guard = self.cache.lock().await;

        let creds_resource = self
            .query_credentials(&guard.creds_tag, extensions.clone())
            .await?;
        let boundary_resource = self.query_boundary(&guard.boundary_tag);

        let new = match (tag, creds_resource, boundary_resource) {
            (Some(tag), CacheableResource::NotModified, CacheableResource::NotModified)
                if Some(tag) == guard.tag.as_ref() =>
            {
                return Ok(CacheableResource::NotModified);
            }
            (None | Some(_), CacheableResource::NotModified, CacheableResource::NotModified) => {
                return Ok(CacheableResource::New {
                    entity_tag: guard
                        .tag
                        .clone()
                        .expect("both credentials and access boundary returned NotModified, we should have a entity tag"),
                    data: guard.combine()?,
                });
            }
            (_, CacheableResource::New { entity_tag, data }, CacheableResource::NotModified) => {
                guard.update_credentials(entity_tag, data)?
            }
            (_, CacheableResource::NotModified, CacheableResource::New { entity_tag, data }) => {
                guard.update_boundary(entity_tag, data)?
            }
            (
                _,
                CacheableResource::New {
                    entity_tag: creds_tag,
                    data: creds_data,
                },
                CacheableResource::New {
                    entity_tag: boundary_tag,
                    data: boundary_data,
                },
            ) => guard.update_both(creds_tag, creds_data, boundary_tag, boundary_data)?,
        };

        Ok(new)
    }

    async fn try_universe_domain(&self) -> Result<Option<String>> {
        self.credentials.try_universe_domain().await
    }
}

impl<T> AccessTokenCredentialsProvider for CredentialsWithAccessBoundary<T>
where
    T: dynamic::AccessTokenCredentialsProvider + 'static,
{
    async fn access_token(&self) -> Result<AccessToken> {
        self.credentials.access_token().await
    }
}

// internal trait for testability and avoid dependency on reqwest
// which causes issues with tokio::time::advance and tokio::task::yield_now
#[async_trait::async_trait]
pub(crate) trait AccessBoundaryProvider: std::fmt::Debug + Send + Sync {
    async fn fetch_access_boundary(&self) -> Result<Option<String>>;
}

fn build_http_client() -> Result<Client> {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(FETCH_TIMEOUT)
        .build()
        .map_err(|e| errors::from_http_error(e, "failed to build access boundary HTTP client"))
}

fn get_or_init_http_client(cell: &OnceLock<Client>) -> Result<Client> {
    if let Some(client) = cell.get() {
        return Ok(client.clone());
    }
    let client = build_http_client()?;
    Ok(cell.get_or_init(|| client).clone())
}

// default implementation that uses IAM Access Boundaries API
#[derive(Debug)]
struct IAMAccessBoundaryProvider<T>
where
    T: dynamic::AccessTokenCredentialsProvider + 'static,
{
    credentials: Weak<T>,
    url: Option<String>,
    http_client: OnceLock<Client>,
}

#[async_trait::async_trait]
impl<T> AccessBoundaryProvider for IAMAccessBoundaryProvider<T>
where
    T: dynamic::AccessTokenCredentialsProvider + 'static,
{
    async fn fetch_access_boundary(&self) -> Result<Option<String>> {
        let Some(credentials) = self.credentials.upgrade() else {
            return Err(errors::non_retryable_from_str("credentials dropped"));
        };
        let universe_domain = credentials.try_universe_domain().await?;
        if !universe_domain
            .as_deref()
            .is_some_and(is_default_universe_domain)
        {
            return Ok(None);
        }
        let Some(url) = self.url.as_ref() else {
            return Ok(None); // No URL means no access boundary
        };
        let http_client = get_or_init_http_client(&self.http_client)?;
        let client = AccessBoundaryClient::new(credentials, url.clone(), http_client);
        client.fetch().await
    }
}

// Extends default IAM implementation to use Metadata Service
#[derive(Debug)]
struct MDSAccessBoundaryProvider<T>
where
    T: dynamic::AccessTokenCredentialsProvider + 'static,
{
    credentials: Weak<T>,
    mds_client: MDSClient,
    iam_endpoint_override: Option<String>,
    url: OnceLock<String>,
    http_client: OnceLock<Client>,
}

#[async_trait::async_trait]
impl<T> AccessBoundaryProvider for MDSAccessBoundaryProvider<T>
where
    T: dynamic::AccessTokenCredentialsProvider + 'static,
{
    async fn fetch_access_boundary(&self) -> Result<Option<String>> {
        let Some(credentials) = self.credentials.upgrade() else {
            return Err(errors::non_retryable_from_str("credentials dropped"));
        };
        let universe_domain = credentials.try_universe_domain().await?;
        if !universe_domain
            .as_deref()
            .is_some_and(is_default_universe_domain)
        {
            return Ok(None);
        }

        let url = if let Some(url) = self.url.get() {
            url.clone()
        } else {
            let email = self.mds_client.email().send().await?;
            let url = service_account_lookup_url(&email, self.iam_endpoint_override.as_deref());
            let _ = self.url.set(url.clone());
            url
        };

        let http_client = get_or_init_http_client(&self.http_client)?;
        let client = AccessBoundaryClient::new(credentials, url, http_client);
        client.fetch().await
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct AllowedLocationsResponse {
    #[allow(dead_code)]
    locations: Vec<String>,
    #[serde(rename = "encodedLocations")]
    encoded_locations: String,
}

/// Retries only HTTP `500`, `502`, `503`, `504`, transient network/timeout
/// errors, and transient pre-RPC authentication errors.
#[derive(Clone, Debug)]
struct AccessBoundaryRetryPolicy;

impl RetryPolicy for AccessBoundaryRetryPolicy {
    fn on_error(&self, state: &RetryState, error: GaxError) -> RetryResult {
        if error.is_transient_and_before_rpc() {
            return RetryResult::Continue(error);
        }
        if !state.idempotent {
            return RetryResult::Permanent(error);
        }
        if error.is_timeout()
            || error.is_io()
            || error
                .http_status_code()
                .is_some_and(is_retryable_http_status)
        {
            return RetryResult::Continue(error);
        }
        RetryResult::Permanent(error)
    }
}

fn is_retryable_http_status(code: u16) -> bool {
    matches!(
        StatusCode::from_u16(code),
        Ok(StatusCode::INTERNAL_SERVER_ERROR
            | StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::GATEWAY_TIMEOUT)
    )
}

fn is_transient_access_boundary_error(error: &GaxError) -> bool {
    error.is_transient_and_before_rpc()
        || error.is_timeout()
        || error.is_io()
        || error.is_exhausted()
        || error
            .http_status_code()
            .is_some_and(is_retryable_http_status)
}

/// Makes the `fetch()` function easier to test.
///
/// In the tests we need to override the retry policies, that is easier to do if the policies are
/// part of some struct.
#[derive(Debug)]
struct AccessBoundaryClient<T> {
    credentials: Arc<T>,
    url: String,
    http_client: Client,
    retry_policy: Arc<dyn RetryPolicy>,
    backoff_policy: Arc<dyn BackoffPolicy>,
    retry_throttler: SharedRetryThrottler,
    attempt_timeout: Duration,
}

impl<T> AccessBoundaryClient<T> {
    fn new(credentials: Arc<T>, url: String, http_client: Client) -> Self {
        let retry_policy = AccessBoundaryRetryPolicy.with_time_limit(FETCH_TIMEOUT);
        let backoff_policy = ExponentialBackoff::default();
        let retry_throttler = Arc::new(std::sync::Mutex::new(AdaptiveThrottler::default()));

        Self {
            credentials,
            url,
            http_client,
            retry_policy: Arc::new(retry_policy),
            backoff_policy: Arc::new(backoff_policy),
            retry_throttler,
            attempt_timeout: ATTEMPT_TIMEOUT,
        }
    }
}

impl<T> AccessBoundaryClient<T>
where
    T: dynamic::AccessTokenCredentialsProvider + Send + Sync + 'static,
{
    async fn fetch(self) -> Result<Option<String>> {
        let body = self.fetch_with_retry().await.map_err(|e| {
            let transient = is_transient_access_boundary_error(&e);
            CredentialsError::new(transient, "failed to fetch access boundary", e)
        })?;

        let resp: AllowedLocationsResponse = serde_json::from_slice(&body).map_err(|e| {
            CredentialsError::new(false, "failed to parse access boundary response", e)
        })?;

        if !resp.encoded_locations.is_empty() {
            return Ok(Some(resp.encoded_locations));
        }

        Ok(None)
    }

    async fn fetch_with_retry(self) -> GaxResult<bytes::Bytes> {
        let client = self.http_client;
        let sleep = async |d| tokio::time::sleep(d).await;

        let creds = self.credentials;
        let url = self.url;
        let attempt_timeout = self.attempt_timeout;
        let retry_policy = self.retry_policy;
        let now = Instant::now();
        let loop_deadline = retry_policy
            .remaining_time(&RetryState::new(true).set_start(now.into_std()))
            .map(|d| now + d);

        let inner = move |d: Option<Duration>| {
            let remaining = match (
                loop_deadline.map(|dl| dl.saturating_duration_since(Instant::now())),
                d,
            ) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            let time_limit = remaining.map_or(attempt_timeout, |r| r.min(attempt_timeout));
            fetch_access_boundary_attempt(creds.clone(), client.clone(), url.clone(), time_limit)
        };

        retry_loop(
            inner,
            sleep,
            true, // fetch access boundary is idempotent
            self.retry_throttler,
            retry_policy,
            self.backoff_policy,
        )
        .await
    }
}

fn fetch_access_boundary_attempt<T>(
    creds: Arc<T>,
    client: Client,
    url: String,
    time_limit: Duration,
) -> Pin<Box<dyn Future<Output = GaxResult<bytes::Bytes>> + Send>>
where
    T: dynamic::AccessTokenCredentialsProvider + Send + Sync + 'static,
{
    Box::pin(async move {
        if time_limit.is_zero() {
            return Err(GaxError::timeout(
                "access boundary lookup time limit exceeded",
            ));
        }
        let attempt = async move {
            let token = creds
                .access_token()
                .await
                .map_err(GaxError::authentication)?;
            fetch_access_boundary_call(client, url, token).await
        };
        match tokio::time::timeout(time_limit, attempt).await {
            Ok(r) => r,
            Err(e) => Err(GaxError::timeout(e)),
        }
    })
}

async fn fetch_access_boundary_call(
    client: Client,
    url: String,
    token: AccessToken,
) -> GaxResult<bytes::Bytes> {
    let mut auth_header = HeaderValue::from_str(&format!("Bearer {}", token.token))
        .map_err(|e| GaxError::authentication(errors::non_retryable(e)))?;
    auth_header.set_sensitive(true);

    let resp = client
        .get(url)
        .header(AUTHORIZATION, auth_header)
        .send()
        .await
        .map_err(map_reqwest_error)?;

    let status = resp.status();
    if !status.is_success() {
        let err_headers = resp.headers().clone();
        let err_payload = resp.bytes().await.unwrap_or_default();
        return Err(GaxError::http(status.as_u16(), err_headers, err_payload));
    }

    resp.bytes().await.map_err(map_reqwest_error)
}

fn map_reqwest_error(err: reqwest::Error) -> GaxError {
    if err.is_builder() || err.is_redirect() {
        GaxError::binding(err)
    } else if err.is_timeout() {
        GaxError::timeout(err)
    } else if err.is_connect() {
        GaxError::connect(err)
    } else {
        GaxError::io(err)
    }
}

/// Exponential cooldown (`15m -> 30m -> 60m -> 2h -> 4h -> 6h` cap) with equal jitter.
#[derive(Debug)]
struct CooldownPolicy {
    jitter: Arc<dyn BackoffPolicy>,
}

impl Default for CooldownPolicy {
    fn default() -> Self {
        let jitter = ExponentialBackoffBuilder::new()
            .with_initial_delay(INITIAL_COOLDOWN / 2)
            .with_maximum_delay(MAX_COOLDOWN / 2)
            .with_scaling(2.0)
            .clamp();
        Self {
            jitter: Arc::new(jitter),
        }
    }
}

impl CooldownPolicy {
    fn next_delay(&self, consecutive_failures: u32) -> Duration {
        let shift = consecutive_failures.saturating_sub(1).min(31);
        let base = INITIAL_COOLDOWN
            .saturating_mul(1u32 << shift)
            .min(MAX_COOLDOWN);
        let half = base / 2;
        let state = RetryState::new(true).set_attempt_count(consecutive_failures);
        half + self.jitter.on_failure(&state).min(half)
    }
}

async fn refresh_task<T>(
    provider: T,
    tx_header: watch::Sender<(Option<BoundaryValue>, EntityTag)>,
    cooldown: CooldownPolicy,
) where
    T: AccessBoundaryProvider,
{
    let mut consecutive_failures: u32 = 0;
    loop {
        if tx_header.is_closed() {
            return;
        }
        match provider.fetch_access_boundary().await {
            Ok(val) => {
                consecutive_failures = 0;
                let boundary = BoundaryValue::new(val);
                let next_refresh = boundary.soft_refresh_at();
                if tx_header.send((Some(boundary), EntityTag::new())).is_err() {
                    return;
                }
                sleep_until(next_refresh).await;
            }
            Err(_e) => {
                if tx_header.is_closed() {
                    return;
                }
                consecutive_failures = consecutive_failures.saturating_add(1);
                sleep(cooldown.next_delay(consecutive_failures)).await;
            }
        }
    }
}

pub(crate) fn service_account_lookup_url(
    email: &str,
    iam_endpoint_override: Option<&str>,
) -> String {
    let iam_endpoint = iam_endpoint_override.unwrap_or("https://iamcredentials.googleapis.com");
    format!("{iam_endpoint}/v1/projects/-/serviceAccounts/{email}/allowedLocations")
}

pub(crate) fn external_account_lookup_url(
    audience: &str,
    iam_endpoint_override: Option<&str>,
) -> Option<String> {
    let iam_endpoint = iam_endpoint_override.unwrap_or("https://iamcredentials.googleapis.com");

    // Strip common domain and scheme prefixes to normalize the relative path.
    let path = audience
        .strip_prefix("//iam.googleapis.com/")
        .or_else(|| audience.strip_prefix("https://iam.googleapis.com/"))
        .or_else(|| audience.strip_prefix('/'))
        .unwrap_or(audience);

    let parts: Vec<&str> = path.split('/').collect();

    match &parts[..] {
        // Workload Identity Pool
        [
            "projects",
            project,
            "locations",
            "global",
            "workloadIdentityPools",
            pool,
            "providers",
            provider,
        ] if !project.is_empty() && !pool.is_empty() && !provider.is_empty() => Some(format!(
            "{}/v1/projects/{}/locations/global/workloadIdentityPools/{}/allowedLocations",
            iam_endpoint, project, pool
        )),
        // Workforce Pool
        [
            "locations",
            "global",
            "workforcePools",
            pool,
            "providers",
            provider,
        ] if !pool.is_empty() && !provider.is_empty() => Some(format!(
            "{}/v1/locations/global/workforcePools/{}/allowedLocations",
            iam_endpoint, pool
        )),
        _ => None,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::credentials::tests::{
        MockCredentials, get_access_boundary_from_headers, get_mock_retry_throttler,
        get_token_from_headers,
    };
    use crate::credentials::{EntityTag, QUOTA_PROJECT_KEY};
    use crate::errors::CredentialsError;
    use bytes::Bytes;
    use google_cloud_gax::exponential_backoff::ExponentialBackoffBuilder;
    use http::header::HeaderValue;
    use http::{Extensions, HeaderMap};
    use httptest::{Expectation, Server, cycle, matchers::*, responders::*};
    use serde_json::json;
    use serial_test::parallel;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use test_case::test_case;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    type TestResult = anyhow::Result<()>;

    fn test_http_client() -> Client {
        build_http_client().expect("test HTTP client builds")
    }

    fn mock_bearer_credentials() -> MockCredentials {
        let mut mock = MockCredentials::new();
        mock.expect_access_token().returning(|| {
            Ok(AccessToken {
                token: "test-token".to_string(),
            })
        });
        mock
    }

    // Used by tests in other modules.
    mockall::mock! {
        #[derive(Debug)]
        pub AccessBoundaryProvider { }

        #[async_trait::async_trait]
        impl AccessBoundaryProvider for AccessBoundaryProvider {
            async fn fetch_access_boundary(&self) -> Result<Option<String>>;
        }
    }

    impl AccessBoundary {
        fn new_with_mock_provider<T>(provider: T) -> Self
        where
            T: AccessBoundaryProvider + 'static,
        {
            Self::new_enabled(provider)
        }

        fn header_value(&self) -> Option<String> {
            let (val, _) = self.latest_header_value_and_entity_tag();
            val
        }
    }

    #[test]
    #[parallel]
    fn test_service_account_url() {
        assert_eq!(
            service_account_lookup_url("sa@project.iam.gserviceaccount.com", None),
            "https://iamcredentials.googleapis.com/v1/projects/-/serviceAccounts/sa@project.iam.gserviceaccount.com/allowedLocations"
        );
    }

    #[test_case("//iam.googleapis.com/projects/p1/locations/global/workloadIdentityPools/pool1/providers/prov1", Some("https://iamcredentials.googleapis.com/v1/projects/p1/locations/global/workloadIdentityPools/pool1/allowedLocations"), None; "workload_full_prefix")]
    #[test_case("https://iam.googleapis.com/projects/p1/locations/global/workloadIdentityPools/pool1/providers/prov1", Some("https://iamcredentials.googleapis.com/v1/projects/p1/locations/global/workloadIdentityPools/pool1/allowedLocations"), None; "workload_https_prefix")]
    #[test_case("/projects/p1/locations/global/workloadIdentityPools/pool1/providers/prov1", Some("https://iamcredentials.googleapis.com/v1/projects/p1/locations/global/workloadIdentityPools/pool1/allowedLocations"), None; "workload_slash_prefix")]
    #[test_case("projects/p1/locations/global/workloadIdentityPools/pool1/providers/prov1", Some("https://iamcredentials.googleapis.com/v1/projects/p1/locations/global/workloadIdentityPools/pool1/allowedLocations"), None; "workload_no_prefix")]
    #[test_case("//iam.googleapis.com/locations/global/workforcePools/pool1/providers/prov1", Some("https://iamcredentials.googleapis.com/v1/locations/global/workforcePools/pool1/allowedLocations"), None; "workforce_full_prefix")]
    #[test_case("https://iam.googleapis.com/locations/global/workforcePools/pool1/providers/prov1", Some("https://iamcredentials.googleapis.com/v1/locations/global/workforcePools/pool1/allowedLocations"), None; "workforce_https_prefix")]
    #[test_case("/locations/global/workforcePools/pool1/providers/prov1", Some("https://iamcredentials.googleapis.com/v1/locations/global/workforcePools/pool1/allowedLocations"), None; "workforce_slash_prefix")]
    #[test_case("locations/global/workforcePools/pool1/providers/prov1", Some("https://iamcredentials.googleapis.com/v1/locations/global/workforcePools/pool1/allowedLocations"), None; "workforce_no_prefix")]
    #[test_case("projects/p1/locations/global/workloadIdentityPools/pool1/providers/prov1/", None, None; "trailing_slash_fails")]
    #[test_case("projects/p1/locations/global/workloadIdentityPools/pool1/providers/prov1/extra", None, None; "extra_parts_fails")]
    #[test_case("projects/p1/locations/global/workloadIdentityPools/pool1", None, None; "missing_parts_fails")]
    #[test_case("projects/p1/locations/global/workforcePools/pool1/providers/prov1", None, None; "workforce_in_workload_format_fails")]
    #[test_case("locations/global/workloadIdentityPools/pool1/providers/prov1", None, None; "workload_in_workforce_format_fails")]
    #[test_case("invalid", None, None; "invalid_string_fails")]
    #[test_case("//iam.googleapis.com/projects/p1/locations/global/workloadIdentityPools/pool1/providers/prov1", Some("http://localhost:8080/v1/projects/p1/locations/global/workloadIdentityPools/pool1/allowedLocations"), Some("http://localhost:8080"); "with_endpoint_override")]
    #[parallel]
    fn test_external_account_lookup_url(
        audience: &str,
        expected: Option<&str>,
        iam_endpoint_override: Option<&str>,
    ) {
        let actual = external_account_lookup_url(audience, iam_endpoint_override);
        assert_eq!(actual.as_deref(), expected);
    }

    #[tokio::test]
    #[parallel]
    #[cfg(google_cloud_unstable_trust_boundaries)]
    async fn test_fetch_access_boundary_success() -> TestResult {
        let server = Server::run();
        server.expect(
            Expectation::matching(all_of![
                request::method_path("GET", "/allowedLocations"),
                request::headers(contains(("authorization", "Bearer test-token"))),
                request::headers(not(contains(key(QUOTA_PROJECT_KEY)))),
            ])
            .respond_with(json_encoded(json!(
                {
                    "encodedLocations": "0x123",
                    "locations": ["us-east1"]
                }
            ))),
        );

        let mut mock = MockCredentials::new();
        mock.expect_access_token().returning(|| {
            Ok(AccessToken {
                token: "test-token".to_string(),
            })
        });
        mock.expect_headers().returning(|_extensions| {
            let headers = HeaderMap::from_iter([
                (AUTHORIZATION, HeaderValue::from_static("Bearer test-token")),
                (
                    http::header::HeaderName::from_static(QUOTA_PROJECT_KEY),
                    HeaderValue::from_static("test-quota-project"),
                ),
            ]);
            Ok(CacheableResource::New {
                entity_tag: EntityTag::default(),
                data: headers,
            })
        });
        mock.expect_universe_domain()
            .returning(|| Some(crate::constants::DEFAULT_UNIVERSE_DOMAIN.to_string()));

        let url = server.url("/allowedLocations").to_string();

        let creds = CredentialsWithAccessBoundary::new(mock, Some(url));

        // wait for the background task to fetch the access boundary.
        creds.wait_for_boundary().await;

        let cached_headers = creds.headers(Extensions::new()).await?;
        let token = get_token_from_headers(cached_headers.clone());
        assert!(token.is_some(), "{token:?}");
        let access_boundary = get_access_boundary_from_headers(cached_headers);
        assert_eq!(
            access_boundary.as_deref(),
            Some("0x123"),
            "{access_boundary:?}"
        );

        Ok(())
    }

    #[tokio::test]
    #[parallel]
    #[cfg(google_cloud_unstable_trust_boundaries)]
    async fn test_fetch_access_boundary_mds_success() -> TestResult {
        use crate::mds::MDS_DEFAULT_URI;

        let server = Server::run();
        server.expect(
            Expectation::matching(all_of![
                request::method_path(
                    "GET",
                    "/v1/projects/-/serviceAccounts/some-client-email/allowedLocations",
                ),
                request::headers(contains(("authorization", "Bearer test-token"))),
                request::headers(not(contains(key(QUOTA_PROJECT_KEY)))),
            ])
            .respond_with(json_encoded(json!(
                {
                    "encodedLocations": "0x123",
                    "locations": ["us-east1"]
                }
            ))),
        );
        server.expect(
            Expectation::matching(all_of![request::path(format!("{MDS_DEFAULT_URI}/email")),])
                .respond_with(status_code(200).body("some-client-email")),
        );

        let mut mock = MockCredentials::new();
        mock.expect_access_token().returning(|| {
            Ok(AccessToken {
                token: "test-token".to_string(),
            })
        });
        mock.expect_headers().returning(|_extensions| {
            let headers = HeaderMap::from_iter([(
                AUTHORIZATION,
                HeaderValue::from_static("Bearer test-token"),
            )]);
            Ok(CacheableResource::New {
                entity_tag: EntityTag::default(),
                data: headers,
            })
        });
        mock.expect_universe_domain()
            .returning(|| Some(crate::constants::DEFAULT_UNIVERSE_DOMAIN.to_string()));

        let endpoint = server
            .url("/")
            .to_string()
            .trim_end_matches('/')
            .to_string();
        let mds_client = MDSClient::new(Some(endpoint.clone()));

        let creds = CredentialsWithAccessBoundary::new_for_mds(mock, mds_client, Some(endpoint));

        // wait for the background task to fetch the access boundary.
        creds.wait_for_boundary().await;

        let cached_headers = creds.headers(Extensions::new()).await?;
        let token = get_token_from_headers(cached_headers.clone());
        assert!(token.is_some(), "{token:?}");
        let access_boundary = get_access_boundary_from_headers(cached_headers);
        assert_eq!(
            access_boundary.as_deref(),
            Some("0x123"),
            "{access_boundary:?}"
        );

        Ok(())
    }

    #[tokio::test]
    #[parallel]
    async fn test_fetch_access_boundary_uses_access_token_only() -> TestResult {
        let server = Server::run();
        server.expect(
            Expectation::matching(all_of![
                request::method_path("GET", "/allowedLocations"),
                request::headers(contains(("authorization", "Bearer test-token"))),
                request::headers(not(contains(key(QUOTA_PROJECT_KEY)))),
            ])
            .times(1)
            .respond_with(json_encoded(json!({
                "encodedLocations": "0x123",
                "locations": ["us-east1"]
            }))),
        );

        let mut mock = MockCredentials::new();
        mock.expect_access_token().times(1).return_once(|| {
            Ok(AccessToken {
                token: "test-token".to_string(),
            })
        });
        mock.expect_headers().never();

        let url = server.url("/allowedLocations").to_string();
        let client = AccessBoundaryClient::new(Arc::new(mock), url, test_http_client());
        let val = client.fetch().await?;
        assert_eq!(val.as_deref(), Some("0x123"));

        Ok(())
    }

    #[tokio::test]
    #[parallel]
    async fn test_fetch_access_boundary_invalid_token_header_is_non_retryable() {
        let mut mock = MockCredentials::new();
        mock.expect_access_token().times(1).return_once(|| {
            Ok(AccessToken {
                token: "invalid\ntoken".to_string(),
            })
        });

        let client = AccessBoundaryClient::new(
            Arc::new(mock),
            "http://localhost".to_string(),
            test_http_client(),
        );
        let err = client.fetch().await.unwrap_err();
        assert!(!err.is_transient(), "{err:?}");
    }

    #[tokio::test]
    #[parallel]
    async fn test_fetch_access_boundary_empty() -> TestResult {
        let server = Server::run();
        server.expect(
            Expectation::matching(request::method_path("GET", "/allowedLocations")).respond_with(
                json_encoded(json!({
                    "encodedLocations": "",
                    "locations": []
                })),
            ),
        );

        let mut mock = MockCredentials::new();
        mock.expect_access_token().return_once(|| {
            Ok(AccessToken {
                token: "test-token".to_string(),
            })
        });
        let url = server.url("/allowedLocations").to_string();
        let client = AccessBoundaryClient::new(Arc::new(mock), url, test_http_client());
        let val = client.fetch().await?;
        assert!(val.is_none(), "{val:?}");

        Ok(())
    }

    #[tokio::test]
    #[parallel]
    async fn test_fetch_access_boundary_error() {
        let server = Server::run();
        server.expect(
            Expectation::matching(request::method_path("GET", "/allowedLocations"))
                .times(1..)
                .respond_with(status_code(503)),
        );

        let mut mock = MockCredentials::new();
        mock.expect_access_token().returning(|| {
            Ok(AccessToken {
                token: "test-token".to_string(),
            })
        });

        let url = server.url("/allowedLocations").to_string();
        let mut client = AccessBoundaryClient::new(Arc::new(mock), url, test_http_client());
        client.retry_policy = Arc::new(AccessBoundaryRetryPolicy.with_attempt_limit(3));
        client.backoff_policy = Arc::new(test_backoff_policy());
        client.retry_throttler = Arc::new(std::sync::Mutex::new(get_mock_retry_throttler()));

        let result = client.fetch().await;
        let err = result.unwrap_err();
        assert!(err.is_transient(), "{err:?}");
    }

    #[tokio::test]
    #[parallel]
    async fn test_fetch_access_boundary_token_error() {
        let mut mock = MockCredentials::new();
        mock.expect_access_token().returning(|| {
            Err(CredentialsError::from_msg(
                false,
                "invalid creds".to_string(),
            ))
        });

        let client = AccessBoundaryClient::new(
            Arc::new(mock),
            "http://localhost".to_string(),
            test_http_client(),
        );
        let err = client.fetch().await.unwrap_err();
        assert!(!err.is_transient(), "{err:?}");
    }

    #[tokio::test]
    #[parallel]
    async fn test_access_boundary_new_disabled() -> TestResult {
        let mut mock = MockCredentials::new();
        mock.expect_headers().return_once(|_extensions| {
            let headers = HeaderMap::from_iter([(
                AUTHORIZATION,
                HeaderValue::from_static("Bearer test-token"),
            )]);
            Ok(CacheableResource::New {
                entity_tag: EntityTag::default(),
                data: headers,
            })
        });
        let creds = CredentialsWithAccessBoundary::new(mock, None);

        let cached_headers = creds.headers(Extensions::new()).await?;
        let token = get_token_from_headers(cached_headers.clone());
        assert!(token.is_some(), "{token:?}");
        let access_boundary = get_access_boundary_from_headers(cached_headers);
        assert!(access_boundary.is_none(), "{access_boundary:?}");

        Ok(())
    }

    #[tokio::test]
    #[parallel]
    async fn test_access_boundary_header_value_no_op() {
        let (tx, rx_header) = watch::channel((None, EntityTag::new()));
        let access_boundary = AccessBoundary {
            rx_header,
            expired_tag: EntityTag::new(),
            refresh_task: None,
        };

        let _ = tx.send((
            Some(BoundaryValue::new(Some("0x123".to_string()))),
            EntityTag::new(),
        ));
        assert_eq!(access_boundary.header_value().as_deref(), Some("0x123"));

        let _ = tx.send((
            Some(BoundaryValue::new(Some(
                NO_OP_ENCODED_LOCATIONS.to_string(),
            ))),
            EntityTag::new(),
        ));
        let val = access_boundary.header_value();
        assert!(val.is_none(), "{val:?}");

        let _ = tx.send((None, EntityTag::new()));
        let val = access_boundary.header_value();
        assert!(val.is_none(), "{val:?}");
    }

    #[test]
    #[parallel]
    fn cooldown_policy_progression_and_jitter() {
        #[derive(Debug)]
        struct MaxJitter;
        impl BackoffPolicy for MaxJitter {
            fn on_failure(&self, _: &RetryState) -> std::time::Duration {
                std::time::Duration::MAX
            }
        }
        let max_policy = CooldownPolicy {
            jitter: Arc::new(MaxJitter),
        };
        let expected = [
            Duration::from_secs(15 * 60),
            Duration::from_secs(30 * 60),
            Duration::from_secs(60 * 60),
            Duration::from_secs(2 * 60 * 60),
            Duration::from_secs(4 * 60 * 60),
            Duration::from_secs(6 * 60 * 60),
            Duration::from_secs(6 * 60 * 60),
        ];
        for (i, want) in expected.iter().enumerate() {
            assert_eq!(max_policy.next_delay((i + 1) as u32), *want);
        }
        assert_eq!(max_policy.next_delay(u32::MAX), MAX_COOLDOWN);

        let default_policy = CooldownPolicy::default();
        for (i, base) in expected.iter().enumerate() {
            let min = *base / 2;
            let samples: Vec<_> = (0..32)
                .map(|_| default_policy.next_delay((i + 1) as u32))
                .collect();
            assert!(samples.iter().all(|&d| d >= min && d <= *base));
            assert!(samples.iter().any(|&d| d != samples[0]));
        }
    }

    #[tokio::test(start_paused = true)]
    #[parallel]
    async fn test_refresh_task_backoff() {
        #[derive(Debug)]
        struct MaxJitter;
        impl BackoffPolicy for MaxJitter {
            fn on_failure(&self, _: &RetryState) -> std::time::Duration {
                std::time::Duration::MAX
            }
        }

        let timestamps = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut seq = mockall::Sequence::new();
        let mut mock_provider = MockAccessBoundaryProvider::new();

        let ts = timestamps.clone();
        mock_provider
            .expect_fetch_access_boundary()
            .times(7)
            .in_sequence(&mut seq)
            .returning(move || {
                ts.lock().unwrap().push(Instant::now());
                Err(CredentialsError::from_msg(false, "test error"))
            });
        let ts = timestamps.clone();
        mock_provider
            .expect_fetch_access_boundary()
            .times(1)
            .in_sequence(&mut seq)
            .returning(move || {
                ts.lock().unwrap().push(Instant::now());
                Ok(Some("0x123".to_string()))
            });
        let ts = timestamps.clone();
        mock_provider
            .expect_fetch_access_boundary()
            .times(1)
            .in_sequence(&mut seq)
            .returning(move || {
                ts.lock().unwrap().push(Instant::now());
                Err(CredentialsError::from_msg(false, "soft refresh error"))
            });
        let ts = timestamps.clone();
        mock_provider
            .expect_fetch_access_boundary()
            .times(1)
            .in_sequence(&mut seq)
            .returning(move || {
                ts.lock().unwrap().push(Instant::now());
                Ok(Some("0x456".to_string()))
            });

        let (tx, rx) = watch::channel((None, EntityTag::new()));
        let policy = CooldownPolicy {
            jitter: Arc::new(MaxJitter),
        };
        tokio::spawn(refresh_task(mock_provider, tx, policy));
        tokio::task::yield_now().await;
        assert!(rx.borrow().0.is_none());

        let expected = [
            Duration::from_secs(15 * 60),
            Duration::from_secs(30 * 60),
            Duration::from_secs(60 * 60),
            Duration::from_secs(2 * 60 * 60),
            Duration::from_secs(4 * 60 * 60),
            Duration::from_secs(6 * 60 * 60),
            Duration::from_secs(6 * 60 * 60),
            DEFAULT_TTL - REFRESH_SLACK,
            INITIAL_COOLDOWN,
        ];
        for step in expected {
            tokio::time::advance(step).await;
            tokio::task::yield_now().await;
        }

        let val = rx.borrow().0.as_ref().and_then(|v| v.value.clone());
        assert_eq!(val.as_deref(), Some("0x456"));
        let deltas: Vec<_> = timestamps
            .lock()
            .unwrap()
            .windows(2)
            .map(|w| w[1].duration_since(w[0]))
            .collect();
        assert_eq!(deltas, expected);
    }

    #[tokio::test(start_paused = true)]
    #[parallel]
    async fn expired_access_boundary_returns_none() {
        let (tx, rx_header) = watch::channel((None, EntityTag::new()));
        let access_boundary = AccessBoundary {
            rx_header,
            expired_tag: EntityTag::new(),
            refresh_task: None,
        };

        let ttl = Duration::from_secs(10);
        let expires_at = Instant::now() + ttl;
        let _ = tx.send((
            Some(BoundaryValue {
                value: Some("old-value".to_string()),
                expires_at,
            }),
            EntityTag::new(),
        ));

        // value is valid
        let (val, valid_tag) = access_boundary.latest_header_value_and_entity_tag();
        assert_eq!(val.as_deref(), Some("old-value"), "{val:?}");

        // advance time to exact expiry -> hard TTL reached and etag changes
        tokio::time::advance(ttl).await;

        // value should return None if expired (non-blocking) with distinct expired etag
        let (val, expired_tag) = access_boundary.latest_header_value_and_entity_tag();
        assert!(val.is_none(), "{val:?}");
        assert_ne!(valid_tag, expired_tag);

        // update with new value
        let _ = tx.send((
            Some(BoundaryValue::new(Some("new-value".to_string()))),
            EntityTag::new(),
        ));

        let (val, new_tag) = access_boundary.latest_header_value_and_entity_tag();
        assert_eq!(val.as_deref(), Some("new-value"), "{val:?}");
        assert_ne!(expired_tag, new_tag);
    }

    #[tokio::test(start_paused = true)]
    #[parallel]
    async fn access_boundary_provider_refreshes() {
        let mut seq = mockall::Sequence::new();
        let mut mock_provider = MockAccessBoundaryProvider::new();

        mock_provider
            .expect_fetch_access_boundary()
            .times(1)
            .in_sequence(&mut seq)
            .returning(|| Ok(Some("old-value".to_string())));
        mock_provider
            .expect_fetch_access_boundary()
            .times(1)
            .in_sequence(&mut seq)
            .returning(|| Ok(Some("new-value".to_string())));
        // Subsequent soft refresh fails: cached value stays valid until exact 6h hard expiry.
        mock_provider
            .expect_fetch_access_boundary()
            .times(1..)
            .in_sequence(&mut seq)
            .returning(|| Err(CredentialsError::from_msg(true, "iam unavailable")));

        let access_boundary = AccessBoundary::new_with_mock_provider(mock_provider);
        tokio::task::yield_now().await;
        assert_eq!(access_boundary.header_value().as_deref(), Some("old-value"));

        // Just before expireTime - 1h (5h), no proactive soft refresh has run yet.
        tokio::time::advance(DEFAULT_TTL - REFRESH_SLACK - Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(access_boundary.header_value().as_deref(), Some("old-value"));

        // At 5h, proactive soft refresh updates the cached value.
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(access_boundary.header_value().as_deref(), Some("new-value"));

        // At next 5h soft refresh, lookup fails; still-valid cached header remains served until 6h.
        tokio::time::advance(DEFAULT_TTL - REFRESH_SLACK).await;
        tokio::task::yield_now().await;
        assert_eq!(access_boundary.header_value().as_deref(), Some("new-value"));

        tokio::time::advance(REFRESH_SLACK - Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(access_boundary.header_value().as_deref(), Some("new-value"));

        // At exact 6h hard expiry, fails open with None.
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(access_boundary.header_value().is_none());
    }

    #[tokio::test(start_paused = true)]
    #[parallel]
    #[cfg(google_cloud_unstable_trust_boundaries)]
    async fn test_entity_tag_caching_behavior() -> TestResult {
        let mut mock_creds = MockCredentials::new();
        let latest_token_etag = Arc::new(std::sync::RwLock::new(EntityTag::new()));
        let closure_latest_token_etag = latest_token_etag.clone();
        mock_creds.expect_headers().returning(move |extensions| {
            let user_etag = extensions.get::<EntityTag>().cloned();
            let token_etag = closure_latest_token_etag.read().unwrap();
            match user_etag {
                Some(etag) if etag.eq(&*token_etag) => Ok(CacheableResource::NotModified),
                _ => Ok(CacheableResource::New {
                    entity_tag: token_etag.clone(),
                    data: HeaderMap::new(),
                }),
            }
        });

        let fail_refresh = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let fail_refresh_clone = fail_refresh.clone();
        let mut seq = mockall::Sequence::new();
        let mut mock_boundary = MockAccessBoundaryProvider::new();
        mock_boundary
            .expect_fetch_access_boundary()
            .times(1)
            .in_sequence(&mut seq)
            .returning(|| Ok(Some("0x123".to_string())));
        mock_boundary
            .expect_fetch_access_boundary()
            .times(1)
            .in_sequence(&mut seq)
            .returning(|| Ok(Some("0x321".to_string())));
        mock_boundary
            .expect_fetch_access_boundary()
            .times(1..)
            .in_sequence(&mut seq)
            .returning(move || {
                if fail_refresh_clone.load(std::sync::atomic::Ordering::SeqCst) {
                    Err(CredentialsError::from_msg(true, "iam unavailable"))
                } else {
                    Ok(Some("0x999".to_string()))
                }
            });

        let access_boundary = AccessBoundary::new_with_mock_provider(mock_boundary);
        let creds = CredentialsWithAccessBoundary {
            credentials: Arc::new(mock_creds),
            access_boundary: Arc::new(access_boundary),
            cache: Arc::new(tokio::sync::Mutex::new(EntityTagCache::new())),
        };

        // First call - no tag yet
        let cached_headers = creds.headers(Extensions::new()).await?;
        let tag1 = match cached_headers {
            CacheableResource::New { ref entity_tag, .. } => entity_tag.clone(),
            _ => panic!("expected New"),
        };
        let boundary = get_access_boundary_from_headers(cached_headers);
        assert!(boundary.is_none(), "{boundary:?}");

        // Second call with same tag - should be NotModified
        let mut ext = Extensions::new();
        ext.insert(tag1.clone());
        let cached_headers = creds.headers(ext).await?;
        assert!(
            matches!(cached_headers, CacheableResource::NotModified),
            "{cached_headers:?}"
        );

        tokio::time::advance(Duration::from_secs(2)).await; // allow boundary to fetch
        tokio::task::yield_now().await;
        creds.wait_for_boundary().await;

        // Using old tag - inner token didn't change but boundary DID.
        let mut ext = Extensions::new();
        ext.insert(tag1.clone());
        let cached_headers = creds.headers(ext).await?;
        let tag2 = match cached_headers {
            CacheableResource::New { ref entity_tag, .. } => entity_tag.clone(),
            _ => panic!("expected New with updated access boundary"),
        };
        let boundary = get_access_boundary_from_headers(cached_headers);
        assert_eq!(boundary.as_deref(), Some("0x123"), "{boundary:?}");
        assert_ne!(tag1, tag2, "New boundary should result in new ETags");

        // Passing the new tag should return NotModified again
        let mut ext = Extensions::new();
        ext.insert(tag2.clone());
        let cached_headers = creds.headers(ext).await?;
        assert!(
            matches!(cached_headers, CacheableResource::NotModified),
            "{cached_headers:?}"
        );

        // wait for proactive soft refresh at 5h
        tokio::time::advance(DEFAULT_TTL - REFRESH_SLACK).await;
        tokio::task::yield_now().await;
        creds.wait_for_boundary().await;

        // Using old tag - inner token didn't change but boundary DID.
        let mut ext = Extensions::new();
        ext.insert(tag2.clone());
        let cached_headers = creds.headers(ext).await?;
        let tag3 = match cached_headers {
            CacheableResource::New { ref entity_tag, .. } => entity_tag.clone(),
            _ => panic!("expected New with updated access boundary"),
        };
        let boundary = get_access_boundary_from_headers(cached_headers);
        assert_eq!(boundary.as_deref(), Some("0x321"), "{boundary:?}");
        assert_ne!(tag2, tag3, "New boundary should result in new ETags");

        // now update the token
        {
            let mut etag = latest_token_etag.write().unwrap();
            *etag = EntityTag::new();
        }

        // Using old tag - boundary didn't change but inner token DID.
        let mut ext = Extensions::new();
        ext.insert(tag3.clone());
        let cached_headers = creds.headers(ext).await?;
        let tag4 = match cached_headers {
            CacheableResource::New { ref entity_tag, .. } => entity_tag.clone(),
            _ => panic!("expected New with updated token"),
        };
        let boundary = get_access_boundary_from_headers(cached_headers);
        assert_eq!(boundary.as_deref(), Some("0x321"), "{boundary:?}");
        assert_ne!(tag3, tag4, "New token should result in new ETags");

        // Using random tag - should return token and boundary just fine.
        let mut ext = Extensions::new();
        ext.insert(EntityTag::new());
        let cached_headers = creds.headers(ext).await?;
        let tag5 = match cached_headers {
            CacheableResource::New { ref entity_tag, .. } => entity_tag.clone(),
            _ => panic!("expected New with updated token"),
        };
        let boundary = get_access_boundary_from_headers(cached_headers);
        assert_eq!(boundary.as_deref(), Some("0x321"), "{boundary:?}");
        assert_eq!(
            tag4, tag5,
            "Same token and boundary should result in same ETags"
        );

        // Soft refresh at 5h fails: still-valid cached header and ETag stay intact.
        tokio::time::advance(DEFAULT_TTL - REFRESH_SLACK).await;
        tokio::task::yield_now().await;
        let mut ext = Extensions::new();
        ext.insert(tag4.clone());
        assert!(matches!(
            creds.headers(ext).await?,
            CacheableResource::NotModified
        ));

        // At 6h hard expiry: cached-etag and fresh callers both fail open with a new ETag.
        tokio::time::advance(REFRESH_SLACK).await;
        tokio::task::yield_now().await;
        let mut ext = Extensions::new();
        ext.insert(tag4.clone());
        let expired = creds.headers(ext).await?;
        let tag6 = match &expired {
            CacheableResource::New { entity_tag, .. } => entity_tag.clone(),
            _ => panic!("expected New on hard expiry: {expired:?}"),
        };
        assert_ne!(tag4, tag6);
        assert!(get_access_boundary_from_headers(expired).is_none());

        let fresh_expired = creds.headers(Extensions::new()).await?;
        assert!(get_access_boundary_from_headers(fresh_expired).is_none());

        let mut ext = Extensions::new();
        ext.insert(tag6.clone());
        assert!(matches!(
            creds.headers(ext).await?,
            CacheableResource::NotModified
        ));

        // Cooldown retry recovers and invalidates the expired ETag.
        fail_refresh.store(false, std::sync::atomic::Ordering::SeqCst);
        tokio::time::advance(Duration::from_secs(30 * 60)).await;
        tokio::task::yield_now().await;
        let mut ext = Extensions::new();
        ext.insert(tag6.clone());
        let recovered = creds.headers(ext).await?;
        let tag7 = match &recovered {
            CacheableResource::New { entity_tag, .. } => entity_tag.clone(),
            _ => panic!("expected New after recovery: {recovered:?}"),
        };
        assert_ne!(tag6, tag7);
        assert_eq!(
            get_access_boundary_from_headers(recovered).as_deref(),
            Some("0x999")
        );

        Ok(())
    }

    #[tokio::test]
    #[parallel]
    async fn test_fetch_access_boundary_retry() -> TestResult {
        let server = Server::run();

        let invalid_res = http::Response::builder()
            .version(http::Version::HTTP_3) // unsupported version
            .status(204)
            .body(Vec::new())
            .unwrap();

        server.expect(
            Expectation::matching(request::method_path("GET", "/allowedLocations"))
                .times(5)
                .respond_with(cycle![
                    invalid_res, // forces i/o error
                    status_code(500).body("internal"),
                    status_code(503).body("try-again"),
                    status_code(504).body("timeout"),
                    json_encoded(json!({
                        "encodedLocations": "0x123",
                        "locations": ["us-east1"]
                    }))
                ]),
        );

        let url = server.url("/allowedLocations").to_string();
        let mut client =
            AccessBoundaryClient::new(Arc::new(mock_bearer_credentials()), url, test_http_client());
        client.backoff_policy = Arc::new(test_backoff_policy());
        client.retry_throttler = Arc::new(std::sync::Mutex::new(get_mock_retry_throttler()));
        let val = client.fetch().await?;
        assert_eq!(val.as_deref(), Some("0x123"));

        Ok(())
    }

    #[tokio::test]
    #[parallel]
    #[cfg(google_cloud_unstable_trust_boundaries)]
    async fn test_credentials_with_access_boundary_non_default_universe() -> TestResult {
        let mut mock = MockCredentials::new();
        mock.expect_headers().returning(|_extensions| {
            let headers = HeaderMap::from_iter([(
                AUTHORIZATION,
                HeaderValue::from_static("Bearer test-token"),
            )]);
            Ok(CacheableResource::New {
                entity_tag: EntityTag::default(),
                data: headers,
            })
        });
        mock.expect_universe_domain()
            .returning(|| Some("my-universe-domain.com".to_string()));

        let creds = CredentialsWithAccessBoundary::new(mock, Some("http://localhost".to_string()));

        let cached_headers = creds.headers(Extensions::new()).await?;
        let token = get_token_from_headers(cached_headers.clone());
        assert!(token.is_some(), "{token:?}");

        let access_boundary = get_access_boundary_from_headers(cached_headers);
        assert!(
            access_boundary.is_none(),
            "Expected no access boundary header for non-default universe: {access_boundary:?}"
        );

        Ok(())
    }

    #[tokio::test]
    #[parallel]
    #[cfg(google_cloud_unstable_trust_boundaries)]
    async fn test_mds_provider_non_default_universe() -> TestResult {
        let mut mock = MockCredentials::new();
        mock.expect_universe_domain()
            .returning(|| Some("my-universe-domain.com".to_string()));
        let mock = Arc::new(mock);

        let mds_client = MDSClient::new(None);

        let provider = MDSAccessBoundaryProvider {
            credentials: Arc::downgrade(&mock),
            mds_client,
            iam_endpoint_override: None,
            url: OnceLock::new(),
            http_client: OnceLock::new(),
        };

        let val = provider.fetch_access_boundary().await?;
        assert!(
            val.is_none(),
            "Expected None for non-default universe domain: {val:?}"
        );
        assert!(provider.http_client.get().is_none());

        Ok(())
    }

    #[tokio::test]
    #[parallel]
    async fn test_access_boundary_providers_fail_closed_on_universe_domain_error() {
        #[derive(Debug)]
        struct ErrorUniverseCredentials;

        impl CredentialsProvider for ErrorUniverseCredentials {
            async fn headers(
                &self,
                _extensions: Extensions,
            ) -> Result<CacheableResource<HeaderMap>> {
                unreachable!()
            }

            async fn universe_domain(&self) -> Option<String> {
                None
            }

            async fn try_universe_domain(&self) -> Result<Option<String>> {
                Err(crate::errors::CredentialsError::from_msg(
                    true,
                    "mds unavailable",
                ))
            }
        }

        impl AccessTokenCredentialsProvider for ErrorUniverseCredentials {
            async fn access_token(&self) -> Result<AccessToken> {
                unreachable!()
            }
        }

        let creds = Arc::new(ErrorUniverseCredentials);

        let iam_provider = IAMAccessBoundaryProvider {
            credentials: Arc::downgrade(&creds),
            url: Some("http://127.0.0.1:1/allowedLocations".to_string()),
            http_client: OnceLock::new(),
        };
        let err = iam_provider.fetch_access_boundary().await.unwrap_err();
        assert!(err.is_transient(), "{err:?}");

        let mds_provider = MDSAccessBoundaryProvider {
            credentials: Arc::downgrade(&creds),
            mds_client: MDSClient::new(Some("http://127.0.0.1:1".to_string())),
            iam_endpoint_override: None,
            url: OnceLock::new(),
            http_client: OnceLock::new(),
        };
        let err = mds_provider.fetch_access_boundary().await.unwrap_err();
        assert!(err.is_transient(), "{err:?}");
    }

    #[tokio::test(start_paused = true)]
    #[parallel]
    async fn dropping_access_boundary_stops_refresh_task() {
        let sentinel = Arc::new(());
        let weak_sentinel = Arc::downgrade(&sentinel);

        let mut mock_provider = MockAccessBoundaryProvider::new();
        mock_provider
            .expect_fetch_access_boundary()
            .times(1)
            .returning(move || {
                let _keep_alive = &sentinel;
                Ok(Some("0x123".to_string()))
            });

        let access_boundary = AccessBoundary::new_with_mock_provider(mock_provider);

        tokio::task::yield_now().await;
        assert_eq!(access_boundary.header_value().as_deref(), Some("0x123"));
        assert!(weak_sentinel.upgrade().is_some());

        drop(access_boundary);
        tokio::task::yield_now().await;
        assert!(
            weak_sentinel.upgrade().is_none(),
            "access boundary refresh task should be aborted and drop its provider immediately"
        );

        // Advancing past DEFAULT_TTL must not trigger another fetch (enforced by .times(1)).
        tokio::time::advance(2 * DEFAULT_TTL).await;
        tokio::task::yield_now().await;
    }

    #[test_case(false; "iam")]
    #[test_case(true; "mds")]
    #[tokio::test]
    async fn provider_returns_error_when_credentials_dropped(use_mds: bool) {
        let creds = Arc::new(MockCredentials::new());
        let weak_creds = Arc::downgrade(&creds);
        drop(creds);

        let result = if use_mds {
            let provider = MDSAccessBoundaryProvider {
                credentials: weak_creds,
                mds_client: MDSClient::new(None),
                iam_endpoint_override: None,
                url: OnceLock::new(),
                http_client: OnceLock::new(),
            };
            provider.fetch_access_boundary().await
        } else {
            let provider = IAMAccessBoundaryProvider {
                credentials: weak_creds,
                url: Some("http://localhost".to_string()),
                http_client: OnceLock::new(),
            };
            provider.fetch_access_boundary().await
        };

        let err = result.expect_err("expected error when credentials have been dropped");
        assert!(!err.is_transient(), "{err:?}");
    }

    #[test_case(false; "iam")]
    #[test_case(true; "mds")]
    #[tokio::test]
    #[cfg(google_cloud_unstable_trust_boundaries)]
    async fn dropping_credentials_with_access_boundary_releases_inner_credentials(
        use_mds: bool,
    ) -> TestResult {
        use crate::mds::MDS_DEFAULT_URI;

        let server = Server::run();
        let allowed_locations_path = if use_mds {
            server.expect(
                Expectation::matching(request::path(format!("{MDS_DEFAULT_URI}/email")))
                    .times(1)
                    .respond_with(status_code(200).body("some-client-email")),
            );
            "/v1/projects/-/serviceAccounts/some-client-email/allowedLocations"
        } else {
            "/allowedLocations"
        };
        server.expect(
            Expectation::matching(request::method_path("GET", allowed_locations_path))
                .times(1)
                .respond_with(json_encoded(json!({
                    "encodedLocations": "0x123",
                    "locations": ["us-east1"]
                }))),
        );

        let sentinel = Arc::new(());
        let weak_sentinel = Arc::downgrade(&sentinel);

        let mut mock = MockCredentials::new();
        mock.expect_access_token().returning(move || {
            let _keep_alive = &sentinel;
            Ok(AccessToken {
                token: "test-token".to_string(),
            })
        });
        mock.expect_universe_domain()
            .returning(|| Some(crate::constants::DEFAULT_UNIVERSE_DOMAIN.to_string()));

        let creds = if use_mds {
            let endpoint = server
                .url("/")
                .to_string()
                .trim_end_matches('/')
                .to_string();
            let mds_client = MDSClient::new(Some(endpoint.clone()));
            CredentialsWithAccessBoundary::new_for_mds(mock, mds_client, Some(endpoint))
        } else {
            let url = server.url(allowed_locations_path).to_string();
            CredentialsWithAccessBoundary::new(mock, Some(url))
        };
        creds.wait_for_boundary().await;
        assert!(weak_sentinel.upgrade().is_some());

        drop(creds);
        tokio::task::yield_now().await;
        assert!(
            weak_sentinel.upgrade().is_none(),
            "dropping CredentialsWithAccessBoundary should immediately release inner credentials"
        );

        Ok(())
    }

    /// Makes the tests go faster.
    fn test_backoff_policy() -> ExponentialBackoff {
        ExponentialBackoffBuilder::new()
            .with_initial_delay(Duration::from_millis(1))
            .with_maximum_delay(Duration::from_millis(1))
            .build()
            .expect("hard-coded policy succeeds")
    }

    #[test_case(GaxError::http(500, HeaderMap::new(), Bytes::new()), true; "http_500")]
    #[test_case(GaxError::http(502, HeaderMap::new(), Bytes::new()), true; "http_502")]
    #[test_case(GaxError::http(503, HeaderMap::new(), Bytes::new()), true; "http_503")]
    #[test_case(GaxError::http(504, HeaderMap::new(), Bytes::new()), true; "http_504")]
    #[test_case(GaxError::timeout("t"), true; "timeout")]
    #[test_case(GaxError::io("io"), true; "io")]
    #[test_case(GaxError::authentication(CredentialsError::from_msg(true, "t")), true; "transient_auth")]
    #[test_case(GaxError::http(302, HeaderMap::new(), Bytes::new()), false; "http_302")]
    #[test_case(GaxError::http(400, HeaderMap::new(), Bytes::new()), false; "http_400")]
    #[test_case(GaxError::http(403, HeaderMap::new(), Bytes::new()), false; "http_403")]
    #[test_case(GaxError::http(404, HeaderMap::new(), Bytes::new()), false; "http_404")]
    #[test_case(GaxError::http(429, HeaderMap::new(), Bytes::new()), false; "http_429")]
    #[test_case(GaxError::deser("bad"), false; "deser")]
    #[test_case(GaxError::authentication(CredentialsError::from_msg(false, "p")), false; "permanent_auth")]
    #[parallel]
    fn access_boundary_retry_policy(err: GaxError, retryable: bool) {
        let res = AccessBoundaryRetryPolicy.on_error(&RetryState::new(true), err);
        assert_eq!(res.is_continue(), retryable, "{res:?}");
    }

    #[tokio::test]
    #[parallel]
    async fn fetch_does_not_retry_client_errors_or_malformed_json() {
        let secret = "sensitive-malformed-body";
        for (status, body) in [
            (302, "redirect"),
            (400, "bad request"),
            (403, "forbidden"),
            (404, "not found"),
            (200, secret),
        ] {
            let server = Server::run();
            let responder = if status == 302 {
                status_code(302)
                    .insert_header("Location", server.url("/redirected").to_string())
                    .body(body)
            } else {
                status_code(status).body(body)
            };
            server.expect(
                Expectation::matching(request::method_path("GET", "/allowedLocations"))
                    .times(1)
                    .respond_with(responder),
            );

            let url = server.url("/allowedLocations").to_string();
            let mut client = AccessBoundaryClient::new(
                Arc::new(mock_bearer_credentials()),
                url,
                test_http_client(),
            );
            client.backoff_policy = Arc::new(test_backoff_policy());
            client.retry_throttler = Arc::new(std::sync::Mutex::new(get_mock_retry_throttler()));

            let err = client.fetch().await.unwrap_err();
            assert!(!err.is_transient(), "status={status}: {err:?}");
            if status == 200 {
                assert!(!err.to_string().contains(secret), "{err}");
                assert!(!format!("{err:?}").contains(secret), "{err:?}");
            }
        }
    }

    #[tokio::test]
    #[parallel]
    async fn fetch_retries_on_truncated_body_disconnect() -> TestResult {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server_task = tokio::spawn(async move {
            for attempt in 0..2 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf).await;
                if attempt == 0 {
                    let _ = stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{\"encoded")
                        .await;
                    drop(stream);
                } else {
                    let body = r#"{"encodedLocations":"0xdef","locations":["us-east1"]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                }
            }
        });

        let url = format!("http://{addr}/allowedLocations");
        let mut client =
            AccessBoundaryClient::new(Arc::new(mock_bearer_credentials()), url, test_http_client());
        client.backoff_policy = Arc::new(test_backoff_policy());
        client.retry_throttler = Arc::new(std::sync::Mutex::new(get_mock_retry_throttler()));

        assert_eq!(client.fetch().await?.as_deref(), Some("0xdef"));
        let _ = server_task.await;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    #[parallel]
    async fn fetch_bounds_slow_token_fetch_within_timeout() {
        #[derive(Debug)]
        struct SlowCreds(Arc<AtomicUsize>);
        impl CredentialsProvider for SlowCreds {
            async fn headers(&self, _: Extensions) -> Result<CacheableResource<HeaderMap>> {
                unreachable!()
            }
            async fn try_universe_domain(&self) -> Result<Option<String>> {
                Ok(None)
            }
        }
        impl AccessTokenCredentialsProvider for SlowCreds {
            async fn access_token(&self) -> Result<AccessToken> {
                self.0.fetch_add(1, Ordering::SeqCst);
                sleep(Duration::from_secs(300)).await;
                unreachable!()
            }
        }

        fn assert_send<F: Future + Send>(f: F) -> F {
            f
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let mut client = AccessBoundaryClient::new(
            Arc::new(SlowCreds(calls.clone())),
            "http://127.0.0.1:1/allowedLocations".to_string(),
            test_http_client(),
        );
        client.backoff_policy = Arc::new(test_backoff_policy());
        client.retry_throttler = Arc::new(std::sync::Mutex::new(get_mock_retry_throttler()));

        let start = Instant::now();
        let err = assert_send(client.fetch()).await.unwrap_err();
        assert!(err.is_transient(), "{err:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 6);
        assert_eq!(start.elapsed(), FETCH_TIMEOUT);
    }

    #[tokio::test]
    #[parallel]
    async fn provider_lazily_initializes_and_reuses_http_client() -> TestResult {
        let server = Server::run();
        server.expect(
            Expectation::matching(request::method_path("GET", "/allowedLocations"))
                .times(2)
                .respond_with(json_encoded(json!({
                    "encodedLocations": "0x123",
                    "locations": ["us-east1"]
                }))),
        );

        let mut mock = mock_bearer_credentials();
        mock.expect_universe_domain()
            .returning(|| Some(crate::constants::DEFAULT_UNIVERSE_DOMAIN.to_string()));
        let mock = Arc::new(mock);

        let provider = IAMAccessBoundaryProvider {
            credentials: Arc::downgrade(&mock),
            url: Some(server.url("/allowedLocations").to_string()),
            http_client: OnceLock::new(),
        };
        assert!(provider.http_client.get().is_none());

        assert_eq!(
            provider.fetch_access_boundary().await?.as_deref(),
            Some("0x123")
        );
        let first = provider.http_client.get().expect("initialized") as *const Client;

        assert_eq!(
            provider.fetch_access_boundary().await?.as_deref(),
            Some("0x123")
        );
        let second = provider.http_client.get().expect("reused") as *const Client;
        assert_eq!(first, second);
        Ok(())
    }
}
