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
        detect_aggregator_pages: false,
        document_types: clairity::models::default_document_types(),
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
        service_mode: clairity::config::ServiceMode::All,
        llm: Some(LlmConfig {
            backend_type: BackendType::OpenAI,
            api_key: "test-key".to_string(),
            model: "gpt-4".to_string(),
            timeout: 30,
        }),
        llm_index: None,
        port: 3000,
        log_level: "info".to_string(),
        db: None,
        semantic: None,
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
            service_api_key: None,
        },
        admin: None,
        api_client: None,
        tls: clairity::config::TlsMode::PlainHttp,
        git_commit: "test".to_string(),
    };

    assert_eq!(config.port, 3000);
    assert_eq!(config.llm.as_ref().unwrap().model, "gpt-4");
    assert_eq!(config.llm.as_ref().unwrap().timeout, 30);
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

/// Regression test: the prompt actually sent to the LLM must be built from
/// preprocessed (HTML-stripped, truncated) text, not the raw fetched
/// document. A prior bug built the prompt from the original document while
/// only using the cleaned one for a parameter the backends ignore, so every
/// URL analysis silently sent raw, untruncated HTML to the LLM regardless
/// of how much stripping/truncation logic existed elsewhere.
#[test]
fn test_pipeline_prompt_is_built_from_cleaned_text() {
    use clairity::models::{AnalysisConfig, Document};
    use clairity::pipeline::preprocess_document;
    use clairity::prompt::PromptBuilder;

    // A page with a huge script block and a mountain of repeated markup,
    // well over the 50KB cleaning cap, wrapping a small amount of real text.
    let script_junk = "console.log('noise');".repeat(5000);
    let filler_tags = "<div class=\"x\"><span>filler</span></div>".repeat(2000);
    let html = format!(
        "<html><head><script>{}</script></head><body>{}<p>The real article text.</p></body></html>",
        script_junk, filler_tags
    );
    assert!(html.len() > 100_000, "fixture should be well over 50KB raw");

    let document = Document {
        text: html,
        url: None,
        format: Some("html".to_string()),
        metadata: Default::default(),
    };

    let cleaned = preprocess_document(&document, None);

    // Cleaning must have actually happened: script content and tags gone,
    // truncated to the 50KB cap.
    assert!(!cleaned.text.contains("console.log"));
    assert!(!cleaned.text.contains("<div"));
    assert!(cleaned.text.len() <= 50_000 + 100); // + truncation marker slack
    assert!(cleaned.text.contains("The real article text."));

    let prompt = PromptBuilder::new().build_prompt(&cleaned, &AnalysisConfig::default());

    // The prompt is what actually reaches the LLM - it must reflect the
    // cleaned text's bound, not the original >100KB raw HTML.
    assert!(
        prompt.len() < 60_000,
        "prompt should be bounded by the cleaned document, was {} bytes",
        prompt.len()
    );
    assert!(!prompt.contains("console.log"));
    assert!(prompt.contains("The real article text."));
}
