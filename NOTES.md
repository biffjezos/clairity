# Clairity Project Notes

## Design Decisions

### 1. Two-Step Filtering
- **Purpose**: Reject off-topic/off-type documents early to save tokens.
- **Tradeoff**: Adds ~50-100 tokens overhead for filtering.
- **Configurable**: Default to `false`; enable via request field `filter.enabled`.
- **Implementation**: The LLM reads only the first 1-2 paragraphs (or ~500 tokens) to determine type/topic.

### 2. Field Prioritization
- **Idea**: Instruct LLM to spend more tokens on `questions`, `answers`, `problems`, `solves`, `raises`.
- **Unclear Impact**: May not save tokens; could just reorder output.
- **Status**: Not implemented yet. Added as a comment in the prompt for future testing.

### 3. `claims` vs. `answers`
- **`claims`**: Assertions or arguments (e.g., "Capitalism is flawed").
- **`answers`**: Solutions or explanations (e.g., "The solution is conscious capitalism").
- **Potential Overlap**: If a document frames a solution as a claim (e.g., "We claim X is the solution"), the LLM may classify it as both.
- **Mitigation**: Explicit instructions in the prompt to distinguish between the two.

### 4. Document Preprocessing
- **Auto Mode**: 
  - If `format` is `"html"` or detected as HTML → strip tags (keep text).
  - If `format` is `"txt"` or `"markdown"` → leave as-is.
  - If `format` is missing → auto-detect (e.g., check for `<html>` tags).
- **Implementation**: Uses simple regex-based HTML tag removal (no external dependencies).

### 5. LLM Backend Abstraction
- **Trait-Based**: The `LlmBackend` trait allows for multiple backends (OpenAI, Anthropic, etc.).
- **Error Handling**: Unified `LlmError` enum for backend-specific errors (API, timeout, malformed response).
- **Future-Proof**: Designed to support additional backends (e.g., local models via Ollama).

### 6. Response Format
- **Default**: JSON.
- **Optional**: TOML (specified in request body via `output_format`).
- **Meta Fields**: Includes `schema_gaps`, `failed_attempts`, and `warnings` for transparency.

---

## Prompt Engineering

### Current Prompt Structure
1. **Two-Step Filtering** (optional):
   - Detect document type and topic from the first 1-2 paragraphs.
   - Reject if not in allowed lists.
2. **Full Analysis**:
   - Schema definition.
   - Instructions (including field distinctions like `claims` vs. `answers`).
   - Document text.

### Future Improvements
- [ ] Add few-shot examples to reduce ambiguity in fields like `questions` vs. `unanswered`.
- [ ] Test prioritization of Q&A/problem-solving fields for token efficiency.
- [ ] Experiment with temperature settings for different backends.

---

## Token Efficiency

### Two-Step Filtering
| Scenario               | Tokens Used               | Outcome                          |
|------------------------|---------------------------|----------------------------------|
| Permitted document     | ~50-100 (filter) + full   | Slight overhead, full analysis   |
| Rejected document      | ~50-100                   | **Saves tokens** (no full analysis) |
| No filtering           | 0                         | Full analysis always runs        |

**Recommendation**: Enable filtering only if many off-topic documents are expected.

---

## Pending Work (Next Steps)

### High Priority
- [ ] Add authentication middleware (client-token, access-token)
- [ ] Implement rate limiting and quota management
- [ ] Add local LLM backends (e.g., Ollama)

### Medium Priority
- [ ] Implement streaming responses for large documents
- [ ] Add caching for repeated requests
- [ ] Add health checks and monitoring (basic health endpoint added)

### Low Priority
- [ ] Support for additional output formats (e.g., XML, CSV)
- [ ] Add a playground UI for testing prompts
- [ ] Implement batch processing for multiple documents
- [ ] Improve HTML preprocessing (currently uses simple regex)

---

## Deployment Checklist

- [x] Dockerfile for containerized deployment
- [x] .dockerignore for optimal Docker builds
- [x] Health check endpoint (`/health`)
- [x] Railway deployment instructions in README
- [x] Environment variable configuration
- [ ] Railway deployment testing
- [ ] First successful request verification

---

## Known Limitations

1. **`claims` vs. `answers` Overlap**: The LLM may struggle to distinguish between assertions and solutions in some cases.
2. **Token Usage**: Full analysis is token-intensive; filtering helps but isn't a silver bullet.
3. **Prompt Ambiguity**: Without examples, the LLM may interpret fields inconsistently.
4. **Error Handling**: Malformed LLM responses are aborted; no retry logic yet.
5. **HTML Preprocessing**: Currently uses simple regex-based stripping which may not handle all edge cases.
