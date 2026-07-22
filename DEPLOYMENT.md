# Deployment Guide for Clairity

## Quick Start

### Railway.app (Recommended)

1. **Connect Repository**
   - Go to [Railway.app](https://railway.app)
   - Click "New Project" → "Deploy from GitHub repo"
   - Select `biffjezos/clairity`
   - Choose the `dev` branch (the default branch)

2. **Configure Environment Variables**
   Add these in Railway's project settings → Variables:
   
   | Name | Value | Required |
   |------|-------|----------|
   | `LLM_BACKEND` | `openai` or `anthropic` | No (default: openai) |
   | `LLM_API_KEY` | Your API key | **Yes** |
   | `LLM_MODEL` | Model name (e.g., `gpt-4`) | No (default: gpt-4) |
   | `LLM_TIMEOUT` | Timeout in seconds | No (default: 30) |
   | `PORT` | Port number | No (default: 3000) |
   | `RUST_LOG` | Log level | No (default: info) |

3. **Deploy**
   - Click "Deploy"
   - Railway will automatically detect the Dockerfile and build the image
   - Deployment typically takes 5-10 minutes

4. **Test Deployment**
   Once deployed, test with:
   ```bash
   # Health check
   curl https://your-app.railway.app/health
   
   # Analyze a document
   curl -X POST https://your-app.railway.app/api/analyze \
     -H "Content-Type: application/json" \
     -d '{
       "document": {
         "text": "This is a test document. It contains some text to analyze."
       },
       "analysis": {},
       "processing": {}
     }'
   ```

---

## Manual Docker Deployment

### Build the Image

```bash
# Clone the repository
git clone https://github.com/biffjezos/clairity.git
cd clairity

# Build the Docker image
docker build -t clairity .
```

### Run the Container

```bash
docker run -d \
  --name clairity \
  -p 3000:3000 \
  -e LLM_BACKEND=openai \
  -e LLM_API_KEY=your-api-key \
  -e LLM_MODEL=gpt-4 \
  clairity
```

### Test

```bash
# Health check
curl http://localhost:3000/health

# Analyze a document
curl -X POST http://localhost:3000/api/analyze \
  -H "Content-Type: application/json" \
  -d '{"document": {"text": "Test"}, "analysis": {}, "processing": {}}'
```

---

## Configuration Reference

### Environment Variables

| Variable | Description | Default | Required |
|----------|-------------|---------|----------|
| `LLM_BACKEND` | LLM provider: `openai` or `anthropic` | `openai` | No |
| `LLM_API_KEY` | API key for the selected backend | - | **Yes** |
| `LLM_MODEL` | Model identifier | `gpt-4` (OpenAI) / `claude-3-sonnet-20240229` (Anthropic) | No |
| `LLM_TIMEOUT` | Request timeout in seconds | `30` | No |
| `PORT` | Server port | `3000` | No |
| `RUST_LOG` | Logging level: `debug`, `info`, `warn`, `error` | `info` | No |

The table above covers only the core LLM/server variables. Several optional
feature groups are configured entirely through env vars and stay disabled
until their variables are set:

- **MongoDB storage/search/crawler** - `MONGODB_URI`, `MONGODB_DATABASE`
- **Semantic search** (Voyage + Qdrant) - `VOYAGE_API_KEY`, `QDRANT_URL`, `QDRANT_API_KEY`, and friends
- **API auth** (bearer tokens, origin allow-list, quotas) - `API_AUTH_ENABLED`, `ALLOWED_ORIGIN`, and friends
- **Admin area** (`/admin/*`) - `ADMIN_EMAIL`, `ADMIN_TOKEN`
- **Crawler bot** - `CRAWLER_ENABLED` and friends (requires MongoDB storage above)

See [`.env.example`](.env.example) for the full list of variables, defaults, and how these groups interact.

### Example Configurations

#### OpenAI
```env
LLM_BACKEND=openai
LLM_API_KEY=sk-...
LLM_MODEL=gpt-4
LLM_TIMEOUT=60
PORT=3000
RUST_LOG=info
```

#### Anthropic (Claude)
```env
LLM_BACKEND=anthropic
LLM_API_KEY=sk-ant-...
LLM_MODEL=claude-3-sonnet-20240229
LLM_TIMEOUT=60
PORT=3000
RUST_LOG=info
```

---

## API Reference

### Endpoints

#### POST /api/analyze
Analyze a document and return structured results.

**Request:**
```json
{
  "document": {
    "text": "Your document text...",
    "format": "html",
    "metadata": {}
  },
  "analysis": {
    "output_format": "json",
    "filter": {"enabled": false}
  },
  "processing": {
    "strip_markup": "auto"
  }
}
```

**Response:**
```json
{
  "status": "success",
  "result": {
    "title": "...",
    "summary": "...",
    "questions": [],
    "answers": [],
    "entities": {...},
    "meta": {...}
  }
}
```

#### GET /health
Health check endpoint.

**Response:**
```json
{"status": "ok"}
```

---

## Troubleshooting

### Build Failures

1. **Docker build fails with OpenSSL errors**
   - The Dockerfile uses `native-tls-vendored` which bundles OpenSSL
   - Ensure you're using the provided Dockerfile

2. **Missing dependencies**
   - The Dockerfile installs all required dependencies
   - No manual installation needed

### Runtime Issues

1. **Connection refused**
   - Check that the container is running: `docker ps`
   - Verify port mapping: `-p 3000:3000`

2. **LLM API errors**
   - Verify your API key is correct
   - Check that the model name is valid for your backend
   - Test with a simple request first

3. **Timeout errors**
   - Increase `LLM_TIMEOUT` (default: 30 seconds)
   - Some models may take longer to respond

---

## Monitoring

### Health Check
The `/health` endpoint returns `{"status": "ok"}` when the service is running.

Use this for:
- Load balancer health checks
- Container orchestration (Kubernetes, Docker Swarm)
- Monitoring tools (Prometheus, Datadog)

### Logging
Logs are written to stdout with the level specified by `RUST_LOG`:
- `debug`: Verbose logging for development
- `info`: Standard operational logging (default)
- `warn`: Only warnings and errors
- `error`: Only errors

---

## Security Considerations

1. **API Keys**
   - Never commit API keys to version control
   - Use Railway's environment variables or Docker secrets
   - Rotate keys regularly

2. **Network**
   - Railway provides HTTPS by default
   - For manual deployments, use a reverse proxy with HTTPS

3. **Rate Limiting**
   - Not yet implemented (see NOTES.md for pending work)
   - Consider adding a reverse proxy with rate limiting

---

## Performance Tips

1. **Token Usage**
   - Enable `filter.enabled` to reject off-topic documents early
   - This saves tokens by avoiding full analysis of irrelevant documents

2. **Model Selection**
   - Use faster, cheaper models for testing (e.g., `gpt-3.5-turbo`)
   - Use more capable models for production (e.g., `gpt-4`, `claude-3-sonnet`)

3. **Timeouts**
   - Set `LLM_TIMEOUT` based on your model's typical response time
   - 30 seconds is usually sufficient for most models

---

## Next Steps After Deployment

Once you've successfully deployed and tested with a request:

1. **Verify the first request works**
2. **Test with different document types** (HTML, plain text)
3. **Test with different LLM backends** (if configured)
4. **Review the NOTES.md** for pending work:
   - Authentication middleware
   - Rate limiting
   - Local LLM backends
   - Streaming responses
   - Caching

---

## Support

For issues or questions:
- Check the [README.md](README.md) for detailed documentation
- Review the [NOTES.md](NOTES.md) for known limitations and pending work
- Open an issue on GitHub: https://github.com/biffjezos/clairity/issues
