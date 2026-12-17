# GDSM migrations 0076–0080: local recovery procedure

This procedure is for an isolated local PostgreSQL database only. It documents a
matched database/image recovery because migration 0076 archives portions of the
hot engine state. An image-only rollback is intentionally rejected by migration
ledger verification and is not a supported recovery.

## Before applying the migration

1. Record the exact source revision (`git rev-parse HEAD`) and the previous API,
   worker, and replay image digests from the release manifest. Do not use mutable
   tags as image identity.
2. Quiesce only the isolated test worker/API that use this test database. Never
   run this procedure against production or stop production services.
3. Take a PostgreSQL custom-format backup to an operator-selected protected
   local path. Record `pg_dump --version`, database identity, timestamp and the
   backup SHA-256 in the validation report. Do not put connection strings or
   credentials in command arguments or the report.
4. Verify the backup by listing its archive contents and restoring it into a
   newly created isolated database. Compare schema/migration ledger and row
   counts for `gdsm_strategies`, `gdsm_journal`, and any existing GDSM history
   tables. A successful `pg_dump` exit alone is not proof of a usable backup.
5. Preserve the exact previous image digests beside the backup manifest. The
   backup and images form one recovery unit; restoring only one side is unsafe.

## Apply and verify

1. Start the target API/migration application path against the isolated database
   using the matching target release images. Do not edit `_sqlx_migrations`.
2. Confirm migrations 0076 through 0080 each appear once in the ledger with the expected checksum. Migration 0076 introduces engine history, 0077 adds the order page index and function, 0078–0079 update the page function, and 0080 replaces `gdsm_archive_engine` / `gdsm_read_engine` so that diagnostic history (`hold_first.log`, `residual_log`, cancel details of finished orders) leaves the hot row; it changes no table and grants `DELETE` on `gdsm_engine_history` for the bounded logs. Preserve the applied SQL files.
3. Run a local scenario that causes the first archival split. Compare before and
   after values for capital identity, inventory, active/cold orders, fills,
   merges, fill/merge/settlement dedup keys and journal sequence. Confirm a retry
   does not duplicate rows and the engine compatibility projection reconstructs
   the same logical state. Read the new order pages across the active and cold
   portions and verify the order IDs and totals within one database snapshot.
4. Start the previous image against the migrated database in the isolated
   environment. It must fail closed at migration-ledger verification before
   processing trading state. Verify that this refusal changed no strategy state,
   journal rows, migration rows or capital projections.

## Recovery decision

- If validation fails before new trading/test operations have been committed,
  stop only the isolated stack and restore the verified database backup together
  with the exact previous image digests.
- If any new operations were committed after the backup, do **not** restore the
  old backup automatically. First reconcile those operations against the current
  database/journal and preserve a fresh copy. Prefer a forward fix using the
  current compatible binary; restoring the old pair would discard post-backup
  operations.
- For a damaged post-migration database, preserve a copy for diagnosis, then use
  the target-compatible binary and a reviewed forward-recovery procedure. Never
  remove migration ledger rows or start the previous binary over split state.

## Validation record

Record backup verification, image identities, split checks, previous-binary
fail-closed result, and restore/forward-recovery result in
`reports/validation/GDSM-PRE-DEPLOY-AUDIT-FIXES.md`. 
Validated on 2026-12-16 with the exact previous release pair (git `3518492`,
image config digest and executable hashes checked against the CI release
manifest) on an isolated network. The database was created and traded by the
previous release itself, not taken from production. The previous pair ran at
ledger head 0075, a verified `pg_dump` was taken, 0076–0079 applied once each
without changing strategy state, the first event step split the history with
every pre-backup fill, merge, key and order preserved, each previous executable
exited at the ledger check without touching the database, and the restored
backup started the previous pair again with all invariants holding. Operations
committed after the backup were lost by the restore, as described above. The
script is `reports/validation/gdsm-final-gates/a5-release-pair-recovery.sh`.
