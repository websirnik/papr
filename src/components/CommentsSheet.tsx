// The reader's comments sheet: a discussion thread (Hacker News for now, see
// crates/papr-core/src/discussion) in a bottom sheet over the reading area.
//
// Closed, it is a slim peek bar (count, points, what's new, "View on HN") —
// unless Settings turns that off. Opened (click, drag, or `c`), it rises to
// the last height it was left at and can be dragged anywhere up to the full
// reading area; × or Esc settles it back to the bar. The reader keeps
// scrolling underneath: the sheet sets its height on the stage as `--sheet-h`,
// which the stage reserves below the article and beneath the in-app web view
// (set directly, so a drag doesn't re-render the reader every frame); the web
// view is hidden when the sheet covers everything (`onCoverChange`).
//
// The thread reads like Hacker News: each comment indented by its depth, a
// header line "author time [–]" in one muted meta colour, then the text.
// Clicking the header (or Enter) collapses the comment and its whole subtree
// to that line, reading "[+N]" with N the replies it hides. In "top-level
// only" mode (Settings › Reading › Comment replies, mirrored by the header's
// switch) only the top-level comments show, each with a "▸ 23 replies" button
// that opens its whole thread.
//
// The thread is virtualized (threads of 500+ comments are common): the tree
// is flattened into rows (lib/discussion.ts), hidden replies left out.
// Collapsed comments and open threads are kept per thread for the session
// (store `commentsCollapsed`, `commentsOpenThreads`), so scrolling them out of
// the virtual window, closing the sheet or leaving the article keeps them.
// Read-only: no voting, replying or HN login.

import { useQuery, useQueryClient, type UseQueryResult } from "@tanstack/react-query";
import { useVirtualizer } from "@tanstack/react-virtual";
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import * as api from "../api";
import { COMMENTS_HEIGHT, useUi } from "../store";
import { relTime } from "../lib/feedMeta";
import {
  columnX,
  commentIds,
  countIn,
  flattenThread,
  foldAll,
  isAllFolded,
  newSince,
  siteName,
  stepRow,
  threadPageUrl,
  toggleCollapsed,
  unfoldAll,
  type Folding,
  type ThreadRow,
} from "../lib/discussion";
import { reportError } from "../toast";
import type { DiscussionRef, DiscussionView } from "../types";
import Icon from "./Icon";

/** Height of the closed sheet's peek bar. */
export const PEEK_PX = 40;
const NONE: ReadonlySet<string> = new Set();
/** Overlays that own the keyboard: the sheet's keys stay out of their way
 *  (the same list App's global shortcuts defer to). */
const OVERLAYS =
  ".cp-backdrop, .settings-backdrop, .modal-backdrop, .ctx-menu, .tag-picker, .hl-popover, .hl-toolbar, .lightbox";

interface Props {
  threadRef: DiscussionRef;
  query: UseQueryResult<DiscussionView>;
  open: boolean;
  /** Show the peek bar while closed. */
  peek: boolean;
  onOpenChange: (open: boolean) => void;
  /** Click handler for links in comment bodies ("Open links in"). */
  onLinkClick: (e: React.MouseEvent) => void;
  /** "View on HN": the thread's page, routed like any other link. */
  onViewOnSite: (url: string, e: React.MouseEvent) => void;
  /** The sheet covers the whole reading area (or no longer does): the
   *  in-app web view, which floats above the page, must hide meanwhile. */
  onCoverChange: (full: boolean) => void;
}

const isoOf = (unix: number | null) =>
  unix == null ? null : new Date(unix * 1000).toISOString();

