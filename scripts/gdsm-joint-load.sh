#!/usr/bin/env bash
# Isolated local component stack for the post-SOAK joint-load exercise.
# This script never targets the default dev/capture Compose projects.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

# Share Cargo artifacts across the backend and Capture V2 validation commands.
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/pom-market-target}"

check_disk_for_heavy_job() {
  local available_kib
  available_kib="$(df -Pk "$ROOT" | awk 'NR == 2 { print $4 }')"
  if [[ ! "$available_kib" =~ ^[0-9]+$ ]] || (( available_kib < 50 * 1024 * 1024 )); then
    echo "Refusing heavy validation: less than 50 GiB available or disk usage unavailable." >&2
    return 1
  fi
}

# Per-invocation test-only credentials stay in this process environment; they are
# never written to a file or printed. Existing services are only exec'ed by later
# subcommands, so these values are not used to recreate a running project.
export GDSM_JOINT_TEST_JWT_SECRET="$(openssl rand -hex 32)"
export GDSM_JOINT_TEST_ENCRYPTION_KEY="$(openssl rand -hex 32)"
export GDSM_JOINT_TEST_PG_PASSWORD="$(openssl rand -hex 24)"
export GDSM_JOINT_TEST_APP_PASSWORD="$(openssl rand -hex 24)"
export GDSM_JOINT_TEST_WORKER_PASSWORD="$(openssl rand -hex 24)"

usage() {
  cat <<'EOF'
Usage: scripts/gdsm-joint-load.sh up [project-suffix] [replay-only]
       scripts/gdsm-joint-load.sh validate-config
       scripts/gdsm-joint-load.sh prepare
       scripts/gdsm-joint-load.sh export-trace <output.jsonl>
       scripts/gdsm-joint-load.sh status <project>
       scripts/gdsm-joint-load.sh replay <project>
       scripts/gdsm-joint-load.sh profile <project> <trace.jsonl> <1x|2x|5x|10x> [100|150|200]
       scripts/gdsm-joint-load.sh api-memory <project>
       scripts/gdsm-joint-load.sh down <project>

`up` creates a uniquely named local stack with its own PostgreSQL, API, worker,
Historical Replay worker, network, and volumes. `down`
stops only the named project and preserves its volumes. Start this only after the active
SOAK ends. The Capture V2 Store is exercised by a local trace-ingestion probe;
the venue-connected recorder service is deliberately not started. Replay worker
remains idle until a real replay run is queued through the API.

`profile` replays a prepared Capture V2 JSONL trace through the 200-market event
execution harness and Capture V2 Store while a real Historical Replay job is
active against the isolated API, worker and PostgreSQL stack.

Required: Docker Compose and the prepared local Capture V2 fixture. Test-only
application credentials are generated in process memory; the root .env is not read
or passed to joint-load services.
EOF
}

compose() {
  local project="$1"
  shift
  export GDSM_JOINT_IMAGE_PREFIX="$project"
  docker compose --env-file /dev/null --project-name "$project" \
    --file docker-compose.yml \
    --file docker-compose.dev.yml \
    --file "$OVERRIDE_FILE" \
    "$@"
}

wait_for_trading_worker() {
  local project="$1"
  local deadline=$((SECONDS + 180))
  local ready=""
  while (( SECONDS < deadline )); do
    ready="$(compose "$project" exec -T postgres psql -U pommarket -d pommarket -Atqc \
      "SELECT CASE WHEN expires_at > now() THEN 1 ELSE 0 END FROM worker_leases WHERE lease_name='trading' AND released_at IS NULL" 2>/dev/null || true)"
    if [[ "$ready" == "1" ]]; then
      return 0
    fi
    sleep 2
  done
  echo "Full worker did not acquire its isolated trading lease within 180 seconds." >&2
  return 1
}

isolated_api_url() {
  local project="$1" container address
  [[ "$(docker network inspect "${project}-network" --format '{{.Internal}}')" == "true" ]] || return 1
  container="$(compose "$project" ps -q api)"
  [[ -n "$container" ]] || return 1
  address="$(docker inspect "$container" --format '{{json .NetworkSettings.Networks}}' | \
    python3 -c 'import ipaddress,json,sys; n=json.load(sys.stdin); x=n.get(sys.argv[1],{}).get("IPAddress",""); ip=ipaddress.ip_address(x); assert ip.version==4 and ip.is_private; print(ip)' "${project}-network")"
  printf 'http://%s:4321\n' "$address"
}

