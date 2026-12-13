"use client";

import Link from "next/link";
import { Fragment, useCallback, useEffect, useMemo, useRef, useState } from "react";

import { errorText, formatCatalogLoadError } from "./catalog-load-error";
import { IntegrityPanel } from "./integrity-panel";
import { canStartRecording, recordingStateLabel, startRecordingLabel } from "./recording-controls";

import "./historical-data.css";
import { MarketThumb } from "./market-thumb";

export type HistoricalClient = {
  request<T>(path: string, init?: { method?: string; body?: string }): Promise<T>;
};

type AuditRow = {
  id: string;
  action: string;
  condition_id?: string | null;
  created_at: string;
  detail?: Record<string, unknown>;
};

type RecordingEventRow = {
  id: string;
  event_type: string;
  outcome: string;
  summary?: string | null;
  detail?: Record<string, unknown>;
  duration_ms?: number | null;
  created_at: string;
};

type Market = {
  kind?: string;
  id?: string | null;
  condition_id: string;
  question?: string | null;
  market_slug?: string | null;
  gamma_event_id?: string | null;
  gamma_event_title?: string | null;
  yes_token_id: string;
  no_token_id?: string | null;
  outcome_count?: number;
  outcomes?: { name: string; token_id: string }[];
  recording_status: string;
  connection_status: string;
  first_ms?: number | null;
  last_ms?: number | null;
  duration_ms?: number | null;
  events: number;
  bytes: number;
  segments: number;
  gaps: number;
  l2_ready: boolean;
  backtest_ready: boolean;
  backtest_blockers?: string[];
  data_quality: string;
  record_enabled: boolean;
  end_ts_sec?: number | null;
  sources?: string[];
  subscription_active?: boolean;
  historical_recording_requested?: boolean;
  flags?: Record<string, boolean>;
  icon_url?: string | null;
  max_storage_bytes?: number | null;
  retention_days?: number | null;
  retention_enabled?: boolean;
  storage_used_bytes?: number;
  storage_limit_pct?: number;
};

type EventGroup = {
  kind: "event_group";
  gamma_event_id: string;
  gamma_event_title?: string | null;
  event_slug?: string | null;
  market_count: number;
  outcome_count?: number;
  recording_markets?: number;
  actively_recording_markets?: number;
  subscribed_markets?: number;
  events: number;
  segments: number;
  gaps: number;
  icon_url?: string | null;
  markets: Market[];
};

type CatalogItem = Market | EventGroup;

type Status = {
  capture_enabled: boolean;
  capture_permission_enabled?: boolean;
  supervisor_desired?: string;
  supervisor_operation?: string;
  supervisor_last_error?: string | null;
  supervisor_last_error_stage?: string | null;
  supervisor_last_reconcile_at?: string | null;
  recording_phase?: string;
  recording_state?: string;
  recording_active?: boolean;
  target_token_count?: number;
  capture_process_running?: boolean;
  capture_process_status?: string;
  connection_status: string;
  websocket_status?: string;
  last_heartbeat_at?: string | null;
  last_event_at?: string | null;
  capture_service_warning?: boolean;
  capture_service_warning_note?: string;
  subscribed_tokens?: number;
  subscribed_markets?: number;
  active_subscriptions?: number;
  parquet_bytes?: number;
  gap_count?: number;
  open_gaps?: number;
  admin_recording_status?: string;
  data_quality?: {
    open_gaps?: number;
    closed_gaps?: number;
    total_gap_downtime_ms?: number;
    damaged_segments?: number;
    backfill_pending?: number;
  };
  degraded?: boolean;
  heartbeat_fresh?: boolean;
  catalog_markets?: number;
  recording_configured?: boolean;
  capture_workflow?: string[];
  supervisor_reachable?: boolean | null;
  supervisor_configured?: boolean;
  supervisor_setup_hint?: string;
  supervisor_hdd_ok?: boolean | null;
};

type Storage = {
  capture_dir?: string;
  archive_bytes?: number;
  segment_count?: number;
  mount?: { mounted?: boolean; hdd_marker_present?: boolean; available?: boolean };
  warn_bytes?: number;
  limit_bytes?: number;
};

function isGroup(item: CatalogItem): item is EventGroup {
  return item.kind === "event_group";
}

function marketTitle(row: Market) {
  return row.question || row.market_slug || row.condition_id || "Untitled";
}

function groupTitle(group: EventGroup) {
  return group.gamma_event_title || group.gamma_event_id;
}

