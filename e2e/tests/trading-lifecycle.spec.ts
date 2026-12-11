// Trading Lifecycle & Capital Protection E2E (PAPER only, deterministic mock exchange).
// Run through scripts/e2e-lifecycle-host.sh: it starts pom-api, the mock exchange (which
// owns pom-worker) and the user app against pommarket_e2e. No real order is ever placed:
// CONFIRM_LIVE_TRADING=false and every Polymarket host points at the mock.
//
// Scenarios (brief numbering):
//  1 normal account with multiple open positions   2 unpaired YES   3 unpaired NO
//  4 YES and NO   5 severe liquidity deterioration  6 no executable bids
//  7 partially filled SELLs   8 interrupted HARD CLOSE   9 interrupted worker deployment
// 10 EMERGENCY STOP followed by an attempted worker restart
import { test, expect, type Page } from "@playwright/test";
import { execFileSync } from "node:child_process";
import { apiLogin, apiPostJson } from "../helpers/api";
import { loginUser, typeInto } from "./helpers/forms";

const api = process.env.E2E_API_BASE_URL ?? "http://127.0.0.1:4324";
const mock = process.env.E2E_MOCK_URL ?? "http://127.0.0.1:4390";
const seedBin = process.env.E2E_SEED_BIN;
const adminEmail = process.env.E2E_ADMIN_EMAIL;
const adminPassword = process.env.E2E_ADMIN_PASSWORD;
const XFF = "203.0.113.77";
const stamp = Date.now();
const email = `pw-lifecycle-${stamp}@example.com`;
// Generated per run by scripts/e2e-lifecycle-host.sh; never a literal.
const password = process.env.E2E_LIFECYCLE_USER_PASSWORD ?? "";

type Market = { key: string; strategy_id: string; condition_id: string; yes_token: string; no_token: string; yes_shares: string; no_shares: string };
type Risk = { positions: { condition_id: string; yes_shares: string; no_shares: string; alerts: { code: string }[] }[]; alert_policy: string };

let token = "";
let accountId = "";
let markets: Record<string, Market> = {};

test.describe.configure({ mode: "serial", timeout: 420_000 });

async function call<T = Record<string, unknown>>(path: string, init?: RequestInit & { json?: unknown }): Promise<{ status: number; body: T }> {
  const res = await fetch(`${api}${path}`, {
    method: init?.method ?? (init?.json !== undefined ? "POST" : "GET"),
    headers: { Authorization: `Bearer ${token}`, "Content-Type": "application/json", "X-Forwarded-For": XFF, ...(init?.headers ?? {}) },
    body: init?.json !== undefined ? JSON.stringify(init.json) : undefined,
  });
  const text = await res.text();
  return { status: res.status, body: (text ? JSON.parse(text) : {}) as T };
}

async function mockPost(path: string, body: unknown = {}) {
  const res = await fetch(`${mock}${path}`, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) });
  expect(res.ok, `mock ${path}`).toBeTruthy();
  return res.json();
}

const book = (token: string, bids: [string, string][], asks: [string, string][] = [["0.99", "10"]]) =>
  mockPost("/__mock/book", { token, bids: bids.map(([price, size]) => ({ price, size })), asks: asks.map(([price, size]) => ({ price, size })) });

async function center() {
  const r = await call<{ worker: { instance_id: string; alive: boolean } | null; accounts: Record<string, any>[] }>("/api/v1/trading-control-center");
  expect(r.status).toBe(200);
  return { worker: r.body.worker, account: r.body.accounts.find((a) => a.id === accountId)! };
}

async function holdings() {
  const r = await call<Risk>(`/api/v1/accounts/${accountId}/positions-risk`);
  expect(r.status).toBe(200);
  return Object.fromEntries(r.body.positions.map((p) => [p.condition_id, `${Number(p.yes_shares)}/${Number(p.no_shares)}`]));
}

async function restartWorker(signal: "SIGTERM" | "SIGKILL") {
  const before = (await center()).worker?.instance_id;
  await mockPost("/__mock/worker/stop", { signal });
  await mockPost("/__mock/worker/start");
  await expect
    .poll(async () => {
      const w = (await center()).worker;
      return Boolean(w && w.alive && w.instance_id !== before);
    }, { timeout: 90_000, intervals: [1000] })
    .toBe(true);
}

