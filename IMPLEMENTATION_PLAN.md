# Implementation Plan for Clairity REST Service

## Overview
This document outlines the phased implementation plan for the Clairity REST service, a Rust-based API for semantic document analysis using LLM backends.

---

## Repository Setup
- **Base Branch**: `main` (default branch)
- **Working Branch**: `vibe/implementation-91be30`
- **Commit Strategy**:
  - Small, focused commits per phase.
  - Include `NOTES.md` for context (e.g., design decisions, TODOs).
  - Push after each phase for continuity.

---

## Phases

### Phase 0: Project Scaffolding
**Goal**: Initialize the Rust project with Axum, dependencies, and basic structure.
**Deliverables**:
- `Cargo.toml` with dependencies:
  - `axum` (web framework)
  - `tokio` (async runtime)
  - `serde` + `serde_json` (JSON serialization)
  - `toml` (TOML support)
  - `html2text` (markup stripping)
  - `async-openai` (OpenAI backend)
  - `reqwest` (HTTP client for Anthropic)
  - `thiserror` (error handling)
- Directory structure.
- Placeholder files for all modules.
- `.gitignore` for Rust/IDE files.

**Status**: In Progress

---

### Phase 1: Core Models (Request/Response)
**Goal**: Define data structures for requests, responses, and analysis.
**Deliverables**:
- `src/models/request.rs`:
  - `Document` (raw text, format, etc.)
  - `AnalysisConfig` (fields to extract, output format)
  - `ProcessingConfig` (strip_markup, embed)
  - `PromptConfig` (system/instructions)
- `src/models/analysis.rs`:
  - `AnalysisResult` (TOML/JSON response)
  - `AnalysisError` (error types)
  - `FieldType` enum (for requested fields)
- `src/models/mod.rs` (exports).

**Status**: Pending

---

### Phase 2: Document Preprocessing
**Goal**: Implement auto-strip_markup and text cleaning.
**Deliverables**:
- `src/preprocessing/mod.rs`:
  - `Preprocessor` struct with config.
  - `clean_document(&self, text: &str, format: Option<&str>) -> String`:
    - Auto-detect HTML/Markdown.
    - Strip markup if `strip_markup: "auto"` or `true`.
    - Use `html2text` for HTML.
- Tests for preprocessing (e.g., HTML → plain text).

**Status**: Pending

---

### Phase 3: LLM Backend Abstraction
**Goal**: Define the `LlmBackend` trait and error types.
**Deliverables**:
- `src/llm/mod.rs`:
  - `LlmBackend` trait (async `analyze` method).
  - `LlmConfig` (backend type, API key, model, timeout).
  - `LlmError` enum (backend, API, timeout, malformed response).
- `src/llm/error.rs`: Detailed error handling.
- Placeholder files for `openai.rs` and `anthropic.rs`.

**Status**: Pending

---

### Phase 4: OpenAI Backend Implementation
**Goal**: Implement OpenAI as the first LLM backend.
**Deliverables**:
- `src/llm/openai.rs`:
  - `OpenAiBackend` struct (implements `LlmBackend`).
  - Use `async-openai` crate to call the API.
  - Handle retries/timeouts.
  - Validate response format (JSON/TOML).
- Update `src/llm/mod.rs` to expose `OpenAiBackend`.

**Status**: Pending

---

### Phase 5: Anthropic Backend Implementation
**Goal**: Add Anthropic (Claude) support.
**Deliverables**:
- `src/llm/anthropic.rs`:
  - `AnthropicBackend` struct (implements `LlmBackend`).
  - Use `reqwest` to call Anthropic’s API.
  - Handle retries/timeouts.
- Update `src/llm/mod.rs` to expose `AnthropicBackend`.

**Status**: Pending

---

### Phase 6: Prompt Engineering
**Goal**: Implement prompt templates and dynamic construction.
**Deliverables**:
- `src/prompt/mod.rs`:
  - `PromptBuilder` struct.
  - `build_prompt(&self, document: &str, config: &AnalysisConfig) -> String`:
    - Combine schema, instructions, and document.
    - Support two-step filtering (type/topic check).
