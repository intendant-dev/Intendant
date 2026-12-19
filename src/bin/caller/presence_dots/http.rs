//! Account-bound, pinned profile GETs. The default probe reads headers only;
//! explicit identity inspection downloads bounded JSON, never challenge or
//! error bodies. No cookies, attestation, redirect, or challenge solver.

use super::{profile, routing};
use crate::codex_cloud::CodexAuth;
use reqwest::{
    header::{HeaderMap, ACCEPT, CONTENT_TYPE},
    redirect::Policy,
    StatusCode,
};
use serde::Serialize;
use serde_json::Value;
use std::time::Duration;

const PROFILE_URL: &str = "https://chatgpt.com/backend-api/tbo/primary";
const HTTP_TIMEOUT: Duration = Duration::from_secs(8);
const IDENTITY_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_PROFILE_BYTES: usize = 256 * 1024;

// Closed GET-only routes, never arbitrary paths or caller-selected origins.
pub(super) enum ProfileRoute<'a> {
    Primary,
    ByThread(&'a str),
    RootThread(&'a str),
    List(Option<&'a str>),
}

// No Debug: successful bodies contain private provider identities. Every
// failed POST is outcome-unknown, even a rejection, until read reconciliation.
pub(super) enum CreationOutcome {
    Received(Value, u16),
    Unknown {
        state: &'static str,
        status: Option<u16>,
    },
}

// A receipt is private, bounded provider data, never a diagnostic or IAM grant.
pub(super) enum ProbeOutcome {
    Received(Value, u16),
    Unknown {
        state: &'static str,
        status: Option<u16>,
    },
}

pub(super) struct ProfileClient {
    client: reqwest::Client,
    base: String,
    headers: HeaderMap,
}

#[derive(Debug, Serialize)]
pub(super) struct HttpReport {
    state: &'static str,
    account_routing_verified: bool,
    http_status: Option<u16>,
    eligibility_validated: bool,
    stable_dot_identity_validated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    root_rotation_observed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    messaging_room_linked: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    schema_observation: Option<profile::SchemaObservation>,
}

impl HttpReport {
    pub(super) fn new(state: &'static str, routed: bool, status: Option<u16>) -> Self {
        Self {
            state,
            account_routing_verified: routed,
            http_status: status,
            eligibility_validated: false,
            stable_dot_identity_validated: false,
            root_rotation_observed: None,
            messaging_room_linked: None,
            schema_observation: None,
        }
    }

    pub(super) fn state_label(&self) -> &'static str {
        self.state
    }

    pub(super) fn identity_validated(&self) -> bool {
        self.stable_dot_identity_validated
    }

    pub(super) fn with_schema(mut self, observation: profile::SchemaObservation) -> Self {
        self.schema_observation = Some(observation);
        self
    }

    pub(super) fn identity_verified(rotated: bool, room_linked: bool) -> Self {
        Self {
            stable_dot_identity_validated: true,
            root_rotation_observed: Some(rotated),
            messaging_room_linked: Some(room_linked),
            ..Self::new("profile_identity_verified", true, Some(200))
        }
    }
}

pub(super) async fn diagnose(auth: &CodexAuth, read_profile: bool) -> HttpReport {
    tokio::time::timeout(IDENTITY_TIMEOUT, diagnose_inner(auth, read_profile))
        .await
        .unwrap_or_else(|_| HttpReport::new("profile_diagnostic_timed_out", false, None))
}

async fn diagnose_inner(auth: &CodexAuth, read_profile: bool) -> HttpReport {
    if let Err(failure) = routing::discover(auth).await {
        return HttpReport::new(failure.label(), false, None);
    }
    let headers = match auth.diagnostic_http_headers() {
        Ok(headers) => headers,
        Err(_) => return HttpReport::new("subscription_credential_invalid", true, None),
    };
    // Honest identity, no cookie jar, no arbitrary origin or redirect.
    let client = match client_builder().build() {
        Ok(client) => client,
        Err(_) => return HttpReport::new("http_client_unavailable", true, None),
    };
    if !read_profile {
        return probe(&client, PROFILE_URL, headers).await;
    }
    let profile_client = ProfileClient {
        client,
        base: "https://chatgpt.com/backend-api/tbo".into(),
        headers,
    };
    profile::diagnose(&profile_client, |id| async move {
        super::verify_current_root(auth, &id).await
    })
    .await
}

impl ProfileClient {
    pub(super) async fn account_bound(auth: &CodexAuth) -> Result<Self, HttpReport> {
        routing::discover(auth)
            .await
            .map_err(|failure| HttpReport::new(failure.label(), false, None))?;
        let headers = auth
            .diagnostic_http_headers()
            .map_err(|_| HttpReport::new("subscription_credential_invalid", true, None))?;
        let client = client_builder()
            .build()
            .map_err(|_| HttpReport::new("http_client_unavailable", true, None))?;
        Ok(Self {
            client,
            base: "https://chatgpt.com/backend-api/tbo".into(),
            headers,
        })
    }

    pub(super) async fn read(&self, route: ProfileRoute<'_>) -> Result<Value, HttpReport> {
        if let ProfileRoute::List(cursor) = route {
            if cursor
                .is_some_and(|s| s.is_empty() || s.len() > 512 || s.chars().any(char::is_control))
            {
                return Err(HttpReport::new("profile_cursor_invalid", true, None));
            }
            let mut url = reqwest::Url::parse(&self.base)
                .map_err(|_| HttpReport::new("profile_route_identity_invalid", true, None))?;
            url.query_pairs_mut().append_pair("limit", "25");
            if let Some(cursor) = cursor {
                url.query_pairs_mut().append_pair("cursor", cursor);
            }
            return read_json(&self.client, url.as_str(), self.headers.clone()).await;
        }
        let mut url = reqwest::Url::parse(&self.base)
            .map_err(|_| HttpReport::new("profile_route_identity_invalid", true, None))?;
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| HttpReport::new("profile_route_identity_invalid", true, None))?;
        match route {
            ProfileRoute::Primary => {
                segments.push("primary");
            }
            ProfileRoute::ByThread(id) => {
                if !profile::valid_thread_id(id) {
                    return Err(HttpReport::new(
                        "profile_route_identity_invalid",
                        true,
                        None,
                    ));
                }
                segments.push("by-thread").push(id);
            }
            ProfileRoute::RootThread(id) => {
                if !profile::valid_resource_id(id) {
                    return Err(HttpReport::new(
                        "profile_route_identity_invalid",
                        true,
                        None,
                    ));
                }
                // Url's segment API escapes slash, query, fragment and percent
                // characters. Provider ids cannot replace the pinned origin,
                // base route, or this fixed suffix, even when not plain atoms.
                segments.push(id).push("root-thread");
            }
            ProfileRoute::List(_) => unreachable!("handled above"),
        }
        drop(segments);
        read_json(&self.client, url.as_str(), self.headers.clone()).await
    }

    /// Exactly one explicitly additional-dot POST, not primary selection,
    /// onboarding messages, attestation or an alternate transport. The caller
    /// must durably journal intent BEFORE invoking this method.
    pub(super) async fn create_additional(&self, label: &str) -> CreationOutcome {
        let unknown = |state, status| CreationOutcome::Unknown { state, status };
        let response = match self
            .client
            .post(&self.base)
            .headers(self.headers.clone())
            .header(ACCEPT, "application/json")
            .timeout(Duration::from_secs(540))
            .json(&serde_json::json!({
                "display_name": label,
                "create_thread": true,
                "create_additional": true,
                "should_initialize": true
            }))
            .send()
            .await
        {
            Ok(response) => response,
            Err(_) => return unknown("creation_transport_outcome_unknown", None),
        };
        let status = response.status();
        let gate = classify(status, response.headers());
        if gate.state != "profile_response_unvalidated" {
            return unknown(gate.state, Some(status.as_u16()));
        }
        if !matches!(status, StatusCode::OK | StatusCode::CREATED) {
            return unknown("creation_status_unconfirmed", Some(status.as_u16()));
        }
        match bounded_json(response).await {
            Ok(value) => CreationOutcome::Received(value, status.as_u16()),
            Err(_) => unknown("creation_response_outcome_unknown", Some(status.as_u16())),
        }
    }

    fn message_url(&self, room: &str) -> Result<reqwest::Url, HttpReport> {
        if !profile::valid_segment(room) {
            return Err(HttpReport::new("probe_room_identity_invalid", true, None));
        }
        let mut url = reqwest::Url::parse(&self.base)
            .map_err(|_| HttpReport::new("probe_route_invalid", true, None))?;
        url.path_segments_mut()
            .map_err(|_| HttpReport::new("probe_route_invalid", true, None))?
            .pop()
            .push("messaging")
            .push("rooms")
            .push(room)
            .push("messages");
        Ok(url)
    }

    /// One fixed, clearly labeled probe. No arbitrary text, native proofs,
    /// integrity flags, resume, alternate transport or automatic retry.
    /// Durable intent and fresh primary identity must precede this call.
    pub(super) async fn send_existing_probe(&self, room: &str, attempt: &str) -> ProbeOutcome {
        let unknown = |state, status| ProbeOutcome::Unknown { state, status };
        let url = match self.message_url(room) {
            Ok(url) => url,
            Err(_) => return unknown("probe_room_identity_invalid", None),
        };
        if !profile::valid_thread_id(attempt) {
            return unknown("probe_request_identity_invalid", None);
        }
        let response = match self
            .client
            .post(url)
            .headers(self.headers.clone())
            .header(ACCEPT, "application/json")
            .timeout(Duration::from_secs(30))
            .json(&super::text_probe::request_body(attempt))
            .send()
            .await
        {
            Ok(response) => response,
            Err(_) => return unknown("probe_transport_outcome_unknown", None),
        };
        let status = response.status();
        let gate = classify(status, response.headers());
        if gate.state != "profile_response_unvalidated" {
            return unknown(gate.state, Some(status.as_u16()));
        }
        if !matches!(status, StatusCode::OK | StatusCode::CREATED) {
            return unknown("probe_status_unconfirmed", Some(status.as_u16()));
        }
        match bounded_json(response).await {
            Ok(value) => ProbeOutcome::Received(value, status.as_u16()),
            Err(_) => unknown("probe_receipt_outcome_unknown", Some(status.as_u16())),
        }
    }

    /// Bounded room reads only. Provider text is data and never leaves the
    /// caller's closed receipt/nonce matcher or authorizes a local action.
    pub(super) async fn read_probe_messages(
        &self,
        room: &str,
        around: Option<&str>,
    ) -> Result<Value, HttpReport> {
        if around.is_some_and(|id| !profile::valid_resource_id(id)) {
            return Err(HttpReport::new(
                "probe_message_identity_invalid",
                true,
                None,
            ));
        }
        let mut url = self.message_url(room)?;
        url.query_pairs_mut().append_pair("limit", "20");
        if let Some(around) = around {
            url.query_pairs_mut().append_pair("around", around);
        }
        read_json(&self.client, url.as_str(), self.headers.clone()).await
    }

    #[cfg(test)]
    pub(super) fn fixture(base: String, headers: HeaderMap) -> Self {
        Self {
            client: client_builder().no_proxy().build().unwrap(),
            base,
            headers,
        }
    }
}

fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .user_agent(format!(
            "intendant-dots-diagnostic/{}",
            env!("CARGO_PKG_VERSION")
        ))
}

// Only production's pinned URL is used. The private URL seam is for
// hermetic loopback tests and is never exposed in configuration or argv.
async fn probe(client: &reqwest::Client, url: &str, headers: HeaderMap) -> HttpReport {
    match client
        .get(url)
        .headers(headers)
        .header(ACCEPT, "application/json")
        .send()
        .await
    {
        Ok(response) => {
            // Do not download or parse a challenge, profile, error body or
            // account identifiers. Headers alone suffice for this diagnosis.
            classify(response.status(), response.headers())
        }
        Err(_) => HttpReport::new("http_transport_failed", true, None),
    }
}

async fn read_json(
    client: &reqwest::Client,
    url: &str,
    headers: HeaderMap,
) -> Result<Value, HttpReport> {
    let response = client
        .get(url)
        .headers(headers)
        .header(ACCEPT, "application/json")
        .send()
        .await
        .map_err(|_| HttpReport::new("http_transport_failed", true, None))?;
    let status = response.status();
    let gate = classify(status, response.headers());
    if gate.state != "profile_response_unvalidated" {
        return Err(gate);
    }
    if status != StatusCode::OK {
        return Err(HttpReport::new(
            "profile_status_unexpected",
            true,
            Some(status.as_u16()),
        ));
    }
    bounded_json(response)
        .await
        .map_err(|state| HttpReport::new(state, true, Some(status.as_u16())))
}