async function openCenter(page: Page) {
  await page.goto("/control-center");
  await expect(page.getByRole("heading", { name: "Trading Control Center" })).toBeVisible();
  return page.getByTestId(`account-control-${accountId}`);
}

test.beforeAll(async () => {
  test.skip(
    !process.env.E2E_LIFECYCLE || !seedBin || !adminEmail || !adminPassword || password.length < 10,
    "run via scripts/e2e-lifecycle-host.sh",
  );
  const admin = await apiLogin(adminEmail!, adminPassword!, XFF);
  const invite = await fetch(`${api}/api/v1/admin/users`, {
    method: "POST",
    headers: { Authorization: `Bearer ${admin}`, "Content-Type": "application/json", "X-Forwarded-For": XFF },
    body: JSON.stringify({ email, display_name: "Lifecycle E2E" }),
  });
  expect(invite.ok).toBeTruthy();
  const setupToken = ((await invite.json()) as { setup_url: string }).setup_url.split("token=")[1];
  expect((await apiPostJson("/api/v1/auth/password/setup", { token: setupToken, password }, { forwardedFor: XFF })).ok).toBeTruthy();
  token = await apiLogin(email, password, XFF);

  const acct = await call<{ id: string }>("/api/v1/accounts", {
    json: { name: "Lifecycle Paper", account_type: "paper" },
  });
  expect(acct.status).toBeLessThan(300);
  accountId = acct.body.id;
  expect((await call(`/api/v1/accounts/${accountId}/mode`, { json: { mode: "paper_trading" } })).status).toBeLessThan(300);
  expect(
    (await call(`/api/v1/accounts/${accountId}/capital/paper-funding`, {
      json: { delta_usd: "20000", reason: "e2e_lifecycle", idempotency_key: `e2e-lifecycle-fund-${stamp}` },
    })).status,
  ).toBeLessThan(300);

  const out = execFileSync(seedBin!, [accountId], { env: process.env, encoding: "utf8" });
  const seeded = JSON.parse(out.trim().split("\n").pop()!) as { markets: Market[] };
  markets = Object.fromEntries(seeded.markets.map((m) => [m.key, m]));
  expect(Number(markets["e2e-yes"].yes_shares)).toBeGreaterThan(0);
  expect(Number(markets["e2e-no"].no_shares)).toBeGreaterThan(0);
  expect(Number(markets["e2e-pair"].yes_shares)).toBeGreaterThan(0);
  expect(Number(markets["e2e-pair"].no_shares)).toBeGreaterThan(0);

  // Deep books everywhere except: e2e-thin YES (severe deterioration: 6 shares at 0.40)
  // and e2e-no NO (no executable bid at all).
  for (const m of Object.values(markets)) {
    const deep = String(Math.ceil(Number(m.yes_shares) + Number(m.no_shares)) * 4 + 100);
    await book(m.yes_token, [["0.45", deep], ["0.44", deep]], [["0.47", deep]]);
    await book(m.no_token, [["0.48", deep], ["0.47", deep]], [["0.50", deep]]);
  }
  await book(markets["e2e-thin"].yes_token, [["0.40", "6"]], [["0.47", "500"]]);
  await book(markets["e2e-no"].no_token, [], [["0.50", "500"]]);

  await mockPost("/__mock/worker/start");
  await expect.poll(async () => Boolean((await center()).worker?.alive), { timeout: 90_000, intervals: [1000] }).toBe(true);
});

