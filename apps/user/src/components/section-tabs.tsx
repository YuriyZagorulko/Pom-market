"use client";

import Link from "next/link";

export type SectionTab = { id: string; label: string };

export function SectionTabs({
  basePath,
  tabs,
  active,
  param = "tab",
}: {
  basePath: string;
  tabs: SectionTab[];
  active: string;
  param?: string;
}) {
  return (
    <nav className="section-tabs" aria-label="Section">
      {tabs.map((tab) => {
        const href = tab.id === tabs[0]?.id ? basePath : `${basePath}?${param}=${encodeURIComponent(tab.id)}`;
        const isActive = active === tab.id;
        return (
          <Link key={tab.id} href={href} className={isActive ? "active" : ""} aria-current={isActive ? "page" : undefined}>
            {tab.label}
          </Link>
        );
      })}
    </nav>
  );
}