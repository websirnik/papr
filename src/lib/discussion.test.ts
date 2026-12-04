import { describe, expect, it } from "vitest";
import { hnAncestors, hnDescendants, hnPlaces, realThread } from "../test/hnFixture";
import type { DiscussionComment } from "../types";
import {
  allCollapsed,
  collapseAll,
  columnX,
  commentIds,
  countComments,
  countIn,
  flattenThread,
  foldAll,
  isAllFolded,
  isThreadPage,
  newSince,
  stepRow,
  threadPageUrl,
  toggleCollapsed,
  unfoldAll,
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
    expect(rows.every((r) => !r.collapsed && r.hidden === 0 && r.replies === null)).toBe(true);
    expect(rows.map((r) => r.descendants)).toEqual([3, 1, 0, 0, 0, 1, 0]);
  });

  it("hides a collapsed comment's whole subtree and counts its descendants", () => {
    const rows = flattenThread(thread, new Set(["1"]));
    expect(ids(rows)).toEqual(["1", "5", "6", "7"]);
    expect(rows[0].collapsed).toBe(true);
    // "[+3]": 2, 3 and 4 are hidden under it.
    expect(rows[0].hidden).toBe(3);
    // A collapsed reply hides its own subtree only.
    const mid = flattenThread(thread, new Set(["2"]));
    expect(ids(mid)).toEqual(["1", "2", "4", "5", "6", "7"]);
    expect(mid[1].hidden).toBe(1);
    // A collapsed leaf folds to its header line, hiding nothing: "[+0]".
    const leaf = flattenThread(thread, new Set(["3", "5"]));
    expect(leaf.find((r) => r.comment.id === "3")).toMatchObject({ collapsed: true, hidden: 0 });
    expect(leaf.find((r) => r.comment.id === "5")).toMatchObject({ collapsed: true, hidden: 0 });
  });

  it("collapse all leaves the top level, each with its count", () => {
    const rows = flattenThread(thread, collapseAll(thread));
    expect(ids(rows)).toEqual(["1", "5", "6"]);
    expect(rows.map((r) => r.hidden)).toEqual([3, 0, 1]);
    expect(countComments(thread)).toBe(7);
  });
});

describe("collapsing", () => {
  it("toggling collapses, then restores, without touching the others", () => {
    const one = toggleCollapsed(new Set(["5"]), "1");
    expect([...one].sort()).toEqual(["1", "5"]);
    expect([...toggleCollapsed(one, "1")]).toEqual(["5"]);
    // The set passed in is left alone (it lives in the store).
    const before = new Set(["2"]);
    toggleCollapsed(before, "2");
    expect([...before]).toEqual(["2"]);
  });

  it("collapse all keeps replies collapsed before; expand all is the empty set", () => {
    const all = collapseAll(thread, new Set(["2"]));
    expect([...all].sort()).toEqual(["1", "2", "5", "6"]);
    expect(allCollapsed(thread, all)).toBe(true);
    expect(allCollapsed(thread, new Set(["1", "5"]))).toBe(false);
    expect(allCollapsed([], new Set())).toBe(false);
    // Expanding the top level brings back the reply as it was left: collapsed.
    const rows = flattenThread(thread, toggleCollapsed(all, "1"));
    expect(ids(rows)).toEqual(["1", "2", "4", "5", "6"]);
  });
});

describe("top-level only", () => {
  it("draws the top level alone, each thread behind its reply button", () => {
    const rows = flattenThread(thread, new Set(), new Set());
    expect(ids(rows)).toEqual(["1", "5", "6"]);
    // "▸ 3 replies" counts every reply, not just the direct ones.
    expect(rows.map((r) => [r.replies, r.descendants])).toEqual([
      ["closed", 3],
      [null, 0],
      ["closed", 1],
    ]);
  });

  it("an open thread shows all its replies, collapsed ones still collapsed", () => {
    const open = flattenThread(thread, new Set(), new Set(["1"]));
    expect(ids(open)).toEqual(["1", "2", "3", "4", "5", "6"]);
    expect(open[0].replies).toBe("open");
    expect(open.slice(1, 4).every((r) => r.replies === null)).toBe(true);
    const folded = flattenThread(thread, new Set(["2"]), new Set(["1"]));
    expect(ids(folded)).toEqual(["1", "2", "4", "5", "6"]);
    expect(folded[1]).toMatchObject({ collapsed: true, hidden: 1 });
  });

  it("a collapsed top-level comment is its [+N] line, no button", () => {
    const rows = flattenThread(thread, new Set(["1"]), new Set(["1"]));
    expect(ids(rows)).toEqual(["1", "5", "6"]);
    expect(rows[0]).toMatchObject({ collapsed: true, hidden: 3, replies: null });
  });

  it("counts the new replies in a thread", () => {
    expect(countIn(thread[0].children, new Set(["3", "4", "5"]))).toBe(2);
    expect(countIn(thread, new Set())).toBe(0);
  });
});

