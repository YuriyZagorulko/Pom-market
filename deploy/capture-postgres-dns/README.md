# Capture Postgres DNS resilience — pinned release

Canonical deployment artifact for **PostgreSQL DNS / pool resilience** (`ResilientDbPool`, capture worker retries, supervisor watchdog).

| Field | Value |
|-------|--------|
| Source code | Git commit recorded in `MANIFEST.json` → `git_sha` |
| Platform | linux x86_64, dynamically linked |
| Binaries | `bin/pom-capture-supervisor`, `bin/pom-clob-capture` |

## Regenerate (maintainers)

```bash
./scripts/deploy/build-capture-postgres-dns.sh
./scripts/deploy/verify-capture-postgres-dns.sh
# optional full tests:
RUN_CAPTURE_TESTS=1 ./scripts/deploy/verify-capture-postgres-dns.sh
```

## Production handoff

```bash
git archive --format=tar.gz HEAD:deploy/capture-postgres-dns | ssh user@capture-host 'tar xzf - -C /tmp'
cd /tmp/capture-postgres-dns && sha256sum -c SHA256SUMS
```

Or clone repo at the release commit and use `deploy/capture-postgres-dns/` in place — no manual copy from `dist/`.

See `DEPLOY_INSTRUCTIONS.md`, `PRODUCTION_AGENT.md`, `docs/deployment/CAPTURE_POSTGRES_CONNECTIVITY.md`.