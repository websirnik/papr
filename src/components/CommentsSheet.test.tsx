// @vitest-environment jsdom
//
// The comments sheet against a real 349-comment Hacker News thread
// (src/test/hnFixture.ts), rendered in a DOM with the real virtual list:
//   1. threading — every reply sits under its parent at its depth, as in
//      HN's own tree (Algolia's nesting), indented by depth (no rails);
//   2. collapsing — the header line "author time [–]" (click or Enter) folds
//      a comment and its whole subtree to "author time [+N]", and back;
//      collapse all / expand all; surviving virtual scrolling and closing and
//      reopening the sheet;
//   3. "top-level only" — only the top level drawn, each thread behind a
//      "▸ 23 replies · 3 new" button that opens all of it; Enter, collapse
//      all / expand all, the header switch, and the setting persisting.
//
// jsdom has no layout, so the geometry the virtualizer reads is stubbed: the
// list's height (`viewportPx`), each row's height, and scrolling.

import { QueryClient, QueryClientProvider, type UseQueryResult } from "@tanstack/react-query";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { useState } from "react";
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import * as api from "../api";
import i18n from "../i18n";
import { columnX, commentIds } from "../lib/discussion";
import { useUi } from "../store";
import { hnAncestors, hnDescendants, hnPlaces, realThread } from "../test/hnFixture";
import type { DiscussionComment, DiscussionRef, DiscussionView } from "../types";
import CommentsSheet from "./CommentsSheet";

// Node's own (experimental) `localStorage` global shadows jsdom's and is
// undefined without a backing file; i18n reads it while the modules load.
vi.hoisted(() => {
  const g = globalThis as { localStorage?: Storage; jsdom?: { window: Window } };
  if (!g.localStorage && g.jsdom) {
    Object.defineProperty(globalThis, "localStorage", {
      configurable: true,
      value: g.jsdom.window.localStorage,
    });
  }
});

vi.mock("../api", () => ({
  discussionSeen: vi.fn(async () => null),
  markDiscussionSeen: vi.fn(async () => {}),
  getDiscussion: vi.fn(),
  setSetting: vi.fn(async () => {}),
  refreshTray: vi.fn(async () => {}),
}));

// ── layout stubs ──
const ROW_PX = 88;
let viewportPx = 100_000;
const heightOf = (el: Element) =>
  el.classList.contains("cs-list")
    ? viewportPx
    : el.classList.contains("cm-slot")
      ? ROW_PX
      : el.classList.contains("stage")
        ? 800
        : 0;
const scrollTops = new WeakMap<Element, number>();
const restore: (() => void)[] = [];
function stub(proto: object, key: string, desc: PropertyDescriptor) {
  const prev = Object.getOwnPropertyDescriptor(proto, key);
  Object.defineProperty(proto, key, { configurable: true, ...desc });
  restore.push(() =>
    prev ? Object.defineProperty(proto, key, prev) : Reflect.deleteProperty(proto, key),
  );
}

beforeAll(async () => {
  await i18n.changeLanguage("en");
  stub(HTMLElement.prototype, "offsetHeight", {
    get(this: HTMLElement) {
      return heightOf(this);
    },
  });
  stub(HTMLElement.prototype, "offsetWidth", { get: () => 640 });
  stub(Element.prototype, "clientHeight", {
    get(this: Element) {
      return heightOf(this);
    },
  });
  // The list scrolls over its content: the virtual list's full height.
  stub(Element.prototype, "scrollHeight", {
    get(this: Element) {
      const inner = this.classList.contains("cs-list") ? this.firstElementChild : null;
      return inner instanceof HTMLElement ? parseFloat(inner.style.height) || 0 : 0;
    },
  });
  stub(Element.prototype, "scrollTop", {
    get(this: Element) {
      return scrollTops.get(this) ?? 0;
    },
    set(this: Element, v: number) {
      scrollTops.set(this, v);
    },
  });
  // As in a browser: no event when the position doesn't change, and the
  // "scroll" event comes after the call, never inside it.
  stub(Element.prototype, "scrollTo", {
    value(this: Element, opts: ScrollToOptions) {
      const top = Math.max(0, opts.top ?? 0);
      if (top === this.scrollTop) return;
      this.scrollTop = top;
      queueMicrotask(() => this.dispatchEvent(new Event("scroll")));
    },
  });
  stub(globalThis, "ResizeObserver", {
    value: class {
      observe() {}
      unobserve() {}
      disconnect() {}
    },
    writable: true,
  });
});
afterAll(() => restore.reverse().forEach((undo) => undo()));
beforeEach(() => {
  viewportPx = 100_000; // tall enough for all 349 rows
  useUi.setState({ commentsCollapsed: {}, commentsOpenThreads: {} });
  useUi.getState().setPref({ commentReplies: "all" });
  vi.mocked(api.discussionSeen).mockResolvedValue(null);
});
afterEach(cleanup);

