"use client";

import Link from "next/link";
import { useCallback, useEffect, useState } from "react";
import { useSession } from "@/lib/session";

type Experiment = {
  id: string;
  name: string;
  description: string;
  status: string;
  dataset_condition_id: string;
  dataset_fingerprint?: string | null;
  locked_at?: string | null;
  created_at: string;
};

export default function StrategyLabPage() {
  const { client } = useSession();
  const [rows, setRows] = useState<Experiment[]>([]);
  const [error, setError] = useState("");

  const load = useCallback(async () => {
    setError("");
    try {
      const page = await client.request<{ experiments: Experiment[] }>("/api/v1/strategy-lab/experiments");
      setRows(page.experiments ?? []);
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to load experiments");
    }
  }, [client]);

  useEffect(() => {
    void load();
  }, [load]);

  return (
    <section className="panel">
      <div className="row-actions">
        <h1>Strategy Lab</h1>
        <Link className="button" href="/strategy-lab/new">
          New experiment
        </Link>
      </div>
      <p className="subtitle" style={{ maxWidth: 720 }}>
        Run and compare GDSM parameter experiments on identical historical datasets. Each variant uses the existing
        Historical Replay worker — Strategy Lab does not run a separate engine.
      </p>
      {error && <p className="notice error">{error}</p>}
      <table className="data">
        <thead>
          <tr>
            <th>Name</th>
            <th>Status</th>
            <th>Dataset</th>
            <th>Fingerprint</th>
            <th>Created</th>
          </tr>
        </thead>
        <tbody>
          {rows.map((row) => (
            <tr key={row.id}>
              <td>
                <Link href={`/strategy-lab/${row.id}`}>{row.name}</Link>
              </td>
              <td>{row.status}</td>
              <td>{row.dataset_condition_id || "—"}</td>
              <td>
                <code className="small">{row.dataset_fingerprint ? row.dataset_fingerprint.slice(0, 12) : "—"}</code>
              </td>
              <td>{new Date(row.created_at).toLocaleString()}</td>
            </tr>
          ))}
          {rows.length === 0 && (
            <tr>
              <td colSpan={5} className="muted">
                No experiments yet.
              </td>
            </tr>
          )}
        </tbody>
      </table>
    </section>
  );
}