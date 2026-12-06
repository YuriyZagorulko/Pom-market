/**
 * Historical Replay submission: one request, deadline, and reconciliation.
 *
 * `POST /api/v1/historical-replay/launch` is idempotent server-side (config
 * fingerprint + partial unique index). The client must not rely on that alone:
 * a timeout or dropped connection may hide a *successful* launch, so the only
 * safe recovery is to look for the matching active run before ever retrying.
 */

export const REPLAY_LAUNCH_TIMEOUT_MS = 60_000;

export const REPLAY_ACTIVE_STATUSES = ["draft", "ready", "running", "paused"] as const;

export type ReplayLaunchMarket = {
  condition_id: string;
  yes_token: string;
  no_token: string;
  title?: string;
  end_ts: number;
};

export type ReplayLaunchBody = {
  capital: string;
  markets: ReplayLaunchMarket[];
  from_ms?: number | null;
  to_ms?: number | null;
  playback_speed?: string;
};

export type ReplayLaunchResult = {
  id: string;
  status: string;
  existing: boolean;
  queued: boolean;
  message?: string;
  /** True when the run was discovered by reconciliation instead of the POST reply. */
  reconciled?: boolean;
};

export type ReplayRunSummary = {
  id: string;
  status: string;
  created_at?: string;
  config?: Record<string, unknown>;
};

/** Minimal client surface so callers and tests can inject a fake. */
export type ReplayRequestClient = {
  request<T>(path: string, init?: RequestInit): Promise<T>;
};

function toNumber(value: unknown): number | null {
  if (typeof value === "number" && Number.isFinite(value)) return value;
  if (typeof value === "string" && value.trim() !== "") {
    const parsed = Number(value);
    if (Number.isFinite(parsed)) return parsed;
  }
  return null;
}

/** Compare capital as numbers so "1000", "1000.0" and "1000.00" match. */
export function sameCapital(a: unknown, b: unknown): boolean {
  const left = toNumber(a);
  const right = toNumber(b);
  if (left == null || right == null) return String(a ?? "") === String(b ?? "");
  return left === right;
}

/** Compare optional millisecond bounds, treating null/undefined as "open". */
export function sameTimeBound(a: unknown, b: unknown): boolean {
  const left = toNumber(a);
  const right = toNumber(b);
  if (left == null && right == null) return true;
  if (left == null || right == null) return false;
  return left === right;
}

function conditionIds(value: unknown): string[] {
  if (!Array.isArray(value)) return [];
  const ids: string[] = [];
  for (const row of value) {
    if (!row || typeof row !== "object") continue;
    const id = String((row as { condition_id?: unknown }).condition_id ?? "").trim();
    if (id) ids.push(id);
  }
  return ids;
}

/** Same material identity as the backend `config_fingerprint` (capital, window, markets). */
export function replayConfigMatchesRun(
  config: Record<string, unknown> | undefined | null,
  body: ReplayLaunchBody,
): boolean {
  if (!config) return false;
  if (!sameCapital(config.capital, body.capital)) return false;
  if (!sameTimeBound(config.from_ms, body.from_ms)) return false;
  if (!sameTimeBound(config.to_ms, body.to_ms)) return false;
  const runMarkets = new Set(conditionIds(config.markets));
  const wanted = new Set(body.markets.map((row) => row.condition_id.trim()).filter(Boolean));
  if (runMarkets.size === 0 || runMarkets.size !== wanted.size) return false;
  for (const id of wanted) {
    if (!runMarkets.has(id)) return false;
  }
  return true;
}

/** Newest active run that already covers this exact configuration, if any. */
export function findMatchingActiveRun<T extends ReplayRunSummary>(
  runs: T[] | undefined,
  body: ReplayLaunchBody,
): T | undefined {
  if (!runs?.length) return undefined;
  const active = new Set<string>(REPLAY_ACTIVE_STATUSES);
  return runs.find(
    (run) => active.has(run.status) && replayConfigMatchesRun(run.config, body),
  );
}

type ErrorWithStatus = { status?: unknown; name?: unknown; message?: unknown };

function hasHttpStatus(err: unknown): boolean {
  return typeof (err as ErrorWithStatus)?.status === "number";
}

/** Timeouts, aborts and transport failures all leave the server-side outcome unknown. */
export function isUnknownOutcomeError(err: unknown): boolean {
  if (!err || typeof err !== "object") return false;
  const candidate = err as ErrorWithStatus;
  if (hasHttpStatus(err)) return false;
  if (candidate.name === "AbortError") return true;
  const message = String(candidate.message ?? "").toLowerCase();
  return (
    message.includes("abort") ||
    message.includes("timed out") ||
    message.includes("timeout") ||
    message.includes("failed to fetch") ||
    message.includes("network")
  );
}

async function reconcileLaunch(
  client: ReplayRequestClient,
  body: ReplayLaunchBody,
): Promise<ReplayLaunchResult | undefined> {
  const list = await client.request<{ runs?: ReplayRunSummary[] }>(
    // Ask for the largest supported page: reconciliation only needs to find the active run,
    // which may be older than the first page of runs.
    "/api/v1/historical-replay?page=1&page_size=100",
  );
  const match = findMatchingActiveRun(list?.runs, body);
  if (!match) return undefined;
  return {
    id: match.id,
    status: match.status,
    existing: true,
    queued: match.status === "ready" || match.status === "running",
    reconciled: true,
    message: `Replay already exists (${match.status}) — reconnected to the submitted run.`,
  };
}

/**
 * Submit a replay launch exactly once per user action.
 *
 * - 4xx/5xx responses are surfaced unchanged (the server rejected the request).
 * - Timeouts / dropped connections are reconciled against the Runs list first,
 *   so a slow network can never create a duplicate active run.
 */
export async function submitReplayLaunch(input: {
  client: ReplayRequestClient;
  body: ReplayLaunchBody;
  timeoutMs?: number;
}): Promise<ReplayLaunchResult> {
  const { client, body, timeoutMs = REPLAY_LAUNCH_TIMEOUT_MS } = input;
  const controller = typeof AbortController !== "undefined" ? new AbortController() : null;
  const timer = controller ? setTimeout(() => controller.abort(), timeoutMs) : undefined;
  try {
    const result = await client.request<ReplayLaunchResult>("/api/v1/historical-replay/launch", {
      method: "POST",
      body: JSON.stringify(body),
      signal: controller?.signal,
    });
    if (!result?.id) {
      throw new Error("launch did not return a run id");
    }
    return {
      ...result,
      existing: Boolean(result.existing),
      queued: Boolean(result.queued),
    };
  } catch (err) {
    if (!isUnknownOutcomeError(err)) throw err;
    const reconciled = await reconcileLaunch(client, body);
    if (reconciled) return reconciled;
    throw new Error(
      "The launch request timed out and no matching replay run was found. Check Runs before retrying — the run may still appear.",
    );
  } finally {
    if (timer) clearTimeout(timer);
  }
}

