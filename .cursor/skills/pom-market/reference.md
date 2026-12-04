# POM Market operating policy — quick reference

Parent: [SKILL.md](./SKILL.md)

## Git sync (diverged branches)

```bash
git fetch origin
git rev-list --left-right --count main...origin/main
git log --oneline main..origin/main
git log --oneline origin/main..main
git branch "backup/main-before-sync-$(date +%Y%m%d)" HEAD
git merge origin/main   # or fast-forward if only behind
# resolve conflicts; test; push when authorized
git push origin main:main
```

## Production deploy path (GitHub Actions)

```text
push main → backend-image.yml
  → qualified-build → publish-registry → deploy-production (if PRODUCTION_DEPLOY_ENABLED)
  → production-remote-cutover.sh on VPS
  → post-deploy-verify.sh
```

## Host cutover (operator / SSH job)

```bash
cd "$POM_DEPLOY_ROOT"
source /path/to/backend-image.env   # from CI artifact
bash scripts/deploy/production-remote-cutover.sh
```

Uses: backup → migrate (`--no-build --pull never`) → api/worker → optional capture recreate.

## Verification

```bash
bash scripts/deploy/verify-backend-fleet-digest.sh .deploy/backend-image.env
bash scripts/deploy/post-deploy-verify.sh .deploy/backend-image.env
curl -fsS http://127.0.0.1:4321/health
```

## Capture host (after backend release)

- Merge `POM_*` into repo `.env`
- Pre-pull image to digest
- Install `pom-capture-supervisor` when supervisor code changed
- `systemctl restart pom-capture-supervisor`
- HDD check before any `up`

## Reboot test record template

```text
Date: 
Host: VPS / capture
Pre-reboot SHA/digest: 
Post-reboot: PASS | FAIL | BLOCKED
Notes:
```