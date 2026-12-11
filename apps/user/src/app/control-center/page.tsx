"use client";

import Link from "next/link";
import { useState } from "react";
import { Desk, useResource } from "@/components/desk";
import { ConfirmationModal } from "@/components/confirmation-modal";
import { LiquidationPanel } from "@/components/trading-lifecycle/liquidation-panel";
import { useSession } from "@/lib/session";
import {
  type ControlAccount,
  type ControlCenter,
  MODE_LABEL,
  ageLabel,
  modeTone,
  num,
  signClass,
  usd,
} from "@/lib/trading-lifecycle";

export default function ControlCenterPage() {
  return (
    <Desk>
      <ControlCenterView />
    </Desk>
  );
}

type Pending =
  | { kind: "soft_close"; account: ControlAccount }
  | { kind: "emergency"; account: ControlAccount }
  | { kind: "resume"; account: ControlAccount }
  | { kind: "deploy_prepare" };

type Readiness = {
  ready: boolean;
  checked_at: string;
  worker_alive: boolean;
  accounts: Array<{
    account_id: string;
    name: string;
    trading_control_state: string;
    ready: boolean;
    checks: Array<{ name: string; passed: boolean; detail: string }>;
    note: string | null;
  }>;
  procedure: string[];
};

type RiskView = {
  counts: { positions: number; critical: number; warning: number };
  alert_policy_note: string;
  positions: Array<{
    strategy_name: string;
    account_name: string;
    condition_id: string;
    market_title: string;
    phase: string;
    yes_shares: string;
    no_shares: string;
    cost_usd: string;
    mark_mid_usd: string | null;
    unrealized_pnl_usd: string | null;
    live_buy_orders: number;
    alerts: Array<{ code: string; severity: string; message: string }>;
  }>;
};