// ── the sheet, as the reader mounts it ──
const REF: DiscussionRef = { site: "hn", id: realThread.id };
const view: DiscussionView = { thread: realThread, fetchedAt: 1_796_000_000, refreshError: null };
const query = {
  data: view,
  isError: false,
  isFetching: false,
  refetch: vi.fn(),
} as unknown as UseQueryResult<DiscussionView>;
const noop = () => {};

function Reader() {
  const [open, setOpen] = useState(true);
  return (
    <div className="stage">
      <CommentsSheet
        threadRef={REF}
        query={query}
        open={open}
        peek
        onOpenChange={setOpen}
        onLinkClick={noop}
        onViewOnSite={noop}
        onCoverChange={noop}
      />
    </div>
  );
}
const mount = () =>
  render(
    <QueryClientProvider client={new QueryClient()}>
      <Reader />
    </QueryClientProvider>,
  );

// ── reading the DOM ──
const TOTAL = hnPlaces.size;
const TOP = realThread.comments.map((c) => c.id);
const rowsInDom = () => [...document.querySelectorAll<HTMLElement>("article.cm")];
const idsInDom = () => rowsInDom().map((el) => el.dataset.id!);
const row = (id: string) => document.querySelector<HTMLElement>(`article.cm[data-id="${id}"]`);
const head = (id: string) => row(id)!.querySelector<HTMLButtonElement>(":scope > .cm-head")!;
/** The header's "[–]" or "[+N]". */
const toggleOf = (id: string) => row(id)?.querySelector(".cm-toggle")?.textContent ?? null;
/** A top-level comment's reply button, in top-level only mode. */
const repliesOf = (id: string) =>
  row(id)?.querySelector<HTMLButtonElement>(":scope > .cm-replies") ?? null;
const current = () => document.querySelector<HTMLElement>("article.cm.current")?.dataset.id;
const switchButton = () => document.querySelector<HTMLButtonElement>(".cs-switch")!;

const byId = new Map<string, DiscussionComment>();
(function walk(list: readonly DiscussionComment[]) {
  for (const c of list) {
    byId.set(c.id, c);
    walk(c.children);
  }
})(realThread.comments);
/** HN's descendants of `id`, straight from Algolia's tree. */
const descendantsOf = (id: string) =>
  [...hnPlaces.keys()].filter((other) => hnAncestors(other).includes(id));
/** A comment at `depth` with at least `min` replies under it (one with an
 *  author: the flagged placeholder gets a test of its own). */
function pick(depth: number, min: number, skip: string[] = []): string {
  for (const [id, place] of hnPlaces) {
    if (
      place.depth === depth &&
      hnDescendants.get(id)! >= min &&
      byId.get(id)!.author &&
      !skip.includes(id)
    )
      return id;
  }
  throw new Error(`no comment at depth ${depth} with ${min}+ replies`);
}

// Each action settles before the next (async act: the list's own scrolling
// lands after the action, as in the browser).
const click = (el: Element) => act(async () => void fireEvent.click(el));
const key = (k: string) =>
  act(async () => void fireEvent.keyDown(document.activeElement ?? document.body, { key: k }));
const focus = (el: HTMLElement) => act(async () => el.focus());
/** Scroll the list to `top` and let it come to rest: the virtualizer counts
 *  a scroll as ongoing until 150ms pass without another. */
function scrollList(top: number) {
  const list = document.querySelector(".cs-list")!;
  return act(async () => {
    list.scrollTop = top;
    fireEvent.scroll(list);
    await new Promise((done) => setTimeout(done, 160));
  });
}
const listBottom = () => {
  const list = document.querySelector(".cs-list")!;
  return list.scrollHeight - list.clientHeight;
};

