# POM Market — Claude Code entry point

Project instructions are in [AGENTS.md](AGENTS.md). Read it first.

**Secrets (mandatory):** before any task involving credentials, `.env` files, tokens, keys, database roles, container environment, rotation, logs, reports, or commits, read [.claude/skills/secrets-handling/SKILL.md](.claude/skills/secrets-handling/SKILL.md) end-to-end. Never create temporary files containing secrets, and never print or pass secret values.

**Capture V2 (mandatory):** Capture V2 is an independent, universal historical-market archive for Polymarket; it is not part of GDSM and its recorded market list must never be bound to the GDSM Universe or any trading strategy, orders, positions or worker state. Historical Replay is strategy-agnostic historical infrastructure; GDSM is one consumer. Capture V1 is permanently retired — never restore it or add V1 compatibility. Read the canonical block **“Capture V2 — purpose and architectural philosophy”** in [AGENTS.md](AGENTS.md) and [.claude/skills/historical-data-recording/SKILL.md](.claude/skills/historical-data-recording/SKILL.md) end-to-end before changing capture, recording, archive or replay paths.

For GDSM work, read [the GDSM skill](.claude/skills/gdsm/SKILL.md), [the PAPER execution and capacity guide](docs/GDSM-EVENT-EXECUTION.md) and [the state persistence guide](docs/GDSM-STATE-PERSISTENCE.md): no-op steps open no PostgreSQL transaction, a change in one market rewrites only that market's row, and mandatory financial data stays atomic and durable.
