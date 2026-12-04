// @vitest-environment jsdom
//
// The comments sheet against a real 349-comment Hacker News thread
// (src/test/hnFixture.ts), rendered in a DOM with the real virtual list:
//   1. threading — every reply sits under its parent at its depth, as in
//      HN's own tree (Algolia's nesting), with one rail per ancestor;
//   2. collapsing — a header or rail click (or Enter) folds a comment and its
//      whole subtree to one line with "(+N)", and back; collapse all / expand
//      all; and the collapsed state survives virtual scrolling and closing
//      and reopening the sheet.
//
// jsdom has no layout, so the geometry the virtualizer reads is stubbed: the
// list's height (`viewportPx`), each row's height, and scrolling.

import { QueryClient, QueryClientProvider, type UseQueryResult } from "@tanstack/react-query";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { useState } from "react";
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import i18n from "../i18n";
import { columnX } from "../lib/discussion";
import { useUi } from "../store";
import { hnAncestors, hnDescendants, hnPlaces, realThread } from "../test/hnFixture";
import type { DiscussionRef, DiscussionView } from "../types";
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
  useUi.setState({ commentsCollapsed: {} });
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
const rowsInDom = () => [...document.querySelectorAll<HTMLElement>("article.cm")];
const idsInDom = () => rowsInDom().map((el) => el.dataset.id!);
const row = (id: string) => document.querySelector<HTMLElement>(`article.cm[data-id="${id}"]`);
const head = (id: string) => row(id)!.querySelector<HTMLButtonElement>(":scope > .cm-head")!;
const ownRail = (id: string) =>
  row(id)!.querySelector<HTMLButtonElement>(":scope > .cm-main > .cm-rail.own")!;
const railIn = (rowId: string, owner: string) =>
  row(rowId)!.querySelector<HTMLButtonElement>(`:scope > .cm-rail[data-owner="${owner}"]`)!;
const badge = (id: string) => row(id)?.querySelector(".cm-hidden")?.textContent ?? null;
const current = () => document.querySelector<HTMLElement>("article.cm.current")?.dataset.id;

/** HN's descendants of `id`, straight from Algolia's tree. */
const descendantsOf = (id: string) =>
  [...hnPlaces.keys()].filter((other) => hnAncestors(other).includes(id));
const authors = new Map<string, string | null>();
(function walk(list: typeof realThread.comments) {
  for (const c of list) {
    authors.set(c.id, c.author);
    walk(c.children);
  }
})(realThread.comments);
/** A comment at `depth` with at least `min` replies under it (one with an
 *  author: the flagged placeholder gets a test of its own). */
function pick(depth: number, min: number, skip: string[] = []): string {
  for (const [id, place] of hnPlaces) {
    if (
      place.depth === depth &&
      hnDescendants.get(id)! >= min &&
      authors.get(id) &&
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
function scrollList(top: number) {
  const list = document.querySelector(".cs-list")!;
  return act(async () => {
    list.scrollTop = top;
    fireEvent.scroll(list);
  });
}

/** Asserts `id` is folded to its header line, "(+N)" counting the comments
 *  HN has under it, none of which are drawn. */
function expectCollapsed(id: string) {
  const below = descendantsOf(id);
  const el = row(id)!;
  expect(el.classList.contains("collapsed")).toBe(true);
  expect(badge(id)).toBe(`(+${below.length})`);
  expect(head(id).getAttribute("aria-expanded")).toBe("false");
  expect(el.querySelector(".cm-main, .cm-body")).toBeNull();
  for (const d of below) expect(row(d)).toBeNull();
}
/** Asserts `id` is open again, with its body and (all rows being drawn) its
 *  whole subtree back under it. */
function expectExpanded(id: string) {
  const el = row(id)!;
  expect(el.classList.contains("collapsed")).toBe(false);
  expect(badge(id)).toBeNull();
  expect(head(id).getAttribute("aria-expanded")).toBe("true");
  expect(el.querySelector(":scope > .cm-main")).not.toBeNull();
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
    const path: string[] = [];
    let deepest = 0;
    for (const el of rows) {
      const id = el.dataset.id!;
      const depth = Number(el.getAttribute("aria-level")) - 1;
      expect(depth).toBeLessThanOrEqual(path.length); // never skips a level
      path.length = depth;
      expect({ id, parent: path.at(-1) ?? null, depth }).toEqual({ id, ...hnPlaces.get(id) });
      path.push(id);
      deepest = Math.max(deepest, depth);

      // One rail per ancestor, outermost first, each collapsing that
      // ancestor; then the comment's own rail beside its body.
      const rails = [...el.querySelectorAll<HTMLElement>(":scope > .cm-rail")];
      expect(rails.map((r) => r.dataset.owner)).toEqual(hnAncestors(id));
      expect(ownRail(id).dataset.owner).toBe(id);

      // Indented one column further than its parent, at any depth.
      const x = parseFloat(el.style.getPropertyValue("--x"));
      expect(x).toBe(columnX(depth));
      const parent = hnPlaces.get(id)!.parent;
      if (parent) expect(x).toBeGreaterThan(parseFloat(row(parent)!.style.getPropertyValue("--x")));
    }
    expect(deepest).toBe(12);
    // Top level in HN's ranking order, as the thread lists it.
    expect(rows.filter((el) => el.getAttribute("aria-level") === "1").map((el) => el.dataset.id))
      .toEqual(realThread.comments.map((c) => c.id));
  });

  it("keeps a flagged comment's replies under its placeholder", async () => {
    mount();
    const flagged = "50745681";
    expect(row(flagged)!.classList.contains("gone")).toBe(true);
    expect(head(flagged).textContent).toContain("[dead]");
    const below = descendantsOf(flagged);
    expect(below).toHaveLength(8);
    for (const d of below) expect(railIn(d, flagged)).not.toBeNull();
  });
});

