"use client";

import { Desk, useResource } from "@/components/desk";
import Link from "next/link";

export default function Page() {
  const storage = useResource<Record<string, unknown>>("/api/v1/historical-data/storage");
  return (
    <Desk>
      <h1>Storage</h1>
      <p><Link href="/historical-data">← Historical Market Data</Link></p>
      <pre className="panel">{JSON.stringify(storage.data, null, 2)}</pre>
    </Desk>
  );
}