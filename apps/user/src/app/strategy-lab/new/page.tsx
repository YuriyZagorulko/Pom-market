"use client";

import Link from "next/link";
import { FormEvent, useCallback, useEffect, useState } from "react";
import { useRouter } from "next/navigation";
import { SimpleFieldLabel } from "@/components/simple-field-label";
import { useSession } from "@/lib/session";

type Dataset = {
  condition_id: string;
  min_ts_ms?: number | null;
  max_ts_ms?: number | null;
  tokens?: Record<string, string>;
};

export default function NewStrategyLabExperimentPage() {
  const router = useRouter();
  const { client } = useSession();
  const [datasets, setDatasets] = useState<Dataset[]>([]);
  const [name, setName] = useState("");
  const [description, setDescription] = useState("");
  const [conditionId, setConditionId] = useState("");
  const [capital, setCapital] = useState("10000");
  const [fromMs, setFromMs] = useState("");
  const [toMs, setToMs] = useState("");
  const [pairA, setPairA] = useState("0.98");
  const [pairB, setPairB] = useState("0.97");
  const [error, setError] = useState("");

  const loadDatasets = useCallback(async () => {
    const catalog = await client.request<{ markets: Dataset[] }>("/api/v1/historical-replay/datasets?limit=200");
    setDatasets(catalog.markets ?? []);
  }, [client]);

  useEffect(() => {
    void loadDatasets();
  }, [loadDatasets]);

  function pickDataset(id: string) {
    const row = datasets.find((d) => d.condition_id === id);
    if (!row) return;
    setConditionId(row.condition_id);
    if (row.min_ts_ms) setFromMs(String(row.min_ts_ms));
    if (row.max_ts_ms) setToMs(String(row.max_ts_ms));
  }

  async function onSubmit(event: FormEvent) {
    event.preventDefault();
    setError("");
    const row = datasets.find((d) => d.condition_id === conditionId);
    if (!row?.tokens?.yes || !row.tokens?.no) {
      setError("Select a dataset with YES/NO tokens in catalog.");
      return;
    }
    try {
      const created = await client.request<{ id: string }>("/api/v1/strategy-lab/experiments", {
        method: "POST",
        body: JSON.stringify({
          name: name.trim(),
          description: description.trim(),
          dataset_condition_id: conditionId,
          capital,
          markets: [
            {
              condition_id: conditionId,
              yes_token: row.tokens.yes,
              no_token: row.tokens.no,
              title: conditionId,
              end_ts: Math.floor(Date.now() / 1000) + 86400 * 30,
            },
          ],
          from_ms: fromMs ? Number(fromMs) : undefined,
          to_ms: toMs ? Number(toMs) : undefined,
          variants: [
            { label: "A", display_name: "Baseline pair limit", gdsm_overrides: { max_pair_cost: pairA } },
            { label: "B", display_name: "Tighter pair limit", gdsm_overrides: { max_pair_cost: pairB } },
          ],
        }),
      });
      router.push(`/strategy-lab/${created.id}`);
    } catch (err) {
      setError(err instanceof Error ? err.message : "Create failed");
    }
  }

  return (
    <section className="panel">
      <p>
        <Link href="/strategy-lab">← Strategy Lab</Link>
      </p>
      <h1>New experiment</h1>
      <p className="subtitle">Shared dataset window and capital; variants differ only in allowlisted GDSM fields.</p>
      {error && <p className="notice error">{error}</p>}
      <form onSubmit={onSubmit} className="stack">
        <SimpleFieldLabel htmlFor="exp-name">Name</SimpleFieldLabel>
        <input id="exp-name" required value={name} onChange={(e) => setName(e.target.value)} />
        <SimpleFieldLabel htmlFor="exp-desc">Description</SimpleFieldLabel>
        <textarea id="exp-desc" value={description} onChange={(e) => setDescription(e.target.value)} rows={2} />
        <h2>Dataset</h2>
        <ul className="list compact">
          {datasets.slice(0, 30).map((d) => (
            <li key={d.condition_id}>
              <button type="button" className="linkish" onClick={() => pickDataset(d.condition_id)}>
                {d.condition_id}
              </button>
            </li>
          ))}
        </ul>
        <SimpleFieldLabel htmlFor="cond">Condition</SimpleFieldLabel>
        <input id="cond" required value={conditionId} onChange={(e) => setConditionId(e.target.value)} />
        <div className="row-2">
          <div>
            <SimpleFieldLabel htmlFor="from">From (ms)</SimpleFieldLabel>
            <input id="from" value={fromMs} onChange={(e) => setFromMs(e.target.value)} />
          </div>
          <div>
            <SimpleFieldLabel htmlFor="to">To (ms)</SimpleFieldLabel>
            <input id="to" value={toMs} onChange={(e) => setToMs(e.target.value)} />
          </div>
        </div>
        <SimpleFieldLabel htmlFor="cap">Capital (USD)</SimpleFieldLabel>
        <input id="cap" required value={capital} onChange={(e) => setCapital(e.target.value)} />
        <h2>Example variants (max_pair_cost)</h2>
        <div className="row-2">
          <div>
            <SimpleFieldLabel htmlFor="pair-a">Variant A</SimpleFieldLabel>
            <input id="pair-a" value={pairA} onChange={(e) => setPairA(e.target.value)} />
          </div>
          <div>
            <SimpleFieldLabel htmlFor="pair-b">Variant B</SimpleFieldLabel>
            <input id="pair-b" value={pairB} onChange={(e) => setPairB(e.target.value)} />
          </div>
        </div>
        <button type="submit">Create draft</button>
      </form>
    </section>
  );
}