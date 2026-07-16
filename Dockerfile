# Dockerfile for Clairity REST Service
# Multi-stage build for production deployment on Railway
# Uses latest Rust and dependencies

# ============================================================================
# Build stage: Compile the Rust application
# ============================================================================
# Using latest Rust image to ensure compatibility with all dependencies
FROM rust:latest AS builder

# Install required build dependencies
RUN apt-get update && \
    apt-get install -y --no-install-recommends pkg-config libssl-dev && \
    rm -rf /var/lib/apt/lists/*

# Set up build directory
WORKDIR /usr/src/clairity

# Copy all source files
COPY . .

# Build the application in release mode
RUN cargo build --release

# ============================================================================
# Runtime stage: Minimal image with only the binary
# ============================================================================
FROM debian:stable-slim

# Install runtime dependencies
# Note: Using libssl3 for Debian stable
RUN apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates libssl3 curl && \
    rm -rf /var/lib/apt/lists/*

# Create a non-root user for security
RUN groupadd -r appuser && \
    useradd -r -g appuser -u 1000 appuser && \
    mkdir -p /home/appuser && \
    chown appuser:appuser /home/appuser

# Set working directory
WORKDIR /home/appuser

# Copy the compiled binary from the builder stage
COPY --from=builder --chown=appuser:appuser /usr/src/clairity/target/release/clairity /usr/local/bin/clairity

# Copy all application files (config, docs, etc.)
COPY --chown=appuser:appuser . .

# Expose the port the app runs on
EXPOSE 3000

# Health check endpoint
HEALTHCHECK --interval=30s --timeout=3s --start-period=5s --retries=3 \
    CMD curl -f http://localhost:3000/health || exit 1

# Switch to non-root user and run
USER appuser
CMD ["clairity"]
