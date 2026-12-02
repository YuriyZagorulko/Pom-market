"use client";

import { Desk } from "@/components/desk";

/** Authenticated shell shared with the rest of the user dashboard. */
export default function HistoricalReplayLayout({ children }: { children: React.ReactNode }) {
  return <Desk>{children}</Desk>;
}