async fn bounded_json(mut response: reqwest::Response) -> Result<Value, &'static str> {
    if response
        .content_length()
        .is_some_and(|n| n > MAX_PROFILE_BYTES as u64)
    {
        return Err("profile_body_oversized");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "profile_body_failed")? {
        if chunk.len() > MAX_PROFILE_BYTES.saturating_sub(body.len()) {
            return Err("profile_body_oversized");
        }
        body.extend_from_slice(&chunk);
    }
    // serde_json retains its recursion bound. Never include parse errors or
    // raw JSON: provider content can reflect credentials or private text.
    serde_json::from_slice(&body).map_err(|_| "profile_body_invalid_json")
}

fn classify(status: StatusCode, headers: &HeaderMap) -> HttpReport {
    let state = if headers.get("cf-mitigated").and_then(|v| v.to_str().ok()) == Some("challenge") {
        "provider_edge_challenge"
    } else if status.is_redirection() {
        "redirect_refused"
    } else if status == StatusCode::UNAUTHORIZED {
        "unauthorized"
    } else if status == StatusCode::FORBIDDEN {
        "forbidden_unknown"
    } else if !status.is_success() {
        "http_refused"
    } else if headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(';')
                .next()
                .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"))
        })
    {
        "profile_response_unvalidated"
    } else {
        "unexpected_media_type"
    };
    HttpReport::new(state, true, Some(status.as_u16()))
}
