import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";

// The comments sheet's look, read off the real stylesheet: the HN-style header
// line in one meta colour that stays readable in every theme, and the thread
// starting at the sheet's own left edge.
const css = readFileSync(new URL("../styles.css", import.meta.url), "utf8");

/** The declarations of the first rule whose selector is exactly `selector`. */
function rule(selector: string): string {
  const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const m = css.match(new RegExp(`(?:^|\\n)${escaped}\\s*\\{([^}]*)\\}`));
  if (!m) throw new Error(`no CSS rule for ${selector}`);
  return m[1].replace(/\/\*[\s\S]*?\*\//g, "");
}
const decl = (decls: string, prop: string) => {
  const m = decls.match(new RegExp(`(?:^|[\\s;])${prop}\\s*:\\s*([^;]+);`));
  return m ? m[1].trim() : null;
};
/** What `prop` ends up as across every rule for exactly `selector`: the last
 *  declaration wins, as in the cascade at equal specificity. */
function cascaded(selector: string, prop: string): string | null {
  const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  let value: string | null = null;
  for (const m of css.matchAll(new RegExp(`(?:^|\\n)${escaped}\\s*\\{([^}]*)\\}`, "g"))) {
    value = decl(m[1].replace(/\/\*[\s\S]*?\*\//g, ""), prop) ?? value;
  }
  return value;
}

// ── colours ──
type RGB = [number, number, number];
function oklchToSrgb(l: number, c: number, h: number): RGB {
  const a = c * Math.cos((h * Math.PI) / 180);
  const b = c * Math.sin((h * Math.PI) / 180);
  const l_ = (l + 0.3963377774 * a + 0.2158037573 * b) ** 3;
  const m_ = (l - 0.1055613458 * a - 0.0638541728 * b) ** 3;
  const s_ = (l - 0.0894841775 * a - 1.291485548 * b) ** 3;
  const lin = [
    4.0767416621 * l_ - 3.3077115913 * m_ + 0.2309699292 * s_,
    -1.2684380046 * l_ + 2.6097574011 * m_ - 0.3413193965 * s_,
    -0.0041960863 * l_ - 0.7034186147 * m_ + 1.707614701 * s_,
  ];
  return lin.map((x) => {
    const v = Math.min(Math.max(x, 0), 1);
    return v <= 0.0031308 ? 12.92 * v : 1.055 * v ** (1 / 2.4) - 0.055;
  }) as RGB;
}
/** A colour as sRGB 0..1 plus alpha. */
function parse(color: string): { rgb: RGB; alpha: number } {
  const c = color.trim();
  let m = c.match(/^#([0-9a-f]{6})$/i);
  if (m) {
    const n = parseInt(m[1], 16);
    return { rgb: [(n >> 16) / 255, ((n >> 8) & 255) / 255, (n & 255) / 255], alpha: 1 };
  }
  m = c.match(/^rgba\(\s*([\d.]+),\s*([\d.]+),\s*([\d.]+),\s*([\d.]+)\s*\)$/);
  if (m) {
    const [r, g, b, a] = m.slice(1).map(Number);
    return { rgb: [r / 255, g / 255, b / 255], alpha: a };
  }
  m = c.match(/^oklch\(\s*([\d.]+)\s+([\d.]+)\s+([\d.]+)\s*\)$/);
  if (m) return { rgb: oklchToSrgb(Number(m[1]), Number(m[2]), Number(m[3])), alpha: 1 };
  throw new Error(`unparsed colour ${color}`);
}
const over = (top: string, base: RGB): RGB => {
  const { rgb, alpha } = parse(top);
  return rgb.map((v, i) => alpha * v + (1 - alpha) * base[i]) as RGB;
};
const luminance = ([r, g, b]: RGB) => {
  const lin = (v: number) => (v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4);
  return 0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b);
};
/** WCAG contrast ratio. */
const contrast = (a: RGB, b: RGB) => {
  const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x);
  return (hi + 0.05) / (lo + 0.05);
};

// ── the 6 themes: palette × mode, each resolved through the cascade ──
const PALETTES = ["paper", "frost", "contrast"] as const;
const MODES = ["light", "dark"] as const;
const BLOCKS = [
  ":root",
  '[data-mode="dark"]',
  '[data-palette="paper"]',
  '[data-palette="paper"][data-mode="dark"]',
  '[data-palette="frost"]',
  '[data-palette="frost"][data-mode="dark"]',
  '[data-palette="contrast"]',
  '[data-palette="contrast"][data-mode="dark"]',
];
/** The custom properties a theme ends up with: every theme block that applies
 *  to `<html data-palette data-mode>`, by specificity then source order. */
function themeVars(palette: string, mode: string): Map<string, string> {
  const applies = (sel: string) =>
    sel === ":root" ||
    sel === `[data-mode="${mode}"]` ||
    sel === `[data-palette="${palette}"]` ||
    sel === `[data-palette="${palette}"][data-mode="${mode}"]`;
  const blocks = BLOCKS.filter(applies)
    .map((sel) => {
      const escaped = sel.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
      const m = new RegExp(`(?:^|\\n)${escaped}\\s*\\{([^}]*)\\}`).exec(css);
      return m && { sel, at: m.index, decls: m[1].replace(/\/\*[\s\S]*?\*\//g, "") };
    })
    .filter((b) => b != null)
    .sort((a, b) => (a.sel.match(/\[|:root/g)!.length - b.sel.match(/\[|:root/g)!.length) || a.at - b.at);
  const vars = new Map<string, string>();
  for (const b of blocks) {
    for (const m of b.decls.matchAll(/(--[\w-]+)\s*:\s*([^;]+);/g)) vars.set(m[1], m[2].trim());
  }
  return vars;
}

describe("comment header colours", () => {
  it("author, time, [–]/[+N] and gone placeholders share the meta colour", () => {
    for (const sel of [".cm-head", ".cm-author", ".cm-time", ".cm-toggle", ".cm-gone"]) {
      expect({ sel, color: decl(rule(sel), "color") }).toEqual({ sel, color: "var(--cm-meta)" });
    }
    // The text keeps the reading colour; the sheet sits on the reading surface.
    expect(decl(rule(".cm-body"), "color")).toBe("var(--ink)");
    expect(decl(rule(".comments-sheet"), "background")).toBe("var(--reader)");
  });

  it("the header line is smaller than the comment text", () => {
    expect(decl(rule(".cm-head"), "font-size")).toBe("12px");
    // The text is the reader size × 0.88: 15px at the smallest reader size.
    expect(decl(rule(".cm-body"), "font-size")).toMatch(/var\(--reader-size, 17px\) \* 0\.88/);
  });

  for (const palette of PALETTES) {
    for (const mode of MODES) {
      it(`meta is readable yet dimmer than the text: ${palette} ${mode}`, () => {
        const v = themeVars(palette, mode);
        const sheet = parse(v.get("--reader")!).rgb;
        const meta = parse(v.get("--cm-meta")!).rgb;
        const ink = parse(v.get("--ink")!).rgb;
        const onSheet = contrast(meta, sheet);
        // On the sheet, and on the cursor's highlighted row.
        expect(onSheet).toBeGreaterThanOrEqual(4.5);
        expect(contrast(meta, over(v.get("--selected")!, sheet))).toBeGreaterThanOrEqual(4.5);
        // Clearly dimmer than the comment text.
        expect(contrast(ink, sheet)).toBeGreaterThan(onSheet * 1.4);
      });
    }
  }
});

describe("comment layout", () => {
  it("the thread sits in the article's reading column, its edge the article text's", () => {
    // One column, declared once on the reader: the reading width and its side
    // padding. Focus mode widens it there, for the article and comments alike.
    expect(decl(rule(".reader"), "--read-col")).toBe("var(--reader-width, 680px)");
    expect(decl(rule(".reader"), "--read-gutter")).toBe("56px");
    expect(cascaded(".window.focus .reader", "--read-col")).toBe("720px");
    expect(css).not.toMatch(/\.window\.focus \.article\s*\{[^}]*max-width/);

    // The article: that width, centred, its text inset by the gutter.
    expect(cascaded(".article", "max-width")).toBe("var(--read-col)");
    expect(cascaded(".article", "margin")).toBe("0 auto");
    expect(cascaded(".article", "padding")).toMatch(/^\S+ var\(--read-gutter\) \S+$/);

    // The comments: the same width, centred the same way, and a top-level
    // comment's text inset by the same gutter, replies by their depth on top.
    expect(decl(rule(".cs-inner"), "max-width")).toBe("var(--read-col)");
    expect(decl(rule(".cs-inner"), "margin")).toBe("0 auto");
    expect(decl(rule(".cs-inner"), "padding")).toBeNull();
    expect(decl(rule(".cm"), "padding")).toBe(
      "7px var(--read-gutter) 7px calc(var(--read-gutter) + var(--x, 0px))",
    );
    expect(decl(rule(".cm-slot"), "width")).toBe("100%");
    // Nothing narrows the comment text inside the column.
    expect(decl(rule(".cm-body"), "max-width")).toBeNull();

    // The header bar stays full width, on its own padding.
    expect(decl(rule(".cs-head"), "padding")).toMatch(/ var\(--cs-pad\)$/);
    expect(rule(".cs-head")).not.toMatch(/--read-/);
  });

  it("the header summary drops what doesn't fit whole, never cut mid-word", () => {
    // With the "Top-level" switch in the header, "updated 5h ago" ran out of
    // room and was clipped to "updated :". Items now wrap onto a clipped line.
    const summary = rule(".cs-summary");
    expect(decl(summary, "flex-wrap")).toBe("wrap");
    expect(decl(summary, "height")).toMatch(/^\d+px$/);
    expect(decl(summary, "overflow")).toBe("hidden");
  });

  it("has no depth rails", () => {
    expect(css).not.toMatch(/\.cm-rail/);
  });
});
