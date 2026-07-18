//! Prompt engineering for the Clairity service.
//!
//! This module handles building prompts for LLM analysis.

use crate::models::{AnalysisConfig, Document, FieldType};

mod templates;

/// The exact schema section sent to the LLM as part of the analysis
/// prompt, for read-only display on `/admin/crawler` - lets an admin see
/// what `document_types`/near-duplicate detection actually produce without
/// needing to read the source. Not used for analysis itself (`PromptBuilder`
/// calls `templates::schema_json` directly).
pub fn preview_schema(document_types: &[String], include_aggregator_field: bool) -> String {
    templates::schema_json(include_aggregator_field, document_types)
}

/// The instructions section sent to the LLM alongside the schema (see
/// `preview_schema`) - `templates::AGGREGATOR_INSTRUCTION` is only appended
/// when `include_aggregator_field` is true, mirroring
/// `PromptBuilder::build_instructions_section` exactly, so this preview
/// changes in step with whatever `document_types`/near-duplicate-detection
/// config actually produces.
pub fn preview_instructions(include_aggregator_field: bool) -> String {
    if include_aggregator_field {
        format!("{}\n{}", templates::INSTRUCTIONS, templates::AGGREGATOR_INSTRUCTION)
    } else {
        templates::INSTRUCTIONS.to_string()
    }
}

/// Prompt builder for LLM analysis.
#[derive(Debug, Clone)]
pub struct PromptBuilder;

impl Default for PromptBuilder {
    fn default() -> Self {
        Self
    }
}

impl PromptBuilder {
    /// Create a new prompt builder.
    pub fn new() -> Self {
        Self
    }

    /// Build a prompt for document analysis.
    /// 
    /// # Arguments
    /// * `document` - The document to analyze.
    /// * `config` - Analysis configuration.
    /// 
    /// # Returns
    /// The full prompt string to send to the LLM.
    pub fn build_prompt(&self, document: &Document, config: &AnalysisConfig) -> String {
        // Check if filtering is enabled
        if let Some(filter) = &config.filter {
            if filter.enabled {
                // Build two-step prompt with filtering
                return self.build_filtered_prompt(document, config, filter);
            }
        }

        // Build standard prompt
        self.build_standard_prompt(document, config)
    }

    /// Build a standard prompt (no filtering).
    ///
    /// Expects `document.text` to already be preprocessed (HTML-stripped,
    /// truncated) by the caller - this function does not clean it itself.
    fn build_standard_prompt(&self, document: &Document, config: &AnalysisConfig) -> String {
        let cleaned_text = document.text.clone();

        format!(
            "{}\n{}\n{}",
            self.build_schema_section(config),
            self.build_instructions_section(config),
            cleaned_text
        )
    }

    /// Build a two-step prompt with filtering.
    fn build_filtered_prompt(
        &self,
        document: &Document,
        config: &AnalysisConfig,
        filter: &crate::models::FilterConfig,
    ) -> String {
        // For filtering, we only use the first 1-2 paragraphs (~500 tokens)
        let preview = self.get_document_preview(&document.text, 500);

        format!(
            "{}\n{}\n{}\n{}",
            self.build_filter_step(&filter.types, &filter.topics),
            self.build_schema_section(config),
            self.build_instructions_section(config),
            preview
        )
    }

    /// Get a preview of the document (first N tokens).
    fn get_document_preview(&self, text: &str, max_chars: usize) -> String {
        // Simple implementation: take first max_chars characters
        // TODO: Improve with proper token counting
        text.chars().take(max_chars).collect()
    }

    /// Build the filter step instructions.
    fn build_filter_step(&self, allowed_types: &[String], allowed_topics: &[String]) -> String {
        let type_check = self.build_type_check(allowed_types);
        let topic_check = self.build_topic_check(allowed_topics);
        format!(
            "Analyze the following document in two steps:\n\n---\n[STEP 1: FILTER]\n{}\n{}\n",
            type_check, topic_check
        )
    }

    /// Build type check instructions.
    fn build_type_check(&self, allowed_types: &[String]) -> String {
        format!(
            "Determine the document type. If type is NOT in {:?}, return ONLY this JSON:\n\n```json\n{{\n  \"error\": \"Document not in list of permitted type or topic\",\n  \"detected_type\": null,\n  \"detected_topic\": null\n}}\n```\n",
            allowed_types
        )
    }

    /// Build topic check instructions.
    fn build_topic_check(&self, allowed_topics: &[String]) -> String {
        format!(
            "Determine the primary topic. If topic is NOT in {:?}, return the same error JSON as above.\nOtherwise, proceed to STEP 2.\n",
            allowed_topics
        )
    }

