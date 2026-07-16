//! Document preprocessing for the Clairity service.
//!
//! This module handles cleaning and preparing documents for LLM analysis.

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
        
        // Clean up multiple spaces
        result.split_whitespace().collect::<Vec<_>>().join(" ")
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
            format: Some("html".to_string()),
            metadata: Default::default(),
        };
        let cleaned = preprocessor.clean_document(&document, Some(StripMarkupMode::Auto));
        assert!(cleaned.contains("Test"));
    }
}
