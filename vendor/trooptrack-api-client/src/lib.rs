pub mod models;

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use reqwest::{Method, StatusCode};
use serde::Serialize;
use serde_json::Value;
use thiserror::Error;

use models::{UserAchievementsQuery, UserPrivilegesEntity};

pub const DEFAULT_BASE_URL: &str = "https://shakertroop15.trooptrack.com/api";

#[derive(Debug, Clone)]
pub struct ApiClientConfig {
    pub base_url: String,
    pub partner_token: String,
    pub user_token: Option<String>,
    pub timeout: Duration,
    pub retry: RetryPolicy,
    /// Called before each wait between tries, e.g. to show that a request is being retried.
    pub on_retry: Option<RetryHook>,
}

impl ApiClientConfig {
    pub fn new(partner_token: impl Into<String>) -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_string(),
            partner_token: partner_token.into(),
            user_token: None,
            timeout: Duration::from_secs(30),
            retry: RetryPolicy::default(),
            on_retry: None,
        }
    }
}

/// When a request that failed for now is tried again.
///
/// A 429 is retried for any method, because the server did not act on the request. A 502, 503
/// or 504, a connection failure or a timeout is retried only for GET, HEAD, PUT, DELETE and
/// OPTIONS, because a POST may already have taken effect.
///
/// The wait is the response's `Retry-After` (seconds or an HTTP date) when it has one;
/// otherwise `base_delay`, doubled after each try, with random jitter, at most `max_delay`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Tries per request, the first one included; 1 turns retrying off.
    pub max_attempts: u32,
    pub base_delay: Duration,
    /// The longest single wait. A `Retry-After` longer than this is not waited out: the request
    /// fails with [`ApiError::RetryAfterTooLong`].
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self { max_attempts: 4, base_delay: Duration::from_secs(1), max_delay: Duration::from_secs(30) }
    }
}

impl RetryPolicy {
    /// Every request is tried once.
    pub fn none() -> Self {
        Self { max_attempts: 1, ..Self::default() }
    }

    /// The wait after failed try `attempt` (counted from 1) when the server didn't say;
    /// `jitter` is from 0 to 1 and scales the wait to between half and all of it.
    fn backoff(&self, attempt: u32, jitter: f64) -> Duration {
        let doubled = self.base_delay.saturating_mul(1u32 << attempt.saturating_sub(1).min(16));
        doubled.min(self.max_delay).mul_f64(0.5 + 0.5 * jitter.clamp(0.0, 1.0))
    }
}

/// A wait about to happen before a request is tried again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryNotice {
    pub method: Method,
    pub path: String,
    /// The try that failed, counted from 1.
    pub attempt: u32,
    /// The status that was returned; `None` for a connection failure or timeout.
    pub status: Option<StatusCode>,
    pub wait: Duration,
    /// Whether the wait came from the response's `Retry-After`.
    pub from_retry_after: bool,
}

/// A callback for [`RetryNotice`]s.
#[derive(Clone)]
pub struct RetryHook(pub Arc<dyn Fn(&RetryNotice) + Send + Sync>);

impl RetryHook {
    pub fn new(f: impl Fn(&RetryNotice) + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }
}

impl fmt::Debug for RetryHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RetryHook")
    }
}

#[derive(Debug, Error)]
pub enum ApiError {
    #[error("http client build failed: {0}")]
    HttpClientBuild(reqwest::Error),
    #[error("http request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("api returned status {status}: {body}")]
    HttpStatus { status: StatusCode, body: String },
    #[error("api returned status {status} and asked to wait {retry_after:?}, longer than the retry policy allows")]
    RetryAfterTooLong { status: StatusCode, retry_after: Duration },
    #[error("missing required user token for this endpoint")]
    MissingUserToken,
    #[error("invalid api response: {0}")]
    InvalidResponse(String),
}

