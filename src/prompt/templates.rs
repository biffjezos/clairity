//! Prompt templates for the Clairity service.

/// The schema definition for the prompt.
pub const SCHEMA: &str = r#"
title: Main title or headline (null if none).
summary: Concise 1-3 sentence summary.
type: One of ["news", "blog", "tutorial", "opinion", "research", "faq", "other"] or null.

# Core Q&A and Problem-Solving Fields
questions: List of questions raised (explicit or implicit).
answers: List of overall answers/solutions provided.
unanswered: List of open questions (explicit or implied).
claims: List of assertions, arguments, or debatable statements made in the document.
  // NOTE: Distinguish from 'answers' (solutions) and 'facts' (objective truths).
  // Potential overlap with 'answers' if not clearly defined; requires LLM to classify statements.

# Problems
problems.solved: Problems explicitly solved.
problems.discussed: Problems discussed but not solved.
problems.raised: New problems introduced.

solves: What the document solves (high-level).
raises: What new issues it introduces.

# Entities
entities.people: All people mentioned.
entities.owner: Inferred owner (prioritize pronouns like "I", "my", "we", "our").
entities.organizations: All organizations mentioned.
entities.locations: All locations mentioned.
entities.dates: All dates in YYYY-MM-DD format.

# Contextual Fields
stance: Author's stance ("positive", "negative", "neutral", "mixed", or null).
confidence: Your confidence in the analysis (0.0 to 1.0).
assumptions: Implicit assumptions in the text.
prerequisites: Prerequisites mentioned (e.g., tools, knowledge).
methods: Methods used (e.g., interviews, data analysis).
results: Key findings/results.
limitations: Limitations of the analysis/document.

# Meta Fields
[meta]
schema_gaps: Fields that couldn't be filled + reasons (e.g., ["methods: not applicable"]).
failed_attempts: Fields where extraction failed (e.g., ["owner: no pronouns"]).
warnings: General warnings (e.g., ["Document includes promotional content"]).
"#;

/// The instructions for the prompt.
pub const INSTRUCTIONS: &str = r#"[INSTRUCTIONS]
1. Focus on identifying questions, answers, and problem-solving context.
2. For entities.owner:
   - If the text uses "I", "my", "me", or "mine", infer the owner as the first person mentioned or the author.
   - If the text uses "we", "our", or "us", infer the owner as the first organization mentioned or the author.
   - Otherwise, leave as null.
3. For 'claims', include only assertions or arguments (e.g., "X is the best solution").
   Do not include verifiable facts (e.g., "The book was published in 2020") or direct answers (use 'answers' for those).
4. If a field cannot be determined, use null for strings or [] for arrays.
5. Be precise. Only extract information explicitly stated or strongly implied.
6. Return valid TOML.
// NOTE: Future improvement - Consider prioritizing Q&A and problem-solving fields if token limits are a concern."#;
