#!/usr/bin/env bash
# Shared production deploy flock (FD 9). Sourced only.
set -euo pipefail

pom_deploy_lock_paths() {
  POM_PRODUCTION_DEPLOY_LOCK_DIR="${POM_PRODUCTION_DEPLOY_LOCK_DIR:-/run/lock/pommarket}"
  POM_PRODUCTION_DEPLOY_LOCK_FILE="${POM_PRODUCTION_DEPLOY_LOCK_FILE:-${POM_PRODUCTION_DEPLOY_LOCK_DIR}/production-deploy.lock}"
  POM_PRODUCTION_DEPLOY_STATE_FILE="${POM_PRODUCTION_DEPLOY_STATE_FILE:-${POM_PRODUCTION_DEPLOY_LOCK_DIR}/production-deploy.state}"
}

pom_deploy_lock_lib_dir() {
  cd "$(dirname "${BASH_SOURCE[1]:-${BASH_SOURCE[0]}}")" && pwd
}

pom_deploy_lock_ensure_dir() {
  pom_deploy_lock_paths
  if [[ ! -d "$POM_PRODUCTION_DEPLOY_LOCK_DIR" ]]; then
    mkdir -p "$POM_PRODUCTION_DEPLOY_LOCK_DIR" 2>/dev/null \
      || {
        echo "production-deploy-lock: cannot create ${POM_PRODUCTION_DEPLOY_LOCK_DIR} (operator: install deploy/systemd/pommarket-deploy.conf)" >&2
        return 1
      }
  fi
}

pom_deploy_lock_acquire() {
  pom_deploy_lock_ensure_dir
  local wait_sec="${POM_PRODUCTION_DEPLOY_LOCK_WAIT_SEC:-7200}"
  echo "production-deploy-lock: waiting file=${POM_PRODUCTION_DEPLOY_LOCK_FILE} max=${wait_sec}s pid=$$"

  touch "$POM_PRODUCTION_DEPLOY_LOCK_FILE"
  exec 9>>"$POM_PRODUCTION_DEPLOY_LOCK_FILE"
  if ! flock -w "$wait_sec" 9; then
    echo "production-deploy-lock: timeout — another deployment is active" >&2
    return 1
  fi

  printf 'holder_pid=%s\nacquired_at=%s\n' "$$" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" >"$POM_PRODUCTION_DEPLOY_STATE_FILE"
  export POM_DEPLOY_LOCK_FD=9
  echo "production-deploy-lock: acquired pid=$$ fd=9"
}

pom_deploy_lock_release() {
  pom_deploy_lock_paths
  rm -f "$POM_PRODUCTION_DEPLOY_STATE_FILE"
  flock -u 9 2>/dev/null || true
}

# Caller must hold exclusive flock on FD 9 (same process, typically after exec from with-production-deploy-lock).
pom_deploy_lock_assert_held() {
  pom_deploy_lock_paths
  local libdir probe
  libdir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
  probe="${libdir}/flock-probe-free.sh"

  if [[ ! -e /proc/self/fd/9 ]]; then
    echo "production-deploy-lock: FD 9 not open — run via with-production-deploy-lock.sh (exec)" >&2
    return 1
  fi

  local fd_target lock_target
  fd_target="$(readlink -f /proc/self/fd/9 2>/dev/null || true)"
  lock_target="$(readlink -f "$POM_PRODUCTION_DEPLOY_LOCK_FILE" 2>/dev/null || true)"
  if [[ -z "$fd_target" || -z "$lock_target" || "$fd_target" != "$lock_target" ]]; then
    echo "production-deploy-lock: FD 9 must be the deployment lock file (${lock_target:-?}), got ${fd_target:-?}" >&2
    return 1
  fi

  if [[ ! -x "$probe" ]]; then
    echo "production-deploy-lock: missing ${probe}" >&2
    return 1
  fi

  if bash "$probe" "$POM_PRODUCTION_DEPLOY_LOCK_FILE"; then
    echo "production-deploy-lock: lock file is free — this process does not hold the deployment flock" >&2
    return 1
  fi

  # Lock file is busy; confirm this process holds it on FD 9 (not another deploy holder).
  if ! flock -n -x 9; then
    echo "production-deploy-lock: lock busy but FD 9 flock not held by this process ($$)" >&2
    return 1
  fi

  return 0
}