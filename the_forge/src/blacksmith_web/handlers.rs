use anyhow::Result;
use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures::stream;
use std::convert::Infallible;
use std::time::Duration;
use tokio::sync::mpsc;
use base64::{engine::general_purpose::STANDARD, Engine};
use blacksmith_core::ai::common::openai::raw_openai_processing;
use blacksmith_core::ai::common::voice_processing::openai_base_tts;
use blacksmith_core::local_db::blacksmith_web::chat_history_storage::fetch_chat_history_from_db;
use blacksmith_core::message_processing_flow::web::default_message_handler::default_message_handler;
use blacksmith_core::models::blacksmith_web::blacksmith_web::ChatMessage;
use blacksmith_core::models::blacksmith_web::blacksmith_web::{
    BlacksmithWebServerResponse, BlacksmithWebTTSRequest, BlacksmithWebTTSResponse,
    BlacksmithWebUserRequest,
};
use blacksmith_core::models::common::ai::OpenAIModel;
use blacksmith_core::models::common::app_name::AppName;
use blacksmith_core::models::common::link_variant::LinkVariant;
use blacksmith_core::models::common::system_roles::{AppsSystemRoles, BlacksmithLabRoleType, W3ARoleType};
use blacksmith_core::state::blacksmith_web::app_state::BlacksmithWebAppState;
use blacksmith_core::utils::common::get_system_role_or_fallback;
use std::collections::HashMap;
use std::fs;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;
use tracing::log::info;
use tracing::{error, warn};
use uuid::Uuid;

// Client-side VPNs and proxies drop HTTP connections that stay silent for ~30s, while LLM
// processing often takes longer. Leading whitespace is valid JSON, so the frontend's
// response.json() still parses the body unchanged.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);

