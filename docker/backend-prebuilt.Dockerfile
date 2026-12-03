# Runtime-only backend image: binaries built on host/CI (cargo) for reproducibility + speed.
# Invoked via POM_USE_HOST_CARGO=1 in scripts/deploy/build-backend-image.sh.

FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e AS runtime
ARG GIT_SHA=unknown
ARG GIT_SHA_FULL=unknown
ARG BUILD_TIME=unknown
ARG REQUIRE_GIT_SHA=0

LABEL org.opencontainers.image.title="pom-market-backend" \
      org.opencontainers.image.vendor="pom-market" \
      org.opencontainers.image.revision="${GIT_SHA_FULL}" \
      org.opencontainers.image.created="${BUILD_TIME}" \
      io.pommarket.git.sha="${GIT_SHA}" \
      io.pommarket.git.sha.full="${GIT_SHA_FULL}"

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl coreutils \
    && rm -rf /var/lib/apt/lists/*

COPY backend/target/release/pom-api /usr/local/bin/pom-api
COPY backend/target/release/pom-worker /usr/local/bin/pom-worker
COPY backend/target/release/pom-clob-capture /usr/local/bin/pom-clob-capture
COPY docker/backend-image-verify.sh /usr/local/bin/backend-image-verify.sh
RUN chmod +x /usr/local/bin/backend-image-verify.sh \
    && /usr/local/bin/backend-image-verify.sh "$GIT_SHA" "$GIT_SHA_FULL" "$BUILD_TIME" "$REQUIRE_GIT_SHA"

USER nobody
EXPOSE 4321
CMD ["pom-api"]