#[derive(Clone, Debug)]
pub struct ApiClient {
    client: reqwest::Client,
    base_url: String,
    partner_token: String,
    user_token: Option<String>,
    retry: RetryPolicy,
    on_retry: Option<RetryHook>,
}

impl ApiClient {
    pub fn new(config: ApiClientConfig) -> Result<Self, ApiError> {
        let client = reqwest::Client::builder()
            .timeout(config.timeout)
            .build()
            .map_err(ApiError::HttpClientBuild)?;

        Ok(Self {
            client,
            base_url: config.base_url.trim_end_matches('/').to_string(),
            partner_token: config.partner_token,
            user_token: config.user_token,
            retry: config.retry,
            on_retry: config.on_retry,
        })
    }

    pub fn set_user_token(&mut self, token: impl Into<String>) {
        self.user_token = Some(token.into());
    }

    pub fn clear_user_token(&mut self) {
        self.user_token = None;
    }

    pub fn user_token(&self) -> Option<&str> {
        self.user_token.as_deref()
    }

    pub fn partner_token(&self) -> &str {
        &self.partner_token
    }

    pub async fn authenticate(
        &mut self,
        username: &str,
        password: &str,
    ) -> Result<Vec<UserPrivilegesEntity>, ApiError> {
        let mut extra_headers = HashMap::new();
        extra_headers.insert("X-Username", username.to_string());
        extra_headers.insert("X-User-Password", password.to_string());

        let response = self
            .request(
                Method::POST,
                "/v1/tokens",
                None::<&[(&str, &str)]>,
                None::<&HashMap<&str, String>>,
                false,
                Some(extra_headers),
            )
            .await?;

        // POST /v1/tokens returns {"users": [...]}, a wrapper object around
        // the array, unlike GET /v1/tokens which returns a bare array.
        // Normalize both shapes into a Vec so callers have a consistent contract.
        let privileges: Vec<UserPrivilegesEntity> = if let Some(users) = response.get("users") {
            serde_json::from_value(users.clone())
                .map_err(|err| ApiError::InvalidResponse(err.to_string()))?
        } else {
            serde_json::from_value(response)
                .map_err(|err| ApiError::InvalidResponse(err.to_string()))?
        };

        if let Some(token) = privileges.first().and_then(|p| p.token.clone()) {
            self.user_token = Some(token);
        }

        Ok(privileges)
    }

    pub async fn get_token_privileges(&self) -> Result<Value, ApiError> {
        self.request(
            Method::GET,
            "/v1/tokens",
            None::<&[(&str, &str)]>,
            None::<&HashMap<&str, String>>,
            true,
            None,
        )
        .await
    }

    pub async fn get_my_basic_info(&self) -> Result<Value, ApiError> {
        self.request(
            Method::GET,
            "/v1/tokens/my_basic_info",
            None::<&[(&str, &str)]>,
            None::<&HashMap<&str, String>>,
            false,
            None,
        )
        .await
    }

    pub async fn get_events(&self, start_on: &str, end_on: &str) -> Result<Value, ApiError> {
        self.request(
            Method::GET,
            "/v1/events",
            Some(&[("start_on", start_on), ("end_on", end_on)]),
            None::<&HashMap<&str, String>>,
            true,
            None,
        )
        .await
    }

    pub async fn get_event(&self, id: i64) -> Result<Value, ApiError> {
        self.request(
            Method::GET,
            &format!("/v1/events/{id}"),
            None::<&[(&str, &str)]>,
            None::<&HashMap<&str, String>>,
            true,
            None,
        )
        .await
    }

    pub async fn get_event_types(&self) -> Result<Value, ApiError> {
        self.request(
            Method::GET,
            "/v1/events/types",
            None::<&[(&str, &str)]>,
            None::<&HashMap<&str, String>>,
            true,
            None,
        )
        .await
    }

    pub async fn get_users(&self) -> Result<Value, ApiError> {
        self.request(
            Method::GET,
            "/v1/users",
            None::<&[(&str, &str)]>,
            None::<&HashMap<&str, String>>,
            true,
            None,
        )
        .await
    }

