#!/usr/bin/env bash
# Shared PostgreSQL readiness for compose service "postgres" (local + CI test DBs).
# Source from scripts/ensure-test-databases.sh — do not execute directly.
set -euo pipefail

POSTGRES_COMPOSE_SERVICE="${POSTGRES_COMPOSE_SERVICE:-postgres}"
POSTGRES_READINESS_TIMEOUT_SEC="${POSTGRES_READINESS_TIMEOUT_SEC:-120}"
POSTGRES_READINESS_STABLE_PROBES="${POSTGRES_READINESS_STABLE_PROBES:-2}"
POSTGRES_READINESS_PROBE_INTERVAL_SEC="${POSTGRES_READINESS_PROBE_INTERVAL_SEC:-1}"
# docker-compose.yml defines a Postgres healthcheck — require explicit healthy by default.
POSTGRES_COMPOSE_HEALTHCHECK_EXPECTED="${POSTGRES_COMPOSE_HEALTHCHECK_EXPECTED:-1}"
POSTGRES_READINESS_DOCKER="${POSTGRES_READINESS_DOCKER:-docker}"

postgres_readiness_fail() {
  echo "postgres-readiness: $*" >&2
  postgres_readiness_print_diagnostics >&2 || true
  return 1
}

postgres_readiness_print_diagnostics() {
  echo "postgres-readiness: diagnostics (service=${POSTGRES_COMPOSE_SERVICE})" >&2
  "${POSTGRES_READINESS_DOCKER}" compose ps "${POSTGRES_COMPOSE_SERVICE}" 2>&1 || true
  "${POSTGRES_READINESS_DOCKER}" compose logs --tail=40 "${POSTGRES_COMPOSE_SERVICE}" 2>&1 || true
}

postgres_readiness_compose_supports_wait() {
  "${POSTGRES_READINESS_DOCKER}" compose up --help 2>/dev/null | grep -q -- '--wait'
}

postgres_readiness_container_health() {
  "${POSTGRES_READINESS_DOCKER}" compose ps "${POSTGRES_COMPOSE_SERVICE}" --format '{{.Health}}' 2>/dev/null \
    | head -1 \
    | tr -d '\r'
}

postgres_readiness_container_state() {
  "${POSTGRES_READINESS_DOCKER}" compose ps "${POSTGRES_COMPOSE_SERVICE}" --format '{{.State}}' 2>/dev/null \
    | head -1 \
    | tr -d '\r'
}

postgres_readiness_pg_isready() {
  "${POSTGRES_READINESS_DOCKER}" compose exec -T "${POSTGRES_COMPOSE_SERVICE}" \
    pg_isready -U pommarket -d pommarket >/dev/null 2>&1
}

postgres_readiness_health_ready() {
  local health=$1
  if [[ "${POSTGRES_COMPOSE_HEALTHCHECK_EXPECTED}" == "1" ]]; then
    [[ "$health" == "healthy" ]]
    return
  fi
  [[ "$health" == "healthy" || -z "$health" ]]
}

postgres_readiness_wait_stable() {
  local deadline=$((SECONDS + POSTGRES_READINESS_TIMEOUT_SEC))
  local consecutive=0

  while (( SECONDS < deadline )); do
    local health state
    health="$(postgres_readiness_container_health)"
    state="$(postgres_readiness_container_state)"

    if [[ "$state" == *"restarting"* ]]; then
      consecutive=0
      sleep "${POSTGRES_READINESS_PROBE_INTERVAL_SEC}"
      continue
    fi

    case "$health" in
      unhealthy)
        postgres_readiness_fail "container reports unhealthy (state=${state})"
        return 1
        ;;
      starting|'')
        consecutive=0
        sleep "${POSTGRES_READINESS_PROBE_INTERVAL_SEC}"
        continue
        ;;
    esac

    if postgres_readiness_pg_isready && postgres_readiness_health_ready "$health"; then
      consecutive=$((consecutive + 1))
      if (( consecutive >= POSTGRES_READINESS_STABLE_PROBES )); then
        return 0
      fi
    else
      consecutive=0
    fi
    sleep "${POSTGRES_READINESS_PROBE_INTERVAL_SEC}"
  done

  postgres_readiness_fail "timed out after ${POSTGRES_READINESS_TIMEOUT_SEC}s (stable probes=${POSTGRES_READINESS_STABLE_PROBES})"
  return 1
}

postgres_readiness_service_start() {
  if postgres_readiness_compose_supports_wait; then
    "${POSTGRES_READINESS_DOCKER}" compose up -d --wait "${POSTGRES_COMPOSE_SERVICE}"
  else
    "${POSTGRES_READINESS_DOCKER}" compose up -d "${POSTGRES_COMPOSE_SERVICE}"
  fi
  postgres_readiness_wait_stable || return 1
}

postgres_readiness_psql_transient_error() {
  local msg=$1
  [[ "$msg" == *"shutting down"* ]] \
    || [[ "$msg" == *"starting up"* ]] \
    || [[ "$msg" == *"connection refused"* ]] \
    || [[ "$msg" == *"No such file or directory"* ]] \
    || [[ "$msg" == *"the database system is not yet accepting connections"* ]] \
    || [[ "$msg" == *"could not connect to server"* ]]
}

postgres_readiness_exec_psql() {
  local deadline=$((SECONDS + POSTGRES_READINESS_TIMEOUT_SEC))
  local attempt_out attempt_status

  while (( SECONDS < deadline )); do
    set +e
    attempt_out="$("${POSTGRES_READINESS_DOCKER}" compose exec -T "${POSTGRES_COMPOSE_SERVICE}" psql "$@" 2>&1)"
    attempt_status=$?
    set -e
    if (( attempt_status == 0 )); then
      printf '%s' "$attempt_out"
      return 0
    fi
    if postgres_readiness_psql_transient_error "$attempt_out"; then
      sleep "${POSTGRES_READINESS_PROBE_INTERVAL_SEC}"
      continue
    fi
    echo "$attempt_out" >&2
    return "$attempt_status"
  done

  echo "postgres-readiness: psql failed after ${POSTGRES_READINESS_TIMEOUT_SEC}s (transient errors)" >&2
  return 1
}