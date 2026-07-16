//! HTTP request handlers for the Clairity API.

use axum::{
    extract::State,
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use std::sync::Arc;

use crate::{
    config::AppConfig,
    llm::create_backend,
    models::{AnalysisRequest, AnalysisResponse, AnalysisResult, DocumentAnalysis, Document, DebugInfo},
    preprocessing::Preprocessor,
    prompt::PromptBuilder,
};

/// Health check handler.
pub async fn health_handler() -> impl IntoResponse {
    (StatusCode::OK, Json(serde_json::json!({"status": "ok"})))
}

/// Handler for the `/analyze` endpoint.
pub async fn analyze_handler(
    State(config): State<Arc<AppConfig>>,
    Json(mut request): Json<AnalysisRequest>,
) -> impl IntoResponse {
    // Fetch content from URL if provided
    if let Some(url) = &request.document.url {
        match fetch_url_content(url).await {
            Ok(content) => {
                request.document.text = content;
                if request.document.format.is_none() {
                    request.document.format = Some("html".to_string());
                }
            }
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(AnalysisResponse::Error(
                        crate::models::AnalysisError::new(
                            format!("Failed to fetch URL: {}", e),
                            None,
                        ),
                    )),
                );
            }
        }
    }

    // Validate the request
    if request.document.text.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(AnalysisResponse::Error(
                crate::models::AnalysisError::new(
                    "Document text cannot be empty",
                    None,
                ),
            )),
        );
    }

    // Create the LLM backend
    let backend = match create_backend(&config.llm).await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(AnalysisResponse::Error(
                    crate::models::AnalysisError::new(
                        format!("Failed to create LLM backend: {}", e),
                        None,
                    ),
                )),
            );
        }
    };

    // Preprocess the document
    let preprocessor = Preprocessor::default();
    let cleaned_text = preprocessor.clean_document(
        &request.document,
        Some(request.processing.strip_markup.clone()),
    );

    // Build the prompt
    let prompt_builder = PromptBuilder::new();
    let prompt = prompt_builder.build_prompt(&request.document, &request.analysis);

    // Update the document with cleaned text
    let cleaned_document = Document {
        text: cleaned_text,
        url: request.document.url.clone(),
        format: request.document.format.clone(),
        metadata: request.document.metadata.clone(),
    };

    // Call the LLM
    let response = match backend.analyze(&prompt, &cleaned_document, &request.analysis).await {
        Ok(res) => res,
        Err(e) => {
            // Return the actual error message to help with debugging
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(AnalysisResponse::Error(
                    crate::models::AnalysisError::new(
                        format!("LLM error: {}", e),
                        Some(format!("Backend: {:?}, Model: {}", backend.backend_type(), backend.model())),
                    ),
                )),
            );
        }
    };

    // Parse the response as JSON
    let cleaned_response = clean_json_response(&response);
    let (parsed_result, parse_error) = match serde_json::from_str::<DocumentAnalysis>(&cleaned_response) {
        Ok(parsed) => (parsed, None),
        Err(e) => {
            eprintln!("Failed to parse LLM response as JSON: {}", e);
            eprintln!("Raw response (first 500 chars): {}", &response[..response.len().min(500)]);
            eprintln!("Cleaned response (first 500 chars): {}", &cleaned_response[..cleaned_response.len().min(500)]);
            (
                DocumentAnalysis::default(),
                Some(format!("JSON parse error: {}", e)),
            )
        }
    };

    let debug_info = if request.debug {
        Some(DebugInfo {
            llm_response: response.clone(),
            parse_success: parse_error.is_none(),
            parse_error,
        })
    } else {
        None
    };

    let result = AnalysisResult {
        status: "success".to_string(),
        result: parsed_result,
        debug: debug_info,
    };

    (StatusCode::OK, Json(AnalysisResponse::Success(Box::new(result))))
}

/// Clean JSON response by removing markdown code fences and extra whitespace.
fn clean_json_response(response: &str) -> String {
    let mut cleaned = response.trim().to_string();

    // Remove markdown code fences
    if cleaned.starts_with("```json") {
        cleaned = cleaned[7..].to_string();
    } else if cleaned.starts_with("```") {
        cleaned = cleaned[3..].to_string();
    }

    if cleaned.ends_with("```") {
        cleaned = cleaned[..cleaned.len() - 3].to_string();
    }

    // Trim again after removing fences
    cleaned.trim().to_string()
}

/// Fetch content from a URL.
async fn fetch_url_content(url: &str) -> Result<String, String> {
    let client = reqwest::Client::new();
    let response = client
        .get(url)
        .header("User-Agent", "Clairity/1.0")
        .send()
        .await
        .map_err(|e| format!("Failed to fetch URL: {}", e))?;

    if !response.status().is_success() {
        return Err(format!("HTTP {}: {}", response.status(), url));
    }

    response
        .text()
        .await
        .map_err(|e| format!("Failed to read response body: {}", e))
}