test("1-6: account with multiple positions, preview shows merge/sell, thin and no-bid books", async ({ page }) => {
  await loginUser(page, email, password);
  const card = await openCenter(page);
  await expect(card.getByTestId("mode-badge")).toHaveText("Run");
  await card.getByRole("button", { name: "Liquidation preview" }).click();
  const panel = page.getByRole("region", { name: "Liquidation preview" });
  await panel.getByRole("button", { name: "Calculate preview" }).click();
  await expect(panel.getByTestId("preview-freshness")).toContainText("valid for");
  for (const title of ["E2E unpaired YES", "E2E unpaired NO", "E2E YES and NO", "E2E thin liquidity"]) {
    await expect(panel.getByRole("row").filter({ hasText: title })).toBeVisible();
  }
  await expect(panel.getByRole("row").filter({ hasText: "E2E thin liquidity" })).toContainText("partial");
  await expect(panel.getByRole("row").filter({ hasText: "E2E unpaired NO" })).toContainText("none");
  await expect(panel.getByRole("row").filter({ hasText: "E2E unpaired YES" })).toContainText("full");
  // The preview only simulates: nothing is sold.
  const p = await call<{ gdsm: { totals: { positions: number; not_liquidatable: number; partially_liquidatable: number } } }>(
    `/api/v1/accounts/${accountId}/hard-close/preview`,
  );
  expect(p.status).toBe(200);
  expect(p.body.gdsm.totals.positions).toBe(4);
  expect(p.body.gdsm.totals.not_liquidatable).toBeGreaterThanOrEqual(1);
  expect(p.body.gdsm.totals.partially_liquidatable).toBeGreaterThanOrEqual(1);

  // Position risk raises alerts but never sells.
  const risk = await call<Risk>(`/api/v1/accounts/${accountId}/positions-risk`);
  expect(risk.body.alert_policy).toBe("notify_only");
  const noLeg = risk.body.positions.find((x) => x.condition_id === markets["e2e-no"].condition_id)!;
  expect(noLeg.alerts.map((a) => a.code)).toContain("no_bid");
  expect(Number(noLeg.no_shares)).toBe(Number(markets["e2e-no"].no_shares));
  const thin = risk.body.positions.find((x) => x.condition_id === markets["e2e-thin"].condition_id)!;
  expect(thin.alerts.map((a) => a.code)).toContain("thin_book");
  expect(thin.alerts.map((a) => a.code)).not.toContain("no_bid");
  await expect(page.getByRole("region", { name: "Position risk" })).toContainText("E2E unpaired NO");
});

let held: Record<string, string> = {};

test("SOFT CLOSE: reduce only through the UI, worker applies it", async ({ page }) => {
  await loginUser(page, email, password);
  const card = await openCenter(page);
  await card.getByRole("button", { name: "SOFT CLOSE (reduce only)" }).click();
  const dialog = page.getByRole("dialog", { name: "Activate SOFT CLOSE (reduce only)?" });
  await typeInto(dialog.getByLabel("Reason"), "e2e: pre-deployment soft close");
  await dialog.getByRole("button", { name: "Activate SOFT CLOSE" }).click();
  await expect(card.getByTestId("mode-badge")).toHaveText("Soft close · Reduce only");
  await expect(card.getByTestId("reduce-only-banner")).toBeVisible();
  await expect(card).toContainText("Reason: e2e: pre-deployment soft close");
  // The worker applies reduce-only and every resting BUY is cancelled (fresh reconciliation).
  await expect
    .poll(async () => {
      const observed = (await center()).account.runtime?.observed_control;
      const rec = await call<{ ok: boolean; live_buy_orders: number }>(`/api/v1/accounts/${accountId}/reconcile`, { json: {} });
      return observed === "reduce_only" && rec.body.ok && rec.body.live_buy_orders === 0;
    }, { timeout: 60_000, intervals: [2000] })
    .toBe(true);
  held = await holdings();
});

test("9: interrupted worker deployment keeps SOFT CLOSE and never liquidates", async ({ page }) => {
  await loginUser(page, email, password);
  await openCenter(page);
  const deploy = page.getByRole("region", { name: "Safe deployment" });
  await deploy.getByRole("button", { name: "Check readiness" }).click();
  await expect(deploy.getByTestId("deployment-readiness")).toContainText("Ready to restart the worker.");
  const prep = await call<{ soft_closed_accounts: unknown[]; readiness: { liquidates: boolean } }>("/api/v1/deployment/prepare", { json: { confirm: true } });
  expect(prep.status).toBe(200);
  expect(prep.body.readiness.liquidates).toBe(false);

  // Crash mid-deployment (SIGKILL: no graceful lease release), then start the new worker.
  await restartWorker("SIGKILL");
  const card = await openCenter(page);
  await expect(card.getByTestId("mode-badge")).toHaveText("Soft close · Reduce only");
  await expect
    .poll(async () => (await center()).account.runtime?.reconciliation_status, { timeout: 60_000, intervals: [1000] })
    .toBe("ok");
  expect(await holdings()).toEqual(held);
  await deploy.getByRole("button", { name: "Check readiness" }).click();
  await expect(deploy.getByTestId("deployment-readiness")).toContainText("reconciliation_ok");
});

