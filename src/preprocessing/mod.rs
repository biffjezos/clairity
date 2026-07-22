//! Document preprocessing for the Clairity service.
//!
//! This module handles cleaning and preparing documents for LLM analysis.

pub mod links;

use crate::models::{Document, StripMarkupMode};

/// Find the first occurrence of `needle` in `haystack[from..]`, comparing
/// ASCII letters case-insensitively (non-letter and non-ASCII bytes must
/// match exactly), and returning the byte offset relative to the start of
/// `haystack` (not `from`).
///
/// This is used instead of `str::to_lowercase().find(...)` for matching
/// HTML tag names, which are always ASCII: `to_lowercase()` is Unicode-aware
/// and can change a character's UTF-8 byte length (e.g. 'İ' U+0130 is 2
/// bytes but lowercases to the 3-byte "i̇"), which shifts byte offsets found
/// in the lowercased copy out of sync with the original string. Because
/// `needle` here is always ASCII, any byte in `haystack` that matches it
/// (case-insensitively or not) is itself a single-byte ASCII byte, so the
/// returned offset always falls on a UTF-8 char boundary in `haystack`.
fn find_ascii_case_insensitive(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from > haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
        .map(|pos| from + pos)
}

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
    ///
    /// Matches tag names ASCII-case-insensitively directly against `text`'s
    /// own bytes (see `find_ascii_case_insensitive`) rather than the
    /// previous approach of searching `result.to_lowercase()` for byte
    /// offsets and then `drain`-ing those same offsets out of the original
    /// (not lowercased) `result`. `str::to_lowercase()` is Unicode-aware and
    /// can change a character's UTF-8 byte length - e.g. 'İ' (U+0130, 2
    /// bytes) lowercases to "i̇" (3 bytes) - so any such character earlier
    /// in the string shifts every subsequent lowercased offset out of sync
    /// with the original string, and slicing/`drain`-ing at one of those
    /// offsets can land mid-character and panic. HTML tag names are always
    /// ASCII, so ASCII-only case folding is both correct and immune to this:
    /// matching bytes are guaranteed ASCII (see `find_ascii_case_insensitive`
    /// doc comment), which are always single-byte and therefore always
    /// land on a char boundary. This also collects all matching ranges in
    /// one forward pass (rather than re-searching from the start of
    /// `result` after every removal), avoiding the previous O(n^2) behavior
    /// on documents containing many tags.
    fn remove_tags_with_content(&self, text: &str, tags: &[&str]) -> String {
        let bytes = text.as_bytes();
        let mut ranges: Vec<(usize, usize)> = Vec::new();

        for tag in tags {
            let open_tag = format!("<{}", tag);
            let close_tag = format!("</{}>", tag);
            let mut pos = 0;
            while let Some(start) = find_ascii_case_insensitive(bytes, open_tag.as_bytes(), pos) {
                match find_ascii_case_insensitive(bytes, close_tag.as_bytes(), start) {
                    Some(close_start) => {
                        let end = close_start + close_tag.len();
                        ranges.push((start, end));
                        pos = end;
                    }
                    // Unclosed tag - nothing more to remove for this tag name.
                    None => break,
                }
            }
        }

        if ranges.is_empty() {
            return text.to_string();
        }

        // Apply in ascending order, skipping any range already covered by a
        // preceding one (can happen if two searched tag names overlap in a
        // malformed document) so we never double-count or slice backwards.
        ranges.sort_unstable();
        let mut result = String::with_capacity(text.len());
        let mut last = 0;
        for (start, end) in ranges {
            if start < last {
                continue;
            }
            result.push_str(&text[last..start]);
            last = end;
        }
        result.push_str(&text[last..]);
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

    /// Regression test for a real crawler-facing bug: 'İ' (U+0130) is 2
    /// bytes in UTF-8 but lowercases (via `str::to_lowercase()`) to the
    /// 3-byte "i̇". The old implementation found `<script>`'s byte offset
    /// in a *lowercased* copy of the string and then `drain`-ed that offset
    /// out of the *original* string - any 'İ' before the tag shifted the
    /// two out of sync, and draining at a desynced offset could land
    /// mid-character and panic. This must strip cleanly instead.
    #[test]
    fn test_remove_tags_with_content_handles_capital_dotted_i() {
        let preprocessor = Preprocessor::default();
        let html = "İstanbul <script>alert('x')</script> rest of text";
        let cleaned = preprocessor.strip_markup(html);
        assert!(!cleaned.contains("alert"));
        assert!(cleaned.contains("İstanbul"));
        assert!(cleaned.contains("rest of text"));
    }

    #[test]
    fn test_remove_tags_with_content_is_case_insensitive() {
        let preprocessor = Preprocessor::default();
        let html = "<p>before</p><SCRIPT>var x = 1;</SCRIPT><Style>body{color:red}</Style><p>after</p>";
        let cleaned = preprocessor.strip_markup(html);
        assert!(!cleaned.contains("var x"));
        assert!(!cleaned.contains("color:red"));
        assert!(cleaned.contains("before"));
        assert!(cleaned.contains("after"));
    }

    #[test]
    fn test_remove_tags_with_content_many_tags_does_not_panic_or_leave_content() {
        let preprocessor = Preprocessor::default();
        // Many repeated script blocks - guards against the previous O(n^2)
        // re-scan-from-start behavior regressing, and against any
        // off-by-one in the range-based rewrite dropping/duplicating text.
        let mut html = String::new();
        for i in 0..200 {
            html.push_str(&format!("<script>doStuff({});</script>keep{} ", i, i));
        }
        let cleaned = preprocessor.strip_markup(&html);
        assert!(!cleaned.contains("doStuff"));
        assert!(cleaned.contains("keep0"));
        assert!(cleaned.contains("keep199"));
    }
}
