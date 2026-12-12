/** Sidebar route matching for tests and {@link Desk}. */

export type NavItem = { href: string; label: string; icon: string };

export const mainLinks: NavItem[] = [
  { href: "/", label: "Overview", icon: "◉" },
  { href: "/accounts", label: "Accounts", icon: "◇" },
  { href: "/traders", label: "Leaders", icon: "◎" },
  { href: "/strategies", label: "Copy Strategies", icon: "⟡" },
  { href: "/trades", label: "Leader Trades", icon: "↗" },
  { href: "/trading", label: "Trading", icon: "⇄" },
  { href: "/control-center", label: "Control Center", icon: "⏻" },
  { href: "/residuals", label: "Residuals", icon: "⚑" },
  { href: "/gdsm", label: "GDSM", icon: "⊞" },
  { href: "/backtesting", label: "Backtesting", icon: "▤" },
  { href: "/historical-replay", label: "Historical Replay", icon: "⏵" },
  { href: "/strategy-lab", label: "Strategy Lab", icon: "⚗" },
  { href: "/settings", label: "Settings", icon: "⚙" },
];

export const advancedLinks: NavItem[] = [
  { href: "/activity", label: "Activity log", icon: "≡" },
  { href: "/decisions", label: "Decisions", icon: "?" },
  { href: "/historical-data", label: "Historical Data", icon: "◫" },
  { href: "/risk", label: "Risk overview", icon: "!" },
];

export function pathMatches(pathname: string, href: string): boolean {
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

export function isAdvancedActive(pathname: string): boolean {
  return advancedLinks.some((link) => pathMatches(pathname, link.href));
}