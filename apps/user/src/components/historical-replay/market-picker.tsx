"use client";

import { useMemo } from "react";
import {
  canReplayMarket,
  isActiveCaptureMarket,
  marketDisplayTitle,
  marketSearchHaystack,
  metadataBlockers,
  type CatalogSourceFilter,
  type ReplayCatalogMarket,
} from "@/lib/historical-replay-catalog";

function fmtMs(ms?: number | null) {
  if (!ms) return "—";
  return new Date(ms).toLocaleString();
}

function scopeBadge(row: ReplayCatalogMarket) {
  if (isActiveCaptureMarket(row)) return "Active capture";
  if (row.catalog_scope === "archive" || (!row.on_active_watchlist && row.has_capture_dataset)) {
    return "Archive · Not in current capture scope";
  }
  if (row.catalog_scope === "watchlist") return "Watchlist";
  return "Catalog only";
}

export function HistoricalReplayMarketPicker({
  catalog,
  totalCatalogCount,
  catalogSource,
  onCatalogSource,
  loading,
  error,
  query,
  onQuery,
  selected,
  onSelected,
  selectionMode,
  onSelectionMode,
  onRefresh,
  watchlistReplayReadyCount,
}: {
  catalog: ReplayCatalogMarket[];
  totalCatalogCount: number;
  watchlistReplayReadyCount: number;
  catalogSource: CatalogSourceFilter;
  onCatalogSource: (source: CatalogSourceFilter) => void;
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
  const activeReady = useMemo(
    () => catalog.filter((row) => canReplayMarket(row) && isActiveCaptureMarket(row)).length,
    [catalog],
  );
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

  function useAllInView() {
    onSelectionMode("all");
    onSelected({});
  }

  const effectiveCount = selectionMode === "all" ? watchlistReplayReadyCount : selectedReady;

  return (
    <div className="panel inset historical-replay-markets">
      <div className="historical-replay-markets-head">
        <h2>Recorded markets</h2>
        <button type="button" className="ghost" onClick={onRefresh} disabled={loading}>
          {loading ? "Loading…" : "Refresh catalog"}
        </button>
      </div>
      <p className="muted historical-replay-markets-stats">
        {totalCatalogCount} with capture data · {readyCount} replay-ready in view · {effectiveCount} selected
        {catalogSource === "active" ? ` · ${activeReady} active capture` : ""}
      </p>
      <div className="historical-replay-source-tabs" role="tablist" aria-label="Market catalog source">
        <button
          type="button"
          role="tab"
          className={catalogSource === "active" ? "" : "ghost"}
          aria-selected={catalogSource === "active"}
          onClick={() => onCatalogSource("active")}
        >
          Active capture
        </button>
        <button
          type="button"
          role="tab"
          className={catalogSource === "archive" ? "" : "ghost"}
          aria-selected={catalogSource === "archive"}
          onClick={() => onCatalogSource("archive")}
        >
          Archive only
        </button>
        <button
          type="button"
          role="tab"
          className={catalogSource === "all" ? "" : "ghost"}
          aria-selected={catalogSource === "all"}
          onClick={() => onCatalogSource("all")}
        >
          All capture data
        </button>
      </div>
      {error ? <p className="warn">{error}</p> : null}
      {!loading && catalog.length === 0 ? (
        <p className="muted">No markets in this view. Try another tab or refresh after capture indexes the catalog.</p>
      ) : null}
      <input
        className="historical-replay-input"
        placeholder="Search by title or condition id…"
        value={query}
        onChange={(event) => onQuery(event.target.value)}
        aria-label="Search markets"
      />
      <div className="historical-replay-market-actions">
        <button type="button" className={selectionMode === "all" ? "" : "ghost"} onClick={useAllInView}>
          All watchlist replay-ready ({watchlistReplayReadyCount})
        </button>
        <button type="button" className="ghost" onClick={() => onSelectionMode("pick")}>
          Customize selection
        </button>
        <button type="button" className="ghost" onClick={selectAllReady}>
          Select all in view
        </button>
        <button type="button" className="ghost" onClick={clearAll}>
          Deselect all
        </button>
      </div>
      <div className="historical-replay-market-scroll">
        <table className="data historical-replay-market-table">
          <thead>
            <tr>
              <th className="historical-replay-col-check" aria-label="Select" />
              <th>Market</th>
              <th className="historical-replay-col-period">Recorded period</th>
              <th className="historical-replay-col-quality">Quality</th>
            </tr>
          </thead>
          <tbody>
            {visible.map((row, index) => {
              const blockers = metadataBlockers(row);
              const ok = canReplayMarket(row);
              const id = row.condition_id?.trim() ?? "";
              const rowKey = id || row.yes_token_id || `row-${index}`;
              const inDefaultBatch = ok && isActiveCaptureMarket(row);
              const checked = selectionMode === "all" ? inDefaultBatch : Boolean(id && selected[id]);
              const display = marketDisplayTitle(row);
              return (
                <tr key={rowKey} className={ok ? "" : "historical-replay-row-muted"}>
                  <td>
                    <input
                      type="checkbox"
                      checked={checked}
                      disabled={!ok || !id || selectionMode === "all"}
                      aria-label={`Select ${display.title}`}
                      onChange={(event) => {
                        if (id) toggle(id, event.target.checked);
                      }}
                    />
                  </td>
                  <td>
                    <strong className="historical-replay-market-title">{display.title}</strong>
                    <span className="muted small historical-replay-market-id">{display.subtitle}</span>
                    <span className="pill historical-replay-scope-pill">{scopeBadge(row)}</span>
                  </td>
                  <td className="small historical-replay-period-cell">
                    <div>{fmtMs(row.catalog_min_ms ?? row.first_ms)}</div>
                    <div>{fmtMs(row.catalog_max_ms ?? row.last_ms)}</div>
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