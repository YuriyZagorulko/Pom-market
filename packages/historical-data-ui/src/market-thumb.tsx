"use client";

import { useMemo, useState } from "react";

export function MarketThumb({ label, imageUrl }: { label: string; imageUrl?: string | null }) {
  const [failed, setFailed] = useState(false);

  const initials = useMemo(() => {
    const t = label.trim();
    if (!t) return "?";
    const parts = t.split(/\s+/).filter(Boolean);
    if (parts.length >= 2) {
      return (parts[0][0] + parts[1][0]).toUpperCase();
    }
    return t.slice(0, 2).toUpperCase();
  }, [label]);

  const src = imageUrl?.trim();
  const showImage = Boolean(src) && !failed;

  return (
    <span className="hd-market-thumb" aria-hidden>
      {showImage ? (
        <img src={src} alt="" loading="lazy" decoding="async" onError={() => setFailed(true)} />
      ) : (
        initials
      )}
    </span>
  );
}