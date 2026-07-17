//! Document preprocessing for the Clairity service.
//!
//! This module handles cleaning and preparing documents for LLM analysis.

pub mod links;

use crate::models::{Document, StripMarkupMode};

/// Preprocessor for document text.
#[derive(Debug, Clone)]
pub struct Preprocessor {
    /// Default mode for stripping markup.
    default_mode: StripMarkupMode,
}

impl Default for Preprocessor {
    fn default() -> Self {
        Self {
            default_mode: StripMarkupMode::Auto,
        }
    }
}

impl Preprocessor {
    /// Create a new preprocessor with the given default mode.
    pub fn new(default_mode: StripMarkupMode) -> Self {
        Self { default_mode }
    }

    /// Clean a document according to its format and the requested mode.
    ///
    /// # Arguments
    /// * `document` - The document to clean.
    /// * `mode` - Override the default strip_markup mode (optional).
    ///
    /// # Returns
    /// The cleaned document text.
    pub fn clean_document(
        &self,
        document: &Document,
        mode: Option<StripMarkupMode>,
    ) -> String {
        let mode = mode.unwrap_or(self.default_mode.clone());
        let text = &document.text;
        let format = document.format.as_deref();

        match mode {
            StripMarkupMode::True => self.strip_markup(text),
            StripMarkupMode::False => text.clone(),
            StripMarkupMode::Auto => {
                if self.is_html(text, format) {
                    self.strip_markup(text)
                } else {
                    text.clone()
                }
            }
        }

        // Oversized-document handling (word-count limit, skip-or-truncate)
        // lives downstream in the pipeline - see
        // pipeline::exceeds_word_limit/truncate_to_word_limit and
        // Settings::max_content_words/oversized_document_action - not here.
        // This used to also byte-slice at 50KB, which could panic if that
        // offset fell inside a multi-byte UTF-8 character.
    }

    /// Check if the text appears to be HTML.
    fn is_html(&self, text: &str, format: Option<&str>) -> bool {
        // Explicit format takes precedence
        if let Some(f) = format {
            return f.eq_ignore_ascii_case("html");
        }

        // Heuristic: check for HTML tags
        text.contains("<html")
            || text.contains("<body")
            || text.contains("<div")
            || text.contains("<p>")
            || text.contains("<!DOCTYPE")
    }

    /// Strip HTML markup from text using a simple approach.
    fn strip_markup(&self, text: &str) -> String {
        // First, remove script and style tags and their content
        let text = self.remove_tags_with_content(text, &["script", "style"]);

        // Remove HTML comments
        let text = self.remove_comments(&text);

        // Remove HTML tags
        let mut result = String::new();
        let mut in_tag = false;

        for c in text.chars() {
            match c {
                '<' => {
                    in_tag = true;
                    result.push(' '); // Replace tag start with space to preserve word boundaries
                }
                '>' => {
                    in_tag = false;
                }
                _ => {
                    if !in_tag {
                        result.push(c);
                    }
                }
            }
        }

        // Clean up multiple spaces and decode HTML entities
        let result = result.split_whitespace().collect::<Vec<_>>().join(" ");
        self.decode_html_entities(&result)
    }

    /// Remove tags with their content (e.g., script, style).
    fn remove_tags_with_content(&self, text: &str, tags: &[&str]) -> String {
        let mut result = text.to_string();
        for tag in tags {
            let open_tag = format!("<{}", tag);
            let close_tag = format!("</{}>", tag);
            while let Some(start) = result.to_lowercase().find(&open_tag.to_lowercase()) {
                if let Some(end) = result[start..].to_lowercase().find(&close_tag.to_lowercase()) {
                    result.drain(start..start + end + close_tag.len());
                } else {
                    break;
                }
            }
        }
        result
    }

    /// Remove HTML comments.
    fn remove_comments(&self, text: &str) -> String {
        let mut result = text.to_string();
        while let Some(start) = result.find("<!--") {
            if let Some(end) = result[start..].find("-->") {
                result.drain(start..start + end + 3);
            } else {
                break;
            }
        }
        result
    }

    /// Decode common HTML entities.
    fn decode_html_entities(&self, text: &str) -> String {
        text.replace("&nbsp;", " ")
            .replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&apos;", "'")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_strip_html() {
        let preprocessor = Preprocessor::default();
        let html = "<p>Hello <strong>world</strong>!</p>";
        let cleaned = preprocessor.strip_markup(html);
        assert_eq!(cleaned, "Hello world !");
    }

    #[test]
    fn test_auto_detect_html() {
        let preprocessor = Preprocessor::default();
        let document = Document {
            text: "<html><body>Test</body></html>".to_string(),
            url: None,
            format: None,
            metadata: Default::default(),
        };
        let cleaned = preprocessor.clean_document(&document, None);
        assert!(cleaned.contains("Test"));
    }

    #[test]
    fn test_no_strip_plain_text() {
        let preprocessor = Preprocessor::default();
        let document = Document {
            text: "Plain text document".to_string(),
            url: None,
            format: None,
            metadata: Default::default(),
        };
        let cleaned = preprocessor.clean_document(&document, None);
        assert_eq!(cleaned, "Plain text document");
    }

    #[test]
    fn test_explicit_format() {
        let preprocessor = Preprocessor::default();
        let document = Document {
            text: "<p>Test</p>".to_string(),
            url: None,
            format: Some("html".to_string()),
            metadata: Default::default(),
        };
        let cleaned = preprocessor.clean_document(&document, Some(StripMarkupMode::Auto));
        assert!(cleaned.contains("Test"));
    }
}
