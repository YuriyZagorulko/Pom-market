"use client";

import { Desk } from "@/components/desk";
import { useSession } from "@/lib/session";
import { HistoricalDataApp } from "@pom/historical-data-ui/historical-data-app";

export default function Page() {
  const { client } = useSession();
  return (
    <Desk>
      <HistoricalDataApp mode="admin" client={client} />
    </Desk>
  );
}