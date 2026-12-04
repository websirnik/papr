import { beforeEach, describe, expect, it, vi } from "vitest";

// The "Open links in" setting is a persisted UI preference (`pref.linkTarget`
// in localStorage) read by the store on startup. Exercise the real store
// module against an in-memory localStorage, re-importing it to simulate a
// relaunch.
// The store's only outside touch points: the i18n singleton (needs a DOM) and
// the Tauri bridge (mirrors appearance to the backend). Neither matters here.
vi.mock("../i18n", () => ({ default: { language: "en", t: (k: string) => k } }));
vi.mock("../api", () => ({ setSetting: () => Promise.resolve() }));

// Node has no localStorage; the store reads it at import time.
const data = new Map<string, string>();
vi.stubGlobal("localStorage", {
  getItem: (k: string) => data.get(k) ?? null,
  setItem: (k: string, v: string) => void data.set(k, String(v)),
  removeItem: (k: string) => void data.delete(k),
});

async function launch() {
  vi.resetModules();
  return (await import("../store")).useUi;
}

describe("Open links in setting", () => {
  beforeEach(() => data.clear());

  it("defaults to the in-app browser", async () => {
    const useUi = await launch();
    expect(useUi.getState().prefs.linkTarget).toBe("inApp");
  });

  it("persists a change across a relaunch", async () => {
    let useUi = await launch();
    useUi.getState().setPref({ linkTarget: "external" });
    expect(data.get("pref.linkTarget")).toBe("external");
    useUi = await launch();
    expect(useUi.getState().prefs.linkTarget).toBe("external");
  });

  it("falls back to the default on a corrupt stored value", async () => {
    data.set("pref.linkTarget", "sideways");
    const useUi = await launch();
    expect(useUi.getState().prefs.linkTarget).toBe("inApp");
  });
});

describe("in-app browse state", () => {
  beforeEach(() => data.clear());

  it("is dropped whenever the selection changes", async () => {
    const useUi = await launch();
    const st = () => useUi.getState();
    st().openArticle(1);
    st().openBrowse({ url: "https://news.ycombinator.com/item?id=1", kind: "comments" });
    expect(st().browse?.kind).toBe("comments");
    st().openArticle(2);
    expect(st().browse).toBeNull();
    st().openBrowse({ url: "https://example.com/", kind: "link" });
    st().select({ kind: "unread" }, "Unread");
    expect(st().browse).toBeNull();
  });
});

describe("Headlines layout setting", () => {
  beforeEach(() => data.clear());

  it("persists like the other list styles", async () => {
    let useUi = await launch();
    expect(useUi.getState().viewMode).toBe("list");
    useUi.getState().setViewMode("headlines");
    useUi = await launch();
    expect(useUi.getState().viewMode).toBe("headlines");
  });
});