/** Asserts `id` is folded to its header line, "[+N]" counting the comments
 *  HN has under it, none of which are drawn. */
function expectCollapsed(id: string) {
  const below = descendantsOf(id);
  const el = row(id)!;
  expect(el.classList.contains("collapsed")).toBe(true);
  expect(toggleOf(id)).toBe(`[+${below.length}]`);
  expect(head(id).getAttribute("aria-expanded")).toBe("false");
  expect(el.querySelector(".cm-body, .cm-replies")).toBeNull();
  for (const d of below) expect(row(d)).toBeNull();
}
/** Asserts `id` is expanded: "[–]" and its text. */
function expectExpanded(id: string) {
  const el = row(id)!;
  expect(el.classList.contains("collapsed")).toBe(false);
  expect(toggleOf(id)).toBe("[–]");
  expect(head(id).getAttribute("aria-expanded")).toBe("true");
  if (byId.get(id)!.html) expect(el.querySelector(":scope > .cm-body")).not.toBeNull();
}
/** Asserts the drawn rows put each comment under its parent at its depth. */
function expectHnTree(els: HTMLElement[]) {
  const path: string[] = [];
  for (const el of els) {
    const id = el.dataset.id!;
    const depth = Number(el.getAttribute("aria-level")) - 1;
    expect(depth).toBeLessThanOrEqual(path.length); // never skips a level
    path.length = depth;
    expect({ id, parent: path.at(-1) ?? null, depth }).toEqual({ id, ...hnPlaces.get(id) });
    path.push(id);
  }
}

describe("threading", () => {
  it("nests every reply under its parent at every depth, as HN's tree has it", async () => {
    mount();
    const rows = rowsInDom();
    expect(TOTAL).toBe(349);
    expect(rows).toHaveLength(TOTAL);
    expect(new Set(idsInDom())).toEqual(new Set(hnPlaces.keys()));

    // Read the tree back off the screen: each row's level (aria-level) and
    // the row order give its parent — the nearest row above it one level up.
    expectHnTree(rows);
    let deepest = 0;
    for (const el of rows) {
      const id = el.dataset.id!;
      const depth = Number(el.getAttribute("aria-level")) - 1;
      deepest = Math.max(deepest, depth);
      // Header and text indented together, one column further than the
      // parent at any depth: 16px a level, 8px past depth 8.
      const x = parseFloat(el.style.getPropertyValue("--x"));
      expect(x).toBe(columnX(depth));
      const parent = hnPlaces.get(id)!.parent;
      if (parent) {
        const step = x - parseFloat(row(parent)!.style.getPropertyValue("--x"));
        expect(step).toBe(depth <= 8 ? 16 : 8);
      }
      // HN's header line: author, time, then the toggle.
      const parts = [...head(id).children].map((c) => c.className.split(" ")[0]);
      expect(parts.at(-1)).toBe("cm-toggle");
      expect(parts).toContain("cm-time");
    }
    expect(deepest).toBe(12);
    // Top level in HN's ranking order, as the thread lists it.
    expect(rows.filter((el) => el.getAttribute("aria-level") === "1").map((el) => el.dataset.id))
      .toEqual(TOP);
    // No depth rails.
    expect(document.querySelector(".cm-rail, .cm-main")).toBeNull();
  });

  it("keeps a flagged comment's replies under its placeholder", async () => {
    mount();
    const flagged = "50745681";
    expect(row(flagged)!.classList.contains("gone")).toBe(true);
    expect(head(flagged).textContent).toContain("[dead]");
    expect(toggleOf(flagged)).toBe("[–]");
    const below = descendantsOf(flagged);
    expect(below).toHaveLength(8);
    const ids = idsInDom();
    const at = ids.indexOf(flagged);
    expect(new Set(ids.slice(at + 1, at + 1 + below.length))).toEqual(new Set(below));
  });
});