export default function CommentsSheet({
  threadRef,
  query,
  open,
  peek,
  onOpenChange,
  onLinkClick,
  onViewOnSite,
  onCoverChange,
}: Props) {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const heightFrac = useUi((s) => s.commentsHeight);
  const setHeightFrac = useUi((s) => s.setCommentsHeight);
  const view = query.data;
  const thread = view?.thread;

  // ── geometry: the reading area's height, the sheet's, and dragging ──
  const rootRef = useRef<HTMLDivElement>(null);
  const [stageH, setStageH] = useState(0);
  useLayoutEffect(() => {
    const stage = rootRef.current?.parentElement;
    if (!stage) return;
    const measure = () => setStageH(stage.clientHeight);
    measure();
    const ro = new ResizeObserver(measure);
    ro.observe(stage);
    return () => ro.disconnect();
  }, []);
  const [dragPx, setDragPx] = useState<number | null>(null);
  // The drag in progress: where it started, and the height it shows now (kept
  // here, not read back from state, so the release settles on exactly that).
  const dragRef = useRef<{ startY: number; startPx: number; px: number; moved: boolean } | null>(
    null,
  );
  // A drag that ends on the peek bar must not also count as a click on it.
  const suppressClickRef = useRef(false);
  const minOpenPx = Math.max(PEEK_PX * 3, stageH * COMMENTS_HEIGHT.min);
  const openPx = Math.round(Math.min(stageH, Math.max(minOpenPx, heightFrac * stageH)));
  const restPx = open ? openPx : peek ? PEEK_PX : 0;
  const px = dragPx ?? restPx;
  const full = stageH > 0 && px >= stageH - 2;

  useLayoutEffect(() => {
    rootRef.current?.parentElement?.style.setProperty("--sheet-h", `${px}px`);
  }, [px]);
  useEffect(() => {
    const stage = rootRef.current?.parentElement;
    return () => {
      stage?.style.removeProperty("--sheet-h");
    };
  }, []);
  useEffect(() => {
    onCoverChange(full);
  }, [full, onCoverChange]);
  useEffect(() => () => onCoverChange(false), [onCoverChange]);

  // A press becomes a drag only once it moves; until then it stays a plain
  // click (pointer capture would retarget the click away from the button).
  // A drag always ends — on release, on a lost capture, or on the first move
  // that finds the button already up — so the sheet never stays stuck at a
  // half-dragged height.
  const finishDrag = (commit: boolean) => {
    const d = dragRef.current;
    dragRef.current = null;
    setDragPx(null);
    if (!d?.moved || !commit) return;
    suppressClickRef.current = true;
    window.setTimeout(() => (suppressClickRef.current = false), 0);
    // Dragged down past the minimum: back to the peek bar. Near the top:
    // full height. Anywhere else: stays there, remembered.
    if (d.px < minOpenPx) {
      onOpenChange(false);
      return;
    }
    setHeightFrac(d.px >= stageH * 0.94 ? 1 : d.px / stageH);
    if (!open) onOpenChange(true);
  };
  const onPointerDown = (e: React.PointerEvent<HTMLDivElement>) => {
    if (e.button !== 0 || stageH === 0) return;
    if ((e.target as HTMLElement).closest("[data-nodrag]")) return;
    dragRef.current = { startY: e.clientY, startPx: px, px, moved: false };
  };
  const onPointerMove = (e: React.PointerEvent<HTMLDivElement>) => {
    const d = dragRef.current;
    if (!d) return;
    if (e.buttons === 0) {
      // Released somewhere the release never reached us.
      finishDrag(true);
      return;
    }
    const dy = d.startY - e.clientY;
    if (!d.moved) {
      if (Math.abs(dy) < 4) return;
      d.moved = true;
      e.currentTarget.setPointerCapture(e.pointerId);
      // WebKit anchors a text selection at the nearest selectable text even
      // when the press was on the (unselectable) handle; a drag selects
      // nothing.
      window.getSelection()?.removeAllRanges();
    }
    d.px = Math.min(stageH, Math.max(PEEK_PX, d.startPx + dy));
    setDragPx(d.px);
  };
  const onPointerUp = (e: React.PointerEvent<HTMLDivElement>) => {
    if (e.currentTarget.hasPointerCapture(e.pointerId)) {
      e.currentTarget.releasePointerCapture(e.pointerId);
    }
    finishDrag(true);
  };
  const dragHandlers = {
    // No text selection starts from the handle (see onPointerMove).
    onMouseDown: (e: React.MouseEvent) => {
      if (e.button === 0 && !(e.target as HTMLElement).closest("[data-nodrag]")) {
        e.preventDefault();
      }
    },
    onPointerDown,
    onPointerMove,
    onPointerUp,
    onPointerCancel: () => finishDrag(false),
    onLostPointerCapture: () => {
      if (dragRef.current?.moved) finishDrag(true);
    },
  };

  // ── what's new since the last visit ──
  // The ids seen on earlier visits, read once per mount (the reader keys the
  // sheet by article): marking this visit seen must not clear today's marks.
  const seen = useQuery({
    queryKey: ["discussion-seen", threadRef.site, threadRef.id],
    queryFn: () => api.discussionSeen(threadRef.site, threadRef.id),
    staleTime: Infinity,
    gcTime: 0,
  });
  const ids = useMemo(() => (thread ? commentIds(thread.comments) : []), [thread]);
  const newIds = useMemo(
    () => (seen.isSuccess ? newSince(seen.data, ids) : new Set<string>()),
    [seen.isSuccess, seen.data, ids],
  );
  // Opening the sheet is the visit: what it shows counts as seen next time.
  const markedRef = useRef<string | null>(null);
  useEffect(() => {
    if (!open || !view || !seen.isSuccess) return;
    const key = `${view.fetchedAt}:${ids.length}`;
    if (markedRef.current === key) return;
    markedRef.current = key;
    api.markDiscussionSeen(threadRef.site, threadRef.id, ids).catch(() => {});
  }, [open, view, seen.isSuccess, ids, threadRef]);

  // ── the thread list ──
  const threadKey = `${threadRef.site}:${threadRef.id}`;
  const collapsed = useUi((s) => s.commentsCollapsed[threadKey]) ?? NONE;
  const storeCollapsed = useUi((s) => s.setCommentsCollapsed);
  const setCollapsed = (next: ReadonlySet<string>) => storeCollapsed(threadKey, next);
  const topOnly = useUi((s) => s.prefs.commentReplies) === "top";
  const setPref = useUi((s) => s.setPref);
  const storedOpen = useUi((s) => s.commentsOpenThreads[threadKey]) ?? NONE;
  const storeOpen = useUi((s) => s.setCommentsOpenThreads);
  const setOpenThreads = (next: ReadonlySet<string>) => storeOpen(threadKey, next);
  const openThreads = topOnly ? storedOpen : null;
  const folding: Folding = { collapsed, openThreads };
  const rows = useMemo(
    () => (thread ? flattenThread(thread.comments, collapsed, openThreads) : []),
    [thread, collapsed, openThreads],
  );
  const [cursor, setCursor] = useState<string | null>(null);
  const cursorIndex = cursor == null ? -1 : rows.findIndex((r) => r.comment.id === cursor);
  const listRef = useRef<HTMLDivElement>(null);
  const virt = useVirtualizer({
    count: open ? rows.length : 0,
    getScrollElement: () => listRef.current,
    estimateSize: () => 88,
    overscan: 6,
    getItemKey: (i) => rows[i]?.comment.id ?? i,
  });
  // Bring row `i` into view: left alone when it is already wholly in view,
  // otherwise scrolled to the top, so a comment is read from its first line
  // (end-aligning a reply taller than the sheet would hide its start).
  const reveal = (i: number) => {
    const item = virt.measurementsCache[i];
    const list = listRef.current;
    if (item && list) {
      const top = list.scrollTop;
      if (item.start >= top && item.end <= top + list.clientHeight) return;
    }
    virt.scrollToIndex(i, { align: "start" });
  };
  // A toggled row is revealed once the rows it belongs to have rendered.
  const revealRef = useRef<string | null>(null);
  useLayoutEffect(() => {
    const id = revealRef.current;
    if (id == null) return;
    revealRef.current = null;
    const i = rows.findIndex((r) => r.comment.id === id);
    if (i >= 0) reveal(i);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [rows]);
  const select = (id: string) => {
    setCursor(id);
    const i = rows.findIndex((r) => r.comment.id === id);
    if (i >= 0) reveal(i);
  };
  const toggle = (id: string) => {
    setCollapsed(toggleCollapsed(collapsed, id));
    setCursor(id);
    revealRef.current = id;
  };
  // Top-level only: open or close a top-level comment's whole thread.
  const toggleThread = (id: string) => {
    setOpenThreads(toggleCollapsed(storedOpen, id));
    setCursor(id);
    revealRef.current = id;
  };
  // Enter: a top-level comment's reply button where there is one, else the
  // comment's own [–]/[+N].
  const activate = (row: ThreadRow) =>
    row.replies ? toggleThread(row.comment.id) : toggle(row.comment.id);
  // The cursor's top-level comment, which stays drawn whatever folds: where
  // the cursor goes when its own row may be folded away.
  const keepCursorOnTop = () => {
    const row = cursorIndex >= 0 ? rows[cursorIndex] : null;
    const keep = row ? (row.ancestors[0] ?? row.comment.id) : null;
    if (keep) {
      setCursor(keep);
      revealRef.current = keep;
    }
  };
  const everythingFolded = !!thread && isAllFolded(thread.comments, folding);
  // Collapse all / expand all, as far as the mode goes (lib/discussion.ts).
  const toggleAll = () => {
    if (!thread) return;
    const next = everythingFolded
      ? unfoldAll(thread.comments, folding)
      : foldAll(thread.comments, folding);
    setCollapsed(next.collapsed);
    if (next.openThreads) setOpenThreads(next.openThreads);
    keepCursorOnTop();
  };
  const setTopOnly = (on: boolean) => {
    setPref({ commentReplies: on ? "top" : "all" });
    if (on) keepCursorOnTop();
  };
  // "· 3 new" on a closed thread's reply button.
  const newInThread = useMemo(() => {
    const map = new Map<string, number>();
    if (thread && topOnly && newIds.size > 0) {
      for (const c of thread.comments) map.set(c.id, countIn(c.children, newIds));
    }
    return map;
  }, [thread, topOnly, newIds]);

  // ── keyboard: j/k, n/p, Enter, x/Esc while open ──
  // Captured ahead of the app's global shortcuts, so j/k move through the
  // thread instead of the article list while the sheet is open.
  const keyState = useRef({ rows, cursorIndex, select, activate, onOpenChange });
  keyState.current = { rows, cursorIndex, select, activate, onOpenChange };
  useEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.metaKey || e.ctrlKey || e.altKey) return;
      const target = e.target instanceof HTMLElement ? e.target : null;
      const tag = target?.tagName;
      if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT" || target?.isContentEditable)
        return;
      if (document.querySelector(OVERLAYS)) return;
      const s = keyState.current;
      const key = e.key.toLowerCase();
      const go = (dir: 1 | -1, topLevel: boolean) => {
        // The cursor moves on; a header left focused behind it (clicked or
        // tabbed to) lets go, so Enter and the focus ring follow the cursor.
        const focused = document.activeElement;
        if (focused instanceof HTMLElement && listRef.current?.contains(focused)) focused.blur();
        const i = stepRow(s.rows, s.cursorIndex, dir, topLevel);
        if (i >= 0) s.select(s.rows[i].comment.id);
      };
      switch (key) {
        case "j": go(1, false); break;
        case "k": go(-1, false); break;
        case "n": go(1, true); break;
        case "p": go(-1, true); break;
        case "enter":
          // Enter on a focused button or link activates it, as usual — but on
          // a comment's header it toggles the comment under the cursor, which
          // focusing the header moved there (it stays one action, not a
          // toggle plus the button's own click).
          if (target?.closest("button, a") && !target.closest(".cm-head")) return;
          if (s.cursorIndex >= 0) s.activate(s.rows[s.cursorIndex]);
          break;
        case "x":
        case "escape":
          s.onOpenChange(false);
          break;
        default:
          return;
      }
      e.preventDefault();
      e.stopPropagation();
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [open]);

  // ── refresh ──
  const [refreshing, setRefreshing] = useState(false);
  const refresh = () => {
    setRefreshing(true);
    api
      .getDiscussion(threadRef.site, threadRef.id, true)
      .then((v) => qc.setQueryData(["discussion", threadRef.site, threadRef.id], v))
      .catch(reportError)
      .finally(() => setRefreshing(false));
  };

  const site = siteName(threadRef);
  const pageUrl = thread?.url ?? threadPageUrl(threadRef);
  const viewOnSite = (
    <a
      className="cs-site-link"
      href={pageUrl}
      data-nodrag
      onClick={(e) => {
        e.preventDefault();
        onViewOnSite(pageUrl, e);
      }}
      onAuxClick={(e) => {
        if (e.button !== 1) return;
        e.preventDefault();
        onViewOnSite(pageUrl, e);
      }}
    >
      {t("comments.viewOn", { site })}
    </a>
  );
  const summary = thread && (
    <>
      <span className="cs-count">{t("comments.count", { count: thread.commentCount })}</span>
      {thread.points != null && (
        <span className="cs-points">{t("comments.points", { count: thread.points })}</span>
      )}
      {newIds.size > 0 && (
        <span className="cs-new-count">{t("comments.newCount", { count: newIds.size })}</span>
      )}
    </>
  );
  const failed = query.isError && !view;

  const style = { height: px } as React.CSSProperties;
  const classes = [
    "comments-sheet",
    open ? "open" : "peek",
    dragPx != null ? "dragging" : "",
    full ? "full" : "",
  ].join(" ");

  if (!open) {
    if (!peek) return <div ref={rootRef} className="comments-sheet hidden" style={{ height: 0 }} />;
    return (
      <div ref={rootRef} className={classes} style={style} {...dragHandlers}>
        <div className="cs-peek">
          <button
            type="button"
            className="cs-peek-open"
            onClick={() => {
              if (suppressClickRef.current) return;
              onOpenChange(true);
            }}
            title={t("comments.openHint")}
            aria-expanded={false}
          >
            <Icon name="message" size={14} />
            {thread ? (
              summary
            ) : failed ? (
              <span className="cs-muted">{t("comments.loadError")}</span>
            ) : (
              <span className="cs-muted">{t("comments.loading")}</span>
            )}
          </button>
          {failed && (
            <button
              type="button"
              className="cs-text-btn"
              data-nodrag
              onClick={() => query.refetch()}
            >
              {t("common.retry")}
            </button>
          )}
          {viewOnSite}
          <Icon name="chevron-down" size={14} className="cs-peek-chevron" />
        </div>
      </div>
    );
  }

  return (
    <div
      ref={rootRef}
      className={classes}
      style={style}
      role="complementary"
      aria-label={t("comments.title")}
    >
      <div className="cs-head" {...dragHandlers}>
        <div className="cs-grabber" aria-hidden="true" />
        <div className="cs-head-row">
          <div className="cs-summary">
            {summary ?? <span className="cs-count">{t("comments.title")}</span>}
            {view && (
              <span className="cs-updated" title={view.refreshError ?? undefined}>
                {view.refreshError
                  ? t("comments.offline", { when: relTime(isoOf(view.fetchedAt)) })
                  : t("comments.updated", { when: relTime(isoOf(view.fetchedAt)) })}
              </span>
            )}
          </div>
          {thread && thread.comments.length > 0 && (
            <>
              <button
                type="button"
                role="switch"
                aria-checked={topOnly}
                className="cs-switch"
                data-nodrag
                onClick={() => setTopOnly(!topOnly)}
                title={t("comments.topLevelHint")}
              >
                <span className="cs-switch-track" aria-hidden="true">
                  <span className="cs-switch-thumb" />
                </span>
                {t("comments.topLevel")}
              </button>
              <button type="button" className="cs-text-btn" data-nodrag onClick={toggleAll}>
                {everythingFolded ? t("comments.expandAll") : t("comments.collapseAll")}
              </button>
            </>
          )}
          <button
            type="button"
            className={`tb-btn ${refreshing ? "spinning" : ""}`}
            data-nodrag
            onClick={refresh}
            disabled={refreshing}
            title={t("comments.refresh")}
            aria-label={t("comments.refresh")}
          >
            <Icon name="refresh" size={14} />
          </button>
          {viewOnSite}
          <button
            type="button"
            className="tb-btn"
            data-nodrag
            onClick={() => onOpenChange(false)}
            title={t("comments.hide")}
            aria-label={t("comments.hide")}
          >
            <Icon name="x" size={14} />
          </button>
        </div>
      </div>

      <div className="cs-list" ref={listRef}>
        {failed ? (
          <div className="cs-state">
            <Icon name="alert" size={18} />
            <span>{t("comments.loadError")}</span>
            <button
              className="empty-retry"
              onClick={() => query.refetch()}
              disabled={query.isFetching}
            >
              <Icon name="refresh" size={12} />
              {t("common.retry")}
            </button>
          </div>
        ) : !thread ? (
          <div className="cs-inner cs-skeleton" aria-busy="true">
            {Array.from({ length: 6 }).map((_, i) => (
              <div
                key={i}
                className="cs-sk-row"
                style={{ paddingLeft: `calc(var(--read-gutter) + ${columnX(i % 3)}px)` }}
              >
                <div className="sk-line" style={{ width: 120 }} />
                <div className="sk-line" style={{ width: "92%" }} />
                <div className="sk-line" style={{ width: "64%" }} />
              </div>
            ))}
          </div>
        ) : rows.length === 0 ? (
          <div className="cs-state">
            <span>{t("comments.none")}</span>
          </div>
        ) : (
          <div className="cs-inner" style={{ height: virt.getTotalSize() }}>
            {virt.getVirtualItems().map((item) => {
              const row = rows[item.index];
              return (
                <div
                  key={item.key}
                  data-index={item.index}
                  ref={virt.measureElement}
                  className="cm-slot"
                  style={{ transform: `translateY(${item.start}px)` }}
                >
                  <CommentRow
                    row={row}
                    op={thread.author}
                    isNew={newIds.has(row.comment.id)}
                    newReplies={newInThread.get(row.comment.id) ?? 0}
                    current={item.index === cursorIndex}
                    onFocusRow={setCursor}
                    onToggle={toggle}
                    onToggleThread={toggleThread}
                    onLinkClick={onLinkClick}
                  />
                </div>
              );
            })}
          </div>
        )}
      </div>
    </div>
  );
}

