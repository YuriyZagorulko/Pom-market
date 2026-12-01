"use client";

import Link from "next/link";
import { useCallback, useEffect, useState } from "react";
import { useParams } from "next/navigation";
import { useSession } from "@/lib/session";

type Variant = {
  id: string;
  label: string;
  display_name: string;
  status: string;
  config_hash?: string | null;
  replay_run_id?: string | null;
  error?: string | null;
  gdsm_diff: Record<string, unknown>;
};

type Experiment = {
  id: string;
  name: string;
  description: string;
  status: string;
  dataset_fingerprint?: string | null;
  locked_at?: string | null;
  started_at?: string | null;
  finished_at?: string | null;
  fairness_bundle: Record<string, unknown>;
};

type Progress = {
  status: string;
  counters: {
    total_variants: number;
    completed_variants: number;
    failed_variants: number;
    pending_variants: number;
    running_variants: number;
    current_variant_label?: string;
    current_replay_run_id?: string;
  };
  variants: {
    id: string;
    label: string;
    status: string;
    replay_run_id?: string;
    replay_status?: string;
    replay_progress?: Record<string, unknown>;
    error?: string;
  }[];
};

export default function StrategyLabExperimentPage() {
  const params = useParams();
  const id = String(params.id ?? "");
  const { client } = useSession();
  const [experiment, setExperiment] = useState<Experiment | null>(null);
  const [variants, setVariants] = useState<Variant[]>([]);
  const [progress, setProgress] = useState<Progress | null>(null);
  const [error, setError] = useState("");
  const [message, setMessage] = useState("");

  const load = useCallback(async () => {
    setError("");
    try {
      const page = await client.request<{ experiment: Experiment; variants: Variant[] }>(
        `/api/v1/strategy-lab/experiments/${id}`,
      );
      setExperiment(page.experiment);
      setVariants(page.variants ?? []);
      if (page.experiment.status !== "draft") {
        const prog = await client.request<Progress>(`/api/v1/strategy-lab/experiments/${id}/progress`);
        setProgress(prog);
      }
    } catch (err) {
      setError(err instanceof Error ? err.message : "Failed to load");
    }
  }, [client, id]);

  useEffect(() => {
    void load();
    const timer = setInterval(() => {
      if (experiment?.status && ["queued", "running", "cancel_requested"].includes(experiment.status)) {
        void load();
      }
    }, 4000);
    return () => clearInterval(timer);
  }, [load, experiment?.status]);

  async function lockExperiment() {
    setMessage("");
    try {
      const res = await client.request<{ dataset_fingerprint: string }>(`/api/v1/strategy-lab/experiments/${id}/lock`, {
        method: "POST",
        body: "{}",
      });
      setMessage(`Locked. Dataset fingerprint ${res.dataset_fingerprint.slice(0, 16)}…`);
      void load();
    } catch (err) {
      setError(err instanceof Error ? err.message : "Lock failed");
    }
  }

  async function startBatch() {
    setMessage("");
    try {
      const res = await client.request<{ status: string }>(`/api/v1/strategy-lab/experiments/${id}/start`, {
        method: "POST",
        body: "{}",
      });
      setMessage(`Batch queued (status ${res.status}).`);
      void load();
    } catch (err) {
      setError(err instanceof Error ? err.message : "Start failed");
    }
  }

  async function cancelBatch() {
    setMessage("");
    try {
      const res = await client.request<{ status: string }>(`/api/v1/strategy-lab/experiments/${id}/cancel`, {
        method: "POST",
        body: "{}",
      });
      setMessage(`Cancel acknowledged (status ${res.status}).`);
      void load();
    } catch (err) {
      setError(err instanceof Error ? err.message : "Cancel failed");
    }
  }

  const active = experiment && ["queued", "running", "cancel_requested"].includes(experiment.status);

  return (
    <section className="panel">
      <p>
        <Link href="/strategy-lab">← Strategy Lab</Link>
      </p>
      {experiment && (
        <>
          <h1>{experiment.name}</h1>
          <p className="subtitle">
            Status <strong>{experiment.status}</strong>
            {experiment.dataset_fingerprint && (
              <>
                {" "}
                · dataset <code>{experiment.dataset_fingerprint.slice(0, 16)}…</code>
              </>
            )}
          </p>
          {experiment.description && <p>{experiment.description}</p>}
        </>
      )}
      {error && <p className="notice error">{error}</p>}
      {message && <p className="notice">{message}</p>}
      <div className="row-actions">
        {experiment && !experiment.locked_at && (
          <button type="button" onClick={() => void lockExperiment()}>
            Lock experiment
          </button>
        )}
        {experiment?.locked_at && experiment.status === "draft" && (
          <button type="button" onClick={() => void startBatch()}>
            Start batch
          </button>
        )}
        {active && (
          <button type="button" onClick={() => void cancelBatch()}>
            Cancel
          </button>
        )}
      </div>
      {progress && (
        <div className="panel inset">
          <h2>Batch progress</h2>
          <p>
            Completed {progress.counters.completed_variants} / {progress.counters.total_variants}
            {progress.counters.failed_variants > 0 && (
              <> · failed {progress.counters.failed_variants}</>
            )}
            {progress.counters.current_variant_label && (
              <> · current variant {progress.counters.current_variant_label}</>
            )}
          </p>
        </div>
      )}
      <h2>Variants</h2>
      <table className="data">
        <thead>
          <tr>
            <th>Label</th>
            <th>Name</th>
            <th>Status</th>
            <th>Replay</th>
            <th>Error</th>
          </tr>
        </thead>
        <tbody>
          {(progress?.variants ?? variants).map((v) => (
            <tr key={v.id}>
              <td>{v.label}</td>
              <td>{"display_name" in v ? (v as Variant).display_name : ""}</td>
              <td>
                {v.status}
                {"replay_status" in v && v.replay_status ? ` (${String(v.replay_status)})` : ""}
              </td>
              <td>
                {v.replay_run_id ? (
                  <Link href={`/historical-replay/${v.replay_run_id}`}>Analytics report</Link>
                ) : (
                  "—"
                )}
              </td>
              <td className="muted small">{v.error ?? ""}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </section>
  );
}