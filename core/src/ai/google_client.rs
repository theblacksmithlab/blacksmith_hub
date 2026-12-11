use crate::models::common::ai::GoogleModel;
use anyhow::{anyhow, Context, Result};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tracing::{info, warn};

// Using v1beta for access to latest models (Gemini 3).
// Note: Response structure may change without notice.
const GOOGLE_API_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta/models/";

// Without a timeout a stalled Gemini call hangs the user request forever with nothing in the logs.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_ATTEMPTS: u32 = 2;
const RETRY_DELAY: Duration = Duration::from_secs(1);

fn build_http_client() -> Client {
    Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()
        .expect("Failed to build HTTP client for Google Gemini API")
}

#[derive(Clone)]
pub struct GoogleClient {
    client: Client,
    api_key: String,
}

#[derive(Serialize)]
struct GoogleRequest {
    contents: Vec<GoogleContent>,
    #[serde(rename = "systemInstruction", skip_serializing_if = "Option::is_none")]
    system_instruction: Option<GoogleSystemInstruction>,
    #[serde(rename = "generationConfig", skip_serializing_if = "Option::is_none")]
    generation_config: Option<GoogleGenerationConfig>,
}

#[derive(Serialize)]
struct GoogleContent {
    role: String,
    parts: Vec<GooglePart>,
}

#[derive(Serialize)]
struct GoogleSystemInstruction {
    parts: Vec<GooglePart>,
}

#[derive(Serialize)]
struct GooglePart {
    text: String,
}

#[derive(Serialize)]
struct GoogleGenerationConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(rename = "responseMimeType", skip_serializing_if = "Option::is_none")]
    response_mime_type: Option<String>,
}

#[derive(Deserialize)]
struct GoogleResponse {
    candidates: Option<Vec<GoogleCandidate>>,
    error: Option<GoogleError>,
}

#[derive(Deserialize)]
struct GoogleCandidate {
    content: Option<GoogleResponseContent>,
    #[serde(rename = "finishReason")]
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct GoogleResponseContent {
    parts: Vec<GoogleResponsePart>,
}

#[derive(Deserialize)]
struct GoogleResponsePart {
    text: Option<String>,
}

#[derive(Deserialize)]
struct GoogleError {
    message: String,
}

impl GoogleClient {
    /// Create a new GoogleClient using GOOGLE_API_KEY environment variable
    pub fn new() -> Result<Self> {
        let api_key = std::env::var("GOOGLE_API_KEY")
            .context("GOOGLE_API_KEY environment variable not set")?;

        Ok(Self {
            client: build_http_client(),
            api_key,
        })
    }

    /// Create a new GoogleClient with explicit API key
    pub fn with_api_key(api_key: String) -> Self {
        Self {
            client: build_http_client(),
            api_key,
        }
    }

    /// Send a chat completion request to Google Gemini API
    pub async fn chat_completion(
        &self,
        system_role: &str,
        user_message: &str,
        model: &GoogleModel,
        temperature: f32,
    ) -> Result<String> {
        let request_body = GoogleRequest {
            contents: vec![GoogleContent {
                role: "user".to_string(),
                parts: vec![GooglePart {
                    text: user_message.to_string(),
                }],
            }],
            system_instruction: if system_role.is_empty() {
                None
            } else {
                Some(GoogleSystemInstruction {
                    parts: vec![GooglePart {
                        text: system_role.to_string(),
                    }],
                })
            },
            generation_config: Some(GoogleGenerationConfig {
                temperature: Some(temperature),
                response_mime_type: None,
            }),
        };

        self.send_request(request_body, model).await
    }

