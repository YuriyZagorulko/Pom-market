export function errorText(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

/** Operator-facing copy when the markets catalog cannot resolve the capture directory. */
export function formatCatalogLoadError(err: unknown): string {
  const raw = errorText(err).trim();
  if (/CLOB_CAPTURE_DATA_DIR/i.test(raw) && /required/i.test(raw)) {
    return "The markets catalog could not be loaded because CLOB_CAPTURE_DATA_DIR is not configured on the API. Set that environment variable and retry. Recording status is independent and remains available.";
  }
  return raw || "The markets catalog could not be loaded.";
}
