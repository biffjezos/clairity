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
    /// Other topics the document meaningfully touches on, beyond the single
    /// primary `topic` above - not every passing mention, only topics
    /// substantive enough that the whole document could confidently be
    /// tagged with them. Intended as raw material for a future topic
    /// knowledge graph; not otherwise consumed by ranking or badges yet.
    #[serde(default, deserialize_with = "deserialize_string_or_seq")]
    pub related_topics: Vec<String>,
    /// The document's primary language, as a lowercase ISO 639-1 code
    /// (e.g. "en", "de") where possible, or null if it can't be determined.
    #[serde(default)]
    pub language: Option<String>,
    /// The education level a reader needs to fully follow this document -
    /// one of "elementary", "middle_school", "high_school", "undergraduate",
    /// "graduate", "postdoctoral_or_expert" (see the prompt schema), or null
    /// if it can't be determined. Free string rather than a Rust enum, same
    /// convention as `r#type`/`stance` - the allowed-value list lives in the
    /// prompt, not enforced by this type.
    #[serde(default)]
    pub education_level: Option<String>,
    /// 0.0 (no promotional content) to 1.0 (the document's entire purpose
    /// is to sell/advertise) - how promotional the document is, not just
    /// whether it is. Was a plain bool before this field existed - a page
    /// analyzed under the old schema has `true`/`false` already stored in
    /// MongoDB, which `deserialize_promotional` below transparently maps to
    /// `1.0`/`0.0` rather than erroring. This isn't cosmetic: a hard
    /// deserialize error on this one field previously failed the *entire*
    /// query it was read as part of (every typed `StoredPage` read, i.e.
    /// all of search and topic/type browsing), not just this field, since
    /// serde has no field-level fallback for "value present but wrong
    /// type" - only `#[serde(default)]`'s "key absent" case.
    #[serde(default, deserialize_with = "deserialize_promotional")]
    pub promotional: Option<f64>,
    /// 0.0 (a conventional article/document) to 1.0 (clearly social-media-
    /// style content: a post, thread, short-form caption-style writing,
    /// engagement-bait) - judged by form, not by which platform it came
    /// from.
    #[serde(default)]
    pub is_social_media: Option<f64>,
    /// True if this is primarily a list/index/category/tag-archive/homepage/
    /// navigation page - little substantive content of its own, mainly
    /// links to other pages - rather than a standalone article. Such pages
    /// are still fetched, analyzed, and cached (so the crawler doesn't
    /// re-visit them every cycle, and their links keep feeding the crawl
    /// queue), but are excluded from search results and topic browsing.
    #[serde(default)]
    pub is_overview_page: Option<bool>,
    /// True if the document's content appears cut off by a paywall or
    /// login/subscription wall rather than ending naturally. Distinct from
    /// a short-but-complete document (see the prompt instruction) - a brief
    /// FAQ answer isn't paywalled just for being short. Not itself a
    /// visitor-facing field; `pipeline` derives a "Paywall" badge from it
    /// post-analysis rather than leaving detection to the LLM's freeform
    /// `meta.warnings` text.
    #[serde(default)]
    pub is_paywalled: Option<bool>,
    /// True if this page reads as one entry pulled from a larger listicle/
    /// roundup/directory of many similar items, rather than a genuinely
    /// standalone piece - see `Settings.near_duplicate_detection`. Only
    /// ever populated by the LLM when that setting is `"llm"`/`"both"` at
    /// analysis time (see `AnalysisConfig::detect_aggregator_pages`) -
    /// `None` otherwise, including for every page analyzed before this
    /// field existed. Distinct from `is_overview_page`: an aggregator page
    /// can have substantial text of its own, it's just fundamentally about
    /// many things instead of one.
    #[serde(default)]
    pub is_aggregator: Option<bool>,

    // Core Q&A and Problem-Solving Fields
    /// Questions raised (explicit or implicit).
    #[serde(default, deserialize_with = "deserialize_string_or_seq")]
    pub questions: Vec<String>,
    /// Solutions/explanations provided by the document.
    #[serde(default, deserialize_with = "deserialize_string_or_seq")]
    pub answers: Vec<String>,
    /// Open questions left unaddressed.
    #[serde(default, deserialize_with = "deserialize_string_or_seq")]
    pub unanswered: Vec<String>,
    /// Assertions, arguments, or debatable statements.
    #[serde(default, deserialize_with = "deserialize_string_or_seq")]
    pub claims: Vec<String>,
    /// Number of distinct external sources, studies, or citations the
    /// document explicitly references as evidence for its claims (a source
    /// cited twice counts once). `None` for pages analyzed before this
    /// field existed. A cheap, LLM-counted complement to `quality.
    /// evidence_quality`'s holistic judgment; `pipeline` derives a
    /// "low citations" warning badge from it post-analysis, same treatment
    /// as `is_paywalled`.
    #[serde(default)]
    pub citation_count: Option<usize>,

    // Problems
    #[serde(default)]
    pub problems: Problems,

    /// What the document solves (high-level).
    #[serde(default, deserialize_with = "deserialize_string_or_seq")]
    pub solves: Vec<String>,
    /// New issues introduced.
    #[serde(default, deserialize_with = "deserialize_string_or_seq")]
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
    #[serde(default, deserialize_with = "deserialize_string_or_seq")]
    pub assumptions: Vec<String>,
    /// Prerequisites mentioned (e.g., tools, knowledge).
    #[serde(default, deserialize_with = "deserialize_string_or_seq")]
    pub prerequisites: Vec<String>,
    /// Methods used (e.g., interviews, data analysis).
    #[serde(default, deserialize_with = "deserialize_string_or_seq")]
    pub methods: Vec<String>,
    /// Key findings/results.
    #[serde(default, deserialize_with = "deserialize_string_or_seq")]
    pub results: Vec<String>,
    /// Limitations of the analysis/document.
    #[serde(default, deserialize_with = "deserialize_string_or_seq")]
    pub limitations: Vec<String>,

    // Meta Fields
    #[serde(default)]
    pub meta: Meta,

    /// Dimensional quality judgment, made by the LLM at analysis time with
    /// full document context, relative to what the document itself is
    /// trying to do. See `Quality::total` for how this feeds ranking.
    #[serde(default)]
    pub quality: Quality,
}

