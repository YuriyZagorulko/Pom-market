---
name: secrets-handling
description: >-
  Mandatory secrets-handling rules for POM Market agents (Cursor, Cline, Claude Code).
  Read before any task that touches credentials, API keys, passwords, tokens, JWT or
  encryption keys, .env files, database roles, container environment, rotation,
  logging, reports, or Git commits. Prohibits temporary secret files and secret
  duplication; requires approved storage only.
---

# Secrets Handling — Mandatory

This skill is mandatory for every agent task that involves credentials. It is a security requirement, not a recommendation. Synchronized copies live at `.cursor/skills/secrets-handling/SKILL.md`, `.claude/skills/secrets-handling/SKILL.md`, and `.cline/skills/secrets-handling/SKILL.md`. The three copies must stay byte-identical.

## 1. Absolute prohibition on temporary secret files

Never create any file containing a credential, in any location, for any reason. This includes:

- `/tmp`, `/var/tmp`, home-directory temp folders, and project scratch directories
- `*.env`, `*.json`, `*.yml`, `*.sql`, `*.csv`, `*.txt`, or any other file holding an API key, JWT secret, password, database URL with a password, encryption key, or token
- copies or backups of `.env` or any secret-bearing file
- generated scripts, generated configuration, or exported environment files
- test fixtures, reports, CSV exports, debugging artifacts, or CI artifacts
- files used as a workaround for passing a secret between processes

There are no exceptions for convenience, debugging, or a one-off task.

**If a task seems to need a temporary secret file: STOP.** Do not choose another temporary location. Use an approved mechanism from §3, or explain the limitation and ask the user for explicit guidance.

## 2. Never print, log, or copy secret values

- Do not `echo` or `printf` a secret value, and do not `cat`, `head`, `tail`, `less`, `grep` (without masking), or `sed -n` a secret file into agent output or logs.
- Do not enable shell tracing (`set -x`) when a secret may be in scope.
- Do not pass a secret as a command-line argument (it appears in process lists and shell history). Pass it on stdin, or let the consumer read it from the approved store.
- Do not embed credentials in shell commands, SQL text, source code, or documentation. Database URLs with passwords count as credentials.
- Do not print environment variables indiscriminately (`env`, `printenv`, `docker inspect` env output, `docker exec … env`). Filter to names only, and never print values.
- Do not include secrets in error messages, debug output, test reports, or commit messages.

When you must check a credential, report **only**:

- present / missing
- valid / invalid
- rotation completed / pending
- old credential accepted / rejected

Never report the value. Never report a hash, a prefix, or a length of a real secret.

Checking a value for equality is allowed only with a hash comparison that prints match/mismatch, never the hash itself.

## 3. Approved secret storage only

Use only these locations and mechanisms:

- the existing canonical `.env` files in the repository root (git-ignored, mode `0600`)
- the container environment set from those files by the existing compose configuration
- production secret management and CI/CD secret stores already configured by the project
- dedicated credential stores that the infrastructure already supports

Do not create a new secret store, a new env file, or a new credential location without explicit user authorization.

For `.env` files:

- keep mode `0600` (set it if it is wider)
- do not print, copy, or summarize their values
- do not include their values in Git changes, reports, or memory
- do not overwrite an existing credential unless the user has explicitly authorized that rotation
- update values in place, atomically, without retaining a backup copy

Scripts must read required variables from the approved source (for example, sourcing `.env` at runtime, or letting `docker compose` read it) without printing them. Do not add fallback literal passwords to scripts or compose files.

## 4. Passing secrets to processes

Prefer, in order:

1. the consumer reads the approved `.env` file itself (for example `docker compose`, or a script that sources `.env` without echoing)
2. stdin of the consuming process (for example `psql` or `docker exec -i … sh -c 'PGPASSWORD=$(cat) …'` with the value written to the pipe, never to argv)
3. a restart of the consumer after the approved `.env` has been updated

Do not use `docker run --env-file <file>` with a file you created. If the only available method needs a secret-bearing file, stop and ask (§1).

## 5. Credential rotation procedure

1. Identify every consumer of the credential (services, scripts, compose files, containers).
2. Identify the approved storage location (§3).
3. Obtain the replacement through the provider's own interface (the provider dashboard, the database, or the application's own password-change endpoint). Generate new values with a cryptographic generator, and keep them in memory or on a pipe only.
4. Update the canonical store directly and atomically, mode `0600`.
5. Restart or recreate dependent services in a controlled, announced way. For a running experiment, record its state first and confirm the interruption window with the user.
6. Verify the new credential works without displaying it.
7. Verify the old credential is rejected. Test database authentication over a non-loopback address; `trust` rules on `127.0.0.1` or the local socket make a password check meaningless.
8. Check that no unintended copies remain (§6).

Never create a temporary secret file during rotation. Never delete or invalidate a working credential before its replacement is confirmed installable, unless an active compromise requires immediate revocation.

## 6. Exposure incidents

If a credential is found in a temporary file, Git history, a log, a report, a CSV, a scratch directory, or shell history:

1. Stop propagating it. Do not open, print, quote, or copy it again.
2. Identify the location (path and line) without showing the value. Use a fixed-string search that prints file names only.
3. Assess whether rotation is needed. Assume any printed value is compromised.
4. Notify the user with the location and the credential's name only.
5. Remove unauthorized copies only when the removal is safe and authorized. If the file belongs to the user, ask before deleting.
6. Verify removal with an existence check. Do not claim removal without verifying it.

Credentials already printed into a session transcript cannot be scrubbed by the agent; say so and treat them as compromised.

## 7. Git and reporting

Before any commit (only when the user asks for one):

- confirm `.env` and every secret-bearing file are git-ignored (`git check-ignore`)
- inspect staged file names and diffs for secret patterns
- scan the change for credential-shaped strings and for values from the approved env files, using fixed-string matching that prints only file names
- never commit a secret, even to a private repository

Reports and documentation describe credential **names** and **rotation status**, never values. Do not paste a credential into a prompt, a chat, or a ticket. If the user has to supply one, direct them to the approved store instead.

## 8. Before you finish a task

- Confirm no secret value was printed, copied, or written to a new file during the task. If one was, say so in the final report, with the file name and the removal status.
- Confirm no temporary file you created still exists.
- Confirm no running process was restarted without the controlled procedure above.

If any check fails, report it plainly.
