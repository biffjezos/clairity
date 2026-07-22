# Clairity

A REST service for semantic document analysis using LLM backends. Clairity receives arbitrary text documents, analyzes them using large language models, and returns structured JSON or TOML responses with extracted information.

## Features

- **Multi-Backend Support**: Works with OpenAI, Anthropic (Claude), and other LLM providers
- **Document Preprocessing**: Automatic HTML markup stripping and text cleaning
- **Structured Analysis**: Extracts questions, answers, claims, entities, problems, and more
- **Flexible Output**: Supports both JSON and TOML response formats
- **Type/Topic Filtering**: Optional two-step filtering to reject off-topic documents early
- **Health Check**: `/health` endpoint for monitoring

## Architecture

By default this is a single process serving the JSON API, the admin UI, and
a server-rendered public search UI together (`SERVICE_MODE=all`). It can
also be split into two separate deployments of the same image -
`SERVICE_MODE=api` (JSON API + admin UI) and `SERVICE_MODE=ui` (public
search UI only, calling the API deployment over HTTPS for its data) - so
the search-facing traffic can scale and fail independently from the
analysis/crawling backend. See [DEPLOYMENT.md](DEPLOYMENT.md#running-the-ui-and-api-as-separate-services)
for how to configure and run the split.

## Schema

The service analyzes documents and extracts the following fields:

### Core Fields
- `title`: Main title or headline
- `summary`: Concise 1-3 sentence summary
- `type`: Document type (news, blog, opinion, research, tutorial, faq, other)

### Q&A and Problem-Solving
- `questions`: List of questions raised (explicit or implicit)
- `answers`: List of solutions/explanations provided
- `unanswered`: List of open questions left unaddressed
- `claims`: List of assertions or debatable statements

### Problems
- `problems.solved`: Problems explicitly solved
- `problems.discussed`: Problems discussed but not solved
- `problems.raised`: New problems introduced
- `solves`: What the document solves (high-level)
- `raises`: What new issues it introduces

### Entities
- `entities.people`: All people mentioned
- `entities.owner`: Inferred owner (from pronouns or metadata)
- `entities.organizations`: All organizations mentioned
- `entities.locations`: All locations mentioned
- `entities.dates`: All dates in YYYY-MM-DD format

### Context
- `stance`: Author's stance (positive, negative, neutral, mixed)
- `confidence`: Model's confidence in the analysis (0.0 to 1.0)
- `assumptions`: Implicit assumptions in the text
- `prerequisites`: Prerequisites mentioned
- `methods`: Methods used (e.g., interviews, data analysis)
- `results`: Key findings/results
- `limitations`: Limitations of the analysis/document

### Meta
- `meta.schema_gaps`: Fields that couldn't be filled + reasons
- `meta.failed_attempts`: Fields where extraction failed
- `meta.warnings`: General warnings

## Getting Started

### Prerequisites

- Rust 1.70+
- Cargo

### Local Development

1. Clone the repository:
   ```bash
   git clone https://github.com/biffjezos/clairity.git
   cd clairity
   ```

2. Create a `.env` file:
   ```bash
   cp .env.example .env
   # Edit .env with your API keys
   ```

3. Build and run:
   ```bash
   cargo run
   ```

The service will start on `http://localhost:3000`.

## Deployment

### Railway.app

1. **Connect your GitHub repository** to Railway
2. **Set environment variables** in Railway:
   - `LLM_BACKEND`: `openai` or `anthropic`
   - `LLM_API_KEY`: Your LLM provider API key
   - `LLM_MODEL`: Model to use (e.g., `gpt-4`, `claude-3-sonnet-20240229`)
   - `LLM_TIMEOUT`: Request timeout in seconds (default: 30)
   - `PORT`: Port to listen on (default: 3000)
   - `RUST_LOG`: Log level (default: `info`)

3. **Deploy**: Railway will automatically:
   - Detect the Dockerfile
   - Build the Docker image
   - Deploy the service

4. **Test**: Once deployed, test with:
   ```bash
   curl -X POST https://your-app.railway.app/analyze \
     -H "Content-Type: application/json" \
     -d '{"document": {"text": "Test document"}, "analysis": {}, "processing": {}}'
   ```

### Docker (Manual)

1. Build the Docker image:
   ```bash
   docker build -t clairity .
   ```

2. Run the container:
   ```bash
   docker run -p 3000:3000 \
     -e LLM_BACKEND=openai \
     -e LLM_API_KEY=your-key \
     -e LLM_MODEL=gpt-4 \
     clairity
   ```

## API Usage

### Endpoints

| Method | Endpoint  | Description                    |
|--------|-----------|--------------------------------|
| POST   | `/analyze` | Analyze a document             |
| GET    | `/health`  | Health check (returns `{"status": "ok"}`) |

### Analyze Request

**POST** `/analyze`

#### Request Body

```json
{
  "document": {
    "text": "Your document text here...",
    "format": "html",  // optional: "html", "markdown", "txt"
    "metadata": {
      "url": "https://example.com",
      "author": "John Doe"
    }
  },
  "analysis": {
    "fields": ["title", "summary", "questions", "answers"],  // optional: list of fields to extract
    "output_format": "json",  // or "toml"
    "filter": {
      "enabled": true,  // optional: enable type/topic filtering
      "types": ["news", "blog", "opinion"],
      "topics": ["economics", "technology", "policy"]
    }
  },
  "processing": {
    "strip_markup": "auto",  // "auto", true, or false
    "embed": false
  },
  "prompt": {
    "system": "You are a precise document analyzer.",
    "instructions": "Focus on identifying questions and answers."
  }
}
```

#### Response (Success)

```json
{
  "status": "success",
  "result": {
    "title": "Document Title",
    "summary": "This is a summary of the document.",
    "type": "opinion",
    "questions": ["What is the solution?"],
    "answers": ["The solution is X."],
    "unanswered": [],
    "claims": ["X is the best solution."],
    "problems": {
      "solved": [],
      "discussed": ["Problem Y"],
      "raised": []
    },
    "solves": ["Problem Y"],
    "raises": [],
    "entities": {
      "people": ["John Doe"],
      "owner": "John Doe",
      "organizations": ["Acme Corp"],
      "locations": ["New York"],
      "dates": ["2024-01-01"]
    },
    "stance": "neutral",
    "confidence": 0.95,
    "assumptions": [],
    "prerequisites": [],
    "methods": [],
    "results": [],
    "limitations": [],
    "meta": {
      "schema_gaps": [],
      "failed_attempts": [],
      "warnings": []
    }
  }
}
```

#### Response (Error)

```json
{
  "status": "error",
  "error": "Document text cannot be empty",
  "details": null
}
```

## Project Structure

```
clairity/
├── Cargo.toml                 # Project configuration
├── Cargo.lock                 # Dependency lock file
├── Dockerfile                 # Docker configuration
├── .dockerignore              # Docker ignore patterns
├── README.md                  # This file
├── .env.example               # Environment variables template
├── IMPLEMENTATION_PLAN.md     # Development plan
├── NOTES.md                   # Design decisions and notes
└── src/
    ├── main.rs                # Entry point
    ├── lib.rs                 # Library exports
    ├── config.rs              # Configuration management
    ├── api/
    │   ├── mod.rs             # Router configuration
    │   ├── handlers.rs        # HTTP request handlers
    │   └── middleware.rs      # Middleware (future)
    ├── models/
    │   ├── mod.rs             # Model exports
    │   ├── request.rs         # Request models
    │   └── analysis.rs        # Response models
    ├── llm/
    │   ├── mod.rs             # LLM backend trait
    │   ├── error.rs           # LLM error types
    │   ├── openai.rs          # OpenAI backend
    │   └── anthropic.rs       # Anthropic backend
    ├── preprocessing/
    │   └── mod.rs             # Document preprocessing
    └── prompt/
        ├── mod.rs             # Prompt builder
        └── templates.rs       # Prompt templates
└── tests/
    └── integration_test.rs    # Integration tests
```

## Configuration

### Environment Variables

| Variable | Required | Default | Description |
|----------|----------|---------|-------------|
| `LLM_BACKEND` | No | `openai` | LLM backend to use (`openai` or `anthropic`) |
| `LLM_API_KEY` | Yes | - | API key for the selected LLM backend |
| `LLM_MODEL` | No | `gpt-4` (OpenAI) / `claude-3-sonnet-20240229` (Anthropic) | Model to use |
| `LLM_TIMEOUT` | No | `30` | Request timeout in seconds |
| `PORT` | No | `3000` | Port to listen on |
| `RUST_LOG` | No | `info` | Log level (`debug`, `info`, `warn`, `error`) |

### Example `.env` File

```env
# LLM Backend Configuration
LLM_BACKEND=openai
LLM_API_KEY=sk-...
LLM_MODEL=gpt-4
LLM_TIMEOUT=30

# Server Configuration
PORT=3000
RUST_LOG=info
```

## Testing

Run the tests with:

```bash
cargo test
```

All integration tests should pass:
- Preprocessing tests
- Prompt building tests
- Model serialization tests
- Configuration tests

## License

MIT License

## Contributing

Contributions are welcome! Please open an issue or submit a pull request.
