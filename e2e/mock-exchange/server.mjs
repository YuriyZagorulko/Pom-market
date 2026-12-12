// Deterministic PAPER exchange simulation for the Trading Lifecycle E2E.
// Serves the public Polymarket read endpoints the worker and API use (CLOB books,
// Data API trades, Gamma markets, price history) from in-memory state, and owns the
// worker process so a spec can stop / restart it (deployment and crash scenarios).
// No order endpoint exists: PAPER execution happens inside the engine against these books.
//
//   MOCK_PORT=4390 MOCK_WORKER_CMD=/path/to/pom-worker node e2e/mock-exchange/server.mjs
import http from "node:http";
import { spawn } from "node:child_process";
import { createWriteStream } from "node:fs";

const port = Number(process.env.MOCK_PORT ?? 4390);
const workerCmd = process.env.MOCK_WORKER_CMD;
const workerLog = process.env.MOCK_WORKER_LOG;

/** token -> { bids, asks, min_order_size, fail } */
const books = new Map();
const defaultBook = (token) => {
  const no = token.endsWith("-no");
  return {
    bids: [{ price: no ? "0.52" : "0.40", size: "800" }],
    asks: [{ price: no ? "0.55" : "0.43", size: "800" }],
    min_order_size: "5",
    fail: false,
  };
};
const bookFor = (token) => books.get(token) ?? defaultBook(token);
const counters = { book: 0, books: 0, trades: 0 };

let worker = null;
let workerStarts = 0;
// A process killed by a signal has exitCode === null and signalCode set.
const alive = (w) => Boolean(w && w.exitCode === null && w.signalCode === null);
function startWorker() {
  if (!workerCmd) throw new Error("MOCK_WORKER_CMD not set");
  if (alive(worker)) return { running: true, pid: worker.pid, starts: workerStarts };
  const out = workerLog ? createWriteStream(workerLog, { flags: "a" }) : "ignore";
  worker = spawn(workerCmd, [], { env: process.env, stdio: ["ignore", "pipe", "pipe"] });
  if (out !== "ignore") {
    worker.stdout.pipe(out);
    worker.stderr.pipe(out);
  } else {
    worker.stdout.resume();
    worker.stderr.resume();
  }
  workerStarts += 1;
  return { running: true, pid: worker.pid, starts: workerStarts };
}
function stopWorker(signal = "SIGTERM") {
  return new Promise((resolve) => {
    if (!alive(worker)) return resolve({ running: false, code: worker?.exitCode ?? null });
    const w = worker;
    const timer = setTimeout(() => w.kill("SIGKILL"), 20_000);
    w.once("exit", (code, sig) => {
      clearTimeout(timer);
      resolve({ running: false, code, signal: sig });
    });
    w.kill(signal);
  });
}

function bookJson(token) {
  const b = bookFor(token);
  return {
    market: "mock",
    asset_id: token,
    timestamp: String(Date.now()),
    bids: b.bids,
    asks: b.asks,
    tick_size: "0.01",
    min_order_size: b.min_order_size,
  };
}

function send(res, status, body) {
  res.writeHead(status, { "content-type": "application/json" });
  res.end(JSON.stringify(body));
}

async function readJson(req) {
  const chunks = [];
  for await (const c of req) chunks.push(c);
  const raw = Buffer.concat(chunks).toString("utf8");
  return raw ? JSON.parse(raw) : {};
}

const server = http.createServer(async (req, res) => {
  const url = new URL(req.url, `http://127.0.0.1:${port}`);
  try {
    // ---- control plane ----
    if (url.pathname === "/__mock/book" && req.method === "POST") {
      const body = await readJson(req);
      const cur = bookFor(body.token);
      books.set(body.token, {
        bids: body.bids ?? cur.bids,
        asks: body.asks ?? cur.asks,
        min_order_size: body.min_order_size ?? cur.min_order_size,
        fail: Boolean(body.fail),
      });
      return send(res, 200, { ok: true, book: bookFor(body.token) });
    }
    if (url.pathname === "/__mock/reset" && req.method === "POST") {
      books.clear();
      return send(res, 200, { ok: true });
    }
    if (url.pathname === "/__mock/state") {
      return send(res, 200, { counters, worker: { running: alive(worker), starts: workerStarts } });
    }
    if (url.pathname === "/__mock/worker/start" && req.method === "POST") return send(res, 200, startWorker());
    if (url.pathname === "/__mock/worker/stop" && req.method === "POST") {
      const body = await readJson(req);
      return send(res, 200, await stopWorker(body.signal === "SIGKILL" ? "SIGKILL" : "SIGTERM"));
    }

    // ---- CLOB ----
    if (url.pathname === "/book" && req.method === "GET") {
      counters.book += 1;
      const token = url.searchParams.get("token_id") ?? "";
      if (bookFor(token).fail) return send(res, 503, { error: "mock: book unavailable" });
      return send(res, 200, bookJson(token));
    }
    if (url.pathname === "/books" && req.method === "POST") {
      counters.books += 1;
      const body = await readJson(req);
      const rows = (Array.isArray(body) ? body : [])
        .map((r) => r.token_id)
        .filter((t) => !bookFor(t).fail)
        .map(bookJson);
      return send(res, 200, rows);
    }
    if (url.pathname === "/prices-history") {
      const now = Math.floor(Date.now() / 1000);
      const token = url.searchParams.get("market") ?? "";
      const mid = Number(bookFor(token).bids[0]?.price ?? 0.4);
      return send(res, 200, { history: Array.from({ length: 24 }, (_, i) => ({ t: now - (23 - i) * 3600, p: Number((mid + Math.sin(i / 3) * 0.02).toFixed(3)) })) });
    }
    if (url.pathname === "/" || url.pathname === "/ok") return send(res, 200, "OK");

    // ---- Data API ----
    if (url.pathname === "/v2/trades" || url.pathname === "/trades") {
      counters.trades += 1;
      return send(res, 200, { data: [] });
    }

    // ---- Gamma ----
    if (url.pathname === "/markets") {
      const cid = url.searchParams.get("condition_ids");
      if (!cid) return send(res, 200, []);
      return send(res, 200, [
        {
          conditionId: cid,
          question: `Mock market ${cid}`,
          slug: cid,
          events: [{ slug: `mock-${cid}` }],
          active: true,
          closed: false,
          acceptingOrders: true,
          endDate: new Date(Date.now() + 30 * 86400_000).toISOString(),
          outcomes: '["Yes","No"]',
        },
      ]);
    }
    return send(res, 200, []);
  } catch (err) {
    return send(res, 500, { error: String(err) });
  }
});

server.listen(port, "127.0.0.1", () => {
  console.log(`mock exchange on 127.0.0.1:${port}`);
  if (workerCmd && process.env.MOCK_WORKER_AUTOSTART === "1") startWorker();
});

for (const sig of ["SIGTERM", "SIGINT"]) {
  process.on(sig, async () => {
    await stopWorker();
    server.closeAllConnections();
    server.close(() => process.exit(0));
    setTimeout(() => process.exit(0), 2_000).unref();
  });
}