    pub async fn get_user(&self, id: i64) -> Result<Value, ApiError> {
        self.request(
            Method::GET,
            &format!("/v1/users/{id}"),
            None::<&[(&str, &str)]>,
            None::<&HashMap<&str, String>>,
            true,
            None,
        )
        .await
    }

    pub async fn get_achievements(&self) -> Result<Value, ApiError> {
        self.request(
            Method::GET,
            "/v1/achievements",
            None::<&[(&str, &str)]>,
            None::<&HashMap<&str, String>>,
            true,
            None,
        )
        .await
    }

    pub async fn get_achievement(&self, id: i64, award_type_id: i64) -> Result<Value, ApiError> {
        let query = vec![("award_type_id", award_type_id.to_string())];
        self.request(
            Method::GET,
            &format!("/v1/achievements/{id}"),
            Some(&query),
            None::<&HashMap<&str, String>>,
            true,
            None,
        )
        .await
    }

    pub async fn get_award_types(&self) -> Result<Value, ApiError> {
        self.request(
            Method::GET,
            "/v1/award_types",
            None::<&[(&str, &str)]>,
            None::<&HashMap<&str, String>>,
            true,
            None,
        )
        .await
    }

    pub async fn get_award_type(&self, id: i64) -> Result<Value, ApiError> {
        self.request(
            Method::GET,
            &format!("/v1/award_types/{id}"),
            None::<&[(&str, &str)]>,
            None::<&HashMap<&str, String>>,
            true,
            None,
        )
        .await
    }

    pub async fn get_mailing_lists(&self) -> Result<Value, ApiError> {
        self.request(
            Method::GET,
            "/v1/mailing_lists",
            None::<&[(&str, &str)]>,
            None::<&HashMap<&str, String>>,
            true,
            None,
        )
        .await
    }

    pub async fn post_mailing_list_message(
        &self,
        id: &str,
        subject: &str,
        body: &str,
    ) -> Result<Value, ApiError> {
        let mut form = HashMap::new();
        form.insert("message[subject]", subject.to_string());
        form.insert("message[body]", body.to_string());

        self.request(
            Method::POST,
            &format!("/v1/mailing_lists/{id}"),
            None::<&[(&str, &str)]>,
            Some(&form),
            true,
            None,
        )
        .await
    }

    pub async fn get_photo_albums(&self) -> Result<Value, ApiError> {
        self.request(
            Method::GET,
            "/v1/photo_albums",
            None::<&[(&str, &str)]>,
            None::<&HashMap<&str, String>>,
            true,
            None,
        )
        .await
    }

    pub async fn get_photo_album(&self, id: &str) -> Result<Value, ApiError> {
        self.request(
            Method::GET,
            &format!("/v1/photo_albums/{id}"),
            None::<&[(&str, &str)]>,
            None::<&HashMap<&str, String>>,
            true,
            None,
        )
        .await
    }

    pub async fn get_offline(&self, troop_id: &str) -> Result<Value, ApiError> {
        self.request(
            Method::GET,
            "/v1/offline",
            Some(&[("troop_id", troop_id)]),
            None::<&HashMap<&str, String>>,
            true,
            None,
        )
        .await
    }

    pub async fn get_user_achievements(
        &self,
        query: UserAchievementsQuery,
    ) -> Result<Value, ApiError> {
        let mut query_params: Vec<(&str, String)> = Vec::new();
        if let Some(v) = query.award_type_id {
            query_params.push(("award_type_id", v.to_string()));
        }
        if let Some(v) = query.user_id {
            query_params.push(("user_id", v.to_string()));
        }
        if let Some(v) = query.patrol_id {
            query_params.push(("patrol_id", v.to_string()));
        }
        if let Some(v) = query.achievement_id {
            query_params.push(("achievement_id", v.to_string()));
        }

        self.request(
            Method::GET,
            "/v1/user_achievements",
            Some(&query_params),
            None::<&HashMap<&str, String>>,
            true,
            None,
        )
        .await
    }

