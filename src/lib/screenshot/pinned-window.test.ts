import { describe, expect, it } from "vitest";
import { pinnedWindowHeight } from "./pinned-window";

describe("pinned screenshot window", () => {
  it("does not correct the window before the image dimensions are known", () => {
    expect(pinnedWindowHeight(400, 0)).toBeNull();
    expect(pinnedWindowHeight(400, Number.NaN)).toBeNull();
    expect(pinnedWindowHeight(0, 2)).toBeNull();
  });

  it("derives the height that keeps the captured aspect ratio", () => {
    expect(pinnedWindowHeight(400, 2)).toBe(200);
    expect(pinnedWindowHeight(300, 2)).toBe(150);
    expect(pinnedWindowHeight(1000, 10)).toBe(100);
    expect(pinnedWindowHeight(30, 2)).toBe(15);
  });
});
