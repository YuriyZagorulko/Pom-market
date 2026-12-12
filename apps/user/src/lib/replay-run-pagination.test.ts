import { describe, expect, it } from "vitest";
import {
  activeRunsOnPage,
  clampPage,
  DEFAULT_PAGE_SIZE,
  deleteManyConfirm,
  DELETE_ONE_CONFIRM,
  isRunDeletable,
  lastValidPage,
  normalizePagination,
  pageAfterDelete,
  pageNumbers,
  pageRange,
  pageSelectionState,
  runsListQuery,
  selectedCount,
  selectedIds,
  setPageSelection,
  summarizeDeleteResult,
  toggleRunSelection,
} from "./replay-run-pagination";

describe("runs list pagination", () => {
  it("builds the query string the server expects", () => {
    expect(runsListQuery(3, 50)).toBe("?page=3&page_size=50");
    expect(runsListQuery(0, 25)).toBe("?page=1&page_size=25");
  });

  it("keeps a consistent pagination object when fields are missing", () => {
    expect(normalizePagination({ total_items: 147, page_size: 25 }, 2, 25)).toEqual({
      page: 2,
      page_size: 25,
      total_items: 147,
      total_pages: 6,
    });
    expect(normalizePagination(undefined, 1, DEFAULT_PAGE_SIZE)).toEqual({
      page: 1,
      page_size: DEFAULT_PAGE_SIZE,
      total_items: 0,
      total_pages: 0,
    });
  });

  it("forgets stale page numbers when filters shrink the result set", () => {
    // Server reported 12 pages before the filter; after the refresh only 3 runs remain.
    expect(clampPage(9, { total_items: 3, page_size: 25 })).toBe(1);
    expect(clampPage(2, { total_items: 40, page_size: 25 })).toBe(2);
    expect(clampPage(0, { total_items: 40, page_size: 25 })).toBe(1);
  });

  it("computes the last valid page", () => {
    expect(lastValidPage({ total_items: 0, page_size: 25 })).toBe(1);
    expect(lastValidPage({ total_items: 25, page_size: 25 })).toBe(1);
    expect(lastValidPage({ total_items: 26, page_size: 25 })).toBe(2);
    expect(lastValidPage({ total_items: 147, page_size: 25 })).toBe(6);
  });

  it("labels the visible row range", () => {
    expect(pageRange(1, 25, 147)).toEqual({ from: 1, to: 25 });
    expect(pageRange(2, 25, 147)).toEqual({ from: 26, to: 50 });
    expect(pageRange(6, 25, 147)).toEqual({ from: 126, to: 147 });
    expect(pageRange(9, 25, 147)).toEqual({ from: 0, to: 0 });
    expect(pageRange(1, 25, 0)).toEqual({ from: 0, to: 0 });
  });

  it("collapses long page lists but always keeps first and last", () => {
    expect(pageNumbers(1, 6)).toEqual([1, 2, 3, null, 6]);
    expect(pageNumbers(3, 6)).toEqual([1, 2, 3, 4, 5, 6]);
    expect(pageNumbers(9, 12)).toEqual([1, null, 7, 8, 9, 10, 11, 12]);
    expect(pageNumbers(1, 0)).toEqual([]);
  });

  it("steps back a page when a deletion empties the current page", () => {
    expect(pageAfterDelete(3, 25, 50)).toBe(2);
    expect(pageAfterDelete(2, 25, 51)).toBe(2);
    expect(pageAfterDelete(1, 25, 0)).toBe(1);
  });
});

describe("run selection", () => {
  it("protects active runs from selection and deletion", () => {
    expect(isRunDeletable("completed")).toBe(true);
    expect(isRunDeletable("failed")).toBe(true);
    expect(isRunDeletable("draft")).toBe(true);
    expect(isRunDeletable("stopped")).toBe(true);
    expect(isRunDeletable("running")).toBe(false);
    expect(isRunDeletable("paused")).toBe(false);
    expect(isRunDeletable("ready")).toBe(false);
    expect(activeRunsOnPage(["completed", "running", "paused"])).toBe(2);
  });

  it("toggles a single run on and off", () => {
    let selected = new Set<string>();
    selected = toggleRunSelection(selected, "run-a");
    expect(selectedCount(selected)).toBe(1);
    selected = toggleRunSelection(selected, "run-b");
    expect(selectedIds(selected).sort()).toEqual(["run-a", "run-b"]);
    selected = toggleRunSelection(selected, "run-a", false);
    expect(selectedIds(selected)).toEqual(["run-b"]);
  });

  it("selects all visible rows without touching other pages", () => {
    const pageTwo = ["run-3", "run-4"];
    let selected = new Set<string>(["run-1", "run-2"]);
    selected = setPageSelection(selected, pageTwo, true);
    expect(selectedCount(selected)).toBe(4);
    selected = setPageSelection(selected, pageTwo, false);
    expect(selectedIds(selected).sort()).toEqual(["run-1", "run-2"]);
  });

  it("reports tri-state header state", () => {
    const page = ["a", "b"];
    expect(pageSelectionState(new Set(), page)).toBe("none");
    expect(pageSelectionState(new Set(["a"]), page)).toBe("some");
    expect(pageSelectionState(new Set(["a", "b"]), page)).toBe("all");
    expect(pageSelectionState(new Set(["a"]), [])).toBe("none");
  });
});

describe("deletion feedback", () => {
  it("summarises a fully successful deletion", () => {
    const one = summarizeDeleteResult({ deleted: ["a"] });
    expect(one).toMatchObject({ deletedCount: 1, rejectedCount: 0, partial: false });
    expect(one.message).toMatch(/results and artifacts were removed/i);

    const many = summarizeDeleteResult({ deleted: ["a", "b"] });
    expect(many.message).toMatch(/^2 replays deleted/);
  });

  it("explains why some runs were not deleted", () => {
    const feedback = summarizeDeleteResult({
      deleted: ["a"],
      rejected: [
        {
          id: "bbbbbbbb-1",
          reason: "active",
          status: "running",
          message: "replay is running; stop it before deleting",
        },
      ],
    });
    expect(feedback.partial).toBe(true);
    expect(feedback.message).toContain("1 deleted, 1 not deleted");
    expect(feedback.message).toContain("stop it before deleting");
  });

  it("reports a total failure without pretending anything was removed", () => {
    const feedback = summarizeDeleteResult({
      deleted: [],
      rejected: [{ id: "cccccccc-1", reason: "not_found", message: "replay not found" }],
    });
    expect(feedback.partial).toBe(true);
    expect(feedback.message).toMatch(/^Nothing deleted/);
  });

  it("states the consequences in the confirmations", () => {
    expect(DELETE_ONE_CONFIRM).toMatch(/Historical Capture data will remain untouched/);
    expect(deleteManyConfirm(5)).toContain("Delete 5 selected Replay runs?");
    expect(deleteManyConfirm(5)).toMatch(/Shared Historical Capture data will not be deleted/);
    expect(deleteManyConfirm(1)).toContain("Delete 1 selected Replay run?");
  });
});
