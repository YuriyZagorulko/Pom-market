# Secrets handling (mandatory)

Before any task involving credentials, `.env` files, passwords, tokens, keys, database roles, container environment, rotation, logs, reports, or commits, read `.cline/skills/secrets-handling/SKILL.md` end-to-end and follow it.

- Never create temporary files that contain secrets, in any location (including `/tmp`, scratch directories, or CI artifacts).
- Never print, echo, or pass secret values on the command line.
- Use only the approved `.env` file and the existing secret stores.

Project instructions: `AGENTS.md`.
