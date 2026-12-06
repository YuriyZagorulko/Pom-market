"use client";

import { useCallback, useEffect, useRef, useState } from "react";

import { errorText } from "./catalog-load-error";

export type IntegrityClient = {
  request<T>(path: string, init?: { method?: string; body?: string }): Promise<T>;
};

type IntegrityProblem = {
  path: string;
  status: string;
  error?: string | null;
  checked_at: string;
};

export type IntegritySummary = {
  run_id?: string | null;
  status?: string | null;
  current_stage?: string | null;
  current_operation?: string | null;
  progress_percent?: number | null;
  files_total: number;
  files_checked: number;
  files_reused: number;
  files_new: number;
  files_changed: number;
  files_ok: number;
  files_corrupt: number;
  files_unreadable: number;
  files_missing: number;
  files_removed: number;
  bytes_checked: number;
  error?: string | null;
  started_at?: string | null;
  finished_at?: string | null;
  heartbeat_at?: string | null;
  created_at?: string | null;
  never_run: boolean;
  last_check_at?: string | null;
  last_successful_full_check_at?: string | null;
  verified_files: number;
  verified_bytes: number;
  problem_files: number;
  pending: {
    files: number;
    bytes: number;
    never_checked: number;
    archive_fully_verified: boolean;
  };
  problems: IntegrityProblem[];
};

export function isIntegrityRunning(summary: IntegritySummary | null): boolean {
  return summary?.status === "queued" || summary?.status === "running";
}

export function formatBytes(bytes: number | null | undefined): string {
  if (bytes == null || !Number.isFinite(bytes)) return "—";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return `${value.toFixed(value >= 10 || unit === 0 ? 0 : 1)} ${units[unit]}`;
}

export function formatAge(iso?: string | null): string {
  if (!iso) return "—";
  const then = Date.parse(iso);
  if (!Number.isFinite(then)) return "—";
  const seconds = Math.max(0, Math.round((Date.now() - then) / 1000));
  if (seconds < 90) return `${seconds}s ago`;
  const minutes = Math.round(seconds / 60);
  if (minutes < 90) return `${minutes}m ago`;
  const hours = Math.round(minutes / 60);
  if (hours < 48) return `${hours}h ago`;
  return `${Math.round(hours / 24)}d ago`;
}

export function formatTime(iso?: string | null): string {
  if (!iso) return "—";
  const parsed = Date.parse(iso);
  if (!Number.isFinite(parsed)) return iso;
  return new Date(parsed).toLocaleString();
}

/** Human summary of what a finished run means, including "not verified yet". */
export function integrityVerdict(summary: IntegritySummary): string {
  if (summary.never_run) {
    return "Integrity check has never run. The archive has not been verified.";
  }
  if (isIntegrityRunning(summary)) {
    return "Integrity check is running in the background.";
  }
  const pending = summary.pending?.files ?? 0;
  if (summary.problem_files > 0) {
    return `Archive has ${summary.problem_files} problem file(s) from the last check.`;
  }
  if (pending > 0) {
    return `Archive is not fully verified: ${pending} new or changed file(s) await a check.`;
  }
  if (summary.status === "completed") {
    return "Last check passed: every scanned file matched its recorded seal.";
  }
  if (summary.status === "cancelled") {
    return "Last integrity check was cancelled; the archive is not fully verified.";
  }
  if (summary.status === "failed") {
    return "Last integrity check failed; the archive is not fully verified.";
  }
  return "Last integrity check did not complete.";
}

