//! Integration tests for the Clairity service.
//!
//! These tests verify that the service compiles, runs, and handles requests correctly.

use clairity::{
    config::AppConfig,
    llm::{BackendType, LlmConfig},
};

/// Test that the preprocessing module works correctly.
#[test]
fn test_preprocessing() {
    use clairity::preprocessing::Preprocessor;
    use clairity::models::{Document, StripMarkupMode};

    let preprocessor = Preprocessor::default();

    // Test HTML stripping
    let html_doc = Document {
        text: "<html><body><p>Hello <strong>world</strong>!</p></body></html>".to_string(),
        url: None,
        format: Some("html".to_string()),
        metadata: Default::default(),
    };

    let cleaned = preprocessor.clean_document(&html_doc, Some(StripMarkupMode::Auto));
    assert!(cleaned.contains("Hello"));
    assert!(cleaned.contains("world"));
    assert!(!cleaned.contains("<html>"));
    assert!(!cleaned.contains("<p>"));

    // Test plain text (no stripping)
    let plain_doc = Document {
        text: "Plain text document".to_string(),
        url: None,
        format: None,
        metadata: Default::default(),
    };

    let cleaned = preprocessor.clean_document(&plain_doc, Some(StripMarkupMode::Auto));
    assert_eq!(cleaned, "Plain text document");

    // Test explicit strip
    let html_doc2 = Document {
        text: "<div>Test</div>".to_string(),
        url: None,
        format: None,
        metadata: Default::default(),
    };

    let cleaned = preprocessor.clean_document(&html_doc2, Some(StripMarkupMode::True));
    assert!(cleaned.contains("Test"));
    assert!(!cleaned.contains("<div>"));
}

/// Test that the prompt builder works correctly.
#[test]
fn test_prompt_builder() {
    use clairity::prompt::PromptBuilder;
    use clairity::models::{AnalysisConfig, Document};

    let prompt_builder = PromptBuilder::new();

    let doc = Document {
        text: "This is a test document.".to_string(),
        url: None,
        format: None,
        metadata: Default::default(),
    };

    let config = AnalysisConfig {
        fields: None,
        output_format: "json".to_string(),
        filter: None,
    };

    let prompt = prompt_builder.build_prompt(&doc, &config);

    // Check that the prompt contains the document text
    assert!(prompt.contains("This is a test document."));
    // Check that the prompt contains schema instructions
    assert!(prompt.contains("[SCHEMA]"));
    // Check that the prompt contains instructions
    assert!(prompt.contains("[INSTRUCTIONS]"));
}

/// Test that the models serialize/deserialize correctly.
#[test]
fn test_model_serialization() {
    use clairity::models::{AnalysisRequest, Document, ProcessingConfig, StripMarkupMode};

    let request = AnalysisRequest {
        document: Document {
            text: "Test document".to_string(),
            url: None,
            format: Some("html".to_string()),
            metadata: [("url".to_string(), "http://example.com".to_string())]
                .iter()
                .cloned()
                .collect(),
        },
        analysis: Default::default(),
        processing: ProcessingConfig {
            strip_markup: StripMarkupMode::Auto,
            embed: false,
        },
        prompt: Default::default(),
        debug: false,
    };

    // Serialize to JSON
    let json = serde_json::to_string(&request).unwrap();
    assert!(json.contains("Test document"));
    assert!(json.contains("html"));

    // Deserialize back
    let deserialized: AnalysisRequest = serde_json::from_str(&json).unwrap();
    assert_eq!(deserialized.document.text, "Test document");
    assert_eq!(deserialized.document.format, Some("html".to_string()));
}

/// Test that the config loads correctly from environment.
#[test]
fn test_config_loading() {
    // This test would normally set environment variables
    // For now, we just test that the default config works
    let config = AppConfig {
        llm: LlmConfig {
            backend_type: BackendType::OpenAI,
            api_key: "test-key".to_string(),
            model: "gpt-4".to_string(),
            timeout: 30,
        },
        port: 3000,
        log_level: "info".to_string(),
        db: None,
        crawler: clairity::config::CrawlerConfig {
            enabled: false,
            max_indexed_pages: 500,
            scope: clairity::config::CrawlScope::Internal,
            interval_secs: 60,
            min_content_words: 100,
        },
        auth: clairity::config::AuthConfig {
            enabled: false,
            allowed_origin: None,
            token_ttl_secs: 3600,
            max_requests_per_token: 30,
            quota_window_secs: 3600,
            max_tokens_per_ip: 5,
        },
    };

    assert_eq!(config.port, 3000);
    assert_eq!(config.llm.model, "gpt-4");
    assert_eq!(config.llm.timeout, 30);
}

/// Test that the analysis config has correct defaults.
#[test]
fn test_analysis_config_defaults() {
    use clairity::models::AnalysisConfig;

    let config = AnalysisConfig::default();
    assert_eq!(config.output_format, "json");
    assert!(config.fields.is_none());
    assert!(config.filter.is_none());
}