describe("collapse all / expand all", () => {
  it("showing all replies: folds the top level, then expands everything", () => {
    const f = { collapsed: new Set(["3"]), openThreads: null };
    expect(isAllFolded(thread, f)).toBe(false);
    const folded = foldAll(thread, f);
    expect([...folded.collapsed].sort()).toEqual(["1", "3", "5", "6"]);
    expect(folded.openThreads).toBeNull();
    expect(isAllFolded(thread, folded)).toBe(true);
    const all = unfoldAll(thread, folded);
    expect(all.collapsed.size).toBe(0);
    expect(all.openThreads).toBeNull();
  });

  it("top-level only: closes every thread, then opens every thread", () => {
    const f = { collapsed: new Set(["1", "3"]), openThreads: new Set(["6"]) };
    expect(isAllFolded(thread, f)).toBe(false);
    const folded = foldAll(thread, f);
    // Every top-level comment readable again; replies keep their state.
    expect([...folded.collapsed]).toEqual(["3"]);
    expect(folded.openThreads!.size).toBe(0);
    expect(isAllFolded(thread, folded)).toBe(true);
    expect(ids(flattenThread(thread, folded.collapsed, folded.openThreads))).toEqual(["1", "5", "6"]);
    const all = unfoldAll(thread, folded);
    expect([...all.openThreads!].sort()).toEqual(["1", "6"]);
    expect(all.collapsed.size).toBe(0);
    expect(flattenThread(thread, all.collapsed, all.openThreads)).toHaveLength(7);
  });
});

describe("columns", () => {
  it("indent every depth one step further than its parent", () => {
    let prev = -1;
    for (let depth = 0; depth <= 40; depth++) {
      expect(columnX(depth)).toBeGreaterThan(prev);
      // 16px a level to depth 8, then 8px.
      if (depth > 0) expect(columnX(depth) - prev).toBe(depth <= 8 ? 16 : 8);
      prev = columnX(depth);
    }
    expect(columnX(0)).toBe(0);
  });
});

// Acceptance (1), at the data level: the rows the sheet draws for a real
// 349-comment HN thread put every comment under its parent at its depth in
// HN's tree, as Algolia nests it.
describe("a real HN thread", () => {
  const rows = flattenThread(realThread.comments, new Set());

  it("is the 100+ comment thread the tests are about", () => {
    expect(hnPlaces.size).toBe(349);
    expect(Math.max(...[...hnPlaces.values()].map((p) => p.depth))).toBe(12);
    expect(rows).toHaveLength(349);
    expect(countComments(realThread.comments)).toBe(349);
  });

  it("puts every comment under its parent, at its depth", () => {
    expect(new Set(ids(rows))).toEqual(new Set(hnPlaces.keys()));
    for (const row of rows) {
      const place = hnPlaces.get(row.comment.id)!;
      expect({ id: row.comment.id, parent: row.ancestors.at(-1) ?? null, depth: row.depth }).toEqual(
        { id: row.comment.id, ...place },
      );
      expect(row.ancestors).toEqual(hnAncestors(row.comment.id));
    }
  });

  it("draws each reply after its parent, inside the parent's run of rows", () => {
    // Depth-first order: from a comment until the next row at its depth or
    // shallower, every row is one of its descendants.
    rows.forEach((row, i) => {
      let j = i + 1;
      while (j < rows.length && rows[j].depth > row.depth) {
        expect(rows[j].ancestors).toContain(row.comment.id);
        j++;
      }
      expect(j - i - 1).toBe(hnDescendants.get(row.comment.id));
    });
  });

  it("top-level only lists its top level, and with every thread open the same tree", () => {
    const top = flattenThread(realThread.comments, new Set(), new Set());
    expect(ids(top)).toEqual(realThread.comments.map((c) => c.id));
    for (const row of top) {
      expect(row.descendants).toBe(hnDescendants.get(row.comment.id));
      expect(row.replies).toBe(row.descendants > 0 ? "closed" : null);
    }
    const all = unfoldAll(realThread.comments, { collapsed: new Set(), openThreads: new Set() });
    const open = flattenThread(realThread.comments, all.collapsed, all.openThreads);
    expect(open.map((r) => [r.comment.id, r.depth, r.ancestors.at(-1) ?? null])).toEqual(
      rows.map((r) => [r.comment.id, r.depth, r.ancestors.at(-1) ?? null]),
    );
  });

  it("collapsing any comment hides exactly its descendants, and says how many", () => {
    for (const row of rows) {
      const id = row.comment.id;
      const folded = flattenThread(realThread.comments, new Set([id]));
      const self = folded.find((r) => r.comment.id === id)!;
      expect(self.collapsed).toBe(true);
      expect(self.hidden).toBe(hnDescendants.get(id));
      expect(folded).toHaveLength(349 - hnDescendants.get(id)!);
      expect(folded.some((r) => r.ancestors.includes(id))).toBe(false);
    }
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
