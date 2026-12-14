#!/usr/bin/env bash
# Remove historical capture catalog rows that reference files deleted by the Capture V2
# reset (2026-12-14: the old v2 store and v2-7cd4fcf-... were deleted).
#
# Scope: `clob_capture_segments` (V1 manifest rows) and `historical_integrity_files`
# (per-file integrity state). A row is deleted only when its `path` does not exist on the
# host. Existing files (including every current V2 part) and every other table — replay
# runs, GDSM strategies/journal, PAPER/ledger rows — are never touched.
#
# Usage (production is NOT modified by this repository task; run only after approval):
#   MIGRATION_DATABASE_URL=... ./scripts/cleanup-stale-capture-catalog.sh dry-run
#   MIGRATION_DATABASE_URL=... ./scripts/cleanup-stale-capture-catalog.sh apply
#
# The script is idempotent: a second apply finds nothing to delete. It prints counts and
# paths only; it never prints database credentials.
set -euo pipefail

MODE="${1:-dry-run}"
case "$MODE" in
    dry-run|apply) ;;
    *) echo "usage: $0 dry-run|apply" >&2; exit 2 ;;
esac
command -v psql >/dev/null || { echo "psql is required" >&2; exit 2; }
: "${MIGRATION_DATABASE_URL:?set MIGRATION_DATABASE_URL (migration/superuser role)}"

psql_at() {
    psql "$MIGRATION_DATABASE_URL" -v ON_ERROR_STOP=1 -At -F "$(printf '\t')" -c "$1"
}

deleted_segments=0
deleted_integrity=0
kept=0

# path<TAB>table
while IFS=$'\t' read -r table path; do
    [[ -n "$path" ]] || continue
    if [[ -e "$path" ]]; then
        kept=$((kept + 1))
        continue
    fi
    if [[ "$MODE" == "apply" ]]; then
        case "$table" in
            clob_capture_segments)
                psql_at "DELETE FROM clob_capture_segments WHERE path = \$\$${path//\$\$/}\$\$" >/dev/null
                deleted_segments=$((deleted_segments + 1))
                ;;
            historical_integrity_files)
                psql_at "DELETE FROM historical_integrity_files WHERE path = \$\$${path//\$\$/}\$\$" >/dev/null
                deleted_integrity=$((deleted_integrity + 1))
                ;;
        esac
    else
        case "$table" in
            clob_capture_segments) deleted_segments=$((deleted_segments + 1)) ;;
            historical_integrity_files) deleted_integrity=$((deleted_integrity + 1)) ;;
        esac
    fi
done < <(
    psql_at "SELECT 'clob_capture_segments', path FROM clob_capture_segments WHERE path IS NOT NULL AND path <> ''"
    psql_at "SELECT 'historical_integrity_files', path FROM historical_integrity_files WHERE path IS NOT NULL AND path <> ''"
)

echo "cleanup-stale-capture-catalog: mode=${MODE} stale_segments=${deleted_segments} stale_integrity_files=${deleted_integrity} existing_files_kept=${kept}"
if [[ "$MODE" == "dry-run" ]]; then
    echo "cleanup-stale-capture-catalog: dry-run only; re-run with 'apply' after approval"
fi