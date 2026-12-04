import { describe, expect, it } from "vitest";
import type { DiscussionComment } from "../types";
import {
  collapseAll,
  commentIds,
  countComments,
  flattenThread,
  isThreadPage,
  newSince,
  stepRow,
  threadPageUrl,
} from "./discussion";

function c(
  id: string,
  children: DiscussionComment[] = [],
  gone?: "deleted" | "dead",
): DiscussionComment {
  return {
    id,
    author: gone ? null : `u${id}`,
    createdAt: 1_796_000_000,
    html: gone ? "" : `<p>${id}</p>`,
    gone,
    children,
  };
}

// 1
// ├─ 2
// │  └─ 3
// └─ 4
// 5
// 6 (deleted, kept for its reply)
// └─ 7
const thread = [c("1", [c("2", [c("3")]), c("4")]), c("5"), c("6", [c("7")], "deleted")];

const ids = (rows: { comment: DiscussionComment }[]) => rows.map((r) => r.comment.id);

describe("flattenThread", () => {
  it("lists comments depth-first with their depth and ancestors", () => {
    const rows = flattenThread(thread, new Set());
    expect(ids(rows)).toEqual(["1", "2", "3", "4", "5", "6", "7"]);
    expect(rows.map((r) => r.depth)).toEqual([0, 1, 2, 1, 0, 0, 1]);
    expect(rows[2].ancestors).toEqual(["1", "2"]);
    expect(rows.every((r) => r.hidden === 0)).toBe(true);
  });

  it("hides a collapsed comment's replies and counts what it hides", () => {
    const rows = flattenThread(thread, new Set(["1"]));
    expect(ids(rows)).toEqual(["1", "5", "6", "7"]);
    // HN's count: the comment itself and its three replies.
    expect(rows[0].hidden).toBe(4);
    const leaf = flattenThread(thread, new Set(["3", "5"]));
    expect(leaf.find((r) => r.comment.id === "3")?.hidden).toBe(1);
    expect(leaf.find((r) => r.comment.id === "5")?.hidden).toBe(1);
  });

  it("collapse all leaves the top level, each with its count", () => {
    const rows = flattenThread(thread, collapseAll(thread));
    expect(ids(rows)).toEqual(["1", "5", "6"]);
    expect(rows.map((r) => r.hidden)).toEqual([4, 1, 2]);
    expect(countComments(thread)).toBe(7);
  });
});

describe("newSince", () => {
  it("marks nothing on a first visit", () => {
    expect(newSince(null, ["1", "2"]).size).toBe(0);
    expect(newSince(undefined, ["1"]).size).toBe(0);
  });

  it("marks the comments not shown last time", () => {
    expect([...newSince(["1", "2", "3"], ["1", "2", "3", "8", "9"])]).toEqual(["8", "9"]);
    // Visited before while the thread was still empty: everything is new.
    expect([...newSince([], ["1"])]).toEqual(["1"]);
    // A comment removed since then is simply gone.
    expect(newSince(["1", "2"], ["1"]).size).toBe(0);
  });

  it("never counts a deleted placeholder as new", () => {
    const all = commentIds(thread);
    expect(all).toEqual(["1", "2", "3", "4", "5", "7"]);
    expect([...newSince(["1", "2", "3", "4", "5"], all)]).toEqual(["7"]);
  });
});

describe("stepRow", () => {
  const rows = flattenThread(thread, new Set());

  it("j/k move one comment, stopping at the ends", () => {
    expect(stepRow(rows, -1, 1)).toBe(0);
    expect(stepRow(rows, 0, 1)).toBe(1);
    expect(stepRow(rows, 6, 1)).toBe(6);
    expect(stepRow(rows, 3, -1)).toBe(2);
    expect(stepRow(rows, 0, -1)).toBe(0);
    expect(stepRow(rows, -1, -1)).toBe(6);
    expect(stepRow([], -1, 1)).toBe(-1);
  });

  it("n/p move between top-level comments", () => {
    expect(stepRow(rows, 1, 1, true)).toBe(4);
    expect(stepRow(rows, 4, 1, true)).toBe(5);
    expect(stepRow(rows, 5, 1, true)).toBe(5);
    expect(stepRow(rows, 3, -1, true)).toBe(0);
    expect(stepRow(rows, -1, -1, true)).toBe(5);
  });
});

describe("isThreadPage", () => {
  const ref = { site: "hn" as const, id: "42" };
  it("is the thread's own HN page only", () => {
    expect(isThreadPage("https://news.ycombinator.com/item?id=42", ref)).toBe(true);
    expect(isThreadPage("http://News.YCombinator.com/item?id=42", ref)).toBe(true);
    expect(isThreadPage("https://news.ycombinator.com/item?id=43", ref)).toBe(false);
    expect(isThreadPage("https://example.com/item?id=42", ref)).toBe(false);
    expect(isThreadPage(null, ref)).toBe(false);
    expect(isThreadPage("not a url", ref)).toBe(false);
  });
});

describe("threadPageUrl", () => {
  it("is the HN item page, whether or not the thread loaded", () => {
    expect(threadPageUrl({ site: "hn", id: "42" })).toBe(
      "https://news.ycombinator.com/item?id=42",
    );
    expect(isThreadPage(threadPageUrl({ site: "hn", id: "7" }), { site: "hn", id: "7" })).toBe(
      true,
    );
  });
});
