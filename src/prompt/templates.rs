//! Prompt templates for the Clairity service.

/// The schema definition for the prompt.
pub const SCHEMA: &str = r#"
Return a JSON object with this structure:
{
  "title": "Main title or headline (null if none)",
  "summary": "Concise 1-3 sentence summary",
  "type": "One of: news, blog, tutorial, opinion, research, faq, other, or null",
  "topic": "Primary topic in a couple words (e.g., technology, finance, health) or null",
  "language": "The document's primary language as a lowercase ISO 639-1 code (e.g. \"en\", \"de\", \"fr\") or null if it can't be determined",
  "promotional": "true if the document's primary purpose is promoting a product, service, book, business, or affiliate offer rather than informing objectively; false otherwise",
  "is_overview_page": "true if this document is primarily a list, index, category/tag archive, homepage, or navigation page (little substantive content of its own, mainly links to other pages) rather than a standalone article; false otherwise",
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
  },
  "quality": {
    "answer_quality": "0.0 to 1.0: how well the document answers the questions it itself raises. 0.0 if it raises no questions, or if leaving them open fits the document's own purpose",
    "evidence_quality": "0.0 to 1.0: how well claims/results are backed by evidence, data, or sound reasoning appropriate to the document's type. 0.0 if the document makes no claims that need support",
    "solving_quality": "0.0 to 1.0: how effectively the document solves or makes progress on the problems it addresses. 0.0 if it isn't attempting to solve anything",
    "unanswered_penalty": "-1.0 to 0.0: penalty for leaving questions unanswered when the document's own purpose implies it should answer them. 0.0 if there are no such gaps, or the document isn't the kind that owes an answer",
    "unsupported_claims_penalty": "-1.0 to 0.0: penalty for asserting claims as fact without support, proportional to how central and unfounded they are. 0.0 if claims are appropriately hedged, clearly opinion, well-supported, or absent"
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
7a. For 'is_overview_page': set true for category/tag archive pages, listing/index pages, homepages, search-results
   pages, or "best of" link roundups whose main content is a list of links/summaries to other pages rather than
   original substantive content of its own. Set false for standalone articles, guides, or analyses - even if they
   contain some links. When genuinely unsure, prefer false.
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
