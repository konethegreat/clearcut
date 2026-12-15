// Written by Kone Tshivhinda & Claude
import type { Citation, Locator, PercentRect, PixelRect } from "./types.js";

/** Scale for bounding box coordinates (thousandths of page width/height). */
export const PER_MILLE = 1000;

function isWholeInRange(value: number, min: number, max: number): boolean {
  return Number.isInteger(value) && value >= min && value <= max;
}

/** Validates a Locator against the P3-08 citation-to-bounding-box contract. */
export function validateLocator(locator: Locator): void {
  if (locator.type === "text_span") {
    if (!Number.isInteger(locator.start) || !Number.isInteger(locator.end) || locator.start < 0 || locator.start >= locator.end) {
      throw new RangeError("text span must end after it starts");
    }
    return;
  }
  if (locator.type === "bounding_box") {
    const { x, y, width, height } = locator;
    if (
      !isWholeInRange(x, 0, PER_MILLE) ||
      !isWholeInRange(y, 0, PER_MILLE) ||
      !isWholeInRange(width, 1, PER_MILLE) ||
      !isWholeInRange(height, 1, PER_MILLE) ||
      x + width > PER_MILLE ||
      y + height > PER_MILLE
    ) {
      throw new RangeError("bounding box must lie within the page (0..1000 per-mille)");
    }
    return;
  }
  throw new TypeError("unknown locator type");
}

/** Validates a Citation (non-empty document, 1-based page, valid optional locator). */
export function validateCitation(citation: Citation): void {
  if (typeof citation.document !== "string" || citation.document.length === 0) {
    throw new RangeError("document id must not be empty");
  }
  if (!Number.isInteger(citation.page) || citation.page < 1) {
    throw new RangeError("page must be a whole number starting at 1");
  }
  if (citation.locator !== undefined) {
    validateLocator(citation.locator);
  }
}

/** Maps a Locator's bounding box to percentage coordinates (0..100) for UI overlays. */
export function locatorToPercentRect(locator: Locator): PercentRect | null {
  validateLocator(locator);
  if (locator.type !== "bounding_box") return null;
  return {
    left: locator.x / 10,
    top: locator.y / 10,
    width: locator.width / 10,
    height: locator.height / 10,
  };
}

/** Maps a Locator's bounding box to integer pixel coordinates for a rendered page image. */
export function locatorToPixelRect(locator: Locator, pageWidth: number, pageHeight: number): PixelRect | null {
  if (!Number.isInteger(pageWidth) || pageWidth <= 0 || !Number.isInteger(pageHeight) || pageHeight <= 0) {
    throw new RangeError("page dimensions must be positive integers");
  }
  validateLocator(locator);
  if (locator.type !== "bounding_box") return null;

  const scale = (perMille: number, dim: number): number => Math.floor((perMille * dim + 500) / PER_MILLE);
  const pxX = Math.min(scale(locator.x, pageWidth), pageWidth - 1);
  const pxY = Math.min(scale(locator.y, pageHeight), pageHeight - 1);
  const right = scale(locator.x + locator.width, pageWidth);
  const bottom = scale(locator.y + locator.height, pageHeight);
  const pxWidth = Math.min(Math.max(right - pxX, 1), pageWidth - pxX);
  const pxHeight = Math.min(Math.max(bottom - pxY, 1), pageHeight - pxY);
  return { x: pxX, y: pxY, width: pxWidth, height: pxHeight };
}

/** Maps a Citation's bounding box (if present) to percentage coordinates (0..100). */
export function citationToPercentRect(citation: Citation): PercentRect | null {
  validateCitation(citation);
  return citation.locator ? locatorToPercentRect(citation.locator) : null;
}

/** Maps a Citation's bounding box (if present) to pixel coordinates for a rendered page image. */
export function citationToPixelRect(citation: Citation, pageWidth: number, pageHeight: number): PixelRect | null {
  validateCitation(citation);
  return citation.locator ? locatorToPixelRect(citation.locator, pageWidth, pageHeight) : null;
}
