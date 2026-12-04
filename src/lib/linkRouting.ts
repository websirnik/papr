// Where a link clicked inside rendered article HTML should go. Pure (no DOM,
// no Tauri) so the routing rules are unit-testable; Reader.tsx turns the
// verdict into a scroll, an in-app web view, or the system browser.

import type { LinkTarget } from "../store";

/** What to do with a clicked link. */
export type LinkRoute =
  /** An in-page anchor (footnote, table of contents): scroll to `hash`. */
  | { kind: "anchor"; hash: string }
  /** Show `url` in the reader's in-app web view. */
  | { kind: "inApp"; url: string }
  /** Hand `url` to the system (default browser, mail client, …). */
  | { kind: "external"; url: string };

/** The parts of a click that decide its route. */
export interface LinkClick {
  /** The `href` attribute as written (may be relative or a bare `#frag`). */
  href: string;
  /** The absolute URL the browser resolved it to (`HTMLAnchorElement.href`). */
  resolved: string;
  /** `MouseEvent.button`: 0 primary, 1 middle. */
  button: number;
  metaKey: boolean;
  ctrlKey: boolean;
}

/** Decode a URL fragment, tolerating a malformed `%` escape. A real-world
 *  anchor can carry a literal percent (`#100%-growth`, `#section-50%`), which
 *  is not a valid escape sequence — `decodeURIComponent` throws `URIError` on
 *  it. The bare value still works as an `id` lookup, so fall back to it rather
 *  than letting the throw escape the click handler and kill the link. */
export function decodeFragment(frag: string): string {
  try {
    return decodeURIComponent(frag);
  } catch {
    return frag;
  }
}

/** Pull the in-page fragment out of a link click, or null if it isn't one.
 *
 *  Two shapes count as in-page: a bare `#frag` href, and — because the body
 *  HTML is sanitized with the article's URL as the rewrite base — an absolute
 *  `https://site/article#frag` that resolves to the very article being read.
 *  `sourceUrl` is the article's own URL, used to recognise that second case.
 */
export function inPageFragment(raw: string, sourceUrl: string | null): string | null {
  if (raw[0] === "#") return decodeFragment(raw.slice(1));
  if (!sourceUrl) return null;
  try {
    const u = new URL(raw);
    const b = new URL(sourceUrl);
    if (u.hash && u.origin === b.origin && u.pathname === b.pathname) {
      return decodeFragment(u.hash.slice(1));
    }
  } catch {
    /* not a parseable absolute URL — treat as external */
  }
  return null;
}

/** True for an absolute http(s) URL — the only kind the in-app web view shows. */
export function isWebUrl(url: string): boolean {
  try {
    const u = new URL(url);
    return (u.protocol === "http:" || u.protocol === "https:") && u.host !== "";
  } catch {
    return false;
  }
}

/** Whether the click asks for "somewhere else": a middle click, or a
 *  ⌘-click (macOS) / Ctrl-click (Windows, Linux). Those always leave the app,
 *  whatever the setting, matching how they behave in any browser. */
export function wantsExternal(click: Pick<LinkClick, "button" | "metaKey" | "ctrlKey">): boolean {
  return click.button === 1 || click.metaKey || click.ctrlKey;
}

/** Route a link click.
 *
 *  - In-page anchors scroll within the reader (any button or modifier).
 *  - Non-web links (`mailto:`, `tel:`, custom schemes) go to the system, as
 *    they always have.
 *  - Middle- and ⌘/Ctrl-clicks open externally.
 *  - Everything else follows the "Open links in" setting.
 *
 *  Returns null when there's nothing to follow (an `<a>` with an empty href).
 */
export function routeLink(
  click: LinkClick,
  sourceUrl: string | null,
  target: LinkTarget,
): LinkRoute | null {
  if (!click.href) return null;
  const hash = inPageFragment(click.href, sourceUrl);
  if (hash != null) return { kind: "anchor", hash };
  if (!isWebUrl(click.resolved)) return { kind: "external", url: click.resolved };
  if (wantsExternal(click) || target === "external") {
    return { kind: "external", url: click.resolved };
  }
  return { kind: "inApp", url: click.resolved };
}

/** The parts of a click anywhere in the app window that decide whether it
 *  should leave for the system browser (see {@link newWindowLinkUrl}). */
export interface WindowClick {
  defaultPrevented: boolean;
  button: number;
  metaKey: boolean;
  altKey: boolean;
  ctrlKey: boolean;
  shiftKey: boolean;
}

/** Schemes a new-window link may hand to the system. */
const NEW_WINDOW_SCHEMES = ["http:", "https:", "mailto:", "tel:"];

/** Where a click on a link that asks for a new window should go, or null to
 *  leave the click alone.
 *
 *  This is the rule the opener plugin's injected script used to apply. The
 *  script is now off because it was injected into every webview, including the
 *  remote page view, where it cancelled `target=_blank` clicks and then failed
 *  its IPC call, so the main window applies the same rule itself: an `<a>` with
 *  `target="_blank"`, or a Ctrl- or Shift-click on any `<a>`, opens its
 *  http(s) / mailto / tel address in the system browser or app. A click the
 *  page already handled (`defaultPrevented`, e.g. the reader's own link
 *  routing), a non-primary button and ⌘/⌥-clicks pass through untouched. */
export function newWindowLinkUrl(
  click: WindowClick,
  anchor: { href: string; target: string } | null | undefined,
): string | null {
  if (click.defaultPrevented || click.button !== 0 || click.metaKey || click.altKey) return null;
  if (!anchor?.href) return null;
  if (anchor.target !== "_blank" && !click.ctrlKey && !click.shiftKey) return null;
  try {
    const u = new URL(anchor.href);
    return NEW_WINDOW_SCHEMES.includes(u.protocol) ? u.href : null;
  } catch {
    return null;
  }
}

