"use client";

import { useMemo } from "react";
import {
  canReplayMarket,
  conditionIdPreview,
  marketLabel,
  marketSearchHaystack,
  metadataBlockers,
  type ReplayCatalogMarket,
} from "@/lib/historical-replay-catalog";

function fmtMs(ms?: number | null) {
  if (!ms) return "—";
  return new Date(ms).toLocaleString();
}

export function HistoricalReplayMarketPicker({
  catalog,
  loading,
  error,
  query,
  onQuery,
  selected,
  onSelected,
  selectionMode,
  onSelectionMode,
  onRefresh,
}: {
  catalog: ReplayCatalogMarket[];
  loading: boolean;
  error: string;
  query: string;
  onQuery: (value: string) => void;
  selected: Record<string, boolean>;
  onSelected: (next: Record<string, boolean>) => void;
  selectionMode: "all" | "pick";
  onSelectionMode: (mode: "all" | "pick") => void;
  onRefresh: () => void;
}) {
  const needle = query.trim().toLowerCase();
  const visible = useMemo(
    () => catalog.filter((row) => !needle || marketSearchHaystack(row).includes(needle)),
    [catalog, needle],
  );
  const readyCount = useMemo(() => catalog.filter(canReplayMarket).length, [catalog]);
  const selectedIds = useMemo(() => Object.keys(selected).filter((id) => selected[id]), [selected]);
  const selectedReady = useMemo(
    () => selectedIds.filter((id) => catalog.some((row) => row.condition_id === id && canReplayMarket(row))).length,
    [catalog, selectedIds],
  );

  function toggle(id: string, on: boolean) {
    onSelected({ ...selected, [id]: on });
    if (on) onSelectionMode("pick");
  }

  function selectAllReady() {
    const next: Record<string, boolean> = {};
    for (const row of visible.filter(canReplayMarket)) {
      if (row.condition_id?.trim()) next[row.condition_id] = true;
    }
    onSelected(next);
    onSelectionMode("pick");
  }

  function clearAll() {
    onSelected({});
    onSelectionMode("pick");
  }

  function useAllMarkets() {
    onSelectionMode("all");
    onSelected({});
  }

  const effectiveCount = selectionMode === "all" ? readyCount : selectedReady;

  return (
    <div className="panel inset" style={{ display: "grid", gap: 12 }}>
      <div className="row-actions" style={{ flexWrap: "wrap", alignItems: "center", gap: 8 }}>
        <h2 style={{ margin: 0, flex: "1 1 auto" }}>Recorded markets</h2>
        <button type="button" className="ghost" onClick={onRefresh} disabled={loading}>
          {loading ? "Loading…" : "Refresh catalog"}
        </button>
      </div>
      <p className="muted" style={{ margin: 0 }}>
        {catalog.length} in catalog · {readyCount} replay-ready · {effectiveCount} selected for run
      </p>
      {error ? <p className="warn">{error}</p> : null}
      {!loading && catalog.length === 0 ? (
        <p className="muted">No recorded datasets yet. Start capture on Historical Data, then refresh.</p>
      ) : null}
      <input
        placeholder="Search by title or condition id…"
        value={query}
        onChange={(event) => onQuery(event.target.value)}
        aria-label="Search markets"
      />
      <div className="row-actions" style={{ flexWrap: "wrap", gap: 8 }}>
        <button type="button" className={selectionMode === "all" ? "" : "ghost"} onClick={useAllMarkets}>
          All replay-ready ({readyCount})
        </button>
        <button type="button" className="ghost" onClick={selectAllReady}>
          Select all in view
        </button>
        <button type="button" className="ghost" onClick={clearAll}>
          Deselect all
        </button>
      </div>
      <div style={{ maxHeight: 420, overflow: "auto", border: "1px solid var(--line)", borderRadius: 10 }}>
        <table className="data" style={{ margin: 0 }}>
          <thead>
            <tr>
              <th aria-label="Select" />
              <th>Market</th>
              <th>Recorded period</th>
              <th>Quality</th>
            </tr>
          </thead>
          <tbody>
            {visible.map((row, index) => {
              const blockers = metadataBlockers(row);
              const ok = canReplayMarket(row);
              const id = row.condition_id?.trim() ?? "";
              const rowKey = id || row.yes_token_id || `row-${index}`;
              const checked = selectionMode === "all" ? ok : Boolean(id && selected[id]);
              return (
                <tr key={rowKey} style={{ opacity: ok ? 1 : 0.72 }}>
                  <td>
                    <input
                      type="checkbox"
                      checked={checked}
                      disabled={!ok || !id || selectionMode === "all"}
                      aria-label={`Select ${marketLabel(row)}`}
                      onChange={(event) => {
                        if (id) toggle(id, event.target.checked);
                      }}
                    />
                  </td>
                  <td>
                    <strong style={{ display: "block", fontWeight: 600 }}>{marketLabel(row)}</strong>
                    <span className="muted small">{conditionIdPreview(row)}</span>
                  </td>
                  <td className="small">
                    {fmtMs(row.first_ms)}
                    <br />
                    {fmtMs(row.last_ms)}
                  </td>
                  <td className="small">
                    {ok ? (
                      <span>Ready · {row.events} events</span>
                    ) : (
                      <span className="warn" title={blockers.join("; ")}>
                        Incomplete
                        {blockers.length ? ` — ${blockers[0]}` : ""}
                      </span>
                    )}
                    {row.gaps > 0 ? <span className="muted"> · {row.gaps} gaps</span> : null}
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>
    </div>
  );
}