# syntax=docker/dockerfile:1
# Build context is the REPO ROOT (the image also holds the setup website from
# setup_ui/), so build with:
#   docker compose build bridge                       (local dev)
#   docker build -f bridge/Dockerfile .               (by hand)
#   scripts/release-bridge.sh                         (release)
# bens-chat-shared comes from crates.io. See /.dockerignore for what is sent.

# --- setup website (Dioxus, setup_ui/) -> /ui/public --------------------------
FROM rust:1-slim-trixie AS ui
RUN apt-get update && apt-get install -y --no-install-recommends curl ca-certificates && rm -rf /var/lib/apt/lists/*
RUN rustup target add wasm32-unknown-unknown
# dx (Dioxus CLI), prebuilt from GitHub. Keep it at the host's `dx --version`
# and, ideally, the `dioxus` version in setup_ui/Cargo.lock (dx logs an
# "incompatible" error otherwise but still builds). dx 0.7.10 leaves DWARF in
# the release wasm (1.9 MB instead of 0.5 MB), so don't go below 0.7.12.
ARG DX_VERSION=0.7.12
RUN set -eu; \
    f=dx-x86_64-unknown-linux-gnu; \
    base="https://github.com/DioxusLabs/dioxus/releases/download/v$DX_VERSION"; \
    cd /tmp; \
    curl -fsSLO "$base/$f.tar.gz"; curl -fsSLO "$base/$f.sha256"; \
    grep " $f.tar.gz\$" "$f.sha256" | sha256sum -c -; \
    tar -xzf "$f.tar.gz" -C /usr/local/bin dx; \
    rm "$f".*; dx --version
WORKDIR /ui
COPY setup_ui/ ./
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/ui/target \
    rm -rf target/dx/setup_ui/release/web/public \
    && dx bundle --web --release \
    && test -f target/dx/setup_ui/release/web/public/index.html \
    && cp -r target/dx/setup_ui/release/web/public /ui/public

# --- bridge binary --------------------------------------------------------------
FROM rust:1-slim-trixie AS build
RUN apt-get update && apt-get install -y --no-install-recommends cmake clang pkg-config libssl-dev && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY bridge/Cargo.toml bridge/Cargo.lock ./
COPY bridge/migrations migrations
COPY bridge/src src
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked && cp target/release/bc-bridge /bc-bridge

FROM gcr.io/distroless/cc-debian13:nonroot
COPY --from=build /bc-bridge /bc-bridge
COPY --from=ui /ui/public /public
WORKDIR /data
ENV DATABASE_URL=sqlite:///data/bridge.db \
    SETUP_UI_DIR=/public
# 29400: appservice API (private, tuwunel only). 29401: setup website + /api.
EXPOSE 29400 29401
ENTRYPOINT ["/bc-bridge"]
CMD ["run"]