test("10: EMERGENCY STOP survives a worker restart; nothing sells; RUN needs authorization", async ({ page }) => {
  await loginUser(page, email, password);
  let card = await openCenter(page);
  await card.getByRole("button", { name: "EMERGENCY STOP" }).click();
  const dialog = page.getByRole("dialog", { name: "Activate EMERGENCY STOP?" });
  await expect(dialog.getByRole("button", { name: "EMERGENCY STOP" })).toBeDisabled();
  await typeInto(dialog.getByLabel("Reason"), "e2e: suspected bad data");
  await dialog.getByRole("button", { name: "EMERGENCY STOP" }).click();
  await expect(card.getByTestId("mode-badge")).toHaveText("Emergency stop");

  await restartWorker("SIGTERM");
  card = await openCenter(page);
  await expect(card.getByTestId("mode-badge")).toHaveText("Emergency stop");
  await expect(card).toContainText("Reason: e2e: suspected bad data");
  const a = (await center()).account;
  expect(a.trading_control_state).toBe("kill_switch");
  expect(a.blocks_all_trading).toBe(true);
  // A restarted worker never resumes and never sells automatically.
  await page.waitForTimeout(8_000);
  expect(await holdings()).toEqual(held);

  // Resume requires an explicit, confirmed request plus a passing reconciliation.
  await card.getByRole("button", { name: "Resume RUN…" }).click();
  const resume = page.getByRole("dialog", { name: "Resume RUN?" });
  await resume.getByRole("button", { name: "Reconcile and resume RUN" }).click();
  await expect(card.getByTestId("mode-badge")).toHaveText("Run");
});

test("5-8: HARD CLOSE through the UI, interrupted by a worker crash, ends partial with residuals", async ({ page }) => {
  await loginUser(page, email, password);
  const card = await openCenter(page);
  await card.getByRole("button", { name: "Liquidation preview" }).click();
  const panel = page.getByRole("region", { name: "Liquidation preview" });
  await panel.getByRole("button", { name: "Calculate preview" }).click();
  await expect(panel.getByTestId("preview-freshness")).toContainText("valid for");
  await panel.getByRole("button", { name: "HARD CLOSE…" }).click();
  const dialog = page.getByRole("dialog", { name: "Confirm HARD CLOSE" });
  await expect(dialog.getByTestId("hard-close-confirm-preview")).toContainText("4 positions");
  const start = dialog.getByRole("button", { name: "Start HARD CLOSE" });
  await expect(start).toBeDisabled();
  await typeInto(dialog.getByLabel("Hard close confirmation phrase"), "CLOSE ALL");
  await expect(start).toBeEnabled();
  await start.click();
  await expect(card.getByTestId("mode-badge")).toHaveText("Hard close in progress", { timeout: 30_000 });

  // Interrupt the worker while the operation runs; it resumes from the database.
  await expect
    .poll(async () => {
      const ops = await call<{ operations: { id: string }[] }>(`/api/v1/accounts/${accountId}/hard-close-operations`);
      return ops.body.operations.length;
    }, { timeout: 30_000 })
    .toBeGreaterThan(0);
  await restartWorker("SIGKILL");

  const ops = await call<{ operations: { id: string }[] }>(`/api/v1/accounts/${accountId}/hard-close-operations`);
  const opId = ops.body.operations[0].id;
  let op: Record<string, any> = {};
  await expect
    .poll(async () => {
      op = (await call(`/api/v1/accounts/${accountId}/hard-close/${opId}`)).body;
      return op.status;
    }, { timeout: 300_000, intervals: [3000] })
    .toMatch(/^(completed|partial|failed)$/);
  expect(op.status).toBe("partial");
  const items = op.gdsm.items as { condition_id: string; status: string; sold_yes: string; sold_no: string; remaining_yes: string; remaining_no: string }[];
  const item = (k: string) => items.find((i) => i.condition_id === markets[k].condition_id)!;
  expect(item("e2e-yes").status).toBe("closed");
  expect(item("e2e-pair").status).toBe("closed");
  expect(["partial", "failed"]).toContain(item("e2e-thin").status);
  expect(["partial", "failed"]).toContain(item("e2e-no").status);
  // Never more sold than held (no duplicate SELLs across the crash).
  for (const k of Object.keys(markets)) {
    const m = markets[k];
    expect(Number(item(k).sold_yes)).toBeLessThanOrEqual(Number(m.yes_shares));
    expect(Number(item(k).sold_no)).toBeLessThanOrEqual(Number(m.no_shares));
  }
  // Thin book: a partial SELL only, the remainder stays open.
  expect(Number(item("e2e-thin").sold_yes)).toBeGreaterThan(0);
  expect(Number(item("e2e-thin").remaining_yes)).toBeGreaterThan(0);
  // No bid: nothing invented, nothing sold.
  expect(Number(item("e2e-no").sold_no)).toBe(0);

  await page.reload();
  await expect(page.getByTestId(`account-control-${accountId}`).getByTestId("mode-badge")).toHaveText("Hard close partial");
});

