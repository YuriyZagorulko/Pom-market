# syntax=docker/dockerfile:1
# Unified production backend image: pom-api, pom-worker, pom-historical-replay-worker,
# pom-clob-capture and pom-capture-supervisor (same Git revision).
# Build: scripts/deploy/build-backend-image.sh (sets GIT_SHA + immutable tag).

FROM rust:1-bookworm@sha256:49b7b30d7c9511319995d1d5f6ad7a1859588064d6d8cb67dac487c548d71d86 AS build
ENV CARGO_BUILD_JOBS=1
WORKDIR /src
# Path dependency in backend/Cargo.toml: ../prototype/capture-v2 → /prototype/capture-v2.
COPY prototype/capture-v2 /prototype/capture-v2
COPY backend/Cargo.toml backend/Cargo.lock ./
COPY backend/src ./src
COPY backend/build.rs ./build.rs
COPY backend/migrations ./migrations
# Capture V2 schema: embedded for checksum validation only, never applied by this release.
COPY backend/migrations-capture-v2 ./migrations-capture-v2
COPY backend/tests ./tests
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked \
    && test -x target/release/pom-api \
    && test -x target/release/pom-worker \
    && test -x target/release/pom-historical-replay-worker \
    && test -x target/release/pom-clob-capture \
    && test -x target/release/pom-capture-supervisor \
    && install -D target/release/pom-api /artifacts/pom-api \
    && install -D target/release/pom-worker /artifacts/pom-worker \
    && install -D target/release/pom-historical-replay-worker /artifacts/pom-historical-replay-worker \
    && install -D target/release/pom-clob-capture /artifacts/pom-clob-capture \
    && install -D target/release/pom-capture-supervisor /artifacts/pom-capture-supervisor

FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e AS runtime
ARG GIT_SHA=unknown
ARG GIT_SHA_FULL=unknown
ARG BUILD_TIME=unknown
ARG REQUIRE_GIT_SHA=0
ARG SOURCE_IDENTITY=unidentified

LABEL org.opencontainers.image.title="pom-market-backend" \
      org.opencontainers.image.vendor="pom-market" \
      org.opencontainers.image.revision="${GIT_SHA_FULL}" \
      org.opencontainers.image.created="${BUILD_TIME}" \
      io.pommarket.git.sha="${GIT_SHA}" \
      io.pommarket.git.sha.full="${GIT_SHA_FULL}" \
      io.pommarket.source.identity="${SOURCE_IDENTITY}"

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl coreutils \
    && rm -rf /var/lib/apt/lists/*

COPY --from=build /artifacts/pom-api /usr/local/bin/pom-api
COPY --from=build /artifacts/pom-worker /usr/local/bin/pom-worker
COPY --from=build /artifacts/pom-historical-replay-worker /usr/local/bin/pom-historical-replay-worker
COPY --from=build /artifacts/pom-clob-capture /usr/local/bin/pom-clob-capture
# The capture supervisor runs on the host (systemd user unit). The deploy copies it out of
# this image, so it always comes from the same commit as every other component.
COPY --from=build /artifacts/pom-capture-supervisor /usr/local/bin/pom-capture-supervisor
COPY docker/backend-image-verify.sh /usr/local/bin/backend-image-verify.sh
RUN chmod +x /usr/local/bin/backend-image-verify.sh \
    && /usr/local/bin/backend-image-verify.sh "$GIT_SHA" "$GIT_SHA_FULL" "$BUILD_TIME" "$REQUIRE_GIT_SHA"

USER nobody
EXPOSE 4321
CMD ["pom-api"]