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
    models::{AnalysisRequest, AnalysisResponse, AnalysisResult, DocumentAnalysis, Document},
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
    Json(request): Json<AnalysisRequest>,
) -> impl IntoResponse {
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

    // Parse the response (JSON or TOML)
    // For now, we'll create a basic DocumentAnalysis with the raw response
    // In a real implementation, we would:
    // 1. Parse the response into DocumentAnalysis
    // 2. Validate required fields
    // 3. Convert to the requested output format
    
    // Try to parse as JSON first
    let parsed_result = if let Ok(parsed) = serde_json::from_str::<DocumentAnalysis>(&response) {
        parsed
    } else {
        // If parsing fails, create a basic result with the raw response
        // This is a placeholder for the actual parsing logic
        DocumentAnalysis {
            title: None,
            summary: None,
            r#type: None,
            questions: vec![],
            answers: vec![],
            unanswered: vec![],
            claims: vec![],
            problems: Default::default(),
            solves: vec![],
            raises: vec![],
            entities: Default::default(),
            stance: None,
            confidence: None,
            assumptions: vec![],
            prerequisites: vec![],
            methods: vec![],
            results: vec![],
            limitations: vec![],
            meta: Default::default(),
        }
    };

    let result = AnalysisResult {
        status: "success".to_string(),
        result: parsed_result,
    };

    (StatusCode::OK, Json(AnalysisResponse::Success(Box::new(result))))
}