test("2-3, 6-7: manual residual dashboard and detail actions resolve the leftovers", async ({ page }) => {
  await loginUser(page, email, password);
  await page.goto(`/residuals?account_id=${accountId}`);
  await expect(page.getByTestId("residual-row")).toHaveCount(2, { timeout: 30_000 });
  await page.getByLabel("Liquidity filter").selectOption("none");
  await page.getByRole("button", { name: "Apply" }).click();
  await expect(page.getByTestId("residual-row")).toHaveCount(1);
  await page.getByTestId("residual-row").getByRole("link").click();
  await expect(page.getByTestId("residual-status")).toBeVisible();
  await expect(page.getByTestId("scenarios")).toBeVisible();
  const actions = page.getByRole("region", { name: "Residual actions" });

  await actions.getByRole("button", { name: /Acknowledge/ }).click();
  let dialog = page.getByRole("dialog");
  await dialog.getByRole("button", { name: "Save" }).click();
  await expect(page.getByTestId("residual-status")).toHaveText(/acknowledged/);

  await typeInto(actions.getByLabel("Note"), "e2e: waiting for the NO book to recover");
  await actions.getByRole("button", { name: "Add note" }).click();
  dialog = page.getByRole("dialog");
  await dialog.getByRole("button", { name: "Save" }).click();
  await expect(page.getByTestId("action-history")).toContainText("note");

  // The NO book recovers; sell half, then the rest, each previewed and confirmed.
  const m = markets["e2e-no"];
  const shares = Number(m.no_shares);
  await book(m.no_token, [["0.48", String(shares * 4)]], [["0.50", "500"]]);
  await page.getByRole("button", { name: "Refresh" }).first().click();
  const half = Math.floor(shares / 2);
  await actions.getByLabel("Sell outcome").selectOption("NO");
  await typeInto(actions.getByLabel("Shares to sell"), String(half));
  await actions.getByRole("button", { name: "Preview sell" }).click();
  dialog = page.getByRole("dialog");
  await expect(dialog.getByTestId("residual-action-preview")).toContainText("VWAP");
  await dialog.getByRole("button", { name: "Execute (PAPER)" }).click();
  await expect(page.getByTestId("residual-status")).toHaveText(/partially resolved|partially_resolved/, { timeout: 30_000 });

  await actions.getByRole("button", { name: /Sell all NO|Sell NO/ }).click();
  dialog = page.getByRole("dialog");
  await dialog.getByRole("button", { name: "Execute (PAPER)" }).click();
  await expect(page.getByTestId("residual-status")).toHaveText(/resolved/, { timeout: 30_000 });
  await expect(page.getByTestId("residual-status")).not.toHaveText(/partially/);
  await expect(page.getByTestId("action-history")).toContainText("sell");
});
