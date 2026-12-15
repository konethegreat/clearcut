// Written by Kone Tshivhinda & Claude
import assert from "node:assert/strict";
import test from "node:test";
import {
  citationToPercentRect,
  citationToPixelRect,
  locatorToPercentRect,
  locatorToPixelRect,
  PER_MILLE,
  validateCitation,
  validateLocator,
} from "./citation.js";
import type { Citation } from "./types.js";

test("maps bounding box per-mille coordinates to percent and pixel rects", () => {
  const citation: Citation = {
    document: "6f9619ff-8b86-4011-b42d-00c04fc964ff",
    page: 2,
    locator: { type: "bounding_box", x: 125, y: 250, width: 500, height: 100 },
  };
  assert.deepEqual(citationToPercentRect(citation), {
    left: 12.5,
    top: 25,
    width: 50,
    height: 10,
  });
  assert.deepEqual(citationToPixelRect(citation, 1000, 2000), {
    x: 125,
    y: 500,
    width: 500,
    height: 200,
  });
});

test("full-page and edge bounding boxes stay within image bounds", () => {
  assert.deepEqual(
    locatorToPixelRect({ type: "bounding_box", x: 0, y: 0, width: PER_MILLE, height: PER_MILLE }, 800, 1200),
    { x: 0, y: 0, width: 800, height: 1200 },
  );
  const tiny = locatorToPixelRect({ type: "bounding_box", x: 999, y: 999, width: 1, height: 1 }, 100, 100);
  assert.ok(tiny !== null);
  assert.ok(tiny.width >= 1 && tiny.height >= 1);
  assert.ok(tiny.x + tiny.width <= 100);
  assert.ok(tiny.y + tiny.height <= 100);
});

test("text_span and absent locator return null for bbox mapping", () => {
  assert.equal(locatorToPercentRect({ type: "text_span", start: 0, end: 12 }), null);
  assert.equal(locatorToPixelRect({ type: "text_span", start: 0, end: 12 }, 800, 600), null);
  assert.equal(citationToPercentRect({ document: "doc-1", page: 1 }), null);
});

test("rejects out-of-bounds bounding boxes, inverted text spans, and invalid page sizes", () => {
  assert.throws(() => validateLocator({ type: "bounding_box", x: 900, y: 0, width: 200, height: 10 }), RangeError);
  assert.throws(() => validateLocator({ type: "bounding_box", x: 0, y: 0, width: 0, height: 10 }), RangeError);
  assert.throws(() => validateLocator({ type: "text_span", start: 10, end: 10 }), RangeError);
  assert.throws(() => validateCitation({ document: "", page: 1 }), RangeError);
  assert.throws(() => validateCitation({ document: "doc-1", page: 0 }), RangeError);
  assert.throws(
    () => locatorToPixelRect({ type: "bounding_box", x: 10, y: 10, width: 50, height: 50 }, 0, 600),
    RangeError,
  );
});