    pub async fn get_user_achievement(
        &self,
        id: i64,
        award_type_id: i64,
    ) -> Result<Value, ApiError> {
        let query = vec![("award_type_id", award_type_id.to_string())];
        self.request(
            Method::GET,
            &format!("/v1/user_achievements/{id}"),
            Some(&query),
            None::<&HashMap<&str, String>>,
            true,
            None,
        )
        .await
    }

    pub async fn get_user_achievement_parameters(&self) -> Result<Value, ApiError> {
        self.request(
            Method::GET,
            "/v1/user_achievements/parameters",
            None::<&[(&str, &str)]>,
            None::<&HashMap<&str, String>>,
            true,
            None,
        )
        .await
    }

    pub async fn raw_request(
        &self,
        method: Method,
        path: &str,
        query: Option<&Vec<(&str, String)>>,
        form: Option<&HashMap<&str, String>>,
        requires_user_token: bool,
    ) -> Result<Value, ApiError> {
        self.request(method, path, query, form, requires_user_token, None)
            .await
    }

    async fn request<Q, F>(
        &self,
        method: Method,
        path: &str,
        query: Option<&Q>,
        form: Option<&F>,
        requires_user_token: bool,
        extra_headers: Option<HashMap<&str, String>>,
    ) -> Result<Value, ApiError>
    where
        Q: Serialize + ?Sized,
        F: Serialize + ?Sized,
    {
        if requires_user_token && self.user_token.is_none() {
            return Err(ApiError::MissingUserToken);
        }

        let idempotent = matches!(
            method,
            Method::GET | Method::HEAD | Method::PUT | Method::DELETE | Method::OPTIONS
        );
        let mut attempt = 1;
        loop {
            let last = attempt >= self.retry.max_attempts;
            let req = self.build_request(method.clone(), path, query, form, extra_headers.as_ref());

            let response = match req.send().await {
                Ok(response) => response,
                Err(err) if !last && idempotent && (err.is_connect() || err.is_timeout()) => {
                    self.wait_before_retry(&method, path, attempt, None, None).await;
                    attempt += 1;
                    continue;
                }
                Err(err) => return Err(err.into()),
            };
            let status = response.status();
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| parse_retry_after(v, SystemTime::now()));
            let body = response.text().await?;

            if status.is_success() {
                return parse_api_body(&body);
            }
            let retryable = status == StatusCode::TOO_MANY_REQUESTS
                || (idempotent
                    && matches!(
                        status,
                        StatusCode::BAD_GATEWAY
                            | StatusCode::SERVICE_UNAVAILABLE
                            | StatusCode::GATEWAY_TIMEOUT
                    ));
            if last || !retryable {
                return Err(ApiError::HttpStatus { status, body });
            }
            if let Some(wait) = retry_after.filter(|w| *w > self.retry.max_delay) {
                return Err(ApiError::RetryAfterTooLong { status, retry_after: wait });
            }
            self.wait_before_retry(&method, path, attempt, Some(status), retry_after).await;
            attempt += 1;
        }
    }

    fn build_request<Q, F>(
        &self,
        method: Method,
        path: &str,
        query: Option<&Q>,
        form: Option<&F>,
        extra_headers: Option<&HashMap<&str, String>>,
    ) -> reqwest::RequestBuilder
    where
        Q: Serialize + ?Sized,
        F: Serialize + ?Sized,
    {
        let url = format!("{}{}", self.base_url, path);
        let mut req = self
            .client
            .request(method, url)
            .header("X-Partner-Token", &self.partner_token)
            .header("Accept", "application/json");

        if let Some(user_token) = &self.user_token {
            req = req.header("X-User-Token", user_token);
        }

        if let Some(extra_headers) = extra_headers {
            for (name, value) in extra_headers {
                req = req.header(*name, value);
            }
        }

        if let Some(query) = query {
            req = req.query(query);
        }

        if let Some(form) = form {
            req = req.form(form);
        }
        req
    }

    async fn wait_before_retry(
        &self,
        method: &Method,
        path: &str,
        attempt: u32,
        status: Option<StatusCode>,
        retry_after: Option<Duration>,
    ) {
        let wait = retry_after.unwrap_or_else(|| self.retry.backoff(attempt, jitter()));
        if let Some(hook) = &self.on_retry {
            (hook.0)(&RetryNotice {
                method: method.clone(),
                path: path.to_string(),
                attempt,
                status,
                wait,
                from_retry_after: retry_after.is_some(),
            });
        }
        tokio::time::sleep(wait).await;
    }
}