pub(crate) async fn handle_blacksmith_web_user_request(
    State(blacksmith_web_app_state): State<Arc<BlacksmithWebAppState>>,
    Json(request): Json<BlacksmithWebUserRequest>,
) -> Response {
    let app_name = match AppName::from_str(&request.app_name) {
        Ok(app) => app,
        Err(_) => {
            warn!("Unsupported app_name received from frontend: {}. Processing request as Blacksmith Web", request.app_name);
            AppName::BlacksmithWeb
        }
    };

    let user_id = request.user_id;
    let request_text = request.text;
    let link_variant = LinkVariant::from_opt(request.link_variant.as_deref());

    info!(
        "App-Source: {} | Link-Variant: {:?} | Got text message from user: {}: {}",
        app_name, link_variant, user_id, request_text
    );

    let (tx, rx) = mpsc::channel::<Bytes>(8);

    // Processing runs in its own task so it finishes (and lands in chat history)
    // even if the client disconnects mid-way.
    tokio::spawn(async move {
        let processing = default_message_handler(
            &request_text,
            blacksmith_web_app_state,
            &user_id,
            &app_name,
            link_variant,
        );
        tokio::pin!(processing);

        let _ = tx.try_send(Bytes::from_static(b" "));
        let mut keepalive = tokio::time::interval(KEEPALIVE_INTERVAL);
        keepalive.tick().await;

        let (response, extra_data) = loop {
            tokio::select! {
                result = &mut processing => break result,
                _ = keepalive.tick() => {
                    let _ = tx.try_send(Bytes::from_static(b" "));
                }
            }
        };

        info!(
            "\n==============================================================================\n\n\
        User query: {}\n\n\
        ------------------------------\n\n\
        Response: {}\n\
        ==============================================================================",
            request_text, response
        );

        let body = BlacksmithWebServerResponse {
            text: response,
            extra_data_parsed: extra_data,
        };

        match serde_json::to_vec(&body) {
            Ok(json) => {
                if tx.send(Bytes::from(json)).await.is_err() {
                    warn!(
                        "Client disconnected before receiving the response, user: {}",
                        user_id
                    );
                }
            }
            Err(e) => error!("Failed to serialize Blacksmith Web response: {}", e),
        }
    });

    let body_stream = stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|chunk| (Ok::<Bytes, Infallible>(chunk), rx))
    });

    match Response::builder()
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-cache")
        // Tells nginx not to buffer, so keepalive bytes reach the client right away
        .header("X-Accel-Buffering", "no")
        .body(Body::from_stream(body_stream))
    {
        Ok(response) => response,
        Err(e) => {
            error!("Failed to build streaming response: {}", e);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

pub(crate) async fn handle_blacksmith_web_chat_fetch(
    State(blacksmith_web_app_state): State<Arc<BlacksmithWebAppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Json<Vec<ChatMessage>> {
    let app_name = match params.get("app_name") {
        Some(name) => match AppName::from_str(name) {
            Ok(app) => app,
            Err(_) => return Json(vec![]),
        },
        None => return Json(vec![]),
    };

    let user_id = match params.get("user_id") {
        Some(id) => id.clone(),
        None => return Json(vec![]),
    };

    match fetch_chat_history_from_db(
        &blacksmith_web_app_state.local_db_pool,
        &user_id,
        app_name.as_str(),
        Some(20),
    )
    .await
    {
        Ok(chat_history) => Json(chat_history),
        Err(_) => Json(vec![]),
    }
}

pub(crate) async fn handle_blacksmith_web_tts_request(
    State(blacksmith_web_app_state): State<Arc<BlacksmithWebAppState>>,
    Json(request): Json<BlacksmithWebTTSRequest>,
) -> Json<BlacksmithWebTTSResponse> {
    let app_name = match AppName::from_str(&request.app_name) {
        Ok(app) => app,
        Err(_) => {
            warn!("Unsupported app type: {}", request.app_name);
            AppName::BlacksmithWeb
        }
    };

    let user_id = request.user_id;
    let request_text = request.text;

    let temp_dir = app_name.temp_dir();

    info!(
        "App-Source: {} | Got TTS request from user: {} for text: {}",
        app_name, user_id, request_text
    );

    let processed_text =
        match prepare_text_for_tts_fn(&app_name, blacksmith_web_app_state.clone(), &request_text)
            .await
        {
            Ok(clean_text) => clean_text,
            Err(err) => {
                warn!(
                    "Failed to pre-process text for TTS: {}. Using original text.",
                    err
                );
                request_text.clone()
            }
        };

    match openai_base_tts(&processed_text, blacksmith_web_app_state.clone(), 1.3).await {
        Ok(audio_response) => {
            let temp_file_id = Uuid::new_v4().to_string();
            let audio_file_path = temp_dir.join(format!("{}.mp3", temp_file_id));

            if let Err(e) = audio_response.save(&audio_file_path).await {
                error!("Failed to save audio file: {}", e);
                return Json(BlacksmithWebTTSResponse {
                    audio_data: String::new(),
                });
            }

            match read_audio_file_as_base64(&audio_file_path) {
                Ok(audio_data) => {
                    if let Err(e) = fs::remove_file(&audio_file_path) {
                        error!(
                            "Failed to delete TTS temp file {:?}: {}",
                            audio_file_path, e
                        );
                    }

                    info!("TTS request processed successfully!");

                    Json(BlacksmithWebTTSResponse { audio_data })
                }
                Err(e) => {
                    error!("Failed to read audio file with TTS result: {}", e);
                    Json(BlacksmithWebTTSResponse {
                        audio_data: String::new(),
                    })
                }
            }
        }
        Err(e) => {
            error!("TTS generation failed: {}", e);
            Json(BlacksmithWebTTSResponse {
                audio_data: String::new(),
            })
        }
    }
}

fn read_audio_file_as_base64(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut buffer = Vec::new();
    file.read_to_end(&mut buffer)?;
    Ok(STANDARD.encode(&buffer))
}

async fn prepare_text_for_tts_fn(
    app_name: &AppName,
    blacksmith_web_app_state: Arc<BlacksmithWebAppState>,
    text_to_process: &str,
) -> Result<String> {
    let system_role = match app_name {
        AppName::W3AWeb => Some(AppsSystemRoles::W3A(W3ARoleType::TTSPreProcessing)),
        AppName::BlacksmithWeb => Some(AppsSystemRoles::BlacksmithLab(
            BlacksmithLabRoleType::TTSPreProcessing,
        )),
        _ => None,
    };

    let system_role = match system_role {
        Some(role) => get_system_role_or_fallback(&app_name, role.as_str(), None),
        None => {
            error!(
                "TTSPreProcessing role is not defined for app '{}'. Using fallback.",
                app_name.as_str()
            );
            "You are a helpful assistant".to_string()
        }
    };

    let llm_message = format!("Text to process: {}", text_to_process);

    let processed_text = raw_openai_processing(
        &system_role,
        &llm_message,
        blacksmith_web_app_state,
        OpenAIModel::GPT5mr,
    )
    .await?;

    Ok(processed_text)
}