describe("collapsing with [–] / [+N]", () => {
  it("a header click folds the comment and its subtree to one line with [+N]; again restores it", async () => {
    mount();
    const id = pick(1, 5);
    const below = descendantsOf(id);
    const parent = hnPlaces.get(id)!.parent!;
    expectExpanded(id);

    await click(head(id));
    expectCollapsed(id);
    expect(rowsInDom()).toHaveLength(TOTAL - below.length);
    expectExpanded(parent); // the rest of the thread is untouched

    await click(head(id));
    expectExpanded(id);
    expect(rowsInDom()).toHaveLength(TOTAL);
    for (const d of below) expect(row(d)).not.toBeNull();
    expect([...document.querySelectorAll(".cm-toggle")].every((t) => t.textContent === "[–]"))
      .toBe(true);
  });

  it("clicking the [–] itself toggles too; a leaf reads [+0]", async () => {
    mount();
    const id = pick(2, 2);
    await click(row(id)!.querySelector(".cm-toggle")!);
    expectCollapsed(id);
    await click(row(id)!.querySelector(".cm-toggle")!);
    expectExpanded(id);

    const leaf = [...hnDescendants].find(([c, n]) => n === 0 && hnPlaces.get(c)!.depth > 0)![0];
    await click(head(leaf));
    expectCollapsed(leaf);
    expect(toggleOf(leaf)).toBe("[+0]");
  });

  it("Enter collapses and restores the comment under the keyboard cursor", async () => {
    mount();
    const [first, second] = realThread.comments;
    await key("n");
    expect(current()).toBe(first.id);
    await key("n");
    expect(current()).toBe(second.id);
    await key("Enter");
    expectCollapsed(second.id);
    await key("Enter");
    expectExpanded(second.id);

    // j steps into the replies; Enter folds the one it is on.
    const reply = pick(1, 3);
    const ids = idsInDom();
    const above = ids[ids.indexOf(reply) - 1];
    await focus(head(above)); // Tab to the row above
    expect(current()).toBe(above);
    await key("j");
    expect(current()).toBe(reply);
    expect(document.activeElement).toBe(document.body); // the cursor moved on
    await key("Enter");
    expectCollapsed(reply);
    expectExpanded(above);
    await key("Enter");
    expectExpanded(reply);

    // Enter on a focused header is one toggle of that comment.
    await focus(head(reply));
    await key("Enter");
    expectCollapsed(reply);
    await key("Enter");
    expectExpanded(reply);
  });

  it("collapse all leaves each top-level comment at [+N]; expand all restores everything", async () => {
    mount();
    const reply = pick(2, 1);
    await click(head(reply));

    await click(screen.getByText("Collapse all"));
    expect(idsInDom()).toEqual(TOP);
    for (const id of TOP) expectCollapsed(id);
    expect(screen.queryByText("Collapse all")).toBeNull();

    await click(screen.getByText("Expand all"));
    expect(rowsInDom()).toHaveLength(TOTAL);
    expect(document.querySelector(".cm.collapsed")).toBeNull();
    expectExpanded(reply); // expand all means all, the reply folded before too
    expect(screen.getByText("Collapse all")).not.toBeNull();
  });

  it("stays collapsed when scrolled out of the virtual window and back", async () => {
    viewportPx = 600;
    mount();
    expect(rowsInDom().length).toBeLessThan(30); // virtualized: a window of rows

    const topId = idsInDom().find((id) => hnDescendants.get(id)! >= 2)!;
    await click(head(topId));
    expectCollapsed(topId);
    const total = TOTAL - descendantsOf(topId).length;

    // Far down: the collapsed row is gone from the DOM; fold one there too.
    await scrollList(ROW_PX * 200);
    expect(row(topId)).toBeNull();
    const farId = idsInDom().find(
      (id) => hnDescendants.get(id)! >= 1 && !descendantsOf(topId).includes(id),
    )!;
    expect(farId).toBeDefined();
    await click(head(farId));
    expectCollapsed(farId);
    const farTop = document.querySelector(".cs-list")!.scrollTop;

    // Back up: still collapsed, its replies still hidden.
    await scrollList(0);
    expect(row(farId)).toBeNull();
    expectCollapsed(topId);
    // The list is sized for what is drawn: one row per visible comment.
    expect(document.querySelector<HTMLElement>(".cs-inner")!.style.height).toBe(
      `${(total - descendantsOf(farId).length) * ROW_PX}px`,
    );

    // And down again.
    await scrollList(farTop);
    expect(row(topId)).toBeNull();
    expectCollapsed(farId);
  });

  it("stays collapsed through closing and reopening the sheet, and a fresh mount", async () => {
    const first = mount();
    const id = pick(1, 5);
    const other = pick(2, 2, descendantsOf(id));
    await click(head(id));
    await click(head(other));

    await key("Escape"); // hide: back to the peek bar
    expect(rowsInDom()).toHaveLength(0);
    await click(document.querySelector(".cs-peek-open")!);
    expectCollapsed(id);
    expectCollapsed(other);

    // Leaving the article unmounts the sheet; coming back mounts a new one.
    await key("x");
    first.unmount();
    mount();
    expectCollapsed(id);
    expectCollapsed(other);
    await click(head(id));
    expectExpanded(id);
    expectCollapsed(other);
  });
});

