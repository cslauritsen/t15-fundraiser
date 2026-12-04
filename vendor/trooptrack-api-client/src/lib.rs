pub mod models;

use std::collections::HashMap;
use std::time::Duration;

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
}

impl ApiClientConfig {
    pub fn new(partner_token: impl Into<String>) -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_string(),
            partner_token: partner_token.into(),
            user_token: None,
            timeout: Duration::from_secs(30),
        }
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
                req = req.header(name, value);
            }
        }

        if let Some(query) = query {
            req = req.query(query);
        }

        if let Some(form) = form {
            req = req.form(form);
        }

        let response = req.send().await?;
        let status = response.status();
        let body = response.text().await?;

        if !status.is_success() {
            return Err(ApiError::HttpStatus { status, body });
        }

        parse_api_body(&body)
    }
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
    use super::parse_api_body;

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