/// Accepts either the current `f64` shape or the old plain `bool` one for
/// `DocumentAnalysis::promotional` (`true` -> `1.0`, `false` -> `0.0`) - see
/// that field's own doc comment for why this matters well beyond just this
/// one field's value.
fn deserialize_promotional<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum PromotionalValue {
        Bool(bool),
        Number(f64),
    }
    let value: Option<PromotionalValue> = Option::deserialize(deserializer)?;
    Ok(value.map(|v| match v {
        PromotionalValue::Bool(true) => 1.0,
        PromotionalValue::Bool(false) => 0.0,
        PromotionalValue::Number(n) => n,
    }))
}

/// Accepts a JSON array of strings (the schema's actual shape for every
/// `Vec<String>` field below) or a single bare string, wrapping the latter
/// into a one-element vec instead of erroring. Real-world models
/// occasionally collapse a one-item list field down to a plain string (seen
/// in production: a `sequence expected, found string` parse failure that
/// killed an entire page's analysis over one field) - same "one bad field
/// shouldn't fail the whole document" reasoning as `deserialize_promotional`,
/// just for a different type mismatch. `#[serde(default)]` alongside this on
/// each field still covers the key-absent case; this only covers
/// key-present-with-the-wrong-shape.
fn deserialize_string_or_seq<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrSeq {
        Seq(Vec<String>),
        Single(String),
    }
    let value: Option<StringOrSeq> = Option::deserialize(deserializer)?;
    Ok(match value {
        Some(StringOrSeq::Seq(v)) => v,
        Some(StringOrSeq::Single(s)) => vec![s],
        None => Vec::new(),
    })
}

/// LLM-judged quality dimensions, each scored relative to the document's own
/// inferred purpose (see the prompt instructions) rather than a universal
/// checklist. The three positive dimensions run 0.0 (not applicable/absent)
/// to 1.0 (excellent); the two penalty dimensions run -1.0 (severe) to 0.0
/// (no penalty/not applicable). A dimension that doesn't apply to a given
/// document (e.g. evidence_quality for a document that makes no factual
/// claims) should be 0.0, never a negative default.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Quality {
    /// How well the document answers the questions it itself raises.
    #[serde(default)]
    pub answer_quality: Option<f64>,
    /// How well claims/results are backed by evidence, data, or sound
    /// reasoning appropriate to the document's type.
    #[serde(default)]
    pub evidence_quality: Option<f64>,
    /// How effectively the document solves or makes progress on the
    /// problems it addresses.
    #[serde(default)]
    pub solving_quality: Option<f64>,
    /// Penalty for leaving questions unanswered when the document's own
    /// purpose implies it should answer them.
    #[serde(default)]
    pub unanswered_penalty: Option<f64>,
    /// Penalty for asserting claims as fact without support, proportional
    /// to how central and unfounded they are.
    #[serde(default)]
    pub unsupported_claims_penalty: Option<f64>,
}

