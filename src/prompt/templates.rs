//! Prompt templates for the Clairity service.

/// The schema definition for the prompt, deliberately missing its final
/// top-level closing `}` - `schema_json` below appends that (and,
/// conditionally, `AGGREGATOR_FIELD` just before it) rather than baking a
/// fixed shape into this constant, so an optional field can be spliced in
/// without fragile string surgery on a large blob. Every existing caller
/// went through `schema_json`, not this constant directly, before this
/// split - see it for the one place that closes the object.
const SCHEMA_BODY: &str = r#"
Return a JSON object with this structure:
{
  "title": "Main title or headline (null if none)",
  "summary": "Concise 1-3 sentence summary",
  "type": "One of: {document_types}, or null",
  "topic": "Primary topic in a couple words (e.g., technology, finance, health) or null",
  "related_topics": ["Other topics this document meaningfully touches on, beyond the single primary 'topic' above (e.g. an article whose primary topic is 'health' might also touch 'nutrition' and 'exercise'). Empty array if there are none beyond the primary topic."],
  "language": "The document's primary language as a lowercase ISO 639-1 code (e.g. \"en\", \"de\", \"fr\") or null if it can't be determined",
  "education_level": "The education level a reader needs to fully follow this document. One of: elementary, middle_school, high_school, undergraduate, graduate, postdoctoral_or_expert, or null if it can't be determined",
  "promotional": "0.0 to 1.0: how promotional the document is. 0.0 = no promotional content at all. Around 0.3-0.6 = native marketing - self-promotion, dropping the author's own book/product/brand names, soft plugs woven into otherwise-informative content. 1.0 = the document's entire purpose is to sell or advertise a product, service, or offer",
  "is_social_media": "0.0 to 1.0: how much this reads like social media content (a post, thread, short-form caption-style writing, engagement-bait) rather than a written article or document. 0.0 = clearly a conventional article/document; 1.0 = clearly a social media post",
  "is_overview_page": "true if this document is primarily a list, index, category/tag archive, homepage, or navigation page (little substantive content of its own, mainly links to other pages) rather than a standalone article; false otherwise",
  "is_paywalled": "true if the document's content appears cut off by a paywall or login/subscription wall - an abrupt stop, a \"subscribe to continue reading\" message, or a wall of unrelated teaser text - rather than ending naturally; false otherwise",
  "questions": ["List of questions raised (explicit or implicit)"],
  "answers": ["List of overall answers/solutions provided"],
  "unanswered": ["List of open questions (explicit or implied)"],
  "claims": ["List of assertions, arguments, or debatable statements"],
  "citation_count": "Number of distinct external sources, studies, or citations the document explicitly references or links to as evidence for its claims (0 if none)",
  "problems": {
    "solved": ["Problems explicitly solved"],
    "discussed": ["Problems discussed but not solved"],
    "raised": ["New problems introduced"]
  },
  "solves": ["What the document solves (high-level)"],
  "raises": ["What new issues it introduces"],
  "entities": {
    "authors": ["The document's own author(s)/byline, if identifiable (e.g., \"By John Mackey\") - NOT repeated in 'people'"],
    "people": ["All people mentioned, EXCLUDING the document's own author(s) - those go in 'authors' instead"],
    "owner": "Inferred owner (prioritize pronouns like I, my, we, our) or null",
    "organizations": ["All organizations mentioned"],
    "locations": ["All locations mentioned"],
    "dates": ["All dates in YYYY-MM-DD format"]
  },
  "stance": "Author's stance (positive, negative, neutral, mixed) or null",
  "confidence": "Confidence level from 0.0 to 1.0",
  "assumptions": ["Implicit assumptions in the text"],
  "prerequisites": ["Prerequisites mentioned (e.g., tools, knowledge)"],
  "methods": ["Methods used (e.g., interviews, data analysis)"],
  "results": ["Key findings/results"],
  "limitations": ["Limitations of the analysis/document"],
  "meta": {
    "schema_gaps": ["Fields that couldn't be filled + reasons"],
    "failed_attempts": ["Fields where extraction failed"],
    "warnings": ["General warnings"]
  },
  "quality": {
    "answer_quality": "0.0 to 1.0: how well the document answers the questions it itself raises. 0.0 if it raises no questions, or if leaving them open fits the document's own purpose",
    "evidence_quality": "0.0 to 1.0: how well claims/results are backed by evidence, data, or sound reasoning appropriate to the document's type. 0.0 if the document makes no claims that need support",
    "solving_quality": "0.0 to 1.0: how effectively the document solves or makes progress on the problems it addresses. 0.0 if it isn't attempting to solve anything",
    "unanswered_penalty": "-1.0 to 0.0: penalty for leaving questions unanswered when the document's own purpose implies it should answer them. 0.0 if there are no such gaps, or the document isn't the kind that owes an answer",
    "unsupported_claims_penalty": "-1.0 to 0.0: penalty for asserting claims as fact without support, proportional to how central and unfounded they are. 0.0 if claims are appropriately hedged, clearly opinion, well-supported, or absent"
  }"#;

/// Spliced in just before the schema's closing brace when
/// `AnalysisConfig::detect_aggregator_pages` is true - see
/// `DocumentAnalysis::is_aggregator`'s own doc comment for why this is
/// opt-in rather than always part of `SCHEMA_BODY`.
const AGGREGATOR_FIELD: &str = r#",
  "is_aggregator": "true if this page reads as one entry pulled from a larger listicle/roundup/directory of many similar items (a book/product summary, or an excerpt that's abrupt, incomplete, or framed as one item of a ranked collection) - even if the surrounding list itself wasn't captured in what you're reading. Different from is_overview_page: an aggregator entry can have substantial text of its own, it's just fundamentally one item from a larger collection rather than a standalone piece. false otherwise""#;

/// Build the full schema JSON text sent to the LLM - `SCHEMA_BODY` (with its
/// `{document_types}` placeholder filled in from `document_types` - see
/// `AnalysisConfig::document_types`/`Settings::document_types`) plus, only
/// when `include_aggregator_field` is true, `AGGREGATOR_FIELD`, plus the
/// top-level closing brace neither constant includes on its own.
pub fn schema_json(include_aggregator_field: bool, document_types: &[String]) -> String {
    let extra = if include_aggregator_field { AGGREGATOR_FIELD } else { "" };
    let body = SCHEMA_BODY.replace("{document_types}", &document_types.join(", "));
    format!("{}{}\n}}\n", body, extra)
}

/// The instructions for the prompt.
pub const INSTRUCTIONS: &str = r#"[INSTRUCTIONS]
1. Focus on identifying questions, answers, and problem-solving context.
2. For entities.owner:
   - If the text uses "I", "my", "me", or "mine", infer the owner as the first person mentioned or the author.
   - If the text uses "we", "our", or "us", infer the owner as the first organization mentioned or the author.
   - Otherwise, leave as null.
2a. For entities.authors vs entities.people:
   - entities.authors: the actual name(s) of the person/people who wrote this specific document -
     inferred from an explicit byline ("By Jane Doe"), unambiguous first-person authorship, an
     "About the author" section, page/site metadata, or other similarly reliable signals, even if
     the name itself never appears verbatim in the main body text.
   - Never put a generic placeholder like "the author", "The author of the blog", or "this blog's
     author" into this field - that is not a name, it's a description of the field itself. If no
     actual name can be reliably identified by any of the above, leave entities.authors as [].
   - entities.people: everyone else mentioned, referenced, quoted, or cited in the document. Do NOT
     duplicate the author(s) here - they belong in entities.authors only.
3. For 'claims', include only assertions or arguments (e.g., "X is the best solution").
   Do not include verifiable facts (e.g., "The book was published in 2020") or direct answers (use 'answers' for those).
4. CRITICAL - For ALL array fields (questions, answers, claims, etc.):
   - Use EMPTY ARRAY [] if no items found, NEVER use null
   - Use ["item"] for single item, ["item1", "item2"] for multiple
5. For string fields (title, summary, owner, stance):
   - Use null if the value cannot be determined
6. Be precise. Only extract information explicitly stated or strongly implied.
7. For 'promotional': score 1.0 for marketing copy, sponsored posts, affiliate content, book/product summaries
   whose primary goal is to sell or promote something, or landing pages for a paid service. Score 0.0 for
   independent journalism, personal essays, research, or documentation that doesn't mention products/companies
   at all. Score in between for native marketing - content that's genuinely informative but weaves in
   self-promotion, the author's own book/product/brand names, or soft plugs. When genuinely unsure, prefer a
   lower score.
7a. For 'is_overview_page': set true for category/tag archive pages, listing/index pages, homepages, search-results
   pages, or "best of" link roundups whose main content is a list of links/summaries to other pages rather than
   original substantive content of its own. Set false for standalone articles, guides, or analyses - even if they
   contain some links. When genuinely unsure, prefer false.
7b. For 'is_social_media': score based on form, not platform - a well-edited article republished on a blog is
   still 0.0-ish even if the source happens to be a social platform, while a caption-and-hashtags style post
   pasted into an otherwise article-shaped page is high regardless of where it's hosted.
7c. For 'is_paywalled': only set true when the cutoff looks like a deliberate content wall, not simply a short
   document. A genuinely brief but complete piece (e.g. a short FAQ answer) is false.
7d. For 'related_topics': list only topics the document substantively engages with, not passing mentions - if
   you wouldn't confidently tag the whole document with that topic, leave it out.
7e. For 'citation_count': count distinct sources (a source cited twice counts once), not every sentence with a
   number in it - a study named once, a linked source, a "according to X" attribution all count.
8. For 'quality': judge each dimension against what THIS DOCUMENT ITSELF is trying to do, not a universal
   checklist. First infer its purpose from its type/topic/stance (does it promise to answer questions, entertain,
   report findings, persuade, or something else?). Only penalize it for failing at that purpose - a piece that
   appropriately leaves things open (opinion, humor, speculation) should score unanswered_penalty near 0.0, not
   negative, while a piece that promises answers (FAQ, how-to, reference) and doesn't deliver should be penalized.
   Likewise, evidence_quality and unsupported_claims_penalty only apply where the document makes factual/empirical
   claims that would benefit from support - a joke or personal anecdote isn't penalized for lacking citations, a
   research or analytical piece is. If a dimension plainly doesn't apply to this document, use 0.0, never a
   negative default. Do not let length or verbosity influence these scores - judge substance, not word count.
   Two documents of different type/topic can score equally well on quality even though one has many claims,
   limitations, or unanswered questions and the other has almost none - having more (or fewer) fields filled
   in is not itself a quality signal in either direction; only how well each document does what it set out to
   do matters. A two-line joke with zero claims and zero gaps can be exactly as high-quality as a thorough
   research paper with a dozen carefully-evidenced claims and openly-stated limitations.
9. Return ONLY valid JSON matching the schema above. Do not include any text before or after the JSON.
// NOTE: Future improvement - Consider prioritizing Q&A and problem-solving fields if token limits are a concern."#;

/// Extra instruction for 'is_aggregator', appended after `INSTRUCTIONS`
/// (not spliced into the middle of its own numbered list) only when
/// `AnalysisConfig::detect_aggregator_pages` is true - see
/// `DocumentAnalysis::is_aggregator`'s doc comment for why this stays
/// conditional rather than always part of `INSTRUCTIONS`.
pub const AGGREGATOR_INSTRUCTION: &str = r#"10. For 'is_aggregator': see the schema description above. This is a corpus-hygiene signal, not a quality judgment - a page can be well-written and still be one entry in a larger roundup. When genuinely unsure, prefer false."#;

#[cfg(test)]
mod tests {
    use super::*;

    /// `schema_json`'s job is entirely string splicing - this is the cheap
    /// way to catch a brace/comma mistake there without eyeballing a large
    /// blob: everything from the first `{` onward (skipping the leading
    /// "Return a JSON object..." prose line) happens to be plain valid
    /// JSON on its own, since every value is just a placeholder description
    /// string - so a real parser either accepts it or doesn't.
    fn parse_object(schema: &str) -> serde_json::Value {
        let object_start = schema.find('{').expect("schema should contain an opening brace");
        serde_json::from_str(&schema[object_start..]).expect("schema object should be valid JSON")
    }

    fn sample_document_types() -> Vec<String> {
        vec!["news".to_string(), "blog".to_string(), "tutorial".to_string()]
    }

    #[test]
    fn schema_json_without_aggregator_field_is_valid_json_and_excludes_the_field() {
        let schema = schema_json(false, &sample_document_types());
        assert!(!schema.contains("is_aggregator"));
        parse_object(&schema);
    }

    #[test]
    fn schema_json_with_aggregator_field_is_valid_json_and_includes_the_field() {
        let schema = schema_json(true, &sample_document_types());
        let parsed = parse_object(&schema);
        assert_eq!(parsed["is_aggregator"].as_str().map(|s| !s.is_empty()), Some(true));
    }

    #[test]
    fn schema_json_substitutes_document_types_into_the_type_field() {
        let schema = schema_json(false, &sample_document_types());
        let parsed = parse_object(&schema);
        let type_desc = parsed["type"].as_str().expect("type description should be a string");
        assert!(type_desc.contains("news, blog, tutorial"));
        assert!(!type_desc.contains("{document_types}"));
    }

    #[test]
    fn schema_json_includes_the_corpus_quality_fields() {
        let schema = schema_json(false, &sample_document_types());
        let parsed = parse_object(&schema);
        for field in [
            "related_topics",
            "education_level",
            "promotional",
            "is_social_media",
            "is_paywalled",
            "citation_count",
        ] {
            assert!(parsed.get(field).is_some(), "schema should include '{}'", field);
        }
    }
}