describe("top-level only", () => {
  /** "▸ 23 replies" for a top-level comment, as HN counts them. */
  const closedLabel = (id: string, fresh = 0) => {
    const n = hnDescendants.get(id)!;
    return `▸${n} ${n === 1 ? "reply" : "replies"}${fresh ? ` · ${fresh} new` : ""}`;
  };
  const withReplies = TOP.filter((id) => hnDescendants.get(id)! > 0);

  it("draws only the top level, each with a reply button counting every reply", async () => {
    mount();
    await click(switchButton());
    expect(switchButton().getAttribute("aria-checked")).toBe("true");
    expect(useUi.getState().prefs.commentReplies).toBe("top");

    expect(idsInDom()).toEqual(TOP);
    expect(rowsInDom().every((el) => el.getAttribute("aria-level") === "1")).toBe(true);
    for (const id of TOP) {
      expectExpanded(id); // each in full
      const button = repliesOf(id);
      if (hnDescendants.get(id)! > 0) {
        expect(button!.textContent).toBe(closedLabel(id));
        expect(button!.getAttribute("aria-expanded")).toBe("false");
      } else {
        expect(button).toBeNull();
      }
    }
    expect(withReplies.length).toBeGreaterThan(10);
  });

  it("adds the thread's new replies to its button", async () => {
    const thread = pick(0, 5);
    // Seen last time: everything but three of this thread's replies.
    const fresh = descendantsOf(thread).filter((id) => !byId.get(id)!.gone).slice(0, 3);
    const seen = commentIds(realThread.comments).filter((id) => !fresh.includes(id));
    vi.mocked(api.discussionSeen).mockResolvedValue(seen);
    useUi.getState().setPref({ commentReplies: "top" });
    mount();
    await waitFor(() => expect(repliesOf(thread)!.textContent).toBe(closedLabel(thread, 3)));
    for (const id of withReplies) {
      if (id !== thread) expect(repliesOf(id)!.textContent).toBe(closedLabel(id));
    }
  });

  it("a reply button opens the whole thread, [–] states kept, and hides it again", async () => {
    useUi.getState().setPref({ commentReplies: "top" });
    mount();
    const thread = pick(0, 5);
    const below = descendantsOf(thread);

    await click(repliesOf(thread)!);
    expect(repliesOf(thread)!.textContent).toBe("▾Hide replies");
    expect(repliesOf(thread)!.getAttribute("aria-expanded")).toBe("true");
    expect(rowsInDom()).toHaveLength(TOP.length + below.length);
    for (const id of below) expect(row(id)).not.toBeNull();
    expectHnTree(rowsInDom()); // all levels, each under its parent
    // Replies carry no buttons of their own.
    expect(below.some((id) => repliesOf(id))).toBe(false);

    // Fold a reply inside; hiding and reopening the thread keeps it folded.
    const reply = below.find((id) => hnDescendants.get(id)! > 0)!;
    await click(head(reply));
    expectCollapsed(reply);
    await click(repliesOf(thread)!);
    expect(idsInDom()).toEqual(TOP);
    expect(repliesOf(thread)!.textContent).toBe(closedLabel(thread));
    await click(repliesOf(thread)!);
    expectCollapsed(reply);
    expect(rowsInDom()).toHaveLength(TOP.length + below.length - descendantsOf(reply).length);
  });

  it("Enter on a top-level comment opens and closes its thread", async () => {
    useUi.getState().setPref({ commentReplies: "top" });
    mount();
    const thread = pick(0, 3);
    await focus(head(thread));
    expect(current()).toBe(thread);
    await key("Enter");
    expect(repliesOf(thread)!.getAttribute("aria-expanded")).toBe("true");
    expectExpanded(thread);
    for (const id of descendantsOf(thread)) expect(row(id)).not.toBeNull();
    // j moves into the thread; Enter on a reply is its own [–].
    await key("j");
    const reply = current()!;
    expect(hnPlaces.get(reply)!.parent).toBe(thread);
    await key("Enter");
    expect(toggleOf(reply)).toMatch(/^\[\+\d+\]$/);
    // Back on the top-level comment, Enter closes the thread.
    await key("k");
    await key("Enter");
    expect(idsInDom()).toEqual(TOP);
  });

  it("open threads stay open through virtual scrolling, closing and reopening, and a remount", async () => {
    viewportPx = 600;
    useUi.getState().setPref({ commentReplies: "top" });
    const first = mount();
    const thread = withReplies.find((id) => idsInDom().includes(id))!;
    await click(repliesOf(thread)!);
    const open = TOP.length + descendantsOf(thread).length;
    expect(document.querySelector<HTMLElement>(".cs-inner")!.style.height).toBe(
      `${open * ROW_PX}px`,
    );

    await scrollList(listBottom());
    expect(row(thread)).toBeNull(); // scrolled out of the virtual window
    await scrollList(0);
    expect(repliesOf(thread)!.textContent).toBe("▾Hide replies");
    expect(row(descendantsOf(thread)[0])).not.toBeNull();

    await key("Escape");
    expect(rowsInDom()).toHaveLength(0);
    await click(document.querySelector(".cs-peek-open")!);
    expect(repliesOf(thread)!.textContent).toBe("▾Hide replies");

    first.unmount();
    mount();
    expect(repliesOf(thread)!.textContent).toBe("▾Hide replies");
    expect(row(descendantsOf(thread)[0])).not.toBeNull();
  });

  it("collapse all closes every thread; expand all opens them all", async () => {
    useUi.getState().setPref({ commentReplies: "top" });
    mount();
    expect(screen.getByText("Expand all")).not.toBeNull(); // nothing open yet
    const thread = pick(0, 5);
    await click(repliesOf(thread)!);
    await click(head(TOP[0])); // a top-level comment folded to its line

    await click(screen.getByText("Collapse all"));
    expect(idsInDom()).toEqual(TOP);
    for (const id of TOP) expectExpanded(id); // each top-level comment in full
    for (const id of withReplies) expect(repliesOf(id)!.textContent).toBe(closedLabel(id));

    await click(screen.getByText("Expand all"));
    expect(rowsInDom()).toHaveLength(TOTAL);
    expectHnTree(rowsInDom());
    for (const id of withReplies) expect(repliesOf(id)!.textContent).toBe("▾Hide replies");
    expect(screen.getByText("Collapse all")).not.toBeNull();
  });

  it("the header switch mirrors the setting, both ways", async () => {
    mount();
    expect(switchButton().getAttribute("aria-checked")).toBe("false");
    await click(switchButton());
    expect(useUi.getState().prefs.commentReplies).toBe("top");
    expect(idsInDom()).toEqual(TOP);
    // Settings › Reading › Comment replies sets the same preference.
    await act(async () => useUi.getState().setPref({ commentReplies: "all" }));
    expect(switchButton().getAttribute("aria-checked")).toBe("false");
    expect(rowsInDom()).toHaveLength(TOTAL);
  });

  it("the setting persists across launches", async () => {
    useUi.getState().setPref({ commentReplies: "top" });
    expect(localStorage.getItem("pref.commentReplies")).toBe("top");
    vi.resetModules();
    const relaunched = await import("../store");
    expect(relaunched.useUi.getState().prefs.commentReplies).toBe("top");

    // A corrupt stored value falls back to the default.
    localStorage.setItem("pref.commentReplies", "sideways");
    vi.resetModules();
    const again = await import("../store");
    expect(again.useUi.getState().prefs.commentReplies).toBe("all");
  });
});