impl Quality {
    /// Sum of all five dimensions, treating an absent (null) dimension as
    /// 0.0 (neutral) rather than penalizing it. Plain addition, deliberately -
    /// each dimension is already a holistic LLM judgment made with full
    /// document context, so combining them doesn't need its own arithmetic
    /// beyond "add up what the LLM already decided."
    pub fn total(&self) -> f64 {
        self.answer_quality.unwrap_or(0.0)
            + self.evidence_quality.unwrap_or(0.0)
            + self.solving_quality.unwrap_or(0.0)
            + self.unanswered_penalty.unwrap_or(0.0)
            + self.unsupported_claims_penalty.unwrap_or(0.0)
    }
}

/// Problems section of the analysis.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Problems {
    /// Problems explicitly solved.
    #[serde(default, deserialize_with = "deserialize_string_or_seq")]
    pub solved: Vec<String>,
    /// Problems discussed but not solved.
    #[serde(default, deserialize_with = "deserialize_string_or_seq")]
    pub discussed: Vec<String>,
    /// New problems introduced.
    #[serde(default, deserialize_with = "deserialize_string_or_seq")]
    pub raised: Vec<String>,
}

/// Entities section of the analysis.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Entities {
    /// The document's own author(s) (byline), if identifiable. Distinct
    /// from `people` - authors are not repeated there.
    #[serde(default, deserialize_with = "deserialize_string_or_seq")]
    pub authors: Vec<String>,
    /// All people mentioned (excluding the document's own author(s)).
    #[serde(default, deserialize_with = "deserialize_string_or_seq")]
    pub people: Vec<String>,
    /// Inferred owner (from pronouns or metadata).
    #[serde(default)]
    pub owner: Option<String>,
    /// All organizations mentioned.
    #[serde(default, deserialize_with = "deserialize_string_or_seq")]
    pub organizations: Vec<String>,
    /// All locations mentioned.
    #[serde(default, deserialize_with = "deserialize_string_or_seq")]
    pub locations: Vec<String>,
    /// All dates mentioned (YYYY-MM-DD format).
    #[serde(default, deserialize_with = "deserialize_string_or_seq")]
    pub dates: Vec<String>,
}

/// Meta section for analysis transparency.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Meta {
    /// Fields that couldn't be filled + reasons.
    #[serde(default, deserialize_with = "deserialize_string_or_seq")]
    pub schema_gaps: Vec<String>,
    /// Fields where extraction failed.
    #[serde(default, deserialize_with = "deserialize_string_or_seq")]
    pub failed_attempts: Vec<String>,
    /// General warnings.
    #[serde(default, deserialize_with = "deserialize_string_or_seq")]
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn promotional_deserializes_old_bool_values() {
        let true_case: DocumentAnalysis = serde_json::from_str(r#"{"promotional": true}"#).unwrap();
        assert_eq!(true_case.promotional, Some(1.0));

        let false_case: DocumentAnalysis = serde_json::from_str(r#"{"promotional": false}"#).unwrap();
        assert_eq!(false_case.promotional, Some(0.0));
    }

    #[test]
    fn promotional_deserializes_new_float_values() {
        let parsed: DocumentAnalysis = serde_json::from_str(r#"{"promotional": 0.4}"#).unwrap();
        assert_eq!(parsed.promotional, Some(0.4));
    }

    #[test]
    fn promotional_defaults_to_none_when_absent() {
        let parsed: DocumentAnalysis = serde_json::from_str("{}").unwrap();
        assert_eq!(parsed.promotional, None);
    }

    #[test]
    fn string_or_seq_fields_accept_a_normal_array() {
        let parsed: DocumentAnalysis = serde_json::from_str(r#"{"claims": ["a", "b"]}"#).unwrap();
        assert_eq!(parsed.claims, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn string_or_seq_fields_wrap_a_bare_string_into_a_single_element_vec() {
        // Regression: a real Mistral response collapsed a one-item list
        // field down to a plain string, which used to fail the whole
        // document's deserialization ("invalid type: string, expected a
        // sequence").
        let parsed: DocumentAnalysis = serde_json::from_str(r#"{"answers": "just one answer"}"#).unwrap();
        assert_eq!(parsed.answers, vec!["just one answer".to_string()]);
    }

    #[test]
    fn string_or_seq_fields_default_to_empty_when_absent() {
        let parsed: DocumentAnalysis = serde_json::from_str("{}").unwrap();
        assert!(parsed.related_topics.is_empty());
    }

    #[test]
    fn string_or_seq_applies_to_nested_struct_fields_too() {
        let parsed: DocumentAnalysis =
            serde_json::from_str(r#"{"entities": {"authors": "Jane Doe"}, "problems": {"solved": "one problem"}, "meta": {"warnings": "one warning"}}"#)
                .unwrap();
        assert_eq!(parsed.entities.authors, vec!["Jane Doe".to_string()]);
        assert_eq!(parsed.problems.solved, vec!["one problem".to_string()]);
        assert_eq!(parsed.meta.warnings, vec!["one warning".to_string()]);
    }
}
