# syntax=docker/dockerfile:1

# ---- build -----------------------------------------------------------------
FROM rust:1.88-slim-bookworm AS builder

WORKDIR /app

# Manifests + stub sources first so dependency compilation is cached across
# code-only changes.
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src \
    && echo "" > src/lib.rs \
    && echo "fn main() {}" > src/main.rs

# Cache the cargo registry and build artifacts across builds.
# Note: cache only /usr/local/cargo/registry — mounting over /usr/local/cargo
# would shadow the cargo/rustc binaries installed by the rust image and
# break the build with "cargo: not found".
RUN --mount=type=cache,id=cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=cargo-target,target=/app/target \
    cargo build --release --locked

COPY src ./src
RUN --mount=type=cache,id=cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=cargo-target,target=/app/target \
    touch src/lib.rs src/main.rs \
    && cargo build --release --locked \
    && cp -p /app/target/release/paddock /app/paddock

# ---- runtime ----------------------------------------------------------------
FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /app/paddock /usr/local/bin/paddock

# OLLAMA_URL is optional: omit it to run vLLM/llama.cpp-only. When set, it must
# point at the Ollama host as seen *from this container*:
#   - separate docker network:  http://<ollama-host>:11434
#   - macOS/Windows:            http://host.docker.internal:11434
#   - --network host (Linux):   http://127.0.0.1:11434
# Note: no baked-in default — an unset OLLAMA_URL means "no default backend",
# which is the documented contract. A baked-in 127.0.0.1 default would make
# readiness require a backend that can never exist inside this container.
#
# PADDOCK_DASHBOARD_TOKEN (optional) guards the dashboard (/dashboard,
# /dashboard/api/*) with a shared token. Unset = dashboard is unauthenticated;
# do not expose the port to untrusted networks in that case. The token must
# be at least 16 characters of letters, digits, '-' and '_'.
ENV PADDOCK_LISTEN=0.0.0.0:8080

EXPOSE 8080

# Run as nobody's numeric UID (65534) so runAsNonRoot can be verified.
USER 65534

HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 \
    CMD curl -fsS http://127.0.0.1:8080/health > /dev/null || exit 1

ENTRYPOINT ["/usr/local/bin/paddock"]