function ControlCenterView() {
  const { client } = useSession();
  const center = useResource<ControlCenter>("/api/v1/trading-control-center", { refreshMs: 5000 });
  const risk = useResource<RiskView>("/api/v1/positions-risk", { refreshMs: 15000 });
  const [pending, setPending] = useState<Pending | null>(null);
  const [reason, setReason] = useState("");
  const [busy, setBusy] = useState(false);
  const [modalError, setModalError] = useState("");
  const [message, setMessage] = useState("");
  const [readiness, setReadiness] = useState<Readiness | null>(null);
  const [selected, setSelected] = useState<string | null>(null);

  const accounts = center.data?.accounts ?? [];
  const current = accounts.find((a) => a.id === selected) ?? accounts[0];

  function open(p: Pending) {
    setPending(p);
    setReason("");
    setModalError("");
  }

  async function run() {
    if (!pending) return;
    setBusy(true);
    setModalError("");
    try {
      if (pending.kind === "deploy_prepare") {
        const res = await client.request<{ readiness: Readiness; soft_closed_accounts: string[] }>(
          "/api/v1/deployment/prepare",
          { method: "POST", body: JSON.stringify({ confirm: true }) },
        );
        setReadiness(res.readiness);
        setMessage(`SOFT CLOSE applied to ${res.soft_closed_accounts.length} account(s) for deployment.`);
      } else {
        const id = pending.account.id;
        const path =
          pending.kind === "soft_close"
            ? `/api/v1/accounts/${id}/trading-control/soft-close/activate`
            : pending.kind === "emergency"
              ? `/api/v1/accounts/${id}/trading-control/kill-switch/activate`
              : pending.account.trading_control_state === "kill_switch"
                ? `/api/v1/accounts/${id}/trading-control/kill-switch/deactivate`
                : `/api/v1/accounts/${id}/trading-control/resume`;
        await client.request(path, { method: "POST", body: JSON.stringify({ confirm: true, reason: reason || undefined }) });
        setMessage(
          pending.kind === "soft_close"
            ? `${pending.account.name}: SOFT CLOSE (reduce only) active.`
            : pending.kind === "emergency"
              ? `${pending.account.name}: EMERGENCY STOP active.`
              : `${pending.account.name}: RUN resumed after a passing reconciliation.`,
        );
      }
      setPending(null);
      center.reload();
    } catch (e) {
      setModalError(e instanceof Error ? e.message : "request failed");
    } finally {
      setBusy(false);
    }
  }

  async function reconcile(account: ControlAccount) {
    setMessage("");
    try {
      const r = await client.request<{ ok: boolean; failures: string[] }>(`/api/v1/accounts/${account.id}/reconcile`, {
        method: "POST",
        body: JSON.stringify({}),
      });
      setMessage(r.ok ? `${account.name}: reconciliation passed.` : `${account.name}: reconciliation FAILED: ${r.failures.join("; ")}`);
      center.reload();
    } catch (e) {
      setMessage(e instanceof Error ? e.message : "reconciliation failed");
    }
  }

  async function checkReadiness() {
    try {
      setReadiness(await client.request<Readiness>("/api/v1/deployment/readiness"));
    } catch (e) {
      setMessage(e instanceof Error ? e.message : "readiness check failed");
    }
  }

  const needsReason = pending?.kind === "emergency";
  const now = Date.now();

  return (
    <section style={{ display: "grid", gap: 16 }}>
      <div className="row">
        <h1 style={{ margin: 0 }}>Trading Control Center</h1>
        <Link href="/residuals">Manual residuals →</Link>
      </div>
      {center.data && (
        <p className="muted" style={{ margin: 0 }}>
          {center.data.note}
          {center.data.global_kill_switch && <strong className="error"> · Global kill switch is ON: every account is stopped.</strong>}
        </p>
      )}
      {center.error && <p className="error">{center.error}</p>}
      {message && <p role="status" className="panel" style={{ margin: 0 }}>{message}</p>}

      <div className="panel" data-testid="worker-status">
        <strong>Worker</strong>{" "}
        {center.data?.worker ? (
          <span className={center.data.worker.alive ? "ok" : "error"}>
            {center.data.worker.alive ? "holding the trading lease" : "lease expired or released"} · {center.data.worker.version} ·
            heartbeat {ageLabel(Date.parse(center.data.worker.heartbeat_at), now)} ago
          </span>
        ) : (
          <span className="muted">no worker has taken the trading lease yet</span>
        )}
      </div>

      <div className="record-cards" style={{ display: "grid", gap: 12 }}>
        {accounts.map((a) => (
          <article key={a.id} className="panel" data-testid={`account-control-${a.id}`} style={{ display: "grid", gap: 8 }}>
            <div className="row">
              <div>
                <h2 style={{ margin: 0 }}>{a.name}</h2>
                <span className="muted">{a.operating_mode}</span>
              </div>
              <span
                data-testid="mode-badge"
                className={`status-badge ${modeTone(a.mode) === "good" ? "capital-funded" : modeTone(a.mode) === "warn" ? "capital-partial" : "capital-not-funded"}`}
              >
                {MODE_LABEL[a.mode] ?? a.mode}
              </span>
            </div>
            {a.reduce_only && (
              <p className="warn" style={{ margin: 0 }} data-testid="reduce-only-banner">
                Reduce Only: no new entries; BUY orders cancelled; fills, merges and sells continue.
              </p>
            )}
            {a.blocks_all_trading && a.mode !== "RUN" && !a.reduce_only && (
              <p className="error" style={{ margin: 0 }}>All new orders are blocked on this account.</p>
            )}
            <p className="muted" style={{ margin: 0, fontSize: 13 }}>
              {a.reason ? `Reason: ${a.reason}` : "No reason recorded"}
              {a.changed_at && ` · changed ${new Date(a.changed_at).toLocaleString()}`}
              {a.changed_by && ` by ${a.changed_by}`}
            </p>
            <p className="muted" style={{ margin: 0, fontSize: 13 }}>
              Reconciliation:{" "}
              <span className={a.runtime?.reconciliation_status === "ok" ? "ok" : a.runtime?.reconciliation_status === "failed" ? "error" : ""}>
                {a.runtime?.reconciliation_status ?? "never run"}
              </span>
              {a.runtime?.reconciled_at && ` (${new Date(a.runtime.reconciled_at).toLocaleString()})`}
              {a.runtime?.observed_at && ` · worker applied "${a.runtime.observed_control}" ${ageLabel(Date.parse(a.runtime.observed_at), now)} ago`}
              {a.runtime?.reconciled_at && ` · at that reconciliation: live orders ${a.runtime.live_orders} (buys ${a.runtime.live_buy_orders})`}
            </p>
            {a.runtime?.reconciliation_status === "failed" && a.runtime.reconciliation_failures && (
              <p className="error" style={{ margin: 0, fontSize: 13 }}>
                Buys stay blocked until reconciliation passes: {a.runtime.reconciliation_failures.join("; ")}
              </p>
            )}
            <p style={{ margin: 0, fontSize: 13 }}>
              GDSM: {a.gdsm.running}/{a.gdsm.strategies} running · invested {usd(a.gdsm.invested_usd)} · realized{" "}
              <span className={signClass(a.gdsm.realized_pnl_usd)}>{usd(a.gdsm.realized_pnl_usd)}</span> · residuals{" "}
              <Link href={`/residuals?account_id=${a.id}`}>{a.residuals.open} open</Link>
              {a.residuals.needs_attention > 0 && <span className="error"> ({a.residuals.needs_attention} need attention)</span>}
              {a.last_hard_close && ` · last HARD CLOSE ${a.last_hard_close.status}`}
            </p>
            <div style={{ display: "flex", gap: 8, flexWrap: "wrap" }}>
              <button
                type="button"
                disabled={a.trading_control_state !== "normal"}
                onClick={() => open({ kind: "soft_close", account: a })}
              >
                SOFT CLOSE (reduce only)
              </button>
              <button
                type="button"
                className="danger"
                disabled={a.trading_control_state === "kill_switch"}
                onClick={() => open({ kind: "emergency", account: a })}
              >
                EMERGENCY STOP
              </button>
              <button
                type="button"
                disabled={!a.resume_requires_confirmation || a.trading_control_state === "hard_close_in_progress"}
                onClick={() => open({ kind: "resume", account: a })}
              >
                Resume RUN…
              </button>
              <button type="button" className="ghost" onClick={() => void reconcile(a)}>
                Reconcile now
              </button>
              <button type="button" className="ghost" onClick={() => setSelected(a.id)}>
                Liquidation preview
              </button>
            </div>
          </article>
        ))}
      </div>

      {current && (
        <div>
          <h2 style={{ marginBottom: 8 }}>HARD CLOSE · {current.name}</h2>
          <LiquidationPanel
            key={current.id}
            accountId={current.id}
            client={client}
            disabled={
              current.trading_control_state === "kill_switch"
                ? "EMERGENCY STOP is active: release it (or move to SOFT CLOSE) before HARD CLOSE."
                : current.trading_control_state === "hard_close_in_progress"
                  ? "A HARD CLOSE is already running on this account."
                  : current.operating_mode !== "paper_trading"
                    ? "HARD CLOSE is only available for PAPER accounts."
                    : null
            }
            onStarted={() => center.reload()}
          />
        </div>
      )}

      <section className="panel" aria-label="Position risk">
        <h2 style={{ marginTop: 0 }}>Position risk</h2>
        <p className="muted" style={{ marginTop: 0 }}>{risk.data?.alert_policy_note ?? "Alerts are notifications only."}</p>
        {risk.data && (
          <>
            <p style={{ margin: "0 0 8px" }}>
              {risk.data.counts.positions} positions · <span className="error">{risk.data.counts.critical} critical</span> ·{" "}
              <span className="warn">{risk.data.counts.warning} warning</span>
            </p>
            <table className="data-table">
              <thead>
                <tr><th>Market</th><th>Strategy</th><th>Phase</th><th>YES / NO</th><th>Cost</th><th>Mark</th><th>Unrealized</th><th>Alerts</th></tr>
              </thead>
              <tbody>
                {risk.data.positions.map((p) => (
                  <tr key={`${p.strategy_name}:${p.condition_id}`}>
                    <td>{p.market_title}</td>
                    <td>{p.strategy_name} · {p.account_name}</td>
                    <td>{p.phase}</td>
                    <td>{num(p.yes_shares)} / {num(p.no_shares)}</td>
                    <td>{usd(p.cost_usd)}</td>
                    <td>{usd(p.mark_mid_usd)}</td>
                    <td className={signClass(p.unrealized_pnl_usd)}>{usd(p.unrealized_pnl_usd)}</td>
                    <td>
                      {p.alerts.length === 0
                        ? "—"
                        : p.alerts.map((al) => (
                            <div key={al.code} className={al.severity === "critical" ? "error" : "warn"} style={{ fontSize: 12 }}>
                              {al.message}
                            </div>
                          ))}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </>
        )}
      </section>

      <section className="panel" aria-label="Safe deployment">
        <h2 style={{ marginTop: 0 }}>Safe deployment</h2>
        <p className="muted" style={{ marginTop: 0 }}>
          SOFT CLOSE every account in RUN, wait until the worker has applied it and no buy is live, reconcile, then restart.
          A deployment never liquidates. After restart RUN must be resumed explicitly.
        </p>
        <div style={{ display: "flex", gap: 8 }}>
          <button type="button" onClick={() => open({ kind: "deploy_prepare" })}>Prepare deployment…</button>
          <button type="button" className="ghost" onClick={() => void checkReadiness()}>Check readiness</button>
        </div>
        {readiness && (
          <div style={{ marginTop: 8 }} data-testid="deployment-readiness">
            <p className={readiness.ready ? "ok" : "error"}>
              {readiness.ready ? "Ready to restart the worker." : "Not ready: see the failing checks."} (checked{" "}
              {new Date(readiness.checked_at).toLocaleTimeString()})
            </p>
            {readiness.accounts.map((a) => (
              <div key={a.account_id}>
                <strong>{a.name}</strong> ({a.trading_control_state}):{" "}
                {a.checks.map((c) => (
                  <span key={c.name} className={c.passed ? "ok" : "error"} title={c.detail} style={{ marginRight: 8 }}>
                    {c.passed ? "✓" : "✗"} {c.name}
                  </span>
                ))}
                {a.note && <span className="muted"> · {a.note}</span>}
              </div>
            ))}
            <ol className="muted" style={{ fontSize: 13 }}>
              {readiness.procedure.map((s) => <li key={s}>{s}</li>)}
            </ol>
          </div>
        )}
      </section>

      <ConfirmationModal
        open={pending !== null}
        title={
          pending?.kind === "soft_close"
            ? "Activate SOFT CLOSE (reduce only)?"
            : pending?.kind === "emergency"
              ? "Activate EMERGENCY STOP?"
              : pending?.kind === "resume"
                ? "Resume RUN?"
                : "Prepare deployment?"
        }
        destructive={pending?.kind === "emergency"}
        busy={busy}
        error={modalError}
        confirmLabel={
          pending?.kind === "soft_close"
            ? "Activate SOFT CLOSE"
            : pending?.kind === "emergency"
              ? "EMERGENCY STOP"
              : pending?.kind === "resume"
                ? "Reconcile and resume RUN"
                : "SOFT CLOSE all RUN accounts"
        }
        confirmDisabled={needsReason && reason.trim() === ""}
        onCancel={() => setPending(null)}
        onConfirm={() => void run()}
        description={
          <div style={{ display: "grid", gap: 8 }}>
            {pending?.kind === "soft_close" && (
              <p style={{ margin: 0 }}>
                {pending.account.name}: no new entries; resting BUY orders are cancelled; fills, merges and sells continue. Persists across restarts.
              </p>
            )}
            {pending?.kind === "emergency" && (
              <p style={{ margin: 0 }}>
                {pending.account.name}: blocks every new order and cancels resting orders. Nothing is sold automatically. Persists across restarts;
                returning to RUN needs explicit authorization and a passing reconciliation.
              </p>
            )}
            {pending?.kind === "resume" && (
              <p style={{ margin: 0 }}>
                {pending.account.name}: a full reconciliation runs first. If it fails, trading stays blocked and the failures are shown here.
              </p>
            )}
            {pending?.kind === "deploy_prepare" && (
              <p style={{ margin: 0 }}>Every account in RUN moves to SOFT CLOSE. No position is sold.</p>
            )}
            {pending && pending.kind !== "deploy_prepare" && (
              <label>
                Reason{needsReason ? " (required)" : " (optional)"}
                <input value={reason} onChange={(e) => setReason(e.target.value)} maxLength={500} aria-label="Reason" />
              </label>
            )}
          </div>
        }
      />
    </section>
  );
}
