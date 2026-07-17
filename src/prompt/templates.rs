//! Prompt templates for the Clairity service.

/// The schema definition for the prompt.
pub const SCHEMA: &str = r#"
Return a JSON object with this structure:
{
  "title": "Main title or headline (null if none)",
  "summary": "Concise 1-3 sentence summary",
  "type": "One of: news, blog, tutorial, opinion, research, faq, other, or null",
  "topic": "Primary topic in a couple words (e.g., technology, finance, health) or null",
  "promotional": "true if the document's primary purpose is promoting a product, service, book, business, or affiliate offer rather than informing objectively; false otherwise",
  "questions": ["List of questions raised (explicit or implicit)"],
  "answers": ["List of overall answers/solutions provided"],
  "unanswered": ["List of open questions (explicit or implied)"],
  "claims": ["List of assertions, arguments, or debatable statements"],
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
  }
}
"#;

/// The instructions for the prompt.
pub const INSTRUCTIONS: &str = r#"[INSTRUCTIONS]
1. Focus on identifying questions, answers, and problem-solving context.
2. For entities.owner:
   - If the text uses "I", "my", "me", or "mine", infer the owner as the first person mentioned or the author.
   - If the text uses "we", "our", or "us", infer the owner as the first organization mentioned or the author.
   - Otherwise, leave as null.
2a. For entities.authors vs entities.people:
   - entities.authors: only the person/people who wrote this specific document (an explicit byline like
     "By Jane Doe", or unambiguous first-person authorship). Leave as [] if no author is identifiable.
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
7. For 'promotional': set true for marketing copy, sponsored posts, affiliate content, book/product summaries
   whose primary goal is to sell or promote something, or landing pages for a paid service. Set false for
   independent journalism, personal essays, research, or documentation - even if they mention products/companies
   in passing. When genuinely unsure, prefer false.
8. Return ONLY valid JSON matching the schema above. Do not include any text before or after the JSON.
// NOTE: Future improvement - Consider prioritizing Q&A and problem-solving fields if token limits are a concern."#;
