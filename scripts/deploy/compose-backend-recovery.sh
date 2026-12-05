#!/usr/bin/env bash
# Service-scoped compose recreate with bounded stale-container recovery.
# Requires caller-defined compose runner: compose_backend() or compose_capture().
set -euo pipefail

compose_service_container_id_for() {
  local compose_fn="$1" svc="$2"
  $compose_fn ps -q "$svc" 2>/dev/null | head -n 1
}

compose_service_running_for() {
  local compose_fn="$1" svc="$2"
  local cid state
  cid="$(compose_service_container_id_for "$compose_fn" "$svc")"
  [[ -n "$cid" ]] || return 1
  state="$(docker inspect "$cid" --format '{{.State.Status}}' 2>/dev/null || true)"
  [[ "$state" == "running" ]]
}

_compose_service_diagnostics() {
  local compose_fn="$1" svc="$2"
  local cid
  cid="$(compose_service_container_id_for "$compose_fn" "$svc" || true)"
  echo "production-remote-cutover: diagnostics service=${svc} ps_id=${cid:-<none>}" >&2
  if [[ -n "$cid" ]]; then
    docker inspect "$cid" --format 'status={{.State.Status}} exit={{.State.ExitCode}} error={{.State.Error}}' 2>/dev/null >&2 \
      || echo "production-remote-cutover: diagnostics inspect failed for ${cid}" >&2
  fi
}

_stale_compose_ref_error() {
  local err_file="$1"
  grep -qE 'No such container' "$err_file"
}

recreate_compose_service() {
  local compose_fn="$1"
  local svc="$2"
  local max_attempts="${POM_COMPOSE_BACKEND_RECOVERY_MAX_ATTEMPTS:-2}"
  local attempt=0
  local force_recreate=""
  local stale_recovery=""

  while (( attempt < max_attempts )); do
    attempt=$((attempt + 1))
    local err_file
    err_file="$(mktemp)"
    local up_args=(up -d --no-deps --no-build --pull never)
    [[ -n "$force_recreate" ]] && up_args+=(--force-recreate)

    echo "production-remote-cutover: compose up ${svc} attempt=${attempt}/${max_attempts} (pre id=$(compose_service_container_id_for "$compose_fn" "$svc" || true))"

    if $compose_fn "${up_args[@]}" "$svc" 2>"$err_file"; then
      rm -f "$err_file"
      if compose_service_running_for "$compose_fn" "$svc"; then
        echo "production-remote-cutover: ${svc} running container=$(compose_service_container_id_for "$compose_fn" "$svc")"
        return 0
      fi
      _compose_service_diagnostics "$compose_fn" "$svc"
      echo "production-remote-cutover: ${svc} compose up exited 0 but container not running" >&2
      force_recreate=1
      if [[ -z "$stale_recovery" ]]; then
        continue
      fi
    elif _stale_compose_ref_error "$err_file"; then
      echo "production-remote-cutover: stale compose ref for ${svc}; rm -sf then force-recreate" >&2
      rm -f "$err_file"
      $compose_fn rm -sf "$svc" 2>/dev/null || true
      stale_recovery=1
      force_recreate=1
      continue
    else
      cat "$err_file" >&2
      rm -f "$err_file"
      return 1
    fi
    rm -f "$err_file"
  done

  echo "production-remote-cutover: failed to start ${svc} after ${max_attempts} attempt(s)" >&2
  return 1
}

recreate_backend_service() {
  recreate_compose_service compose_backend "$1"
}

run_migrate_with_recovery() {
  local max_attempts="${POM_COMPOSE_BACKEND_RECOVERY_MAX_ATTEMPTS:-2}"
  local attempt=0
  local force_recreate=""

  while (( attempt < max_attempts )); do
    attempt=$((attempt + 1))
    local err_file
    err_file="$(mktemp)"
    local up_args=(up -d --no-deps --no-build --pull never)
    [[ -n "$force_recreate" ]] && up_args+=(--force-recreate)

    echo "production-remote-cutover: migrate up attempt=${attempt}/${max_attempts}"

    if compose_backend "${up_args[@]}" migrate 2>"$err_file"; then
      rm -f "$err_file"
      local cid
      cid="$(compose_backend ps -a -q migrate | head -n 1)"
      [[ -n "$cid" ]] || {
        echo "production-remote-cutover: migrate container missing after up" >&2
        force_recreate=1
        continue
      }
      local code
      code="$(docker wait "$cid")"
      [[ "$code" == "0" ]] && return 0
      echo "production-remote-cutover: migrate exit ${code}" >&2
      return 1
    elif _stale_compose_ref_error "$err_file"; then
      echo "production-remote-cutover: stale compose ref for migrate; rm -sf then retry" >&2
      rm -f "$err_file"
      compose_backend rm -sf migrate 2>/dev/null || true
      force_recreate=1
      continue
    else
      cat "$err_file" >&2
      rm -f "$err_file"
      return 1
    fi
    rm -f "$err_file"
  done
  echo "production-remote-cutover: migrate failed after ${max_attempts} attempt(s)" >&2
  return 1
}