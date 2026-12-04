// Geometry of the article-list rows that the virtualizer needs up front.

import type { Density } from "../store";

/** `--row-py` per density — mirrors `[data-density=…]` in styles.css. */
export const ROW_PY: Record<Density, number> = { compact: 10, cozy: 14, spacious: 20 };

/** Fixed parts of a "Headlines" row (`.art.headline` in styles.css): the 16px
 *  feed line, its 2px gap, the 19px single-line title and the 1px bottom rule. */
export const HEADLINE_FIXED_PX = 16 + 2 + 19 + 1;

/** Exact height of one "Headlines" row: the fixed lines plus half the
 *  density's vertical padding above and below. */
export function headlineRowHeight(density: Density): number {
  return HEADLINE_FIXED_PX + ROW_PY[density];
}