- `src/prompt/templates.rs`: Hardcoded schema/instructions.
- `NOTES.md`: Add prompt-related notes (e.g., future examples).

**Status**: Pending

---

### Phase 7: API Layer (Axum)
**Goal**: Set up HTTP endpoints and request handling.
**Deliverables**:
- `src/api/mod.rs`:
  - Axum router (`Router`).
  - `analyze_handler` (POST `/analyze`).
- `src/api/handlers.rs`:
  - Parse request body (JSON).
  - Validate input.
  - Call preprocessing → LLM → return response.
- `src/api/middleware.rs`: Placeholder for future auth.

**Status**: Pending

---

### Phase 8: Configuration
**Goal**: Add app configuration (API keys, timeouts, etc.).
**Deliverables**:
- `src/config.rs`:
  - `AppConfig` struct (LLM backends, defaults).
  - Load from `.env` or `config.toml`.
- `.env.example` with placeholder values.

**Status**: Pending

---

### Phase 9: Main Entry Point
**Goal**: Wire everything together in `main.rs`.
**Deliverables**:
- `src/main.rs`:
  - Initialize logging.
  - Load config.
  - Set up Axum router.
  - Start server.

**Status**: Pending

---

### Phase 10: Testing and Validation
**Goal**: Ensure the service compiles, runs, and handles a test request.
**Deliverables**:
- Basic integration test:
  - Send a mock request to `/analyze`.
  - Verify preprocessing → LLM call → response.
- Fix any issues (e.g., serialization, error handling).

**Status**: Pending

---

### Phase 11: Documentation
**Goal**: Add minimal documentation for future development.
**Deliverables**:
- `README.md`:
  - Project overview.
  - Setup instructions.
  - Example requests/responses.
- Update `NOTES.md` with:
  - Design decisions (e.g., two-step filtering).
  - Known limitations (e.g., `claims` vs. `answers` overlap).

**Status**: Pending

---

## Recovery Plan
If the session is interrupted:
1. **Check the branch**:
   ```bash
   git -C /workspace/biffjezos__clairity checkout vibe/implementation-91be30
   git -C /workspace/biffjezos__clairity log --oneline  # See latest commit
   ```
2. **Resume from the last phase**:
   - Each phase is self-contained and committed.
   - Unfinished work will be in the working directory (not staged).

3. **Verify progress**:
   ```bash
   git -C /workspace/biffjezos__clairity status
   ```

---

## Schema Reference
The latest schema (v4) includes the following fields:
```toml
title = "string | null"
summary = "string | null"
type = ["news", "blog", "tutorial", "opinion", "research", "faq", "other"] | null

# Core Q&A and Problem-Solving Fields
questions = ["string"]      # Questions raised (explicit or implicit)
answers = ["string"]        # Solutions/explanations provided by the document
unanswered = ["string"]     # Open questions left unaddressed
claims = ["string"]         # Assertions, arguments, or debatable statements made in the document

[problems]
solved = ["string"]
discussed = ["string"]
raised = ["string"]

solves = ["string"]         # What the document solves (high-level)
raises = ["string"]         # New issues introduced

[entities]
people = ["string"]
owner = "string | null"    # Inferred from pronouns or metadata
organizations = ["string"]
locations = ["string"]
dates = ["string"]

# Contextual Fields
stance = "positive | negative | neutral | mixed | null"
confidence = 0.0-1.0
assumptions = ["string"]
prerequisites = ["string"]
methods = ["string"]
results = ["string"]
limitations = ["string"]

[meta]
schema_gaps = ["string"]   # Fields that couldn't be filled + reasons
failed_attempts = ["string"] # Fields where extraction failed
warnings = ["string"]       # General warnings
```

---

## Notes
- **Prompt Engineering**: The prompt includes a two-step filtering process to reject off-topic documents early and save tokens.
- **Field Prioritization**: Future improvement to prioritize Q&A and problem-solving fields (`questions`, `answers`, `problems`, `solves`, `raises`) for token efficiency.
- **Overlap Warning**: The `claims` field may overlap with `answers` if not clearly defined. The LLM is instructed to distinguish between assertions (`claims`) and solutions (`answers`).
