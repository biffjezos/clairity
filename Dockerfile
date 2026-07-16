# Dockerfile for Clairity REST Service
# Multi-stage build for smaller final image

# Build stage
FROM rust:1.70-slim AS builder

# Install build dependencies
RUN apt-get update && apt-get install -y \
    pkg-config \
    libssl-dev \
    && rm -rf /var/lib/apt/lists/*

# Copy all source files
WORKDIR /usr/src/clairity
COPY . .

# Build in release mode
RUN cargo build --release

# Runtime stage
FROM debian:stable-slim

# Install runtime dependencies
RUN apt-get update && apt-get install -y \
    ca-certificates \
    libssl1.1 \
    curl \
    && rm -rf /var/lib/apt/lists/*

# Create non-root user for security
RUN useradd -r -u 1000 -g root appuser && \
    mkdir -p /home/appuser && \
    chown appuser:root /home/appuser

# Set up working directory
WORKDIR /home/appuser

# Copy binary from builder
COPY --from=builder /usr/src/clairity/target/release/clairity /usr/local/bin/clairity

# Copy all application files (including config, docs, etc.)
COPY --chown=appuser:root . .

# Expose port
EXPOSE 3000

# Health check
HEALTHCHECK --interval=30s --timeout=3s --start-period=5s --retries=3 \
    CMD curl -f http://localhost:3000/health || exit 1

# Run the application
USER appuser
CMD ["clairity"]
