FROM node:20-bookworm-slim
WORKDIR /app
RUN apt-get update \
    && apt-get install -y --no-install-recommends wget ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && corepack enable
COPY package.json pnpm-workspace.yaml pnpm-lock.yaml ./
COPY packages ./packages
COPY apps/admin ./apps/admin
RUN pnpm install --frozen-lockfile --filter @pom/admin...
ARG API_INTERNAL_URL=http://api:4321
ENV API_INTERNAL_URL=$API_INTERNAL_URL
RUN pnpm --filter @pom/admin build
RUN chown -R node:node /app
WORKDIR /app/apps/admin
USER node
EXPOSE 4322
CMD ["pnpm", "start"]
# Release identity, set by CI from the release commit (after the build so it does not bust
# the build cache). The deploy compares this label with the release manifest.
ARG GIT_SHA_FULL=unknown
LABEL org.opencontainers.image.title="pom-market-admin" \
      org.opencontainers.image.revision="${GIT_SHA_FULL}" \
      org.opencontainers.image.source="https://github.com/YuriyZagorulko/Pom-market" \
      io.pommarket.git.sha.full="${GIT_SHA_FULL}"
