import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import HeadlineRow from "./HeadlineRow";

// FeedAvatar → feedMeta imports the i18n singleton, which needs a DOM to
// initialise; the row itself renders no translated text.
vi.mock("../i18n", () => ({ default: { language: "en", t: (k: string) => k } }));

describe("HeadlineRow", () => {
  const html = renderToStaticMarkup(
    <HeadlineRow
      feedId={57}
      feedTitle="Hacker News: Newest"
      faviconUrl="https://news.ycombinator.com/favicon.ico"
      title="NixOS 26.11"
    />,
  );

  it("renders exactly two lines: the feed (favicon + name), then the title", () => {
    const doc = html.replace(/\s+/g, " ");
    expect(doc).toMatch(
      /^<div class="art-head"><span class="sb-feed-avatar has-icon"[^>]*><img src="https:\/\/news\.ycombinator\.com\/favicon\.ico"[^>]*\/><\/span><span class="art-feed">Hacker News: Newest<\/span><\/div><h3 class="art-title">NixOS 26\.11<\/h3>$/,
    );
  });

  it("shows nothing else — no time, snippet, thumbnail, unread dot or icons", () => {
    for (const cls of ["art-time", "art-snippet", "art-thumb", "art-dot", "art-star", "src-badge"]) {
      expect(html).not.toContain(cls);
    }
    expect(html.match(/<img/g)).toHaveLength(1); // the favicon only
  });

  it("falls back to the letter avatar without a favicon", () => {
    const noIcon = renderToStaticMarkup(
      <HeadlineRow feedId={3} feedTitle="Lobsters" title="T" faviconUrl={null} />,
    );
    expect(noIcon).not.toContain("<img");
    expect(noIcon).toContain('class="sb-feed-avatar "');
    expect(noIcon).toContain('<span class="art-feed">Lobsters</span>');
  });

  it("keeps the original title as a tooltip when showing a translation", () => {
    const tr = renderToStaticMarkup(
      <HeadlineRow feedId={1} feedTitle="F" title="译标题" originalTitle="Original" />,
    );
    expect(tr).toContain('<h3 class="art-title" title="Original">译标题</h3>');
  });
});
