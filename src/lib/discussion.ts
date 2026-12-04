// Pure thread logic for the reader's comments sheet (CommentsSheet.tsx):
// flattening the nested tree into the rows the virtual list draws, collapse
// counts, the "top-level only" reply mode, keyboard stepping, and what is new
// since the last visit.

import type { DiscussionComment, DiscussionRef } from "../types";

/** One visible row of the thread list: a comment at its depth. */
export interface ThreadRow {
  comment: DiscussionComment;
  /** 0 for a top-level comment. */
  depth: number;
  /** The comment's ancestors, outermost first, its parent last: one depth
   *  rail each, and clicking a rail collapses that ancestor. */
  ancestors: string[];
  /** Collapsed: the comment shows as its header line alone, "[+N]". */
  collapsed: boolean;
  /** For a collapsed comment, how many replies it hides — all of its
   *  descendants, the N of "[+N]"; 0 when expanded. */
  hidden: number;
  /** Every reply under the comment, at any depth. */
  descendants: number;
  /** "Top-level only" mode: a top-level comment's reply button — its replies
   *  hidden ("closed", "▸ 23 replies") or shown ("open", "▾ Hide replies").
   *  null when there is no button: showing all replies, a reply, a comment
   *  without replies, or a collapsed one. */
  replies: "closed" | "open" | null;
}

/** Every comment in `comments`, replies included. */
export function countComments(comments: readonly DiscussionComment[]): number {
  let n = 0;
  for (const c of comments) n += 1 + countComments(c.children);
  return n;
}

/** The rows to draw: depth-first, a collapsed comment's replies left out.
 *  With `openThreads` ("top-level only" mode) the replies of a top-level
 *  comment are drawn only while its thread is open — then all of them,
 *  collapsed comments among them still collapsed. */
export function flattenThread(
  comments: readonly DiscussionComment[],
  collapsed: ReadonlySet<string>,
  openThreads: ReadonlySet<string> | null = null,
): ThreadRow[] {
  const rows: ThreadRow[] = [];
  const walk = (list: readonly DiscussionComment[], ancestors: string[]) => {
    for (const comment of list) {
      const isCollapsed = collapsed.has(comment.id);
      const descendants = countComments(comment.children);
      const replies =
        openThreads && ancestors.length === 0 && !isCollapsed && descendants > 0
          ? openThreads.has(comment.id)
            ? "open"
            : "closed"
          : null;
      rows.push({
        comment,
        depth: ancestors.length,
        ancestors,
        collapsed: isCollapsed,
        hidden: isCollapsed ? descendants : 0,
        descendants,
        replies,
      });
      if (!isCollapsed && replies !== "closed" && comment.children.length > 0) {
        walk(comment.children, [...ancestors, comment.id]);
      }
    }
  };
  walk(comments, []);
  return rows;
}

/** How many of `ids` are among `comments` and all their replies (the "· 3
 *  new" of a closed thread's reply button). */
export function countIn(
  comments: readonly DiscussionComment[],
  ids: ReadonlySet<string>,
): number {
  let n = 0;
  for (const c of comments) n += (ids.has(c.id) ? 1 : 0) + countIn(c.children, ids);
  return n;
}

/** Ids of the real comments in the thread (placeholders for deleted or dead
 *  comments are left out: there is nothing in them to be new). */
export function commentIds(comments: readonly DiscussionComment[]): string[] {
  const ids: string[] = [];
  const walk = (list: readonly DiscussionComment[]) => {
    for (const c of list) {
      if (!c.gone) ids.push(c.id);
      walk(c.children);
    }
  };
  walk(comments);
  return ids;
}

/** The comments that are new since the last visit: those not among the ids
 *  `seen` then. On a first visit (`seen` null) nothing is marked: every
 *  comment would be. */
export function newSince(
  seen: readonly string[] | null | undefined,
  ids: readonly string[],
): Set<string> {
  if (!seen) return new Set();
  const before = new Set(seen);
  return new Set(ids.filter((id) => !before.has(id)));
}

/** `collapsed` with comment `id` collapsed if it wasn't, expanded if it was. */
export function toggleCollapsed(collapsed: ReadonlySet<string>, id: string): Set<string> {
  const next = new Set(collapsed);
  if (next.has(id)) next.delete(id);
  else next.add(id);
  return next;
}

/** "Collapse all": every top-level comment collapsed, each then showing its
 *  "(+N)". Replies collapsed before stay so, for when their thread opens. */
export function collapseAll(
  comments: readonly DiscussionComment[],
  collapsed: ReadonlySet<string> = new Set(),
): Set<string> {
  return new Set([...collapsed, ...comments.map((c) => c.id)]);
}

