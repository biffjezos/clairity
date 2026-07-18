//! Request models for the Clairity API.
//!
//! This module defines the structures for incoming analysis requests.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// The root request body for the `/analyze` endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalysisRequest {
    /// The document to analyze.
    pub document: Document,
    /// Configuration for the analysis.
    pub analysis: AnalysisConfig,
    /// Configuration for document preprocessing.
    #[serde(default)]
    pub processing: ProcessingConfig,
    /// Custom prompt instructions (optional).
    #[serde(default)]
    pub prompt: PromptConfig,
    /// Enable debug mode to include raw LLM responses.
    #[serde(default)]
    pub debug: bool,
}

/// The document to be analyzed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Document {
    /// Raw text of the document (optional if url is provided).
    #[serde(default)]
    pub text: String,
    /// Optional URL to fetch the document from.
    #[serde(default)]
    pub url: Option<String>,
    /// Optional format hint (e.g., "html", "markdown", "txt").
    #[serde(default)]
    pub format: Option<String>,
    /// Optional metadata (e.g., author, source).
    #[serde(default)]
    pub metadata: HashMap<String, String>,
}

/// Configuration for the analysis.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalysisConfig {
    /// List of fields to extract (null = all fields).
    #[serde(default)]
    pub fields: Option<Vec<FieldType>>,
    /// Output format: "json" or "toml".
    #[serde(default = "default_output_format")]
    pub output_format: String,
    /// Enable two-step filtering (type/topic check).
    #[serde(default)]
    pub filter: Option<FilterConfig>,
    /// Ask the LLM to also judge whether the document is a listicle/
    /// roundup/directory aggregating many things rather than a focused
    /// piece (see `DocumentAnalysis::is_aggregator`) - `false` by default.
    /// Deliberately opt-in per request/config rather than always-on: the
    /// crawler/`analyze_handler` set this from `Settings.
    /// near_duplicate_detection` (only true for `"llm"`/`"both"`), so the
    /// extra prompt section is only ever sent when that setting actually
    /// calls for it - see `prompt::PromptBuilder`.
    #[serde(default)]
    pub detect_aggregator_pages: bool,
    /// Allowed values for the schema's `type` field, spliced into the
    /// prompt via `templates::schema_json` - see `Settings::document_types`,
    /// the admin-configurable source of truth the crawler/`analyze_handler`
    /// populate this from.
    #[serde(default = "default_document_types")]
    pub document_types: Vec<String>,
}

impl Default for AnalysisConfig {
    fn default() -> Self {
        Self {
            fields: None,
            output_format: default_output_format(),
            filter: None,
            detect_aggregator_pages: false,
            document_types: default_document_types(),
        }
    }
}

fn default_output_format() -> String {
    "json".to_string()
}

/// The original hardcoded document-type list, now the default value for
/// `Settings::document_types`/`AnalysisConfig::document_types`.
pub fn default_document_types() -> Vec<String> {
    vec![
        "news".to_string(),
        "blog".to_string(),
        "tutorial".to_string(),
        "opinion".to_string(),
        "research".to_string(),
        "faq".to_string(),
        "other".to_string(),
    ]
}

/// Configuration for document preprocessing.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProcessingConfig {
    /// Strip markup: "auto", true, or false.
    #[serde(default = "default_strip_markup")]
    pub strip_markup: StripMarkupMode,
    /// Enable embedding (future use).
    #[serde(default)]
    pub embed: bool,
}

fn default_strip_markup() -> StripMarkupMode {
    StripMarkupMode::Auto
}

/// Mode for stripping markup from documents.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StripMarkupMode {
    Auto,
    True,
    False,
}

impl Default for StripMarkupMode {
    fn default() -> Self {
        Self::Auto
    }
}

/// Custom prompt instructions.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PromptConfig {
    /// System-level instructions.
    #[serde(default)]
    pub system: Option<String>,
    /// Additional instructions for the LLM.
    #[serde(default)]
    pub instructions: Option<String>,
}

/// Fields that can be requested for analysis.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FieldType {
    Title,
    Summary,
    Type,
    Questions,
    Answers,
    Unanswered,
    Claims,
    ProblemsSolved,
    ProblemsDiscussed,
    ProblemsRaised,
    Solves,
    Raises,
    Entities,
    Stance,
    Confidence,
    Assumptions,
    Prerequisites,
    Methods,
    Results,
    Limitations,
    Meta,
}

/// Configuration for two-step filtering.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FilterConfig {
    /// Enable filtering.
    #[serde(default)]
    pub enabled: bool,
    /// Allowed document types.
    #[serde(default = "default_allowed_types")]
    pub types: Vec<String>,
    /// Allowed document topics.
    #[serde(default = "default_allowed_topics")]
    pub topics: Vec<String>,
}

fn default_allowed_types() -> Vec<String> {
    vec![
        "news".to_string(),
        "blog".to_string(),
        "opinion".to_string(),
        "research".to_string(),
        "tutorial".to_string(),
        "faq".to_string(),
    ]
}

fn default_allowed_topics() -> Vec<String> {
    vec![
        "economics".to_string(),
        "finance".to_string(),
        "technology".to_string(),
        "policy".to_string(),
        "society".to_string(),
        "business".to_string(),
    ]
}