describe("collapsing", () => {
  it("a header click folds the comment and its subtree to one line with (+N); again restores it", async () => {
    mount();
    const id = pick(1, 5);
    const below = descendantsOf(id);
    const parent = hnPlaces.get(id)!.parent!;

    await click(head(id));
    expectCollapsed(id);
    expect(rowsInDom()).toHaveLength(TOTAL - below.length);
    expectExpanded(parent); // the rest of the thread is untouched

    await click(head(id));
    expectExpanded(id);
    expect(rowsInDom()).toHaveLength(TOTAL);
    for (const d of below) expect(row(d)).not.toBeNull();
    expect(document.querySelector(".cm-hidden")).toBeNull();
  });

  it("a leaf folds too, hiding nothing: (+0)", async () => {
    mount();
    const leaf = [...hnDescendants].find(([id, n]) => n === 0 && hnPlaces.get(id)!.depth > 0)![0];
    await click(head(leaf));
    expectCollapsed(leaf);
    expect(badge(leaf)).toBe("(+0)");
  });

  it("a rail click collapses the comment it belongs to, beside its body or any reply under it", async () => {
    mount();
    // Its own rail, beside its body.
    const id = pick(1, 5);
    expect(ownRail(id).getAttribute("aria-label")).toBe(`Collapse ${authors.get(id)}'s comment`);
    await click(ownRail(id));
    expectCollapsed(id);
    await click(head(id));
    expectExpanded(id);

    // The same comment's rail as it runs beside a reply far below it.
    const deep = [...hnPlaces].find(([, p]) => p.depth === 12)![0];
    const [top, second] = hnAncestors(deep);
    await click(railIn(deep, second));
    expectCollapsed(second);
    expect(row(deep)).toBeNull();
    await click(head(second));
    expectExpanded(second);
    expect(row(deep)).not.toBeNull();

    // And the outermost rail folds the whole top-level thread.
    await click(railIn(deep, top));
    expectCollapsed(top);
    await click(head(top));
    expectExpanded(top);
    expect(rowsInDom()).toHaveLength(TOTAL);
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
    const rows = idsInDom();
    await focus(head(rows[rows.indexOf(reply) - 1])); // Tab to the row above
    expect(current()).toBe(rows[rows.indexOf(reply) - 1]);
    await key("j");
    expect(current()).toBe(reply);
    expect(document.activeElement).toBe(document.body); // the cursor moved on
    await key("Enter");
    expectCollapsed(reply);
    expectExpanded(rows[rows.indexOf(reply) - 1]);
    await key("Enter");
    expectExpanded(reply);

    // Enter on a focused header is one toggle of that comment.
    await focus(head(reply));
    await key("Enter");
    expectCollapsed(reply);
    await key("Enter");
    expectExpanded(reply);
  });

  it("collapse all leaves each top-level comment with its (+N); expand all restores everything", async () => {
    mount();
    const reply = pick(2, 1);
    await click(head(reply));

    await click(screen.getByText("Collapse all"));
    expect(idsInDom()).toEqual(realThread.comments.map((c) => c.id));
    for (const c of realThread.comments) expectCollapsed(c.id);
    expect(screen.queryByText("Collapse all")).toBeNull();

    await click(screen.getByText("Expand all"));
    expect(rowsInDom()).toHaveLength(TOTAL);
    expect(document.querySelector(".cm-hidden")).toBeNull();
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
    const farId = idsInDom().find((id) => hnDescendants.get(id)! >= 1 && !descendantsOf(topId).includes(id))!;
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
