//! Analysis result models for the Clairity API.
//!
//! This module defines the structures for analysis responses and errors.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// The root response body for the `/analyze` endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AnalysisResponse {
    /// Successful analysis result.
    Success(Box<AnalysisResult>),
    /// Error response.
    Error(AnalysisError),
}

/// Result of a successful document analysis.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalysisResult {
    /// Analysis status (always "success" for this variant).
    pub status: String,
    /// The structured analysis result.
    pub result: DocumentAnalysis,
    /// Debug information (included when debug mode is enabled).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub debug: Option<DebugInfo>,
}

/// Debug information for troubleshooting.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DebugInfo {
    /// The raw LLM response before parsing.
    #[serde(default)]
    pub llm_response: String,
    /// Whether the response was successfully parsed as JSON.
    #[serde(default)]
    pub parse_success: bool,
    /// Any parsing errors.
    #[serde(default)]
    pub parse_error: Option<String>,
}

impl Default for AnalysisResult {
    fn default() -> Self {
        Self {
            status: "success".to_string(),
            result: DocumentAnalysis::default(),
            debug: None,
        }
    }
}

/// Structured analysis of a document.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DocumentAnalysis {
    /// Document title or headline.
    #[serde(default)]
    pub title: Option<String>,
    /// Concise summary of the document.
    #[serde(default)]
    pub summary: Option<String>,
    /// Document type (e.g., "news", "blog", "opinion").
    #[serde(default)]
    pub r#type: Option<String>,
    /// Primary topic (e.g., "technology", "finance").
    #[serde(default)]
    pub topic: Option<String>,
    /// Whether the document's primary purpose is promoting a product,
    /// service, book, or business rather than informing objectively.
    #[serde(default)]
    pub promotional: Option<bool>,

    // Core Q&A and Problem-Solving Fields
    /// Questions raised (explicit or implicit).
    #[serde(default)]
    pub questions: Vec<String>,
    /// Solutions/explanations provided by the document.
    #[serde(default)]
    pub answers: Vec<String>,
    /// Open questions left unaddressed.
    #[serde(default)]
    pub unanswered: Vec<String>,
    /// Assertions, arguments, or debatable statements.
    #[serde(default)]
    pub claims: Vec<String>,

    // Problems
    #[serde(default)]
    pub problems: Problems,

    /// What the document solves (high-level).
    #[serde(default)]
    pub solves: Vec<String>,
    /// New issues introduced.
    #[serde(default)]
    pub raises: Vec<String>,

    // Entities
    #[serde(default)]
    pub entities: Entities,

    // Contextual Fields
    /// Author's stance (positive, negative, neutral, mixed, or null).
    #[serde(default)]
    pub stance: Option<String>,
    /// Model's confidence in the analysis (0.0 to 1.0).
    #[serde(default)]
    pub confidence: Option<f64>,
    /// Implicit assumptions in the text.
    #[serde(default)]
    pub assumptions: Vec<String>,
    /// Prerequisites mentioned (e.g., tools, knowledge).
    #[serde(default)]
    pub prerequisites: Vec<String>,
    /// Methods used (e.g., interviews, data analysis).
    #[serde(default)]
    pub methods: Vec<String>,
    /// Key findings/results.
    #[serde(default)]
    pub results: Vec<String>,
    /// Limitations of the analysis/document.
    #[serde(default)]
    pub limitations: Vec<String>,

    // Meta Fields
    #[serde(default)]
    pub meta: Meta,
}

/// Problems section of the analysis.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Problems {
    /// Problems explicitly solved.
    #[serde(default)]
    pub solved: Vec<String>,
    /// Problems discussed but not solved.
    #[serde(default)]
    pub discussed: Vec<String>,
    /// New problems introduced.
    #[serde(default)]
    pub raised: Vec<String>,
}

/// Entities section of the analysis.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Entities {
    /// The document's own author(s) (byline), if identifiable. Distinct
    /// from `people` - authors are not repeated there.
    #[serde(default)]
    pub authors: Vec<String>,
    /// All people mentioned (excluding the document's own author(s)).
    #[serde(default)]
    pub people: Vec<String>,
    /// Inferred owner (from pronouns or metadata).
    #[serde(default)]
    pub owner: Option<String>,
    /// All organizations mentioned.
    #[serde(default)]
    pub organizations: Vec<String>,
    /// All locations mentioned.
    #[serde(default)]
    pub locations: Vec<String>,
    /// All dates mentioned (YYYY-MM-DD format).
    #[serde(default)]
    pub dates: Vec<String>,
}

/// Meta section for analysis transparency.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Meta {
    /// Fields that couldn't be filled + reasons.
    #[serde(default)]
    pub schema_gaps: Vec<String>,
    /// Fields where extraction failed.
    #[serde(default)]
    pub failed_attempts: Vec<String>,
    /// General warnings.
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Error response for analysis failures.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalysisError {
    /// Error status (always "error" for this variant).
    pub status: String,
    /// Error message.
    pub error: String,
    /// Optional details (e.g., backend error message).
    #[serde(default)]
    pub details: Option<String>,
}

impl AnalysisError {
    /// Create a new error response.
    pub fn new(error: impl Into<String>, details: Option<String>) -> Self {
        Self {
            status: "error".to_string(),
            error: error.into(),
            details,
        }
    }

    /// Create an error for a document that failed filtering.
    pub fn filter_error(detected_type: Option<String>, detected_topic: Option<String>) -> Self {
        let mut details_map = HashMap::new();
        if let Some(t) = detected_type {
            details_map.insert("type".to_string(), t);
        }
        if let Some(topic) = detected_topic {
            details_map.insert("topic".to_string(), topic);
        }
        Self {
            status: "error".to_string(),
            error: "Document not in list of permitted type or topic".to_string(),
            details: Some(serde_json::to_string(&details_map).unwrap_or_default()),
        }
    }
}

impl Default for AnalysisError {
    fn default() -> Self {
        Self {
            status: "error".to_string(),
            error: "An unknown error occurred".to_string(),
            details: None,
        }
    }
}
