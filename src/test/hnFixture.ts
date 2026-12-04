// Test support: a real Hacker News thread, shared with the Rust adapter's
// tests (crates/papr-core/src/discussion/testdata): HN item 50745275, 349
// comments up to 13 levels deep, with a flagged comment kept over its
// replies, as Algolia answered on 2026-12-04.
//
// `realThread` is what the reader gets for it — the adapter's output, which
// the Rust test `the_frontend_fixture_is_this_adapters_thread` keeps in step.
// `hnPlaces` is HN's own tree, read straight off Algolia's JSON nesting and
// independent of the adapter: what the threading tests compare against.

import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import type { DiscussionThread } from "../types";

// A path, not a URL object: under jsdom, `URL` is jsdom's, which node:fs
// doesn't take.
const dir = join(dirname(fileURLToPath(import.meta.url)), "../../crates/papr-core/src/discussion/testdata");
const read = (name: string) => JSON.parse(readFileSync(join(dir, name), "utf8"));

export const realThread: DiscussionThread = read("hn-50745275-thread.json");

interface AlgoliaItem {
  id: number;
  parent_id: number | null;
  type: string;
  author: string | null;
  text: string | null;
  children: AlgoliaItem[];
}

export interface Place {
  /** The comment it replies to; `null` at the top level. */
  parent: string | null;
  depth: number;
}

/** Each comment's place in HN's tree. Like the reader, it leaves out a
 *  comment that is gone (deleted, dead, flagged) with no replies under it. */
export const hnPlaces = new Map<string, Place>();
/** How many comments sit under each comment in HN's tree (its descendants). */
export const hnDescendants = new Map<string, number>();

(function walkTree() {
  const root: AlgoliaItem = read("hn-50745275-algolia.json");
  // Returns the number of kept comments in `item`'s subtree, itself included.
  const walk = (item: AlgoliaItem, parent: string | null, depth: number): number => {
    const id = String(item.id);
    if (item.parent_id !== Number(parent ?? root.id)) {
      throw new Error(`fixture: ${id} is nested under ${parent}, says parent ${item.parent_id}`);
    }
    let below = 0;
    for (const child of item.children) below += walk(child, id, depth + 1);
    const text = (item.text ?? "").trim();
    const gone = item.author == null || text === "" || text === "[dead]" || text === "[flagged]";
    if (gone && below === 0) return 0;
    hnPlaces.set(id, { parent, depth });
    hnDescendants.set(id, below);
    return below + 1;
  };
  for (const child of root.children) walk(child, null, 0);
})();

/** The comment's ancestors in HN's tree, outermost first. */
export function hnAncestors(id: string): string[] {
  const chain: string[] = [];
  for (let p = hnPlaces.get(id)?.parent ?? null; p != null; p = hnPlaces.get(p)?.parent ?? null) {
    chain.unshift(p);
  }
  return chain;
}
