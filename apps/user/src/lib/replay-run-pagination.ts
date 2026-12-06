/**
 * Pure helpers for the Historical Replay runs list: server-side pagination, selection and
 * deletion bookkeeping. Kept free of React so the behaviour is unit-testable.
 *
 * The server owns pagination (`GET /api/v1/historical-replay?page=&page_size=`); this module only
 * mirrors its rules so the UI can clamp pages, label ranges and keep selection consistent.
 */

export const PAGE_SIZE_OPTIONS = [10, 25, 50, 100] as const;

export const DEFAULT_PAGE_SIZE = 25;

export type ReplayPageSize = (typeof PAGE_SIZE_OPTIONS)[number];

export type ReplayPagination = {
  page: number;
  page_size: number;
  total_items: number;
  total_pages: number;
};

/** Statuses the server refuses to delete (a worker may still progress them, or they resume). */
const ACTIVE_STATUSES = new Set(["ready", "running", "paused"]);

export function isRunDeletable(status: string): boolean {
  return !ACTIVE_STATUSES.has(status);
}

export function activeRunsOnPage(statuses: readonly string[]): number {
  return statuses.filter((status) => !isRunDeletable(status)).length;
}

export function runsListQuery(page: number, pageSize: number): string {
  const params = new URLSearchParams({
    page: String(Math.max(1, Math.trunc(page))),
    page_size: String(pageSize),
  });
  return `?${params.toString()}`;
}

/**
 * Trusts the server's numbers but keeps them internally consistent when a field is missing
 * (older server, empty catalog) so the UI can never divide by zero or show page 0.
 */
export function normalizePagination(
  raw: Partial<ReplayPagination> | undefined,
  fallbackPage: number,
  fallbackPageSize: number,
): ReplayPagination {
  const pageSize =
    typeof raw?.page_size === "number" && raw.page_size > 0 ? raw.page_size : fallbackPageSize;
  const totalItems = typeof raw?.total_items === "number" && raw.total_items > 0 ? raw.total_items : 0;
  const totalPages =
    typeof raw?.total_pages === "number" && raw.total_pages >= 0
      ? raw.total_pages
      : totalItems > 0
        ? Math.ceil(totalItems / pageSize)
        : 0;
  const page = typeof raw?.page === "number" && raw.page > 0 ? raw.page : fallbackPage;
  return { page, page_size: pageSize, total_items: totalItems, total_pages: totalPages };
}

/** Highest page that still holds rows; an empty catalog reports page 1. */
export function lastValidPage(pagination: Pick<ReplayPagination, "total_items" | "page_size">): number {
  if (pagination.total_items <= 0 || pagination.page_size <= 0) return 1;
  return Math.max(1, Math.ceil(pagination.total_items / pagination.page_size));
}

export function clampPage(page: number, pagination: Pick<ReplayPagination, "total_items" | "page_size">): number {
  const last = lastValidPage(pagination);
  if (!Number.isFinite(page)) return 1;
  return Math.min(Math.max(1, Math.trunc(page)), last);
}

/** 1-based inclusive row range, e.g. `{ from: 26, to: 50 }` on page 2 at size 25 of 147. */
export function pageRange(
  page: number,
  pageSize: number,
  totalItems: number,
): { from: number; to: number } {
  if (totalItems <= 0 || pageSize <= 0) return { from: 0, to: 0 };
  const safePage = Math.max(1, page);
  const from = (safePage - 1) * pageSize + 1;
  if (from > totalItems) return { from: 0, to: 0 };
  return { from, to: Math.min(totalItems, safePage * pageSize) };
}

/** Compact page list: always first/last, a window around the current page, gaps as `null`. */
export function pageNumbers(
  current: number,
  totalPages: number,
  window = 2,
): (number | null)[] {
  if (totalPages <= 0) return [];
  const pages = new Set<number>([1, totalPages]);
  for (let page = current - window; page <= current + window; page += 1) {
    if (page >= 1 && page <= totalPages) pages.add(page);
  }
  const sorted = [...pages].sort((a, b) => a - b);
  const out: (number | null)[] = [];
  sorted.forEach((page, index) => {
    if (index > 0 && page - sorted[index - 1] > 1) out.push(null);
    out.push(page);
  });
  return out;
}