    /// Build the schema section of the prompt.
    fn build_schema_section(&self, config: &AnalysisConfig) -> String {
        let schema = templates::schema_json(config.detect_aggregator_pages, &config.document_types);
        // If specific fields are requested, filter the schema
        if let Some(ref _fields) = config.fields {
            // TODO: Implement field filtering
            // let filtered_schema = self.filter_schema_by_fields(fields);
            format!("Analyze the following document according to this schema:\n\n---\n[SCHEMA]\n{}", schema)
        } else {
            format!("Analyze the following document according to this schema:\n\n---\n[SCHEMA]\n{}", schema)
        }
    }

    /// Byte length of the cacheable prefix `build_prompt` produces before
    /// per-document content begins (schema + instructions, and the filter
    /// step when two-step filtering is enabled) - wholly determined by
    /// `config`, never by the document itself, so it's safe to compute
    /// ahead of a specific document. Used to mark that prefix as cacheable
    /// (see `Settings.llm_prompt_caching_enabled`,
    /// `llm::LlmBackend::analyze`'s `cache_boundary` parameter).
    pub fn cache_boundary(&self, config: &AnalysisConfig) -> usize {
        if let Some(filter) = &config.filter {
            if filter.enabled {
                return format!(
                    "{}\n{}\n{}\n",
                    self.build_filter_step(&filter.types, &filter.topics),
                    self.build_schema_section(config),
                    self.build_instructions_section(config)
                )
                .len();
            }
        }
        format!(
            "{}\n{}\n",
            self.build_schema_section(config),
            self.build_instructions_section(config)
        )
        .len()
    }

    /// Filter the schema to only include requested fields.
    #[allow(unused)]
    fn filter_schema_by_fields(&self, fields: &[FieldType]) -> String {
        // TODO: Implement field filtering
        templates::schema_json(false, &crate::models::default_document_types())
    }

    /// Build the instructions section of the prompt - `INSTRUCTIONS` plus,
    /// only when `config.detect_aggregator_pages` is true,
    /// `AGGREGATOR_INSTRUCTION` (see its own doc comment for why this
    /// stays conditional rather than always included).
    fn build_instructions_section(&self, config: &AnalysisConfig) -> String {
        if config.detect_aggregator_pages {
            format!("{}\n{}", templates::INSTRUCTIONS, templates::AGGREGATOR_INSTRUCTION)
        } else {
            templates::INSTRUCTIONS.to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Document, FilterConfig};

    #[test]
    fn preview_instructions_matches_the_instructions_section_a_real_prompt_uses() {
        let builder = PromptBuilder::new();
        for detect_aggregator_pages in [false, true] {
            let config = AnalysisConfig {
                detect_aggregator_pages,
                ..AnalysisConfig::default()
            };
            let doc = document_with_marker();
            let prompt = builder.build_prompt(&doc, &config);
            let boundary = builder.cache_boundary(&config);
            let instructions_end = boundary - 1; // trailing "\n" before the document content
            let schema_len = builder.build_schema_section(&config).len();
            let instructions_in_prompt = &prompt[schema_len + 1..instructions_end];

            assert_eq!(instructions_in_prompt, preview_instructions(detect_aggregator_pages));
        }
    }

    fn document_with_marker() -> Document {
        Document {
            text: "UNIQUE_DOCUMENT_MARKER_TEXT".to_string(),
            url: None,
            format: None,
            metadata: Default::default(),
        }
    }

    #[test]
    fn cache_boundary_matches_the_static_prefix_length_of_the_standard_prompt() {
        let builder = PromptBuilder::new();
        let config = AnalysisConfig::default();
        let doc = document_with_marker();

        let prompt = builder.build_prompt(&doc, &config);
        let boundary = builder.cache_boundary(&config);

        assert_eq!(&prompt[boundary..], doc.text);
    }

    #[test]
    fn cache_boundary_matches_the_static_prefix_length_of_the_filtered_prompt() {
        let builder = PromptBuilder::new();
        let config = AnalysisConfig {
            filter: Some(FilterConfig {
                enabled: true,
                types: vec!["article".to_string()],
                topics: vec!["technology".to_string()],
            }),
            ..AnalysisConfig::default()
        };
        let doc = document_with_marker();

        let prompt = builder.build_prompt(&doc, &config);
        let boundary = builder.cache_boundary(&config);

        // The filtered path only sends a short preview, not the full text -
        // still enough to confirm the prefix lengths line up exactly.
        assert_eq!(&prompt[boundary..], &doc.text[..prompt.len() - boundary]);
    }
}