function fmtTime(iso?: string | null) {
  if (!iso) return "—";
  try {
    return new Date(iso).toLocaleString();
  } catch {
    return iso;
  }
}

export function HistoricalDataApp({ mode, client }: { mode: "admin" | "user"; client: HistoricalClient }) {
  const isAdmin = mode === "admin";
  const [tab, setTab] = useState<"markets" | "storage" | "quality" | "integrity" | "audit">("markets");
  const [audit, setAudit] = useState<AuditRow[]>([]);
  const [recordingEvents, setRecordingEvents] = useState<RecordingEventRow[]>([]);
  const [status, setStatus] = useState<Status | null>(null);
  const [storage, setStorage] = useState<Storage | null>(null);
  const [catalog, setCatalog] = useState<CatalogItem[]>([]);
  const [totalRows, setTotalRows] = useState(0);
  const [totalMarkets, setTotalMarkets] = useState(0);
  const [expanded, setExpanded] = useState<Record<string, boolean>>({});
  const [q, setQ] = useState("");
  const [recordingFilter, setRecordingFilter] = useState("");
  const [catalogScope, setCatalogScope] = useState<"watchlist" | "archive" | "all">("watchlist");
  const [scopeCounts, setScopeCounts] = useState({ active: 0, archive: 0, all: 0 });
  const [backtestReady, setBacktestReady] = useState(false);
  const [offset, setOffset] = useState(0);
  const [message, setMessage] = useState("");
  const [importUrl, setImportUrl] = useState("");
  const [importPreview, setImportPreview] = useState<{
    reference_type: string;
    market_count: number;
    outcome_count: number;
    event_title?: string | null;
    markets: { question?: string | null; condition_id: string; outcomes: { name: string; token_id: string }[] }[];
  } | null>(null);
  const [importBusy, setImportBusy] = useState(false);
  const [importResult, setImportResult] = useState<string | null>(null);
  const [recordingBusy, setRecordingBusy] = useState<"start" | "stop" | null>(null);
  const [statusLoading, setStatusLoading] = useState(true);
  const [marketsLoading, setMarketsLoading] = useState(true);
  const [statusError, setStatusError] = useState("");
  const [marketsError, setMarketsError] = useState("");
  const statusReqId = useRef(0);
  const marketsReqId = useRef(0);
  const storageReqId = useRef(0);
  const auditReqId = useRef(0);

  const loadStatus = useCallback(async () => {
    const reqId = ++statusReqId.current;
    setStatusLoading(true);
    try {
      const st = await client.request<Status>("/api/v1/historical-data/status");
      if (reqId !== statusReqId.current) return;
      setStatus(st);
      setStatusError("");
    } catch (err) {
      if (reqId !== statusReqId.current) return;
      setStatusError(errorText(err) || "Recording status could not be loaded.");
    } finally {
      if (reqId === statusReqId.current) setStatusLoading(false);
    }
  }, [client]);

  const loadMarkets = useCallback(async () => {
    const reqId = ++marketsReqId.current;
    setMarketsLoading(true);
    try {
      const params = new URLSearchParams();
      if (q.trim()) params.set("q", q.trim());
      if (recordingFilter) params.set("recording", recordingFilter);
      if (backtestReady) params.set("backtest_ready", "true");
      params.set("scope", catalogScope);
      params.set("limit", "50");
      params.set("offset", String(offset));
      const list = await client.request<{
        items: CatalogItem[];
        total: number;
        total_markets?: number;
        total_active?: number;
        total_archive?: number;
        total_all?: number;
        scope?: string;
      }>(`/api/v1/historical-data/markets?${params}`);
      if (reqId !== marketsReqId.current) return;
      setCatalog(list.items || []);
      setTotalRows(list.total || 0);
      const scopeTotal =
        catalogScope === "archive"
          ? (list.total_archive ?? list.total_markets ?? list.total ?? 0)
          : catalogScope === "all"
            ? (list.total_all ?? list.total_markets ?? list.total ?? 0)
            : (list.total_active ?? list.total_markets ?? list.total ?? 0);
      setTotalMarkets(scopeTotal);
      setScopeCounts({
        active: list.total_active ?? 0,
        archive: list.total_archive ?? 0,
        all: list.total_all ?? 0,
      });
      setMarketsError("");
    } catch (err) {
      if (reqId !== marketsReqId.current) return;
      setCatalog([]);
      setTotalRows(0);
      setTotalMarkets(0);
      setMarketsError(formatCatalogLoadError(err));
    } finally {
      if (reqId === marketsReqId.current) setMarketsLoading(false);
    }
  }, [backtestReady, catalogScope, client, offset, q, recordingFilter]);

  const loadStorage = useCallback(async () => {
    if (!isAdmin) return;
    const reqId = ++storageReqId.current;
    try {
      const row = await client.request<Storage>("/api/v1/historical-data/storage");
      if (reqId !== storageReqId.current) return;
      setStorage(row);
    } catch (err) {
      if (reqId !== storageReqId.current) return;
      setMessage(errorText(err));
    }
  }, [client, isAdmin]);

  const loadQuality = useCallback(async () => {
    try {
      await client.request("/api/v1/historical-data/quality?refresh=true");
    } catch (err) {
      setMessage(errorText(err));
    }
  }, [client]);

  const loadAudit = useCallback(async () => {
    if (!isAdmin) return;
    const reqId = ++auditReqId.current;
    try {
      const [rows, events] = await Promise.all([
        client.request<{ items: AuditRow[] }>("/api/v1/historical-data/audit?limit=100"),
        client.request<{ items: RecordingEventRow[] }>("/api/v1/historical-data/recording/events?limit=100"),
      ]);
      if (reqId !== auditReqId.current) return;
      setAudit(rows.items || []);
      setRecordingEvents(events.items || []);
    } catch (err) {
      if (reqId !== auditReqId.current) return;
      setMessage(errorText(err));
    }
  }, [client, isAdmin]);

  const load = useCallback(async () => {
    setMessage("");
    const tasks: Promise<void>[] = [loadStatus(), loadMarkets()];
    if (isAdmin && tab === "storage") tasks.push(loadStorage());
    if (tab === "quality") tasks.push(loadQuality());
    if (isAdmin && tab === "audit") tasks.push(loadAudit());
    await Promise.all(tasks);
  }, [isAdmin, loadAudit, loadMarkets, loadQuality, loadStatus, loadStorage, tab]);

  useEffect(() => {
    void loadStatus();
    return () => {
      statusReqId.current += 1;
    };
  }, [loadStatus]);

  useEffect(() => {
    void loadMarkets();
    return () => {
      marketsReqId.current += 1;
    };
  }, [loadMarkets]);

  useEffect(() => {
    if (isAdmin && tab === "storage") void loadStorage();
    return () => {
      storageReqId.current += 1;
    };
  }, [isAdmin, loadStorage, tab]);

  useEffect(() => {
    if (tab === "quality") void loadQuality();
  }, [loadQuality, tab]);

  useEffect(() => {
    if (isAdmin && tab === "audit") void loadAudit();
    return () => {
      auditReqId.current += 1;
    };
  }, [isAdmin, loadAudit, tab]);

  async function startRecording() {
    setRecordingBusy("start");
    setMessage("");
    try {
      await client.request("/api/v1/historical-data/recording/start", { method: "POST", body: "{}" });
      await load();
    } catch (err) {
      setMessage(err instanceof Error ? err.message : String(err));
    } finally {
      setRecordingBusy(null);
    }
  }

  async function stopRecording() {
    setRecordingBusy("stop");
    setMessage("");
    try {
      await client.request("/api/v1/historical-data/recording/stop", { method: "POST", body: "{}" });
      await load();
    } catch (err) {
      setMessage(err instanceof Error ? err.message : String(err));
    } finally {
      setRecordingBusy(null);
    }
  }

  async function previewImport() {
    setImportBusy(true);
    setImportResult(null);
    setMessage("");
    try {
      const preview = await client.request<typeof importPreview>("/api/v1/historical-data/import/preview", {
        method: "POST",
        body: JSON.stringify({ reference: importUrl.trim() }),
      });
      setImportPreview(preview);
    } catch (err) {
      setImportPreview(null);
      setMessage(err instanceof Error ? err.message : String(err));
    } finally {
      setImportBusy(false);
    }
  }

  async function confirmImport() {
    if (!importUrl.trim()) return;
    setImportBusy(true);
    setImportResult(null);
    setMessage("");
    try {
      const result = await client.request<{
        imported: number;
        created: number;
        updated: number;
        outcomes: number;
      }>("/api/v1/historical-data/import", {
        method: "POST",
        body: JSON.stringify({ reference: importUrl.trim() }),
      });
      setImportUrl("");
      setImportPreview(null);
      setImportResult(
        `Imported: ${result.imported} markets. Created: ${result.created}. Updated: ${result.updated}. Outcomes: ${result.outcomes}.`,
      );
      await load();
    } catch (err) {
      setMessage(err instanceof Error ? err.message : String(err));
    } finally {
      setImportBusy(false);
    }
  }

  async function setMarketRecording(row: Market, enabled: boolean) {
    await client.request(`/api/v1/historical-data/markets/${encodeURIComponent(row.condition_id)}/recording`, {
      method: "POST",
      body: JSON.stringify({ id: row.id, record_enabled: enabled }),
    });
    await load();
  }

  async function setGroupRecording(group: EventGroup, enabled: boolean) {
    await client.request(`/api/v1/historical-data/events/${encodeURIComponent(group.gamma_event_id)}/recording`, {
      method: "POST",
      body: JSON.stringify({ record_enabled: enabled }),
    });
    await load();
  }

  async function removeMarket(row: Market) {
    if (!row.id) {
      setMessage("Only watchlist markets can be removed from the catalog. Strategy subscriptions stay active.");
      return;
    }
    await client.request(`/api/v1/historical-data/markets/${encodeURIComponent(row.condition_id)}`, {
      method: "DELETE",
      body: JSON.stringify({ id: row.id, condition_id: row.condition_id, yes_token_id: row.yes_token_id }),
    });
    await load();
  }

  const pageLabel = useMemo(() => {
    const end = Math.min(offset + 50, totalRows);
    const scopeLabel =
      catalogScope === "archive" ? "archive" : catalogScope === "all" ? "all markets" : "watchlist";
    return `${offset + 1}–${end} of ${totalRows} (${totalMarkets} ${scopeLabel})`;
  }, [catalogScope, offset, totalMarkets, totalRows]);

  function toggleGroup(id: string) {
    setExpanded((prev) => ({ ...prev, [id]: !prev[id] }));
  }

  type NestCtx = { parentTitle: string; index: number; total: number };

  function renderMarketRow(row: Market, nest?: NestCtx) {
    const title = marketTitle(row);
    const isLast = nest != null && nest.index === nest.total - 1;
    return (
      <tr
        key={row.condition_id}
        data-group-level={nest ? "child" : undefined}
        className={[nest ? "nested" : "", nest && isLast ? "hd-tree-last" : ""].filter(Boolean).join(" ") || undefined}
      >
        <td className="col-market">
          <div className={`hd-tree-node${nest ? " hd-tree-node--child" : ""}`}>
            {nest ? (
              <span className="hd-tree-gutter" aria-hidden="true">
                <span className="hd-tree-rail" />
                <span className="hd-tree-branch" />
              </span>
            ) : null}
            <div className="hd-market-label">
              <MarketThumb label={title} imageUrl={row.icon_url} />
              <div className="hd-market-title-wrap">
                <div className="hd-title-line">
                  {nest ? (
                    <span className="hd-row-badge hd-row-badge--child" title="Child market in event">
                      Market
                    </span>
                  ) : null}
              <Link
                className="hd-market-title"
                title={title}
                href={`/historical-data/market?condition=${encodeURIComponent(row.condition_id)}`}
              >
                {title}
              </Link>
              <Link className="hd-subtitle" href={`/historical-data/market?condition=${encodeURIComponent(row.condition_id)}`}>
                Details →
              </Link>
                </div>
                {nest ? (
                  <span className="hd-subtitle hd-child-of" title={nest.parentTitle}>
                    Child of: {nest.parentTitle}
                  </span>
                ) : null}
                {row.market_slug ? (
                  <span className="hd-subtitle" title={row.market_slug}>
                    {row.market_slug}
                  </span>
                ) : null}
              </div>
            </div>
          </div>
        </td>
        <td className="col-condition">
          <span className="hd-truncate" title={row.condition_id}>
            {row.condition_id.slice(0, 10)}…
          </span>
        </td>
        <td className="col-outcomes">{row.outcome_count ?? row.outcomes?.length ?? 2}</td>
        <td className="col-sources">
          <span className="hd-truncate" title={(row.sources || []).join(", ")}>
            {(row.sources || []).join(", ") || "—"}
          </span>
        </td>
        <td className="col-recording">
          {row.recording_status}
          {row.retention_enabled ? (
            <span className="hd-subtitle" title="Per-market retention policy">
              retention on
              {row.max_storage_bytes ? ` · cap ${Math.round(row.max_storage_bytes / 1_048_576)}MB` : ""}
              {row.retention_days ? ` · ${row.retention_days}d` : ""}
              {row.storage_limit_pct != null && row.storage_limit_pct >= 75 ? ` · ${row.storage_limit_pct.toFixed(0)}% full` : ""}
            </span>
          ) : null}
        </td>
        <td className="col-subscribed">{row.subscription_active ? "yes" : "no"}</td>
        <td className="col-span">
          {row.first_ms ? new Date(row.first_ms).toISOString().slice(0, 10) : "—"} –{" "}
          {row.last_ms ? new Date(row.last_ms).toISOString().slice(0, 10) : "—"}
        </td>
        <td className="col-events">{row.events}</td>
        <td className="col-segments">{row.segments}</td>
        <td className="col-gaps">{row.gaps}</td>
        <td className="col-l2">{row.l2_ready ? "ready" : "no"}</td>
        <td className="col-backtest" title={(row.backtest_blockers || []).join("; ")}>
          {row.backtest_ready ? "yes" : "no"}
        </td>
        {isAdmin ? (
          <td className="col-actions">
            <div className="hd-cell-actions">
              <button type="button" className="ghost" disabled={!row.id} onClick={() => void setMarketRecording(row, !row.record_enabled)}>
                {row.record_enabled ? "Pause" : "Enable"}
              </button>
              <button type="button" className="ghost" onClick={() => void removeMarket(row)}>
                Remove
              </button>
            </div>
          </td>
        ) : null}
      </tr>
    );
  }

  function renderGroupRow(group: EventGroup) {
    const open = expanded[group.gamma_event_id] ?? false;
    const title = groupTitle(group);
    const recordingOn = group.recording_markets ?? 0;
    return (
      <Fragment key={`group-${group.gamma_event_id}`}>
        <tr className={`group-row${open ? " group-row--open" : ""}`} data-group-level="parent">
          <td className="col-market">
            <div className="hd-tree-node hd-tree-node--parent">
              <button
                type="button"
                className="hd-group-toggle"
                onClick={() => toggleGroup(group.gamma_event_id)}
                aria-expanded={open}
                aria-label={`${open ? "Collapse" : "Expand"} event ${title}`}
              >
                <span className="hd-chevron" aria-hidden="true">
                  {open ? "▾" : "▸"}
                </span>
                <MarketThumb label={title} imageUrl={group.icon_url} />
                <span className="hd-market-title-wrap">
                  <div className="hd-title-line">
                    <span className="hd-row-badge hd-row-badge--parent" title="Parent event (gamma event)">
                      Event
                    </span>
                    <span className="hd-market-title" title={title}>
                      {title}
                    </span>
                  </div>
                  <span className="hd-subtitle">
                    Parent · {group.market_count} markets
                    {open ? " · expanded" : " · click to expand"}
                  </span>
                </span>
              </button>
            </div>
          </td>
          <td className="col-condition">
            <span className="hd-truncate" title={group.gamma_event_id}>
              {group.gamma_event_id.slice(0, 10)}…
            </span>
          </td>
          <td className="col-outcomes">{group.outcome_count ?? "—"}</td>
          <td className="col-sources">—</td>
          <td className="col-recording">
            {recordingOn}/{group.market_count} on
          </td>
          <td className="col-subscribed">{group.subscribed_markets ?? 0}</td>
          <td className="col-span">—</td>
          <td className="col-events">{group.events}</td>
          <td className="col-segments">{group.segments}</td>
          <td className="col-gaps">{group.gaps}</td>
          <td className="col-l2">—</td>
          <td className="col-backtest">—</td>
          {isAdmin ? (
            <td className="col-actions">
              <div className="hd-cell-actions">
                <button type="button" className="ghost" onClick={() => void setGroupRecording(group, true)}>
                  Enable event
                </button>
                <button type="button" className="ghost" onClick={() => void setGroupRecording(group, false)}>
                  Pause event
                </button>
              </div>
            </td>
          ) : null}
        </tr>
        {open
          ? group.markets.map((row, index) =>
              renderMarketRow(row, { parentTitle: title, index, total: group.markets.length }),
            )
          : null}
      </Fragment>
    );
  }

  return (
    <section className="historical-data">
      <h1>Historical Market Data</h1>
      <nav className="filters" aria-label="Historical data sections">
        <button type="button" className={tab === "markets" ? "active" : "ghost"} onClick={() => setTab("markets")}>
          Markets
        </button>
        <button type="button" className={tab === "storage" ? "active" : "ghost"} onClick={() => setTab("storage")}>
          Storage
        </button>
        <button type="button" className={tab === "quality" ? "active" : "ghost"} onClick={() => setTab("quality")}>
          Quality
        </button>
        <button type="button" className={tab === "integrity" ? "active" : "ghost"} onClick={() => setTab("integrity")}>
          Integrity
        </button>
        {isAdmin ? (
          <button type="button" className={tab === "audit" ? "active" : "ghost"} onClick={() => setTab("audit")}>
            Audit
          </button>
        ) : null}
      </nav>
      {status ? (
        <article className="panel">
          <h2>Recording status</h2>
          {statusLoading ? <p className="muted">Refreshing recording status…</p> : null}
          {statusError ? <p className="warn">{statusError}</p> : null}
          <ol>
            <li>
              <strong>Desired (supervisor):</strong> {status.supervisor_desired ?? "unknown"}
              {status.supervisor_operation && status.supervisor_operation !== "idle"
                ? ` (${status.supervisor_operation})`
                : ""}
            </li>
            <li>
              <strong>Recording state:</strong> {recordingStateLabel(status)}
            </li>
            <li>
              <strong>Admin status:</strong>{" "}
              {status.admin_recording_status ?? status.recording_phase ?? (status.recording_active ? "recording_active" : "stopped")}
            </li>
            <li>
              <strong>Phase (gate):</strong> {status.recording_phase ?? (status.recording_active ? "recording_active" : "stopped")}
            </li>
            <li>
              <strong>Global permission:</strong> {status.capture_permission_enabled ?? status.capture_enabled ? "allowed" : "off"}
            </li>
            <li>
              <strong>Capture process:</strong> {status.capture_process_running ? "running" : "stopped"}
              {status.capture_process_status ? ` (${status.capture_process_status})` : ""}
            </li>
            <li>
              <strong>WebSocket:</strong> {status.websocket_status ?? status.connection_status}
            </li>
            <li>
              <strong>Target tokens:</strong> {status.target_token_count ?? 0}
            </li>
            <li>
              <strong>Subscribed tokens:</strong>{" "}
              {Math.max(status.active_subscriptions ?? 0, status.subscribed_tokens ?? 0)}
              {status.active_subscriptions != null &&
              status.subscribed_tokens != null &&
              status.active_subscriptions !== status.subscribed_tokens
                ? ` (capture health row: ${status.subscribed_tokens})`
                : null}
            </li>
            <li>
              <strong>Parquet bytes:</strong> {status.parquet_bytes ?? 0}
            </li>
            <li>
              <strong>Last reconcile:</strong> {fmtTime(status.supervisor_last_reconcile_at)}
            </li>
            <li>
              <strong>Last event:</strong> {fmtTime(status.last_event_at)}
            </li>
            <li>
              <strong>Last heartbeat:</strong> {fmtTime(status.last_heartbeat_at)}
              {status.heartbeat_fresh === false ? " (stale)" : ""}
            </li>
            <li>
              <strong>Gap history (lifetime):</strong> {status.gap_count ?? 0}
              {typeof status.open_gaps === "number" ? ` · open gaps: ${status.open_gaps}` : null}
              {status.degraded ? " · degraded" : ""}
            </li>
            {status.data_quality ? (
              <li>
                <strong>Data quality:</strong> open {status.data_quality.open_gaps ?? 0} · recovered{" "}
                {status.data_quality.closed_gaps ?? 0} · downtime {status.data_quality.total_gap_downtime_ms ?? 0} ms · damaged segments{" "}
                {status.data_quality.damaged_segments ?? 0}
              </li>
            ) : null}
          </ol>
          {status.degraded ? (
            <p className="warn">
              Capture reports degraded (open WebSocket gap or parse errors). Lifetime gap count does not by itself block recording_active.
            </p>
          ) : null}
          {status.supervisor_configured === false ? (
            <p className="warn">
              Capture supervisor is not configured for this API ({status.supervisor_setup_hint ??
                "set CAPTURE_SUPERVISOR_URL and CAPTURE_SUPERVISOR_TOKEN, run ./scripts/run-capture-supervisor-dev.sh on the host, then recreate the api container."})
            </p>
          ) : null}
          {status.supervisor_reachable === false ? (
            <p className="warn">
              Capture supervisor is configured but not reachable from the API.
              {status.supervisor_setup_hint ? ` ${status.supervisor_setup_hint}` : " Start it with ./scripts/run-capture-supervisor-dev.sh."}
            </p>
          ) : null}
          {status.supervisor_last_error ? (
            <p className="warn">
              Supervisor error ({status.supervisor_last_error_stage ?? "unknown"}): {status.supervisor_last_error}
            </p>
          ) : null}
          {status.capture_service_warning_note ? <p className="warn">{status.capture_service_warning_note}</p> : null}
          {isAdmin ? (
            <div className="hd-section-actions">
              <button
                type="button"
                disabled={!canStartRecording(status, recordingBusy)}
                onClick={() => void startRecording()}
              >
                {startRecordingLabel(status, recordingBusy)}
              </button>
              <button
                type="button"
                className="ghost"
                disabled={
                  recordingBusy !== null ||
                  status.supervisor_desired === "stopped" ||
                  status.supervisor_operation === "stopping"
                }
                onClick={() => void stopRecording()}
              >
                {recordingBusy === "stop" ? "Stopping…" : "Stop recording"}
              </button>
            </div>
          ) : (
            <p className="muted">Start/stop recording is managed by administrators.</p>
          )}
          {status.capture_workflow ? (
            <details>
              <summary>Recording workflow</summary>
              <ol>
                {status.capture_workflow.map((step) => (
                  <li key={step}>{step}</li>
                ))}
              </ol>
            </details>
          ) : null}
        </article>
      ) : (
        <article className="panel">
          <h2>Recording status</h2>
          {statusLoading ? <p className="muted">Loading recording status…</p> : null}
          {statusError ? (
            <>
              <p className="warn">{statusError}</p>
              <div className="hd-section-actions">
                <button type="button" className="ghost" disabled={statusLoading} onClick={() => void loadStatus()}>
                  {statusLoading ? "Retrying…" : "Retry status"}
                </button>
              </div>
            </>
          ) : null}
        </article>
      )}
      {tab === "quality" ? (
        <p>
          Open the full <Link href="/historical-data/quality">Data Quality</Link> table.
        </p>
      ) : null}
      {tab === "integrity" ? <IntegrityPanel client={client} /> : null}
      {tab === "storage" && storage ? (
        <article className="panel">
          <p>Path {storage.capture_dir}. Archive {storage.archive_bytes ?? 0} bytes across {storage.segment_count ?? 0} indexed segments.</p>
          <p>
            HDD mounted {storage.mount?.mounted ? "yes" : "no"}. Marker {storage.mount?.hdd_marker_present ? "present" : "missing"}. Limits warn{" "}
            {storage.warn_bytes} / stop {storage.limit_bytes}.
          </p>
        </article>
      ) : null}
      {tab === "markets" ? (
        <>
          {isAdmin ? (
            <article className="panel">
              <h2>Import from Polymarket</h2>
              <p className="muted">Preview first. Nothing is written until you confirm Import.</p>
              <div className="hd-import-row">
                <input
                  placeholder="Polymarket URL"
                  value={importUrl}
                  onChange={(e) => {
                    setImportUrl(e.target.value);
                    setImportPreview(null);
                    setImportResult(null);
                  }}
                />
                <div className="hd-import-actions">
                  <button type="button" disabled={importBusy || !importUrl.trim()} onClick={() => void previewImport()}>
                    Preview import
                  </button>
                  <button type="button" disabled={importBusy || !importPreview} onClick={() => void confirmImport()}>
                    Import market{importPreview && importPreview.market_count > 1 ? "s" : ""}
                  </button>
                </div>
              </div>
              {importPreview ? (
                <div className="panel">
                  <p>
                    <strong>{importPreview.event_title || "Import preview"}</strong>
                  </p>
                  <p>
                    Type <strong>{importPreview.reference_type}</strong>. Markets <strong>{importPreview.market_count}</strong>, total outcomes{" "}
                    <strong>{importPreview.outcome_count}</strong>.
                  </p>
                  <ul>
                    {importPreview.markets.map((m) => (
                      <li key={m.condition_id}>
                        {m.question || m.condition_id.slice(0, 12)} — {m.outcomes.length} outcomes ({m.outcomes.map((o) => o.name).join(", ")})
                      </li>
                    ))}
                  </ul>
                </div>
              ) : null}
              {importResult ? <p className="panel">{importResult}</p> : null}
            </article>
          ) : null}
          <div className="filter-toolbar">
            <select
              value={catalogScope}
              aria-label="Catalog scope"
              onChange={(e) => {
                setCatalogScope(e.target.value as "watchlist" | "archive" | "all");
                setOffset(0);
              }}
            >
              <option value="watchlist">Watchlist ({scopeCounts.active})</option>
              <option value="archive">Archive ({scopeCounts.archive})</option>
              <option value="all">All ({scopeCounts.all})</option>
            </select>
            <input placeholder="Search name, slug, condition, event" value={q} onChange={(e) => { setQ(e.target.value); setOffset(0); }} />
            <select value={recordingFilter} onChange={(e) => { setRecordingFilter(e.target.value); setOffset(0); }}>
              <option value="">Any recording</option>
              <option value="recording">Recording</option>
              <option value="enabled">Enabled</option>
              <option value="disabled">Disabled</option>
            </select>
            <label>
              <input type="checkbox" checked={backtestReady} onChange={(e) => { setBacktestReady(e.target.checked); setOffset(0); }} /> Ready for backtest
            </label>
            <button type="button" className="ghost" onClick={() => void load()}>
              Refresh
            </button>
          </div>
          {message ? <p className="warn">{message}</p> : null}
          {catalogScope === "archive" ? (
            <p className="muted">
              Archive markets have historical Parquet data but are not in the current capture watchlist. They are not active recording targets.
            </p>
          ) : null}
          {marketsLoading && !marketsError && catalog.length === 0 ? <p className="muted">Loading markets…</p> : null}
          {marketsError ? (
            <div className="hd-markets-error">
              <p className="warn">{marketsError}</p>
              <button type="button" className="ghost" disabled={marketsLoading} onClick={() => void loadMarkets()}>
                {marketsLoading ? "Retrying…" : "Retry markets"}
              </button>
            </div>
          ) : null}
          <table className="data-table">
            <thead>
              <tr>
                <th className="col-market">Market / Event</th>
                <th className="col-condition">Condition</th>
                <th className="col-outcomes">Outcomes</th>
                <th className="col-sources">Sources</th>
                <th className="col-recording">Recording</th>
                <th className="col-subscribed">Subscribed</th>
                <th className="col-span">Span</th>
                <th className="col-events">Events</th>
                <th className="col-segments">Segments</th>
                <th className="col-gaps">Gaps</th>
                <th className="col-l2">L2</th>
                <th className="col-backtest">Backtest</th>
                {isAdmin ? <th className="col-actions">Actions</th> : null}
              </tr>
            </thead>
            <tbody>
              {catalog.map((item) => (isGroup(item) ? renderGroupRow(item) : renderMarketRow(item)))}
            </tbody>
          </table>
          <div className="hd-pager">
            <div className="filters">
              <button type="button" className="ghost" disabled={offset === 0} onClick={() => setOffset(Math.max(0, offset - 50))}>
                Previous
              </button>
              <button type="button" className="ghost" disabled={offset + 50 >= totalRows} onClick={() => setOffset(offset + 50)}>
                Next
              </button>
            </div>
            <span className="muted">{pageLabel}</span>
          </div>
        </>
      ) : null}
      {tab === "audit" && isAdmin ? (
        <>
        <h3>Recording events</h3>
        <table>
          <thead>
            <tr>
              <th>When</th>
              <th>Event</th>
              <th>Outcome</th>
              <th>Summary</th>
            </tr>
          </thead>
          <tbody>
            {recordingEvents.map((row) => (
              <tr key={row.id}>
                <td>{fmtTime(row.created_at)}</td>
                <td>{row.event_type}</td>
                <td>{row.outcome}</td>
                <td>{row.summary || "—"}</td>
              </tr>
            ))}
          </tbody>
        </table>
        <h3>Catalog audit</h3>
        <table>
          <thead>
            <tr>
              <th>When</th>
              <th>Action</th>
              <th>Condition</th>
              <th>Detail</th>
            </tr>
          </thead>
          <tbody>
            {audit.map((row) => (
              <tr key={row.id}>
                <td>{row.created_at}</td>
                <td>{row.action}</td>
                <td>{row.condition_id || "—"}</td>
                <td><code>{JSON.stringify(row.detail || {})}</code></td>
              </tr>
            ))}
          </tbody>
        </table>
        </>
      ) : null}
    </section>
  );
}