/**
 * Page to show after a deletion wiped the current page: stay put when rows remain, otherwise
 * step back to the new last page (never below 1).
 */
export function pageAfterDelete(
  page: number,
  pageSize: number,
  totalItemsAfter: number,
): number {
  return clampPage(page, { total_items: totalItemsAfter, page_size: pageSize });
}

export type RunSelection = ReadonlySet<string>;

export function toggleRunSelection(selected: RunSelection, id: string, checked?: boolean): Set<string> {
  const next = new Set(selected);
  const shouldCheck = checked ?? !next.has(id);
  if (shouldCheck) next.add(id);
  else next.delete(id);
  return next;
}

/** Select or clear every run on the page; the caller passes only visible, deletable ids. */
export function setPageSelection(
  selected: RunSelection,
  pageIds: readonly string[],
  checked: boolean,
): Set<string> {
  const next = new Set(selected);
  for (const id of pageIds) {
    if (checked) next.add(id);
    else next.delete(id);
  }
  return next;
}

export type PageSelectionState = "all" | "some" | "none";

export function pageSelectionState(selected: RunSelection, pageIds: readonly string[]): PageSelectionState {
  if (pageIds.length === 0) return "none";
  const picked = pageIds.filter((id) => selected.has(id)).length;
  if (picked === 0) return "none";
  return picked === pageIds.length ? "all" : "some";
}

/** Selection count for the toolbar; ids from other pages are never counted as selected here. */
export function selectedCount(selected: RunSelection): number {
  return selected.size;
}

export function selectedIds(selected: RunSelection): string[] {
  return [...selected];
}

// ---- Deletion result shaping -------------------------------------------------------------

export type ReplayDeleteRejection = {
  id: string;
  reason: string;
  status?: string;
  message: string;
};

export type ReplayBulkDeleteResult = {
  requested?: number;
  max_batch?: number;
  deleted?: string[];
  rejected?: ReplayDeleteRejection[];
  invalid?: string[];
  duplicates?: number;
};

export type DeleteFeedback = {
  deletedCount: number;
  rejectedCount: number;
  message: string;
  /** True when at least one record could not be removed (drives the warning style). */
  partial: boolean;
};

/**
 * Turns the bulk-delete response into a single human sentence. Rejections are always surfaced:
 * an active run is named with the reason "stop it first", never silently skipped.
 */
export function summarizeDeleteResult(result: ReplayBulkDeleteResult | undefined): DeleteFeedback {
  const deleted = result?.deleted?.length ?? 0;
  const rejected = result?.rejected ?? [];
  const rejectedCount = rejected.length;
  if (rejectedCount === 0) {
    return {
      deletedCount: deleted,
      rejectedCount: 0,
      partial: false,
      message:
        deleted === 1
          ? "Replay deleted. Its run-specific results and artifacts were removed."
          : `${deleted} replays deleted. Their run-specific results and artifacts were removed.`,
    };
  }
  const details = rejected
    .slice(0, 3)
    .map((row) => `${row.id.slice(0, 8)} — ${row.message}`)
    .join("; ");
  const more = rejectedCount > 3 ? ` (+${rejectedCount - 3} more)` : "";
  return {
    deletedCount: deleted,
    rejectedCount,
    partial: true,
    message:
      deleted > 0
        ? `${deleted} deleted, ${rejectedCount} not deleted: ${details}${more}`
        : `Nothing deleted: ${details}${more}`,
  };
}

export const DELETE_ONE_CONFIRM =
  "Delete this Replay? Its run-specific results and artifacts will be permanently removed. " +
  "Original Historical Capture data will remain untouched.";

export function deleteManyConfirm(count: number): string {
  return (
    `Delete ${count} selected Replay run${count === 1 ? "" : "s"}? This action cannot be undone. ` +
    "Shared Historical Capture data will not be deleted."
  );
}

