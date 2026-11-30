"use client";

import Link from "next/link";
import { usePathname } from "next/navigation";

const links = [
  ["/market-data", "Markets"],
  ["/market-data/storage", "Storage"],
  ["/market-data/analytics", "Analytics"],
  ["/market-data/quality", "Data Quality"],
];

export function MarketDataNav() {
  const pathname = usePathname();
  return (
    <nav className="filters" aria-label="Market data sections">
      {links.map(([href, label]) => (
        <Link key={href} href={href} className={pathname === href ? "active" : ""}>
          {label}
        </Link>
      ))}
    </nav>
  );
}