/** One comment, as on HN: its header line — author, OP, time, new, then
 *  "[–]" (or "[+N]" when collapsed) — and its text, all indented by its
 *  depth. Clicking anywhere on the header line collapses or expands it. In
 *  top-level only mode a top-level comment with replies ends with its reply
 *  button. */
function CommentRow({
  row,
  op,
  isNew,
  newReplies,
  current,
  onFocusRow,
  onToggle,
  onToggleThread,
  onLinkClick,
}: {
  row: ThreadRow;
  op: string | null;
  isNew: boolean;
  /** New comments in the thread, for its closed reply button. */
  newReplies: number;
  current: boolean;
  /** Keyboard focus reached the comment's header (Tab): it becomes the
   *  cursor, for j/k and Enter. */
  onFocusRow: (id: string) => void;
  onToggle: (id: string) => void;
  onToggleThread: (id: string) => void;
  onLinkClick: (e: React.MouseEvent) => void;
}) {
  const { t } = useTranslation();
  const { comment, depth, collapsed, hidden, descendants, replies } = row;
  return (
    <article
      className={[
        "cm",
        current && "current",
        comment.gone && "gone",
        depth === 0 && "top",
        collapsed && "collapsed",
      ]
        .filter(Boolean)
        .join(" ")}
      style={{ "--x": `${columnX(depth)}px` } as React.CSSProperties}
      data-id={comment.id}
      aria-level={depth + 1}
    >
      <button
        type="button"
        className="cm-head"
        aria-expanded={!collapsed}
        onClick={() => {
          if (window.getSelection()?.toString()) return;
          onToggle(comment.id);
        }}
        onFocus={() => onFocusRow(comment.id)}
      >
        {comment.gone ? (
          <span className="cm-gone">
            {comment.gone === "dead" ? t("comments.dead") : t("comments.deleted")}
          </span>
        ) : (
          <>
            <span className="cm-author">{comment.author}</span>
            {comment.author != null && comment.author === op && (
              <span className="cm-op" title={t("comments.opHint")}>
                OP
              </span>
            )}
          </>
        )}
        <time className="cm-time" dateTime={isoOf(comment.createdAt) ?? undefined}>
          {relTime(isoOf(comment.createdAt))}
        </time>
        {isNew && <span className="cm-new">{t("comments.new")}</span>}
        <span
          className="cm-toggle"
          title={collapsed ? t("comments.expand") : t("comments.collapse")}
        >
          {collapsed ? `[+${hidden}]` : "[–]"}
        </span>
      </button>
      {!collapsed && comment.html && (
        <div
          className="cm-body"
          onClick={onLinkClick}
          onAuxClick={onLinkClick}
          dangerouslySetInnerHTML={{ __html: comment.html }}
        />
      )}
      {replies && (
        <button
          type="button"
          className="cm-replies"
          aria-expanded={replies === "open"}
          onClick={() => onToggleThread(comment.id)}
        >
          <span className="cm-replies-caret" aria-hidden="true">
            {replies === "open" ? "▾" : "▸"}
          </span>
          {replies === "open" ? (
            t("comments.hideReplies")
          ) : (
            <>
              {t("comments.replies", { count: descendants })}
              {newReplies > 0 && (
                <span className="cm-replies-new">
                  {" · "}
                  {t("comments.newCount", { count: newReplies })}
                </span>
              )}
            </>
          )}
        </button>
      )}
    </article>
  );
}
