# Production rollback and deployment baseline

## Rollback (image only)

1. Restore **previous** `pom-backend-release-published-*` artifact (or saved `backend-image.env` + `release-manifest.json` from snapshot `~/pom-deploy-snapshots/`).
2. On VPS: stage artifact under `/tmp/pom-backend-release-<run_id>/` and run the locked entry (see [DEPLOYMENT_RELIABILITY.md](DEPLOYMENT_RELIABILITY.md) § Safe manual recovery) — **not** bare `production-remote-cutover.sh`.
3. On capture host: same `POM_*` digest; recreate `clob-capture`; set supervisor `POM_BACKEND_IMAGE_DIGEST` to **config** digest.
4. Run `scripts/deploy/post-deploy-verify.sh` with that env file.

**If migrate applied new schema:** image rollback does **not** downgrade Postgres. Restore from `scripts/deploy/backup.sh` dump only with an explicit recovery plan ([MIGRATIONS.md](MIGRATIONS.md)).

## Baseline recorded (migration task start)

| Item | Value |
|------|--------|
| Production API IP (DNS) | `146.158.30.138` (`pommarket-api.pomvix.com`) |
| Known DB migration head (operator) | **67** |
| API startup | `POM_SKIP_STARTUP_MIGRATION=true` |
| Current qualified release (GHCR) | `ghcr.io/yuriyzagorulko/pom-market-backend:ba775d8cb8b2` |
| Config digest (fleet / supervisor) | `sha256:5ec53d6ff6e6671201c4e40917dcfbc6ad24033c9b5ffee6e00519a150ce388a` |
| Registry manifest (pull pin) | `sha256:281e8f7b65a12e3f42aebfc0c65e3977d0d82c877a5ff30512b9d634ebd6e08c` |
| Git (image build) | `ba775d8cb8b24df1b1808906bd20f90f3c47adb2` |
| Prior publish | `bf2d4a9c8a20` / `sha256:195cd464…` (same binary SHA256s) |
| App backend last change | `a9e4d8afc9c6d4dc4d8ad7801afe5c56fe98cbf6` (commits after are CI/docs only) |
| Qualified build workflow | `.github/workflows/backend-image.yml` job **Qualified build** |
| Publish run (example) | https://github.com/YuriyZagorulko/Pom-market/actions/runs/47324297185 |

Replace this table after each successful production deploy.

## Mixed-image risk (pre-cutover)

Before unified cutover, **do not assume** API, worker, migrate, and capture share one digest. Use `docker inspect` per container and compare to the active release manifest `config_digest`.