/// A `Retry-After` value: whole seconds, or an HTTP date (a date in the past means now).
fn parse_retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    if let Ok(secs) = value.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let at = httpdate::parse_http_date(value).ok()?;
    Some(at.duration_since(now).unwrap_or(Duration::ZERO))
}

/// A number from 0 to 1, different each call; enough to keep clients from retrying in step.
fn jitter() -> f64 {
    use std::hash::BuildHasher;
    let n = std::collections::hash_map::RandomState::new().hash_one(SystemTime::now());
    (n >> 11) as f64 / (1u64 << 53) as f64
}

fn parse_api_body(body: &str) -> Result<Value, ApiError> {
    if body.trim().is_empty() {
        return Ok(serde_json::json!({ "ok": true }));
    }

    if let Ok(json) = serde_json::from_str::<Value>(body) {
        return Ok(json);
    }

    Ok(serde_json::json!({ "raw": body }))
}

#[cfg(test)]
mod tests {
    use super::{parse_api_body, parse_retry_after, RetryPolicy};
    use std::time::{Duration, SystemTime};

    #[test]
    fn retry_after_in_seconds() {
        assert_eq!(parse_retry_after(" 120 ", SystemTime::now()), Some(Duration::from_secs(120)));
        assert_eq!(parse_retry_after("0", SystemTime::now()), Some(Duration::ZERO));
    }

    #[test]
    fn retry_after_as_http_date() {
        let now = httpdate::parse_http_date("Sun, 06 Dec 2026 15:00:00 GMT").unwrap();
        assert_eq!(
            parse_retry_after("Sun, 06 Dec 2026 15:00:45 GMT", now),
            Some(Duration::from_secs(45))
        );
        assert_eq!(parse_retry_after("Sun, 06 Dec 2026 14:59:00 GMT", now), Some(Duration::ZERO));
    }

    #[test]
    fn retry_after_garbage_is_ignored() {
        assert_eq!(parse_retry_after("soon", SystemTime::now()), None);
        assert_eq!(parse_retry_after("-5", SystemTime::now()), None);
    }

    #[test]
    fn backoff_doubles_and_stops_at_the_cap() {
        let p = RetryPolicy {
            max_attempts: 10,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(5),
        };
        assert_eq!(p.backoff(1, 1.0), Duration::from_secs(1));
        assert_eq!(p.backoff(2, 1.0), Duration::from_secs(2));
        assert_eq!(p.backoff(3, 1.0), Duration::from_secs(4));
        assert_eq!(p.backoff(4, 1.0), Duration::from_secs(5));
        assert_eq!(p.backoff(40, 1.0), Duration::from_secs(5));
        assert_eq!(p.backoff(2, 0.0), Duration::from_secs(1));
    }

    #[test]
    fn parse_json_body() {
        let value = parse_api_body("{\"x\":1}").expect("must parse");
        assert_eq!(value["x"], 1);
    }

    #[test]
    fn parse_non_json_body() {
        let value = parse_api_body("created").expect("must parse");
        assert_eq!(value["raw"], "created");
    }

    #[test]
    fn parse_empty_body() {
        let value = parse_api_body("\n").expect("must parse");
        assert_eq!(value["ok"], true);
    }
}
