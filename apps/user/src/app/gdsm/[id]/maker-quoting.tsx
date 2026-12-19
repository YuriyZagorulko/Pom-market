"use client";

import { useState } from "react";
import { useResource } from "@/components/desk";
import {
  MAKER_NUMBERS,
  MAKER_SWITCHES,
  cents,
  decisionLabel,
  entryScenarioLine,
  horizonLabel,
  makerConfigError,
  makerConfigFromForm,
  makerConfigOf,
  makerHeadline,
  pct,
  slotState,
  type MakerConfig,
  type MakerSummary,
  type MarkoutRow,
  type QuoteDiag,
  type SizeDecision,
  calibrationOf,
  flowBasisLabel,
} from "@/lib/gdsm-maker";

type Props = {
  id: string;
  config: Record<string, unknown>;
  /** False for an archived strategy: nothing is editable and nothing is polled. */
  editable: boolean;
  /** Saves the whole strategy config; resolves when the server answered. */
  onSave: (config: Record<string, unknown>) => Promise<void>;
};

function money(v: string | number | null | undefined): string {
  const n = Number(v);
  return Number.isFinite(n) ? `$${n.toLocaleString("en-US", { maximumFractionDigits: 2 })}` : "—";
}

function DecisionTable({ diag }: { diag: QuoteDiag }) {
  const horizons = diag.candidates.find((c) => c.p_fill.length > 0)?.p_fill.length ?? 0;
  const chosenScenarios = diag.candidates.find((c) => c.price === diag.chosen)?.scenarios ?? null;
  return (
    <div>
      <div>
        <strong>{diag.side === "buy" ? "BUY" : "SELL"} {diag.leg.toUpperCase()}</strong>
        {" · "}
        {decisionLabel(diag.code)}
        {diag.chosen ? ` at ${diag.chosen}` : ""}
        {diag.standard && diag.standard !== diag.chosen ? ` (best bid ${diag.standard})` : ""}
      </div>
      <div className="muted">{diag.reason}</div>
      {diag.side === "buy" && chosenScenarios && (
        <div className="muted">Expected exits of this purchase — {entryScenarioLine(chosenScenarios)}</div>
      )}
      <div className="muted">
        Prints behind the estimate: {diag.samples.toFixed(1)}
        {diag.uncertain ? " (uncertain)" : ""}
        {diag.flow_basis ? ` · trade rate: ${flowBasisLabel(diag.flow_basis)}` : ""}
        {diag.side === "buy" && (
          <>
            {" · "}adverse-selection score {diag.toxicity.toFixed(2)}
            {" · "}exposure limit used {pct(diag.utilisation)}
            {" · "}size ×{diag.size_multiplier.toFixed(2)}
          </>
        )}
      </div>
      {diag.side === "buy" && diag.size && <SizeTable size={diag.size} />}
      {diag.candidates.length > 0 && (
        <table className="data-table">
          <thead>
            <tr>
              <th>Price</th>
              <th>Queue ahead</th>
              <th>Fill probability{horizons > 0 ? " (by horizon)" : ""}</th>
              <th>Conservative fill</th>
              <th>Expected / share</th>
              <th>% / day on capital</th>
              {diag.side === "buy" && <th>Exit: SELL · MERGE · hold</th>}
              <th>Status</th>
            </tr>
          </thead>
          <tbody>
            {diag.candidates.map((c) => (
              <tr key={`${c.label}-${c.price}`}>
                <td>
                  {c.price} <span className="muted">{c.label}</span>
                </td>
                <td>{c.queue.toFixed(0)}</td>
                <td>{c.p_fill.length > 0 ? c.p_fill.map((p) => pct(p)).join(" · ") : "—"}</td>
                <td>{pct(c.p_fill_low)}</td>
                <td>{cents(c.ev_per_share)}</td>
                <td>{c.efficiency_pct_day.toFixed(2)}</td>
                {diag.side === "buy" && (
                  <td>
                    {c.scenarios
                      ? `${pct(c.scenarios.p_sell)} · ${pct(c.scenarios.p_merge)} · ${pct(Math.max(0, 1 - c.scenarios.p_exit))}`
                      : "—"}
                  </td>
                )}
                <td>{c.price === diag.chosen ? "Chosen" : c.eligible ? "Allowed" : c.block ?? "Not allowed"}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </div>
  );
}

function SizeTable({ size }: { size: SizeDecision }) {
  return (
    <div>
      <div className="muted">
        Size: {size.refused ? `refused — ${size.refused}` : `${money(size.usd)} (${size.shares} shares)`} · base{" "}
        {money(size.base_usd)} · ceiling {money(size.ceiling_usd)}
        {Number(size.risk_multiplier) < 1 ? ` · adverse selection and skew ×${size.risk_multiplier}` : ""}
      </div>
      {size.reasons.length > 0 && <div className="muted">{size.reasons.join(" · ")}</div>}
      {size.options.length > 0 && (
        <table className="data-table">
          <thead>
            <tr>
              <th>Size</th>
              <th>Shares</th>
              <th>Expected filled share</th>
              <th>Exit by SELL or MERGE</th>
              <th>Expected result</th>
              <th>Status</th>
            </tr>
          </thead>
          <tbody>
            {size.options.map((o) => (
              <tr key={o.usd}>
                <td>{money(o.usd)}</td>
                <td>{o.shares}</td>
                <td>{pct(o.fill_fraction)}</td>
                <td>{pct(o.exit_fraction)}</td>
                <td>{money(o.ev_usd)}</td>
                <td>{o.block ?? (o.usd === size.usd ? "Chosen" : "Allowed")}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </div>
  );
}

function CalibrationTable({ title, raw }: { title: string; raw: Parameters<typeof calibrationOf>[0] }) {
  const cal = calibrationOf(raw);
  if (cal.complete + cal.censored === 0) return null;
  return (
    <div>
      <h4>{title}</h4>
      <p className="muted">
        {cal.complete} orders watched to their horizon · {cal.censored} withdrawn earlier (censored) · {cal.fills} filled
        against {cal.expected_fills.toFixed(1)} expected
        {cal.ratio === null ? "" : ` · realised / predicted ${cal.ratio.toFixed(2)}`}
        {cal.sufficient ? "" : " · fewer than 30 orders: not yet evidence"}
      </p>
      <table className="data-table">
        <thead>
          <tr>
            <th>Predicted range</th>
            <th>Orders</th>
            <th>Mean predicted (any fill)</th>
            <th>Filled</th>
            <th>Predicted full fill</th>
            <th>Filled in full</th>
            <th>Censored</th>
          </tr>
        </thead>
        <tbody>
          {cal.buckets.map((b) => (
            <tr key={b.range_pct[0]}>
              <td>{b.range_pct[0]}–{b.range_pct[1]}%</td>
              <td>{b.orders}</td>
              <td>{b.predicted_pct == null ? "—" : `${b.predicted_pct.toFixed(0)}%`}</td>
              <td>{b.filled_pct == null ? "—" : `${b.filled_pct.toFixed(0)}%`}</td>
              <td>{b.predicted_full_pct == null ? "—" : `${b.predicted_full_pct.toFixed(0)}%`}</td>
              <td>{b.filled_full_pct == null ? "—" : `${b.filled_full_pct.toFixed(0)}%`}</td>
              <td>{b.censored ?? 0}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

function MarkoutTable({ title, rows }: { title: string; rows: MarkoutRow[] }) {
  if (rows.every((r) => r.n === 0)) return null;
  return (
    <div>
      <h4>{title}</h4>
      <table className="data-table">
        <thead>
          <tr>
            <th>After the fill</th>
            <th>Fills</th>
            <th>Against the fill price</th>
            <th>Price move</th>
            <th>Moved against</th>
          </tr>
        </thead>
        <tbody>
          {rows.map((r) => (
            <tr key={r.horizon_secs}>
              <td>{horizonLabel(r.horizon_secs)}</td>
              <td>{r.n}</td>
              <td>{cents(r.per_share)}</td>
              <td>{cents(r.after_fill_move)}</td>
              <td>{r.adverse_pct === null ? "—" : `${r.adverse_pct.toFixed(0)}%`}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

function Diagnostics({ summary }: { summary: MakerSummary }) {
  const [open, setOpen] = useState<string | null>(null);
  const ex = summary.execution;
  const d = ex.decisions;
  const pnl = summary.pnl_by_mechanism;
  const perf = summary.performance;
  return (
    <>
      <h3>Result</h3>
      <div className="cards">
        <div className="card">Realized P&amp;L<b>{money(perf.realized_pnl)}</b></div>
        <div className="card">
          Unrealized P&amp;L
          <b>{perf.unrealized_pnl_mid === null ? "unavailable" : money(perf.unrealized_pnl_mid)}</b>
          <span className="muted">held shares at the mid price</span>
        </div>
        <div className="card">
          MTM equity
          <b>{perf.mtm_equity === null ? "unavailable" : money(perf.mtm_equity)}</b>
        </div>
        <div className="card">
          Turnover
          <b>{money(perf.turnover_usd)}</b>
          <span className="muted">bought {money(perf.bought_usd)} · sold {money(perf.sold_usd)}</span>
        </div>
        <div className="card">
          Capital efficiency
          <b>{perf.capital_turnover === null ? "—" : `${perf.capital_turnover.toFixed(2)}× bankroll`}</b>
          <span className="muted">
            {perf.net_pnl_bps_of_turnover === null
              ? "no result per dollar traded yet"
              : `${perf.net_pnl_bps_of_turnover.toFixed(1)} bps net per dollar traded`}
          </span>
        </div>
      </div>

      <h3>Slots and inventory</h3>
      <div className="cards">
        <div className="card">
          Active slots
          <b>{summary.slots.active} / {summary.slots.limit}</b>
        </div>
        <div className="card">
          Waiting inventory
          <b>{summary.slots.waiting} / {summary.slots.waiting_limit}</b>
        </div>
        <div className="card">
          Open positions
          <b>{summary.slots.positions}</b>
        </div>
        <div className="card">
          Exposure
          <b>{money(summary.slots.unpaired_usd)}</b>
          <span className="muted">limit {money(summary.slots.unpaired_limit_usd)}</span>
        </div>
      </div>

      <h3>Result by mechanism</h3>
      <div className="cards">
        <div className="card">MERGE<b>{money(pnl.merge)}</b></div>
        <div className="card">Profitable SELL<b>{money(pnl.profit_sell)}</b></div>
        <div className="card">Resolution and other<b>{money(pnl.settlement_and_other)}</b></div>
        {(Number(pnl.loss_sell) !== 0 || Number(pnl.loss_merge) !== 0) && (
          <div className="card">Loss exits (research)<b>{money(Number(pnl.loss_sell) + Number(pnl.loss_merge))}</b></div>
        )}
        <div className="card">Realized total<b>{money(pnl.realized_total)}</b></div>
      </div>

      <h3>Execution quality</h3>
      <p className="muted">
        Bid decisions: {d.buy_standard ?? 0} at the best bid · {d.buy_adaptive ?? 0} adaptive ({d.buy_improved ?? 0} improved,{" "}
        {d.buy_passive ?? 0} passive) · {d.buy_uncertain ?? 0} at the best bid for lack of prints ·{" "}
        {d.buy_refused_expected_value ?? 0} refused on expected value · {d.buy_refused_adverse_selection ?? 0} refused
        on adverse selection. Ask decisions: {d.sell_standard ?? 0} at the best ask · {d.sell_adaptive ?? 0} adaptive ·{" "}
        {d.take_profit_adaptive ?? 0} take-profit asks above the profit floor. Second-leg bids: {d.second_leg_standard ?? 0}{" "}
        at the touch · {d.second_leg_adaptive ?? 0} adaptive.
      </p>
      <p className="muted">
        Fills: {ex.fills.at_limit_after_queue} at the limit after the queue · {ex.fills.through_the_limit} through the
        limit · mean wait to the first fill{" "}
        {ex.fills.mean_wait_secs === null ? "—" : `${(ex.fills.mean_wait_secs / 60).toFixed(1)} min`}. Protection:{" "}
        {ex.protection.adverse_pauses ?? 0} pauses · {ex.protection.adverse_cancels ?? 0} bids withdrawn ·{" "}
        {ex.protection.size_reductions ?? 0} smaller orders. Inventory: {ex.inventory.entry_completions ?? 0}{" "}
        first-purchase completions · {ex.inventory.waiting_moves ?? 0} moved to waiting ·{" "}
        {ex.inventory.waiting_returns ?? 0} returned.
        {ex.sizing
          ? ` Sizes: ${ex.sizing.above_base} above the base order · ${ex.sizing.at_base} at it · ${ex.sizing.below_base} below · ${ex.sizing.refused} refused.`
          : ""}
      </p>
      <MarkoutTable title="Signed markout after BUY fills" rows={ex.buy_markout} />
      <MarkoutTable title="Signed markout after SELL fills" rows={ex.sell_markout} />
      <CalibrationTable title="Fill probability of bids: predicted against realised" raw={ex.fill_probability_calibration} />
      <CalibrationTable title="Fill probability of asks: predicted against realised" raw={ex.fill_probability_calibration_sell} />

      <h3>Markets</h3>
      {summary.markets.length === 0 && <p className="muted">No market has been observed yet.</p>}
      <ul className="gdsm-list">
        {summary.markets.map((m) => (
          <li key={m.condition_id} className="gdsm-list-row">
            <div className="gdsm-row-main">
              <div>
                <strong>{m.title || m.condition_id}</strong> · {slotState(m)}
                {m.paused_until ? " · new entries paused (adverse selection)" : ""}
              </div>
              <div className="muted">
                {m.buy ? `BUY ${m.buy.leg.toUpperCase()}: ${decisionLabel(m.buy.code)}${m.buy.chosen ? ` at ${m.buy.chosen}` : ""}` : "No bid decision"}
                {m.sell ? ` · SELL ${m.sell.leg.toUpperCase()}: ${decisionLabel(m.sell.code)}${m.sell.chosen ? ` at ${m.sell.chosen}` : ""}` : ""}
                {m.exit ? ` · exit ${m.exit.action.toUpperCase()}` : ""}
              </div>
              {m.buy && <div className="muted">Entry: {m.buy.reason}</div>}
              {m.exit && <div className="muted">{m.exit.action.toUpperCase()}: {m.exit.reason}</div>}
              <div className="muted">
                Trades per hour — YES: {m.flow_per_hour.yes_sells.toFixed(1)} sells, {m.flow_per_hour.yes_buys.toFixed(1)} buys ·
                NO: {m.flow_per_hour.no_sells.toFixed(1)} sells, {m.flow_per_hour.no_buys.toFixed(1)} buys
              </div>
              {open === m.condition_id && (
                <div className="gdsm-stack">
                  {m.buy && <DecisionTable diag={m.buy} />}
                  {m.sell && <DecisionTable diag={m.sell} />}
                </div>
              )}
            </div>
            {(m.buy || m.sell) && (
              <button type="button" onClick={() => setOpen(open === m.condition_id ? null : m.condition_id)}>
                {open === m.condition_id ? "Hide prices" : "Show prices"}
              </button>
            )}
          </li>
        ))}
      </ul>
    </>
  );
}

export function MakerQuoting({ id, config, editable, onSave }: Props) {
  const stored = makerConfigOf(config);
  const [error, setError] = useState("");
  const [saving, setSaving] = useState(false);
  const { data: summary } = useResource<MakerSummary>(`/api/v1/gdsm/${id}/maker`, {
    refreshMs: 15000,
    enabled: editable,
  });
  const base: MakerConfig = stored;

  async function save(next: MakerConfig) {
    setError("");
    const invalid = makerConfigError(next);
    if (invalid) {
      setError(invalid);
      return;
    }
    const updated: Record<string, unknown> = { ...config, maker_quoting: next };
    setSaving(true);
    try {
      await onSave(updated);
    } finally {
      setSaving(false);
    }
  }

  return (
    <>
      <h2>Entry, quoting and exits</h2>
      <div className="panel gdsm-section">
        <p className="muted">{makerHeadline(stored)}</p>
        <p className="muted">
          A purchase is placed when its expected value over SELL, the second leg with MERGE and holding is positive;
          a pair that can be merged is one way out, not a condition of the purchase. Every order stays a post-only
          limit order. Nothing here sells at a loss, exits on age or adds to a position below its cost. A change
          applies from the next evaluation of each market.
        </p>
        {editable && (
          <form
            className="form-grid"
            onSubmit={(event) => {
              event.preventDefault();
              void save(makerConfigFromForm(new FormData(event.currentTarget), base));
            }}
          >
            {MAKER_SWITCHES.map((sw) => (
              <div className="form-field" key={sw.key}>
                <label className="gdsm-check">
                  <input name={`maker_${sw.key}`} type="checkbox" defaultChecked={Boolean(base[sw.key])} />
                  <span>{sw.label}</span>
                </label>
                <p className="muted">{sw.help}</p>
              </div>
            ))}
            {MAKER_NUMBERS.map((field) => (
              <div className="form-field" key={field.key}>
                <label className="simple-field-label" htmlFor={`maker_${field.key}`}>{field.label}</label>
                <input
                  id={`maker_${field.key}`}
                  name={`maker_${field.key}`}
                  type="number"
                  min={field.min}
                  max={field.max}
                  step={field.step}
                  defaultValue={String(base[field.key])}
                />
              </div>
            ))}
            {error && <p className="error" style={{ gridColumn: "1 / -1" }}>{error}</p>}
            <div className="form-grid-actions">
              <button type="submit" disabled={saving}>
                Save settings
              </button>
            </div>
          </form>
        )}
        {summary && <Diagnostics summary={summary} />}
      </div>
    </>
  );
}
