# Production rollback and deployment baseline

## Rollback (image only)

1. Restore **previous** `pom-backend-release-published-*` artifact (or saved `backend-image.env` + `release-manifest.json` from snapshot `~/pom-deploy-snapshots/`).
2. On VPS: `BACKEND_IMAGE_ENV=/path/to/backend-image.env POM_DEPLOY_ROOT=/path/to/repo bash scripts/deploy/production-remote-cutover.sh`
3. On capture host: same `POM_*` digest; recreate `clob-capture`; set supervisor `POM_BACKEND_IMAGE_DIGEST` to **config** digest.
4. Run `scripts/deploy/post-deploy-verify.sh` with that env file.

**If migrate applied new schema:** image rollback does **not** downgrade Postgres. Restore from `scripts/deploy/backup.sh` dump only with an explicit recovery plan ([MIGRATIONS.md](MIGRATIONS.md)).

## Baseline recorded (migration task start)

| Item | Value |
|------|--------|
| Production API IP (DNS) | `146.158.30.138` (`pommarket-api.pomvix.com`) |
| Known DB migration head (operator) | **67** |
| API startup | `POM_SKIP_STARTUP_MIGRATION=true` |
| Published qualified release (GHCR) | `ghcr.io/yuriyzagorulko/pom-market-backend:bf2d4a9c8a20` |
| Config digest | `sha256:195cd464240586b1d247489654ca6fba52efe0f84426ef52092acd6678981d59` |
| Git (image build) | `bf2d4a9c8a2012f17b00cf032434e900765f4fb1` |
| App backend last change | `a9e4d8afc9c6d4dc4d8ad7801afe5c56fe98cbf6` (commits after are CI/docs only) |
| Qualified build workflow | `.github/workflows/backend-image.yml` job **Qualified build** |
| Publish run (example) | https://github.com/YuriyZagorulko/Pom-market/actions/runs/47324297185 |

Replace this table after each successful production deploy.

## Mixed-image risk (pre-cutover)

Before unified cutover, **do not assume** API, worker, migrate, and capture share one digest. Use `docker inspect` per container and compare to the active release manifest `config_digest`.