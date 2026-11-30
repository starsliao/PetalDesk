import { describe, expect, it } from "vitest";
import {
  annotationBounds,
  clampRect,
  hitTestAnnotation,
  moveRect,
  normalizeRect,
  placeToolbar,
  resizeRect,
  scaleAnnotation,
  solidArrowHead,
  translateAnnotation,
} from "./geometry";
import {
  DEFAULT_TOOL_SETTINGS,
  nextAnnotationNumber,
  type LineAnnotation,
  type NumberAnnotation,
  type ShapeAnnotation,
} from "./types";

const bounds = { x: 0, y: 0, width: 800, height: 600 };

function shape(): ShapeAnnotation {
  return {
    id: "shape-1",
    kind: "shape",
    shape: "rectangle",
    rect: { x: 100, y: 120, width: 200, height: 100 },
    stroke: { color: "#f00", width: 4, lineStyle: "solid" },
    fill: null,
  };
}

describe("screenshot geometry", () => {
  it("normalizes a selection dragged in any direction", () => {
    expect(normalizeRect({ x: 520, y: 410 }, { x: 120, y: 80 })).toEqual({
      x: 120,
      y: 80,
      width: 400,
      height: 330,
    });
  });

  it("clamps moves and all resize directions to the active monitor", () => {
    expect(moveRect({ x: 700, y: 500, width: 100, height: 100 }, { x: 50, y: 60 }, bounds)).toEqual({
      x: 700,
      y: 500,
      width: 100,
      height: 100,
    });
    expect(resizeRect({ x: 100, y: 100, width: 200, height: 200 }, "nw", { x: -50, y: -20 }, bounds)).toEqual({
      x: 0,
      y: 0,
      width: 300,
      height: 300,
    });
    expect(clampRect({ x: -20, y: -20, width: 900, height: 700 }, bounds)).toEqual(bounds);
  });

  it("places the toolbar above where possible and flips below near the top edge", () => {
    expect(placeToolbar({ x: 100, y: 300, width: 300, height: 160 }, bounds, 280, 90)).toMatchObject({ side: "above", top: 200 });
    expect(placeToolbar({ x: 100, y: 20, width: 300, height: 160 }, bounds, 280, 90)).toMatchObject({ side: "below", top: 190 });
  });

  it("hit-tests, moves, and resizes vector annotations", () => {
    const original = shape();
    expect(hitTestAnnotation(original, { x: 100, y: 170 })).toBe(true);
    expect(hitTestAnnotation(original, { x: 200, y: 170 })).toBe(false);
    const moved = translateAnnotation(original, { x: 20, y: -10 });
    expect(annotationBounds(moved)).toEqual({ x: 120, y: 110, width: 200, height: 100 });
    const scaled = scaleAnnotation(original, original.rect, { x: 100, y: 120, width: 400, height: 50 });
    expect(annotationBounds(scaled)).toEqual({ x: 100, y: 120, width: 400, height: 50 });
  });

  it("auto-numbers labels from the highest value already on the canvas", () => {
    const number = (value: number): NumberAnnotation => ({
      id: `number-${value}`,
      kind: "number",
      center: { x: 100, y: 100 },
      radius: 16,
      value,
      color: "#ff3b30",
      sequence: 0,
    });
    expect(nextAnnotationNumber([])).toBe(1);
    expect(nextAnnotationNumber([number(1), number(2)])).toBe(3);
    expect(nextAnnotationNumber([number(1), number(4), number(2)])).toBe(5);
    expect(nextAnnotationNumber([{ ...number(2), kind: "shape", shape: "rectangle", rect: { x: 0, y: 0, width: 10, height: 10 }, stroke: { color: "#f00", width: 2, lineStyle: "solid" }, fill: null }])).toBe(1);
  });

  it("starts a new numbering run after a reset without touching older numbers", () => {
    const number = (value: number, sequence: number): NumberAnnotation => ({
      id: `number-${sequence}-${value}`,
      kind: "number",
      center: { x: 100, y: 100 },
      radius: 16,
      value,
      color: "#ff3b30",
      sequence,
    });
    const annotations = [number(1, 0), number(2, 0), number(1, 1)];
    expect(nextAnnotationNumber(annotations, 0)).toBe(3);
    expect(nextAnnotationNumber(annotations, 1)).toBe(2);
    expect(nextAnnotationNumber(annotations, 2)).toBe(1);
  });

  it("bounds, hit-tests, and moves number badges", () => {
    const badge: NumberAnnotation = {
      id: "number-1",
      kind: "number",
      center: { x: 100, y: 120 },
      radius: 16,
      value: 1,
      color: "#ff3b30",
      sequence: 0,
    };
    expect(annotationBounds(badge)).toEqual({ x: 84, y: 104, width: 32, height: 32 });
    expect(hitTestAnnotation(badge, { x: 112, y: 128 })).toBe(true);
    expect(hitTestAnnotation(badge, { x: 140, y: 150 })).toBe(false);
    expect(translateAnnotation(badge, { x: 10, y: -20 })).toMatchObject({ center: { x: 110, y: 100 } });
    expect(scaleAnnotation(badge, annotationBounds(badge), { x: 0, y: 0, width: 320, height: 320 })).toMatchObject({
      center: { x: 160, y: 160 },
      radius: 16,
    });
  });

  it("uses the solid arrow as the default line style", () => {
    expect(DEFAULT_TOOL_SETTINGS.line).toBe("solid-arrow");
  });

  it("builds a wide solid arrowhead that stays on the line", () => {
    const from = { x: 100, y: 100 };
    const to = { x: 300, y: 100 };
    const head = solidArrowHead(from, to, 4);
    expect(head.tip).toEqual(to);
    expect(head.length).toBeCloseTo(25.6, 10);
    expect(head.left.x).toBeCloseTo(274.4, 10);
    expect(head.right.x).toBeCloseTo(274.4, 10);
    // The head flares wide: base ≈ 0.72 × length.
    expect(head.left.y).toBeCloseTo(109.216, 10);
    expect(head.right.y).toBeCloseTo(90.784, 10);
    expect(head.shaftHalf).toBeCloseTo(3.2, 10);
  });

  it("shrinks the solid arrowhead so it never swallows a short line", () => {
    expect(solidArrowHead({ x: 0, y: 0 }, { x: 10, y: 0 }, 8).length).toBe(6);
    expect(solidArrowHead({ x: 0, y: 0 }, { x: 0, y: 0 }, 8).length).toBe(1);
  });

  it("hit-tests inside the solid arrowhead but outside the shaft", () => {
    const arrow: LineAnnotation = {
      id: "line-1",
      kind: "line",
      line: "solid-arrow",
      from: { x: 100, y: 100 },
      to: { x: 500, y: 100 },
      stroke: { color: "#f00", width: 20, lineStyle: "solid" },
    };
    expect(hitTestAnnotation(arrow, { x: 410, y: 130 })).toBe(true);
    expect(hitTestAnnotation(arrow, { x: 410, y: 150 })).toBe(false);
    expect(hitTestAnnotation({ ...arrow, line: "arrow" }, { x: 410, y: 130 })).toBe(false);
  });
});