isolated_mock_gateway() {
  local project="$1" gateway
  [[ "$(docker network inspect "${project}-network" --format '{{.Internal}}')" == "true" ]] || return 1
  gateway="$(docker network inspect "${project}-network" --format '{{range .IPAM.Config}}{{.Gateway}}{{end}}')"
  python3 -c 'import ipaddress,sys; ip=ipaddress.ip_address(sys.argv[1]); assert ip.version==4 and ip.is_private; print(ip)' "$gateway"
}

set_isolated_mock_alias() {
  local project="$1" gateway="$2" service container
  for service in api worker historical-replay-worker; do
    container="$(compose "$project" ps -q "$service")"
    [[ -n "$container" ]] || return 1
    docker exec "$container" /bin/sh -c \
      'lines=$(grep -v "[[:space:]]host.docker.internal$" /etc/hosts || true); printf "%s\n%s host.docker.internal\n" "$lines" "$1" > /etc/hosts' \
      _ "$gateway"
  done
}

action="${1:-}"
case "$action" in
  prepare)
    check_disk_for_heavy_job
    if pgrep -af '[g]dsm_event_capacity 200 .*soak=21600' >/dev/null; then
      echo "Refusing heavy builds while the six-hour GDSM SOAK process is running." >&2
      exit 2
    fi
    cargo build --locked --release --manifest-path backend/Cargo.toml --bins --example gdsm_event_capacity
    cargo build --locked --release --manifest-path prototype/capture-v2/Cargo.toml \
      --bin gdsm_profile --bin ingestprobe
    ;;
  export-trace)
    check_disk_for_heavy_job
    if pgrep -af '[g]dsm_event_capacity 200 .*soak=21600' >/dev/null; then
      echo "Refusing Capture V2 parquet scan while the six-hour GDSM SOAK process is running." >&2
      exit 2
    fi
    output="${2:-}"
    fixture_root="$ROOT/reports/validation/final-2026-12-10/rec"
    if [[ -z "$output" || ! -f "$fixture_root/v2/catalog.jsonl" ]]; then
      usage >&2
      exit 2
    fi
    mapfile -t parts < <(find "$fixture_root/v2/capture_v2" -type f -name '*.parquet' -print | sort)
    if (( ${#parts[@]} == 0 )); then
      echo "No sealed Capture V2 parts found in the selected fixture." >&2
      exit 2
    fi
    cargo run --release --manifest-path prototype/capture-v2/Cargo.toml --bin gdsm_profile -- \
      "$output" "${parts[@]}"
    ;;
  up|validate-config)
    if [[ "$action" == "up" ]]; then check_disk_for_heavy_job; fi
    if [[ "$action" == "up" ]] && pgrep -af '[g]dsm_event_capacity 200 .*soak=21600' >/dev/null; then
      echo "Refusing to start while the six-hour GDSM SOAK process is running." >&2
      exit 2
    fi
    suffix="${2:-$(date -u +%Y%m%dT%H%M%SZ)-$$}"
    project="gdsm-joint-${suffix,,}"
    if [[ ! "$project" =~ ^[a-z0-9][a-z0-9_-]*$ ]]; then
      echo "Invalid Compose project name." >&2
      exit 2
    fi
    runtime_dir="${TMPDIR:-/tmp}/${project}"
    mkdir -p "$runtime_dir/socket"
    chmod 0777 "$runtime_dir/socket"
    : >"$runtime_dir/socket/gdsm-capacity-scratch"
    export GDSM_JOINT_SOCKET_DIR="$runtime_dir/socket"
    export GDSM_JOINT_FIXTURE_ROOT="${GDSM_JOINT_FIXTURE_ROOT:-$ROOT/reports/validation/final-2026-12-10/rec}"
    export GDSM_JOINT_TARGET_DIR="$CARGO_TARGET_DIR"
    if [[ "${3:-}" == "replay-only" ]]; then
      export GDSM_JOINT_EVENT_EXECUTION=false
    else
      export GDSM_JOINT_EVENT_EXECUTION=true
    fi
    printf '%s\n' "$GDSM_JOINT_EVENT_EXECUTION" >"$runtime_dir/event-execution"
    mock_port="$(python3 -c 'import socket; s=socket.socket(); s.bind(("0.0.0.0", 0)); print(s.getsockname()[1]); s.close()')"
    printf '%s\n' "$mock_port" >"$runtime_dir/mock-port"
    export GDSM_JOINT_MOCK_PORT="$mock_port"
    export GDSM_JOINT_IMAGE_PREFIX="$project"
    if [[ ! -f "$GDSM_JOINT_FIXTURE_ROOT/v2/catalog.jsonl" ]]; then
      echo "The prepared local Capture V2 fixture is missing its V2 catalog." >&2
      exit 2
    fi
    OVERRIDE_FILE="$(mktemp "${TMPDIR:-/tmp}/gdsm-joint-compose.XXXXXX.yml")"
    trap 'rm -f "$OVERRIDE_FILE"' EXIT
    cat >"$OVERRIDE_FILE" <<'YAML'
x-gdsm-bounded-logs: &gdsm-bounded-logs
  driver: json-file
  options:
    max-size: "100m"
    max-file: "3"
services:
  postgres:
    logging: *gdsm-bounded-logs
    networks: [pommarket_dev]
    ports: !reset []
    environment:
      POSTGRES_HOST_AUTH_METHOD: trust
      POSTGRES_PASSWORD: ${GDSM_JOINT_TEST_PG_PASSWORD}
    volumes:
      - ${GDSM_JOINT_SOCKET_DIR}:/var/run/postgresql
  api:
    logging: *gdsm-bounded-logs
    networks: [pommarket_dev]
    build: !reset null
    image: ubuntu:24.04
    command: ["/validation-target/release/pom-api"]
    ports: !reset []
    env_file: []
    environment:
      MIGRATION_DATABASE_URL: postgres://pommarket@postgres:5432/pommarket
      APP_DATABASE_URL: postgres://pommarket_app@postgres:5432/pommarket
      WORKER_DATABASE_URL: postgres://pommarket_worker@postgres:5432/pommarket
      APP_DB_PASSWORD: ${GDSM_JOINT_TEST_APP_PASSWORD}
      WORKER_DB_PASSWORD: ${GDSM_JOINT_TEST_WORKER_PASSWORD}
      CONFIRM_LIVE_TRADING: "false"
      ENVIRONMENT: test
      JWT_SECRET: ${GDSM_JOINT_TEST_JWT_SECRET}
      ENCRYPTION_MASTER_KEY: ${GDSM_JOINT_TEST_ENCRYPTION_KEY}
      ENCRYPTION_KEY_ID: joint-test
      CLOB_CAPTURE_DATA_DIR: /var/lib/pommarket-capture
      POLYMARKET_CLOB_HOST: http://host.docker.internal:${GDSM_JOINT_MOCK_PORT}
      POLYMARKET_DATA_API_HOST: http://host.docker.internal:${GDSM_JOINT_MOCK_PORT}
      POLYMARKET_GAMMA_HOST: http://host.docker.internal:${GDSM_JOINT_MOCK_PORT}
      POLYMARKET_RTDS_URL: ws://host.docker.internal:${GDSM_JOINT_MOCK_PORT}/rtds
      POLYGON_RPC_URL: ""
      POLYGON_LOGS_ENABLED: "false"
      CAPTURE_SUPERVISOR_URL: http://127.0.0.1:9
      CAPTURE_SUPERVISOR_TOKEN: ""
    extra_hosts:
      - "host.docker.internal:host-gateway"
    volumes: !override
      - ${GDSM_JOINT_TARGET_DIR}:/validation-target:ro
      - ${GDSM_JOINT_FIXTURE_ROOT}:/var/lib/pommarket-capture:ro
  worker:
    logging: *gdsm-bounded-logs
    networks: [pommarket_dev]
    build: !reset null
    image: ubuntu:24.04
    command: ["/validation-target/release/pom-worker"]
    volumes: !override
      - ${GDSM_JOINT_TARGET_DIR}:/validation-target:ro
    env_file: []
    environment:
      MIGRATION_DATABASE_URL: postgres://pommarket@postgres:5432/pommarket
      APP_DATABASE_URL: postgres://pommarket_app@postgres:5432/pommarket
      WORKER_DATABASE_URL: postgres://pommarket_worker@postgres:5432/pommarket
      APP_DB_PASSWORD: ${GDSM_JOINT_TEST_APP_PASSWORD}
      WORKER_DB_PASSWORD: ${GDSM_JOINT_TEST_WORKER_PASSWORD}
      CONFIRM_LIVE_TRADING: "false"
      ENVIRONMENT: test
      JWT_SECRET: ${GDSM_JOINT_TEST_JWT_SECRET}
      ENCRYPTION_MASTER_KEY: ${GDSM_JOINT_TEST_ENCRYPTION_KEY}
      ENCRYPTION_KEY_ID: joint-test
      GDSM_EVENT_EXECUTION: "${GDSM_JOINT_EVENT_EXECUTION}"
      GDSM_TECHNICAL_MAX_MARKETS: "200"
      GDSM_CERTIFIED_MARKETS: "200"
      GDSM_MARKET_WS_URL: ws://host.docker.internal:${GDSM_JOINT_MOCK_PORT}/ws
      POLYMARKET_CLOB_HOST: http://host.docker.internal:${GDSM_JOINT_MOCK_PORT}
      POLYMARKET_DATA_API_HOST: http://host.docker.internal:${GDSM_JOINT_MOCK_PORT}
      POLYMARKET_GAMMA_HOST: http://host.docker.internal:${GDSM_JOINT_MOCK_PORT}
      POLYMARKET_RTDS_URL: ws://host.docker.internal:${GDSM_JOINT_MOCK_PORT}/rtds
      POLYGON_RPC_URL: ""
      POLYGON_LOGS_ENABLED: "false"
      CAPTURE_SUPERVISOR_URL: http://127.0.0.1:9
      CAPTURE_SUPERVISOR_TOKEN: ""
    extra_hosts:
      - "host.docker.internal:host-gateway"
  historical-replay-worker:
    logging: *gdsm-bounded-logs
    networks: [pommarket_dev]
    build: !reset null
    image: ubuntu:24.04
    command: ["/validation-target/release/pom-historical-replay-worker"]
    env_file: []
    volumes: !override
      - ${GDSM_JOINT_TARGET_DIR}:/validation-target:ro
      - ${GDSM_JOINT_FIXTURE_ROOT}:/var/lib/pommarket-capture:ro
    environment:
      MIGRATION_DATABASE_URL: postgres://pommarket@postgres:5432/pommarket
      APP_DATABASE_URL: postgres://pommarket_app@postgres:5432/pommarket
      WORKER_DATABASE_URL: postgres://pommarket_worker@postgres:5432/pommarket
      APP_DB_PASSWORD: ${GDSM_JOINT_TEST_APP_PASSWORD}
      WORKER_DB_PASSWORD: ${GDSM_JOINT_TEST_WORKER_PASSWORD}
      CONFIRM_LIVE_TRADING: "false"
      ENVIRONMENT: test
      JWT_SECRET: ${GDSM_JOINT_TEST_JWT_SECRET}
      ENCRYPTION_MASTER_KEY: ${GDSM_JOINT_TEST_ENCRYPTION_KEY}
      ENCRYPTION_KEY_ID: joint-test
      GDSM_EVENT_EXECUTION: "false"
      CLOB_CAPTURE_DATA_DIR: /var/lib/pommarket-capture
      POLYMARKET_CLOB_HOST: http://host.docker.internal:${GDSM_JOINT_MOCK_PORT}
      POLYMARKET_DATA_API_HOST: http://host.docker.internal:${GDSM_JOINT_MOCK_PORT}
      POLYMARKET_GAMMA_HOST: http://host.docker.internal:${GDSM_JOINT_MOCK_PORT}
      POLYMARKET_RTDS_URL: ws://host.docker.internal:${GDSM_JOINT_MOCK_PORT}/rtds
      POLYGON_RPC_URL: ""
      POLYGON_LOGS_ENABLED: "false"
      CAPTURE_SUPERVISOR_URL: http://127.0.0.1:9
      CAPTURE_SUPERVISOR_TOKEN: ""
    extra_hosts:
      - "host.docker.internal:host-gateway"
volumes:
  capture-data-dev:
    external: false
    name: ${GDSM_JOINT_IMAGE_PREFIX}-capture-data
networks:
  pommarket_dev:
    external: false
    internal: true
    name: ${GDSM_JOINT_IMAGE_PREFIX}-network
YAML
    compose "$project" config --quiet
    compose "$project" config --format json | python3 -c 'import json,sys,os; c=json.load(sys.stdin); s=c["services"]; names=("api","worker","historical-replay-worker"); local=("POLYMARKET_CLOB_HOST","POLYMARKET_DATA_API_HOST","POLYMARKET_GAMMA_HOST","POLYMARKET_RTDS_URL"); checks={"isolated_ports":not s["postgres"].get("ports") and not s["api"].get("ports"),"local_runtime":all(s[n].get("image")=="ubuntu:24.04" for n in names),"no_build":all(not s[n].get("build") for n in names),"release_bins":all(s[n].get("command")==["/validation-target/release/"+b] for n,b in (("api","pom-api"),("worker","pom-worker"),("historical-replay-worker","pom-historical-replay-worker"))),"shared_readonly_target":all(any(v.get("target")=="/validation-target" and v.get("read_only") is True and v.get("source")==os.environ["GDSM_JOINT_TARGET_DIR"] for v in s[n].get("volumes",[])) for n in names),"env_file":all(not s[n].get("env_file") for n in names),"paper":all(s[n].get("environment",{}).get("CONFIRM_LIVE_TRADING") == "false" for n in names),"internal_network":any(n.get("internal") is True for n in c["networks"].values()),"local_venue":all(s[n]["environment"].get(k,"").startswith(("http://host.docker.internal:","ws://host.docker.internal:")) for n in names for k in local),"polygon_disabled":all(s[n]["environment"].get("POLYGON_RPC_URL","") == "" and s[n]["environment"].get("POLYGON_LOGS_ENABLED") == "false" for n in names),"local_supervisor":all(s[n]["environment"].get("CAPTURE_SUPERVISOR_URL") == "http://127.0.0.1:9" for n in names)}; failed=[k for k,v in checks.items() if not v]; print("failed isolation checks: "+", ".join(failed)+("; networks="+str([(k,v.get("internal"),v.get("external")) for k,v in c["networks"].items()]) if "internal_network" in failed else "")) if failed else print("isolated compose config validated (allowlisted env, local endpoints, PAPER-only, internal network)"); sys.exit(bool(failed))'
    if [[ "$action" == "validate-config" ]]; then
      rm -f "$runtime_dir/socket/gdsm-capacity-scratch" "$runtime_dir/mock-port" "$runtime_dir/event-execution"
      rmdir "$runtime_dir/socket" "$runtime_dir"
      exit 0
    fi
    echo "Starting isolated project: $project"
    compose "$project" up -d --no-build --pull never postgres api worker historical-replay-worker
    mock_gateway="$(isolated_mock_gateway "$project")"
    set_isolated_mock_alias "$project" "$mock_gateway"
    echo "Project started. Keep this project name for status/down: $project"
    compose "$project" ps
    ;;
  profile|api-memory)
    check_disk_for_heavy_job
    project="${2:-}"
    trace="${3:-}"
    factor="${4:-}"
    markets="${5:-200}"
    if [[ ! "$project" =~ ^gdsm-joint-[a-z0-9][a-z0-9_-]*$ ]]; then
      usage >&2
      exit 2
    fi
    if [[ "$action" == "profile" ]]; then
      [[ -f "$trace" ]] || { usage >&2; exit 2; }
      case "$factor" in 1x|2x|5x|10x) ;; *) usage >&2; exit 2 ;; esac
      case "$markets" in 100|150|200) ;; *) usage >&2; exit 2 ;; esac
    fi
    if pgrep -af '[g]dsm_event_capacity 200 .*soak=21600' >/dev/null; then
      echo "Refusing to run a profile while the six-hour GDSM SOAK process is running." >&2
      exit 2
    fi
    socket_dir="${TMPDIR:-/tmp}/${project}/socket"
    if [[ ! -f "$socket_dir/gdsm-capacity-scratch" || ! -S "$socket_dir/.s.PGSQL.5432" ]]; then
      echo "The isolated project is not running with its marked PostgreSQL socket." >&2
      exit 2
    fi
    OVERRIDE_FILE="$(mktemp "${TMPDIR:-/tmp}/gdsm-joint-compose.XXXXXX.yml")"
    trap 'rm -f "$OVERRIDE_FILE"' EXIT
    cat >"$OVERRIDE_FILE" <<'YAML'