export function IntegrityPanel({ client }: { client: IntegrityClient }) {
  const [summary, setSummary] = useState<IntegritySummary | null>(null);
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState("");
  const reqId = useRef(0);

  const load = useCallback(async () => {
    const id = ++reqId.current;
    try {
      const next = await client.request<IntegritySummary>(
        "/api/v1/historical-data/integrity",
      );
      if (id !== reqId.current) return;
      setSummary(next);
      setMessage("");
    } catch (err) {
      if (id !== reqId.current) return;
      setMessage(errorText(err) || "Integrity status could not be loaded.");
    } finally {
      if (id === reqId.current) setLoading(false);
    }
  }, [client]);

  useEffect(() => {
    void load();
  }, [load]);

  // Poll only while a check is queued or running.
  useEffect(() => {
    if (!isIntegrityRunning(summary)) return;
    const timer = setInterval(() => void load(), 3000);
    return () => clearInterval(timer);
  }, [load, summary]);

  const start = useCallback(async () => {
    setBusy(true);
    try {
      await client.request("/api/v1/historical-data/integrity/check", {
        method: "POST",
        body: "{}",
      });
      setMessage("Integrity check queued. It runs in the worker.");
      await load();
    } catch (err) {
      setMessage(errorText(err) || "Integrity check could not be queued.");
    } finally {
      setBusy(false);
    }
  }, [client, load]);

  const cancel = useCallback(async () => {
    if (!summary?.run_id) return;
    setBusy(true);
    try {
      await client.request(
        `/api/v1/historical-data/integrity/${encodeURIComponent(summary.run_id)}/cancel`,
        { method: "POST", body: "{}" },
      );
      await load();
    } catch (err) {
      setMessage(errorText(err) || "Integrity check could not be cancelled.");
    } finally {
      setBusy(false);
    }
  }, [client, load, summary?.run_id]);

  const running = isIntegrityRunning(summary);
  const problems = summary?.problems ?? [];


  return (
    <article className="panel">
      <h2>Archive integrity</h2>
      <div className="hd-section-actions">
        <button type="button" disabled={busy || running} onClick={() => void start()}>
          {running ? "Check in progress…" : "Check data integrity"}
        </button>
        <button
          type="button"
          className="ghost"
          disabled={busy || !running || !summary?.run_id}
          onClick={() => void cancel()}
        >
          Cancel check
        </button>
        <button type="button" className="ghost" disabled={busy} onClick={() => void load()}>
          Refresh
        </button>
      </div>
      <p className="muted">
        A full check walks the whole archive, hashes every new or changed segment and verifies
        its captured seal. Historical Replay does not do this: it only validates the catalog
        scope it needs.
      </p>
      <p className="muted">
        &quot;Verified&quot; means the file matched the seal recorded when the capture closed it, and its
        size and modification time still match the stored record. Reusing that record is a
        speed optimisation, not a cryptographic proof: a rewrite that preserved both size and
        modification time is only caught by the next full check (it is then reported as changed).
        Replay refuses segments this check recorded as corrupt, unreadable or changed.
      </p>
      {message ? <p className="warn">{message}</p> : null}
      {loading && !summary ? <p className="muted">Loading integrity status…</p> : null}
      {summary ? (
        <>
          <p className={summary.problem_files > 0 ? "warn" : "muted"}>
            {integrityVerdict(summary)}
          </p>
          <ol>
            <li>
              <strong>Status:</strong> {summary.status ?? "never run"}
              {summary.current_stage ? ` · ${summary.current_stage}` : ""}
            </li>
            <li>
              <strong>Progress:</strong> {summary.files_checked} / {summary.files_total} file(s)
              {summary.progress_percent != null
                ? ` (${summary.progress_percent.toFixed(0)}%)`
                : running
                  ? " (indeterminate)"
                  : ""}
              {summary.current_operation ? ` · ${summary.current_operation}` : ""}
            </li>
            <li>
              <strong>Last heartbeat:</strong> {formatAge(summary.heartbeat_at)}
            </li>
            <li>
              <strong>Last successful full check:</strong>{" "}
              {summary.last_successful_full_check_at
                ? formatTime(summary.last_successful_full_check_at)
                : "never"}
            </li>
            <li>
              <strong>Last check finished:</strong> {formatTime(summary.last_check_at)}
            </li>
            <li>
              <strong>Verified archive (last check, matched size + mtime):</strong>{" "}
              {summary.verified_files} file(s) · {formatBytes(summary.verified_bytes)}
            </li>
            <li>
              <strong>This run:</strong> reused {summary.files_reused} · new {summary.files_new} ·
              changed {summary.files_changed} · hashed {formatBytes(summary.bytes_checked)}
            </li>
            <li>
              <strong>Problems:</strong> corrupt {summary.files_corrupt} · unreadable{" "}
              {summary.files_unreadable} · missing {summary.files_missing}
            </li>
            <li>
              <strong>Awaiting verification:</strong> {summary.pending.files} file(s) ·{" "}
              {formatBytes(summary.pending.bytes)}
              {summary.pending.never_checked > 0
                ? ` (never checked: ${summary.pending.never_checked})`
                : ""}
            </li>
          </ol>
          {summary.error ? <p className="warn">{summary.error}</p> : null}
          {problems.length > 0 ? (
            <table className="data-table">
              <thead>
                <tr>
                  <th>File</th>
                  <th>Status</th>
                  <th>Detail</th>
                  <th>Checked</th>
                </tr>
              </thead>
              <tbody>
                {problems.map((row) => (
                  <tr key={`${row.path}-${row.checked_at}`}>
                    <td className="hd-truncate">{row.path}</td>
                    <td>{row.status}</td>
                    <td>{row.error || "—"}</td>
                    <td>{formatTime(row.checked_at)}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          ) : null}
        </>
      ) : null}
    </article>
  );
}