    /// Send a chat completion request expecting JSON response
    pub async fn chat_completion_json(
        &self,
        system_role: &str,
        user_message: &str,
        model: &GoogleModel,
    ) -> Result<String> {
        if system_role.is_empty() {
            warn!("Google chat_completion_json called with empty system_role");
            return Ok("Error generating response... Please try again".to_string());
        }

        let request_body = GoogleRequest {
            contents: vec![GoogleContent {
                role: "user".to_string(),
                parts: vec![GooglePart {
                    text: user_message.to_string(),
                }],
            }],
            system_instruction: Some(GoogleSystemInstruction {
                parts: vec![GooglePart {
                    text: system_role.to_string(),
                }],
            }),
            generation_config: Some(GoogleGenerationConfig {
                temperature: Some(0.0),
                response_mime_type: Some("application/json".to_string()),
            }),
        };

        self.send_request(request_body, model).await
    }

    async fn send_request(
        &self,
        request_body: GoogleRequest,
        model: &GoogleModel,
    ) -> Result<String> {
        let url = format!(
            "{}{}:generateContent?key={}",
            GOOGLE_API_BASE_URL,
            model.as_str(),
            self.api_key
        );

        info!(
            "Sending request to Google Gemini API, model: {}",
            model.as_str()
        );

        let body = serde_json::to_vec(&request_body)
            .context("Failed to serialize Google Gemini API request")?;

        let raw_response = self.send_with_retry(&url, body, model).await?;

        let response_body: GoogleResponse = serde_json::from_str(&raw_response)
            .context("Failed to parse Google Gemini API response")?;

        if let Some(error) = response_body.error {
            return Err(anyhow!("Google Gemini API error: {}", error.message));
        }

        let candidates = response_body
            .candidates
            .ok_or_else(|| anyhow!("No candidates in Google Gemini API response"))?;

        // Check if response was blocked by safety filter
        if let Some(candidate) = candidates.first() {
            if candidate.content.is_none() {
                let reason = candidate.finish_reason.as_deref().unwrap_or("unknown");
                warn!("Google Gemini response blocked, finish_reason: {}", reason);
                return Ok("Error generating response... Please try again".to_string());
            }
        }

        let text = candidates
            .into_iter()
            .filter_map(|candidate| candidate.content)
            .flat_map(|content| content.parts)
            .filter_map(|part| part.text)
            .collect::<Vec<_>>()
            .join("");

        if text.is_empty() {
            return Err(anyhow!("Empty response from Google Gemini API"));
        }

        Ok(text)
    }

    async fn send_with_retry(
        &self,
        url: &str,
        body: Vec<u8>,
        model: &GoogleModel,
    ) -> Result<String> {
        let mut attempt = 1;
        loop {
            match self.try_send(url, body.clone()).await {
                Ok(text) => return Ok(text),
                Err((err, retryable)) if retryable && attempt < MAX_ATTEMPTS => {
                    warn!(
                        "Google Gemini API request failed (attempt {}/{}), model: {}: {:#}. Retrying",
                        attempt,
                        MAX_ATTEMPTS,
                        model.as_str(),
                        err
                    );
                    tokio::time::sleep(RETRY_DELAY).await;
                    attempt += 1;
                }
                Err((err, _)) => return Err(err),
            }
        }
    }

    /// Returns the raw response body, or the error with a flag telling whether a retry may help.
    /// Billing and auth errors (402/403) and bad requests are not retried.
    async fn try_send(
        &self,
        url: &str,
        body: Vec<u8>,
    ) -> std::result::Result<String, (anyhow::Error, bool)> {
        let response = self
            .client
            .post(url)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .map_err(|e| {
                let retryable = e.is_timeout() || e.is_connect() || e.is_request();
                (
                    anyhow::Error::new(e).context("Failed to send request to Google Gemini API"),
                    retryable,
                )
            })?;

        let status = response.status();
        if !status.is_success() {
            let error_text = response.text().await.unwrap_or_default();
            let retryable = status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS;
            return Err((
                anyhow!("Google Gemini API error ({}): {}", status, error_text),
                retryable,
            ));
        }

        response.text().await.map_err(|e| {
            let retryable = e.is_timeout();
            (
                anyhow::Error::new(e).context("Failed to read Google Gemini API response body"),
                retryable,
            )
        })
    }
}
