import { describe, expect, it } from "vitest";
import { inPageFragment, isWebUrl, routeLink, wantsExternal, type LinkClick } from "./linkRouting";

const ARTICLE = "https://blog.example.com/posts/hello";

/** A plain left click on `href` (resolved against the article URL). */
const click = (href: string, over: Partial<LinkClick> = {}): LinkClick => ({
  href,
  resolved: new URL(href, ARTICLE).href,
  button: 0,
  metaKey: false,
  ctrlKey: false,
  ...over,
});

describe("routeLink", () => {
  it("opens web links in the in-app browser by default", () => {
    expect(routeLink(click("https://other.example.org/a"), ARTICLE, "inApp")).toEqual({
      kind: "inApp",
      url: "https://other.example.org/a",
    });
    // Relative links resolve against the article first.
    expect(routeLink(click("/about"), ARTICLE, "inApp")).toEqual({
      kind: "inApp",
      url: "https://blog.example.com/about",
    });
  });

  it("opens web links externally when the setting says so", () => {
    expect(routeLink(click("https://other.example.org/a"), ARTICLE, "external")).toEqual({
      kind: "external",
      url: "https://other.example.org/a",
    });
  });

  it("always opens ⌘-, Ctrl- and middle-clicks externally", () => {
    for (const over of [{ metaKey: true }, { ctrlKey: true }, { button: 1 }]) {
      expect(routeLink(click("https://x.example/", over), ARTICLE, "inApp")).toEqual({
        kind: "external",
        url: "https://x.example/",
      });
    }
  });

  it("hands mailto: and other non-web links to the system, whatever the setting", () => {
    expect(routeLink(click("mailto:me@example.com"), ARTICLE, "inApp")).toEqual({
      kind: "external",
      url: "mailto:me@example.com",
    });
    expect(routeLink(click("tel:+441234"), ARTICLE, "inApp")).toEqual({
      kind: "external",
      url: "tel:+441234",
    });
  });

  it("keeps in-page anchors in the reader, even with a modifier", () => {
    expect(routeLink(click("#fn1"), ARTICLE, "inApp")).toEqual({ kind: "anchor", hash: "fn1" });
    // The sanitizer rewrites `#frag` to an absolute URL on the article itself.
    expect(routeLink(click(`${ARTICLE}#notes`, { metaKey: true }), ARTICLE, "external")).toEqual({
      kind: "anchor",
      hash: "notes",
    });
  });

  it("ignores an anchor without an href", () => {
    expect(routeLink(click(""), ARTICLE, "inApp")).toBeNull();
  });
});

describe("helpers", () => {
  it("recognises only absolute http(s) URLs as web pages", () => {
    expect(isWebUrl("https://a.example/x")).toBe(true);
    expect(isWebUrl("http://a.example")).toBe(true);
    expect(isWebUrl("mailto:a@b.c")).toBe(false);
    expect(isWebUrl("javascript:alert(1)")).toBe(false);
    expect(isWebUrl("/relative")).toBe(false);
  });

  it("treats a malformed fragment escape as its literal text", () => {
    expect(inPageFragment("#100%-growth", null)).toBe("100%-growth");
    expect(inPageFragment("https://elsewhere.example/#x", ARTICLE)).toBeNull();
  });

  it("flags external-intent clicks", () => {
    expect(wantsExternal({ button: 0, metaKey: false, ctrlKey: false })).toBe(false);
    expect(wantsExternal({ button: 1, metaKey: false, ctrlKey: false })).toBe(true);
  });
});
