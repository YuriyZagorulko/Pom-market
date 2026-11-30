"use client";

import { ApiClient, ApiError, ApiUser } from "@pom/api-client";
import { createContext, useContext, useEffect, useMemo, useState } from "react";

type Session = {
  user: ApiUser | null;
  ready: boolean;
  client: ApiClient;
  login: (email: string, password: string) => Promise<void>;
  logout: () => Promise<void>;
};

const Ctx = createContext<Session | null>(null);

/** Refresh before default 15m access JWT expires (ACCESS_TTL_SECONDS=900). */
const SESSION_REFRESH_MS = 12 * 60 * 1000;
const REFRESH_BOOT_RETRIES = 2;

function isAuthFailure(err: unknown): boolean {
  return err instanceof ApiError && err.status === 401;
}

async function refreshWithRetry(
  client: ApiClient,
  attempts = REFRESH_BOOT_RETRIES + 1,
): Promise<{ access_token: string; user: ApiUser }> {
  let last: unknown;
  for (let i = 0; i < attempts; i++) {
    try {
      return await client.refresh();
    } catch (err) {
      last = err;
      if (isAuthFailure(err)) throw err;
      if (i < attempts - 1) {
        await new Promise((resolve) => setTimeout(resolve, 400 * (i + 1)));
      }
    }
  }
  throw last;
}

function applySession(
  client: ApiClient,
  role: "user" | "admin",
  result: { access_token: string; user: ApiUser },
  setUser: (u: ApiUser | null) => void,
) {
  if (result.user.role === role) {
    client.setToken(result.access_token);
    setUser(result.user);
  }
}

export function SessionProvider({ children, role }: { children: React.ReactNode; role: "user" | "admin" }) {
  const client = useMemo(() => new ApiClient(), []);
  const [user, setUser] = useState<ApiUser | null>(null);
  const [ready, setReady] = useState(false);

  useEffect(() => {
    client.setOnRefreshed((accessToken, refreshedUser) => {
      applySession(client, role, { access_token: accessToken, user: refreshedUser }, setUser);
    });
    return () => client.setOnRefreshed(null);
  }, [client, role]);

  useEffect(() => {
    let cancelled = false;
    void refreshWithRetry(client)
      .then((result) => {
        if (cancelled) return;
        applySession(client, role, result, setUser);
      })
      .catch((err) => {
        if (cancelled) return;
        if (isAuthFailure(err)) {
          client.setToken(null);
          setUser(null);
        }
      })
      .finally(() => {
        if (!cancelled) setReady(true);
      });
    return () => {
      cancelled = true;
    };
  }, [client, role]);

  useEffect(() => {
    if (!user) return;
    const timer = setInterval(() => {
      client
        .refresh()
        .then((result) => {
          applySession(client, role, result, setUser);
        })
        .catch((err) => {
          if (isAuthFailure(err)) {
            client.setToken(null);
            setUser(null);
          }
        });
    }, SESSION_REFRESH_MS);
    return () => clearInterval(timer);
  }, [client, role, user]);

  const value: Session = {
    user,
    ready,
    client,
    async login(email, password) {
      const result = await client.login(email, password);
      if (result.user.role !== role) {
        await client.logout();
        throw new ApiError(403, role === "admin" ? "This console is for administrators." : "Use the admin console for this account.");
      }
      client.setToken(result.access_token);
      setUser(result.user);
    },
    async logout() {
      await client.logout().catch(() => undefined);
      client.setToken(null);
      setUser(null);
    },
  };
  return <Ctx.Provider value={value}>{children}</Ctx.Provider>;
}

export function useSession() {
  const value = useContext(Ctx);
  if (!value) throw new Error("session missing");
  return value;
}
