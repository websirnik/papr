import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { HEADLINE_FIXED_PX, ROW_PY, headlineRowHeight } from "./listLayout";

// The virtualizer's "Headlines" row estimate is meant to be exact, so it must
// track the stylesheet. Read the real CSS and check the numbers agree.
const css = readFileSync(new URL("../styles.css", import.meta.url), "utf8");

/** The declarations of the first rule whose selector is exactly `selector`. */
function rule(selector: string): string {
  const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const m = css.match(new RegExp(`(?:^|\\n)${escaped}\\s*\\{([^}]*)\\}`));
  if (!m) throw new Error(`no CSS rule for ${selector}`);
  return m[1];
}
const px = (decls: string, prop: string) => {
  const m = decls.match(new RegExp(`(?:^|[\\s;{])${prop}\\s*:\\s*([\\d.]+)px`));
  if (!m) throw new Error(`no ${prop} in ${decls}`);
  return Number(m[1]);
};

describe("headline row geometry", () => {
  it("matches each density's --row-py", () => {
    for (const d of ["compact", "cozy", "spacious"] as const) {
      expect(px(rule(`[data-density="${d}"]`), "--row-py")).toBe(ROW_PY[d]);
    }
  });

  it("matches the fixed line heights of .art.headline", () => {
    const head = rule(".art.headline .art-head");
    const title = rule(".art.headline .art-title");
    expect(px(head, "height") + px(head, "margin-bottom") + px(title, "line-height") + 1).toBe(
      HEADLINE_FIXED_PX,
    );
    expect(rule(".art.headline")).toContain("calc(var(--row-py) / 2)");
  });

  it("is tighter than a Compact list row in every density", () => {
    // ArticleList's Compact list-row estimate is 78px.
    for (const d of ["compact", "cozy", "spacious"] as const) {
      expect(headlineRowHeight(d)).toBeLessThan(78);
    }
    expect(headlineRowHeight("compact")).toBe(48);
  });
});