services:
  postgres:
    networks: [pommarket_dev]
    ports: !reset []
  api:
    networks: [pommarket_dev]
    ports: !reset []
    env_file: []
  worker:
    networks: [pommarket_dev]
    env_file: []
  historical-replay-worker:
    networks: [pommarket_dev]
    env_file: []
volumes:
  capture-data-dev:
    external: false
    name: ${GDSM_JOINT_IMAGE_PREFIX}-capture-data
networks:
  pommarket_dev:
    external: false
    internal: true
    name: ${GDSM_JOINT_IMAGE_PREFIX}-network
YAML
    running="$(compose "$project" ps --services --status running)"
    for service in postgres api worker historical-replay-worker; do
      if ! grep -Fxq "$service" <<<"$running"; then
        echo "Required isolated service is not running: $service" >&2
        exit 2
      fi
    done
    api_url="$(isolated_api_url "$project")" || {
      echo "Could not resolve the isolated API address." >&2
      exit 2
    }
    api_health="${api_url}/health"
    ready_deadline=$((SECONDS + 180))
    until curl --noproxy '*' -fsS --max-time 3 "$api_health" >/dev/null; do
      if (( SECONDS >= ready_deadline )); then
        echo "Isolated API did not become healthy within 180 seconds." >&2
        exit 2
      fi
      sleep 2
    done
    wait_for_trading_worker "$project"
    mock_gateway="$(isolated_mock_gateway "$project")"
    set_isolated_mock_alias "$project" "$mock_gateway"
    export GDSM_TEST_PGUSER=pommarket
    export GDSM_TEST_PGPORT=5432
    export GDSM_TEST_PGDATABASE=pommarket
    export GDSM_HARNESS_ONLY=true
    export GDSM_MOCK_BIND="$mock_gateway"
    export GDSM_MOCK_PORT="$(cat "${TMPDIR:-/tmp}/${project}/mock-port")"
    export GDSM_JOINT_API_URL="$api_url"
    export GDSM_REPLAY_UNIVERSE_PATH="$ROOT/reports/validation/final-2026-12-10/live-universe.json"
    artifact_dir="$ROOT/reports/validation/${project}"
    mkdir -p "$artifact_dir"
    if [[ "$action" == "api-memory" ]]; then
      api_container="$(compose "$project" ps -q api)"
      export GDSM_JOINT_API_PID="$(docker inspect "$api_container" --format '{{.State.Pid}}')"
      timeout --preserve-status --signal=TERM --kill-after=15s 3m \
        "$CARGO_TARGET_DIR/release/examples/gdsm_event_capacity" \
        100 "$socket_dir" 100000 api-memory
      exit
    fi
    run_id="$(date -u +%Y%m%dT%H%M%SZ)-$$"
    capture_root="$artifact_dir/capture-ingest-${factor}-${run_id}"
    capture_log="$artifact_dir/capture-ingest-${factor}-${run_id}.log"
    export GDSM_JOINT_READY_FILE="$artifact_dir/ready-${factor}-${run_id}.marker"
    timeout --preserve-status --signal=TERM --kill-after=15s 45m \
      "$CARGO_TARGET_DIR/release/examples/gdsm_event_capacity" \
      "$markets" "$socket_dir" 100000 "capture-$factor" "$trace" &
    harness_pid=$!
    (
      while [[ ! -f "$GDSM_JOINT_READY_FILE" ]]; do
        kill -0 "$harness_pid" 2>/dev/null || exit 1
        sleep 0.2
      done
      exec "$CARGO_TARGET_DIR/release/ingestprobe" trace "$capture_root" "$trace" "${factor%x}"
    ) >"$capture_log" 2>&1 &
    capture_pid=$!
    metrics_file="$artifact_dir/resources-${factor}-${run_id}.log"
    summary_file="$artifact_dir/result-${factor}-${run_id}.json"
    cleanup_profile() {
      kill -TERM "$harness_pid" "$capture_pid" 2>/dev/null || true
      python3 - "$summary_file" "${harness_status:-}" "${capture_status:-}" \
        "${api_health_failures:-0}" "${disk_stop:-0}" "${log_stop:-0}" "${memory_stop:-0}" \
        "$capture_log" "$metrics_file" "$markets" "$factor" "$GDSM_JOINT_READY_FILE" <<'PY' || true
import json, os, sys
path, harness, capture, health, disk, log, memory, capture_log, metrics, markets, factor, ready = sys.argv[1:]
ready_epoch = os.path.getmtime(ready) if os.path.isfile(ready) else None
def status(value):
    return int(value) if value else None
with open(path, "w") as output:
    json.dump({"markets": int(markets), "factor": factor, "ready_epoch": ready_epoch,
               "harness_exit": status(harness), "capture_exit": status(capture),
               "api_health_failures": int(health), "disk_stop": disk == "1",
               "log_stop": log == "1", "memory_stop": memory == "1", "capture_log": capture_log,
               "resources": metrics}, output, indent=2)
    output.write("\n")
PY
      rm -f "$OVERRIDE_FILE" "$GDSM_JOINT_READY_FILE"
    }
    trap cleanup_profile EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    api_health_failures=0
    disk_stop=0
    disk_warned=0
    log_stop=0
    memory_stop=0
    next_metrics=0
    replay_container="$(compose "$project" ps -q historical-replay-worker)"
    replay_pid="$(docker inspect "$replay_container" --format '{{.State.Pid}}')"
    while kill -0 "$harness_pid" 2>/dev/null; do
      available_kib="$(df -Pk "$ROOT" | awk 'NR == 2 { print $4 }')"
      if [[ ! "$available_kib" =~ ^[0-9]+$ ]] || (( available_kib < 20 * 1024 * 1024 )); then
        echo "Stopping isolated load: disk below 20 GiB or usage unavailable." >&2
        disk_stop=1
        kill -TERM "$harness_pid" "$capture_pid" 2>/dev/null || true
        break
      fi
      if (( available_kib < 50 * 1024 * 1024 && disk_warned == 0 )); then
        echo "Warning: disk free space is below 50 GiB." >&2
        disk_warned=1
      fi
      memory_available_kib="$(awk '/^MemAvailable:/ {print $2}' /proc/meminfo)"
      replay_rss_kib="$(awk '/^VmRSS:/ {print $2}' "/proc/$replay_pid/status" 2>/dev/null || true)"
      if [[ ! "$memory_available_kib" =~ ^[0-9]+$ ]] || (( memory_available_kib < 8 * 1024 * 1024 )) || \
         { [[ "$replay_rss_kib" =~ ^[0-9]+$ ]] && (( replay_rss_kib > 3 * 1024 * 1024 )); }; then
        {
          printf 'guard_trigger time=%s memory_available_kib=%s replay_rss_kib=%s threshold_replay_kib=%s threshold_host_kib=%s\n' \
            "$(date -Is)" "$memory_available_kib" "$replay_rss_kib" "$((3 * 1024 * 1024))" "$((8 * 1024 * 1024))"
          docker stats --no-stream --format '{{.Name}} cpu={{.CPUPerc}} memory={{.MemUsage}}' \
            "$replay_container" || true
          replay_cgroup="$(awk -F: '$1 == "0" { print $3 }' "/proc/$replay_pid/cgroup" 2>/dev/null || true)"
          if [[ -n "$replay_cgroup" && -r "/sys/fs/cgroup${replay_cgroup}/memory.current" ]]; then
            for metric in memory.current memory.peak memory.max memory.swap.current memory.events memory.stat; do
              if [[ -r "/sys/fs/cgroup${replay_cgroup}/${metric}" ]]; then
                printf 'cgroup_%s\n' "$metric"
                case "$metric" in
                  memory.events) cat "/sys/fs/cgroup${replay_cgroup}/${metric}" ;;
                  memory.stat) awk '$1 ~ /^(anon|file|file_mapped|inactive_file|active_file|slab)$/ { print }' "/sys/fs/cgroup${replay_cgroup}/${metric}" ;;
                  *) cat "/sys/fs/cgroup${replay_cgroup}/${metric}" ;;
                esac
              fi
            done
          fi
        } >>"$metrics_file" 2>&1
        echo "Stopping isolated load: host memory is low or Replay RSS exceeded 3 GiB; trigger sample is in $metrics_file." >&2
        memory_stop=1
        kill -TERM "$harness_pid" "$capture_pid" 2>/dev/null || true
        docker stop --time 5 "$replay_container" >/dev/null || true
        break
      fi
      log_bytes="$(stat -c %s "$capture_log")"
      if (( log_bytes > 200 * 1024 * 1024 )); then
        echo "Stopping isolated load: capture diagnostic log exceeded 200 MiB." >&2
        log_stop=1
        kill -TERM "$harness_pid" "$capture_pid" 2>/dev/null || true
        break
      fi
      if (( SECONDS >= next_metrics )); then
        {
          printf 'time=%s free_kib=%s memory_available_kib=%s replay_rss_kib=%s\n' \
            "$(date -Is)" "$available_kib" "$memory_available_kib" "$replay_rss_kib"
          mapfile -t project_container_ids < <(docker ps -q --filter "label=com.docker.compose.project=$project")
          if (( ${#project_container_ids[@]} )); then
            docker stats --no-stream --format '{{.Name}} cpu={{.CPUPerc}} memory={{.MemUsage}} block_io={{.BlockIO}} pids={{.PIDs}}' \
              "${project_container_ids[@]}" || true
          fi
          ps -p "$capture_pid,$harness_pid" -o pid=,pcpu=,rss=,comm= || true
        } >>"$metrics_file"
        next_metrics=$((SECONDS + 10))
      fi
      if ! curl --noproxy '*' -fsS --max-time 3 "$api_health" >/dev/null; then
        api_health_failures=$((api_health_failures + 1))
      fi
      sleep 2
    done
    set +e
    wait "$harness_pid"
    harness_status=$?
    if (( harness_status != 0 )); then
      kill -TERM "$capture_pid" 2>/dev/null || true
    fi
    wait "$capture_pid"
    capture_status=$?
    set -e
    harness_pid=""
    capture_pid=""
    if (( disk_stop )); then
      echo "Partial capture output remains at $capture_log; load did not complete." >&2
      exit 1
    fi
    if (( log_stop )); then
      echo "Partial capture output remains at $capture_log; load did not complete." >&2
      exit 1
    fi
    if (( memory_stop )); then
      echo "Partial output remains at $capture_log; load did not complete." >&2
      exit 1
    fi
    cat "$capture_log"
    if (( capture_status != 0 )); then
      echo "Capture V2 trace ingestion/readback failed; details: $capture_log" >&2
      exit "$capture_status"
    fi
    if (( api_health_failures > 0 )); then
      echo "API health failures during the event profile: $api_health_failures" >&2
      exit 1
    fi
    exit "$harness_status"
    ;;
  replay)
    check_disk_for_heavy_job
    project="${2:-}"
    if [[ ! "$project" =~ ^gdsm-joint-[a-z0-9][a-z0-9_-]*$ ]]; then
      usage >&2
      exit 2
    fi
    if pgrep -af '[g]dsm_event_capacity 200 .*soak=21600' >/dev/null; then
      echo "Refusing to run while the six-hour GDSM SOAK process is running." >&2
      exit 2
    fi
    socket_dir="${TMPDIR:-/tmp}/${project}/socket"
    if [[ ! -f "$socket_dir/gdsm-capacity-scratch" || ! -S "$socket_dir/.s.PGSQL.5432" ]]; then
      echo "The isolated project is not running with its marked PostgreSQL socket." >&2
      exit 2
    fi
    if [[ "$(cat "${TMPDIR:-/tmp}/${project}/event-execution")" != "false" ]]; then
      echo "Start this project with the replay-only option to measure Replay separately." >&2
      exit 2
    fi
    OVERRIDE_FILE="$(mktemp "${TMPDIR:-/tmp}/gdsm-joint-compose.XXXXXX.yml")"
    trap 'rm -f "$OVERRIDE_FILE"' EXIT
    cat >"$OVERRIDE_FILE" <<'YAML'
services:
  postgres:
    networks: [pommarket_dev]
    ports: !reset []
  api:
    networks: [pommarket_dev]
    ports: !reset []
    env_file: []
  worker:
    networks: [pommarket_dev]
    env_file: []
  historical-replay-worker:
    networks: [pommarket_dev]
    env_file: []
volumes:
  capture-data-dev:
    external: false
    name: ${GDSM_JOINT_IMAGE_PREFIX}-capture-data
networks:
  pommarket_dev:
    external: false
    internal: true
    name: ${GDSM_JOINT_IMAGE_PREFIX}-network
YAML
    api_url="$(isolated_api_url "$project")" || { echo "Could not resolve the isolated API address." >&2; exit 2; }
    wait_for_trading_worker "$project"
    mock_gateway="$(isolated_mock_gateway "$project")"
    set_isolated_mock_alias "$project" "$mock_gateway"
    export GDSM_TEST_PGUSER=pommarket GDSM_TEST_PGPORT=5432 GDSM_TEST_PGDATABASE=pommarket
    export GDSM_HARNESS_ONLY=true GDSM_MOCK_BIND="$mock_gateway"
    export GDSM_MOCK_PORT="$(cat "${TMPDIR:-/tmp}/${project}/mock-port")"
    export GDSM_JOINT_API_URL="$api_url"
    export GDSM_REPLAY_UNIVERSE_PATH="$ROOT/reports/validation/final-2026-12-10/live-universe.json"
    timeout --preserve-status --signal=TERM --kill-after=15s 35m \
      "$CARGO_TARGET_DIR/release/examples/gdsm_event_capacity" \
      1 "$socket_dir" 0 replay-only
    ;;
  status|down)
    project="${2:-}"
    if [[ ! "$project" =~ ^gdsm-joint-[a-z0-9][a-z0-9_-]*$ ]]; then
      usage >&2
      exit 2
    fi
    OVERRIDE_FILE="$(mktemp "${TMPDIR:-/tmp}/gdsm-joint-compose.XXXXXX.yml")"
    trap 'rm -f "$OVERRIDE_FILE"' EXIT
    cat >"$OVERRIDE_FILE" <<'YAML'
services:
  postgres:
    ports: !reset []
  api:
    ports: !reset []
volumes:
  capture-data-dev:
    external: false
    name: ${GDSM_JOINT_IMAGE_PREFIX}-capture-data
networks:
  pommarket_dev:
    external: false
    name: ${GDSM_JOINT_IMAGE_PREFIX}-network
YAML
    if [[ "$action" == status ]]; then
      compose "$project" ps
    else
      compose "$project" down --remove-orphans
      rm -rf "${TMPDIR:-/tmp}/${project}"
    fi
    ;;
  *) usage >&2; exit 2 ;;
esac
