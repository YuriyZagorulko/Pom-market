"use client";

import Link from "next/link";
import { usePathname, useRouter } from "next/navigation";
import { FormEvent, useEffect, useState } from "react";
import { useSession } from "@/lib/session";

type NavItem = { href: string; label: string; icon: string };

const mainLinks: NavItem[] = [
  { href: "/", label: "Overview", icon: "◉" },
  { href: "/accounts", label: "Accounts", icon: "◇" },
  { href: "/traders", label: "Leaders", icon: "◎" },
  { href: "/strategies", label: "Copy Strategies", icon: "⟡" },
  { href: "/trades", label: "Leader Trades", icon: "↗" },
  { href: "/trading", label: "Trading", icon: "⇄" },
  { href: "/gdsm", label: "GDSM", icon: "⊞" },
  { href: "/backtesting", label: "Backtesting", icon: "▤" },
  { href: "/historical-replay", label: "Hist. Replay", icon: "⏵" },
  { href: "/strategy-lab", label: "Strategy Lab", icon: "⚗" },
  { href: "/settings", label: "Settings", icon: "⚙" },
];

const advancedLinks: NavItem[] = [
  { href: "/activity", label: "Activity log", icon: "≡" },
  { href: "/decisions", label: "Decisions", icon: "?" },
  { href: "/historical-data", label: "Historical Data", icon: "◫" },
  { href: "/risk", label: "Risk overview", icon: "!" },
];

function pathMatches(pathname: string, href: string): boolean {
  if (href === "/") return pathname === "/";
  if (href === "/trading") {
    return (
      pathname === "/trading" ||
      pathname === "/orders" ||
      pathname === "/executions" ||
      pathname === "/positions"
    );
  }
  if (href === "/backtesting") {
    return pathname === "/backtesting" || pathname === "/backtests" || pathname.startsWith("/backtests/");
  }
  if (href === "/trades") return pathname === "/trades" || pathname.startsWith("/trades/");
  if (href === "/traders") return pathname === "/traders" || pathname.startsWith("/traders/");
  if (href === "/strategies") return pathname === "/strategies" || pathname.startsWith("/strategies/");
  if (href === "/accounts") return pathname === "/accounts" || pathname.startsWith("/accounts/");
  if (href === "/gdsm") return pathname === "/gdsm" || pathname.startsWith("/gdsm/");
  if (href === "/historical-data") return pathname === "/historical-data" || pathname.startsWith("/historical-data/");
  if (href === "/historical-replay") return pathname === "/historical-replay" || pathname.startsWith("/historical-replay/");
  if (href === "/strategy-lab") return pathname === "/strategy-lab" || pathname.startsWith("/strategy-lab/");
  if (href === "/market-data") return pathname === "/market-data" || pathname.startsWith("/market-data/");
  return pathname === href || pathname.startsWith(`${href}/`);
}

function isAdvancedActive(pathname: string): boolean {
  return advancedLinks.some((link) => pathMatches(pathname, link.href));
}

export function Desk({ children }: { children: React.ReactNode }) {
  const { user, ready, logout } = useSession();
  const pathname = usePathname();
  const router = useRouter();
  const [advancedOpen, setAdvancedOpen] = useState(false);

  useEffect(() => {
    if (ready && !user) router.replace("/login");
  }, [ready, user, router]);

  useEffect(() => {
    if (isAdvancedActive(pathname)) setAdvancedOpen(true);
  }, [pathname]);

  if (!ready || !user) return <main>Loading session…</main>;

  return (
    <div className="shell">
      <nav aria-label="Main">
        <strong>Pom-Market</strong>
        {mainLinks.map((link) => (
          <Link key={link.href} href={link.href} className={pathMatches(pathname, link.href) ? "active" : ""}>
            <span className="nav-icon" aria-hidden>
              {link.icon}
            </span>
            {link.label}
          </Link>
        ))}
        <details className="nav-advanced" open={advancedOpen} onToggle={(e) => setAdvancedOpen(e.currentTarget.open)}>
          <summary>Advanced / Diagnostics</summary>
          {advancedLinks.map((link) => (
            <Link
              key={link.href}
              href={link.href}
              className={pathMatches(pathname, link.href) ? "active" : "nav-advanced-link"}
            >
              <span className="nav-icon" aria-hidden>
                {link.icon}
              </span>
              {link.label}
            </Link>
          ))}
        </details>
        <button className="ghost nav-logout" onClick={() => logout().then(() => router.push("/login"))}>
          Log out
        </button>
      </nav>
      <main>{children}</main>
    </div>
  );
}

export function useResource<T>(
  path: string,
  options?: { refreshMs?: number; enabled?: boolean },
) {
  const { client, user } = useSession();
  const [data, setData] = useState<T | null>(null);
  const [error, setError] = useState("");
  const [loading, setLoading] = useState(true);
  const [nonce, setNonce] = useState(0);
  const [refreshMs] = useState(options?.refreshMs);
  const enabled = options?.enabled !== false;

  useEffect(() => {
    if (!enabled || !path) {
      setLoading(false);
      return;
    }
    if (!user) {
      setLoading(false);
      return;
    }
    let cancelled = false;
    setLoading(true);

    const fetchData = async (opts: { initial: boolean }) => {
      try {
        const d = await client.request<T>(path);
        if (cancelled) return;
        setData(d);
        setError("");
        if (opts.initial) setLoading(false);
      } catch (err) {
        if (cancelled) return;
        if (opts.initial) {
          setError(err instanceof Error ? err.message : String(err));
          setLoading(false);
        } else {
          console.warn(`Resource poll failed for ${path}:`, err);
        }
      }
    };

    void fetchData({ initial: true });

    let timer: ReturnType<typeof setTimeout> | null = null;
    let handleVisibility = (() => {}) as () => void;
    if (refreshMs) {
      const schedule = () => {
        if (timer) clearTimeout(timer);
        timer = setTimeout(() => {
          void fetchData({ initial: false });
          schedule();
        }, refreshMs);
      };
      handleVisibility = () => {
        if (document.visibilityState === "hidden") {
          if (timer) {
            clearTimeout(timer);
            timer = null;
          }
        } else {
          schedule();
        }
      };
      schedule();
      document.addEventListener("visibilitychange", handleVisibility);
    }

    return () => {
      cancelled = true;
      if (timer) clearTimeout(timer);
      document.removeEventListener("visibilitychange", handleVisibility);
    };
  }, [client, path, user, nonce, refreshMs, enabled]);

  return {
    data,
    error,
    loading,
    reload: () => setNonce((n) => n + 1),
  };
}

export function Field({ label, children }: { label: string; children: React.ReactNode }) {
  return (
    <label>
      {label}
      <div>{children}</div>
    </label>
  );
}

export async function submitJson(
  event: FormEvent<HTMLFormElement>,
  action: (body: Record<string, FormDataEntryValue>) => Promise<void>,
) {
  event.preventDefault();
  const body = Object.fromEntries(new FormData(event.currentTarget).entries());
  await action(body);
}