/** Whether every top-level comment is collapsed (the button then offers
 *  "Expand all", which expands everything). */
export function allCollapsed(
  comments: readonly DiscussionComment[],
  collapsed: ReadonlySet<string>,
): boolean {
  return comments.length > 0 && comments.every((c) => collapsed.has(c.id));
}

/** What the sheet folds: the collapsed comments, and in "top-level only"
 *  mode (`openThreads` non-null) the top-level threads whose replies show. */
export interface Folding {
  collapsed: ReadonlySet<string>;
  openThreads: ReadonlySet<string> | null;
}

/** Whether the thread is folded as far as "Collapse all" folds it in this
 *  mode, so the button offers "Expand all": showing all replies, every
 *  top-level comment collapsed; top-level only, no thread open. */
export function isAllFolded(comments: readonly DiscussionComment[], f: Folding): boolean {
  if (!f.openThreads) return allCollapsed(comments, f.collapsed);
  const open = f.openThreads;
  return !comments.some((c) => c.children.length > 0 && open.has(c.id));
}

/** "Collapse all". Showing all replies: every top-level comment collapsed to
 *  its line, replies collapsed before kept so. Top-level only: every thread
 *  closed, each top-level comment shown in full again. */
export function foldAll(comments: readonly DiscussionComment[], f: Folding): Folding {
  if (!f.openThreads) return { collapsed: collapseAll(comments, f.collapsed), openThreads: null };
  const top = new Set(comments.map((c) => c.id));
  return {
    collapsed: new Set([...f.collapsed].filter((id) => !top.has(id))),
    openThreads: new Set(),
  };
}

/** "Expand all": every comment expanded — and in top-level only mode every
 *  thread opened. */
export function unfoldAll(comments: readonly DiscussionComment[], f: Folding): Folding {
  return {
    collapsed: new Set(),
    openThreads: f.openThreads
      ? new Set(comments.filter((c) => c.children.length > 0).map((c) => c.id))
      : null,
  };
}

/** Nesting columns: each reply level starts one column right of its parent,
 *  at every depth, header and body alike (as on HN). The first levels get a
 *  full column; deeper ones a narrow one, so a long back-and-forth keeps
 *  nesting without squeezing the text away. */
const COLUMN_PX = 16;
const NARROW_COLUMN_PX = 8;
const FULL_COLUMNS = 8;

/** Where nesting level `depth` starts, from the thread's left edge. */
export function columnX(depth: number): number {
  return depth <= FULL_COLUMNS
    ? depth * COLUMN_PX
    : FULL_COLUMNS * COLUMN_PX + (depth - FULL_COLUMNS) * NARROW_COLUMN_PX;
}

/** The row j/k (or n/p, with `topLevel`) moves to from row `from` (−1 when
 *  nothing is selected yet). Stays put at either end. */
export function stepRow(
  rows: readonly ThreadRow[],
  from: number,
  dir: 1 | -1,
  topLevel = false,
): number {
  if (rows.length === 0) return -1;
  if (from < 0) {
    // Nothing selected yet: j/n start at the top, k/p at the bottom.
    if (dir > 0) return 0;
    for (let i = rows.length - 1; i >= 0; i--) {
      if (!topLevel || rows[i].depth === 0) return i;
    }
    return -1;
  }
  for (let i = from + dir; i >= 0 && i < rows.length; i += dir) {
    if (!topLevel || rows[i].depth === 0) return i;
  }
  return from;
}

/** Whether `url` is the thread's own page, which makes the story a text post
 *  (Ask HN, Show HN without a link …): its body is the post's text from the
 *  thread, and there is no other page to extract. */
export function isThreadPage(url: string | null, ref: DiscussionRef): boolean {
  if (!url) return false;
  try {
    const u = new URL(url);
    switch (ref.site) {
      case "hn":
        return (
          u.hostname.toLowerCase() === "news.ycombinator.com" &&
          u.pathname === "/item" &&
          u.searchParams.get("id") === ref.id
        );
    }
  } catch {
    return false;
  }
  return false;
}

/** The thread's own page on its site, known from the reference alone: "View
 *  on HN" still works when the thread itself could not be loaded. */
export function threadPageUrl(ref: DiscussionRef): string {
  switch (ref.site) {
    case "hn":
      return `https://news.ycombinator.com/item?id=${encodeURIComponent(ref.id)}`;
  }
}

/** The site's name, for "View on …". */
export function siteName(ref: DiscussionRef): string {
  switch (ref.site) {
    case "hn":
      return "HN";
  }
}
