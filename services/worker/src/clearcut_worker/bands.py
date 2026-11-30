# Written by Kone Tshivhinda & Claude
"""Finding horizontal whitespace bands on a page with no words (long-invoice completeness, B.2)."""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass

from PIL import Image

from .images import MAX_IMAGE_PIXELS, open_image, sniff
from .pagetext import (
    PageOutOfRange,
    PdfiumDocument,
    check_time,
    open_engine,
    open_pdfium,
    read_structure,
)
from .render import DEFAULT_DPI, MAX_PER_MILLE, MIN_PER_MILLE, _draw

MIN_BAND_PARTS = 2
MAX_BAND_PARTS = 6
DEFAULT_BAND_PARTS = 3

# A pixel darker than this counts as ink.
_INK_THRESHOLD = 240
# A row with at most this fraction of dark pixels counts as whitespace.
_MAX_DARK_RATIO = 0.005


@dataclass(frozen=True)
class Band:
    top: int
    bottom: int


@dataclass(frozen=True)
class PageBands:
    page: int
    bands: list[Band]
    seam_uncertain: bool


def find_bands(
    data: bytes,
    page: int,
    *,
    parts: int = DEFAULT_BAND_PARTS,
    dpi: float = DEFAULT_DPI,
    max_pages: int,
    deadline: float,
    max_pixels: int = MAX_IMAGE_PIXELS,
    pdfium_open: Callable[[bytes], PdfiumDocument] = open_pdfium,
) -> PageBands:
    """Splits page ``page`` (1-based) into ``parts`` horizontal bands at whitespace seams.

    When no safe whitespace seam can be found for a split, falls back to equal bands and
    marks ``seam_uncertain=True``.
    """
    if not (MIN_BAND_PARTS <= parts <= MAX_BAND_PARTS):
        raise ValueError("parts must be between 2 and 6")
    if page < 1:
        raise ValueError("the page must be 1 or later")

    if sniff(data) in ("png", "jpeg"):
        check_time(deadline)
        if page != 1:
            raise PageOutOfRange(1)
        picture = open_image(data, max_pixels=max_pixels)
        check_time(deadline)
        return _bands_from_image(page, picture, parts)

    _reader, count = read_structure(data, max_pages=max_pages, deadline=deadline)
    if page > count:
        raise PageOutOfRange(count)
    document = open_engine(data, count, pdfium_open)
    try:
        check_time(deadline)
        picture = _draw(document[page - 1], dpi, max_pixels)
    finally:
        document.close()
    check_time(deadline)
    return _bands_from_image(page, picture, parts)


def _bands_from_image(page: int, picture: Image.Image, parts: int) -> PageBands:
    gray = picture.convert("L")
    width, height = gray.size
    if width < 1 or height < parts:
        return _equal_bands(page, parts, uncertain=True)

    raw = gray.tobytes()
    max_dark = int(width * _MAX_DARK_RATIO)
    is_white: list[bool] = []
    for y in range(height):
        row_start = y * width
        row = raw[row_start : row_start + width]
        dark = 0
        for px in row:
            if px < _INK_THRESHOLD:
                dark += 1
                if dark > max_dark:
                    break
        is_white.append(dark <= max_dark)

    ink_rows = [y for y, white in enumerate(is_white) if not white]
    if len(ink_rows) < 2:
        return _equal_bands(page, parts, uncertain=True)
    content_top = ink_rows[0]
    content_bottom = ink_rows[-1]

    min_gap_px = max(2, height // 500)
    gaps: list[tuple[int, int]] = []
    in_gap = False
    gap_start = 0
    for y in range(content_top, content_bottom + 1):
        if is_white[y]:
            if not in_gap:
                in_gap = True
                gap_start = y
        else:
            if in_gap:
                if y - gap_start >= min_gap_px:
                    gaps.append((gap_start, y))
                in_gap = False

    if not gaps:
        return _equal_bands(page, parts, uncertain=True)

    seams: list[int] = []
    prev_seam = MIN_PER_MILLE
    half_band = height / (2.0 * parts)
    for k in range(1, parts):
        target_y = height * k / parts
        best_permille: int | None = None
        best_dist = float("inf")
        for start_y, end_y in gaps:
            mid_y = (start_y + end_y) / 2.0
            dist = abs(mid_y - target_y)
            if dist > half_band:
                continue
            permille = round(mid_y * MAX_PER_MILLE / height)
            if permille <= prev_seam or permille >= MAX_PER_MILLE:
                continue
            # Leave room for remaining seams.
            if MAX_PER_MILLE - permille < (parts - k):
                continue
            if dist < best_dist:
                best_dist = dist
                best_permille = permille
        if best_permille is None:
            return _equal_bands(page, parts, uncertain=True)
        seams.append(best_permille)
        prev_seam = best_permille

    return PageBands(page=page, bands=_bands_from_seams(seams), seam_uncertain=False)


def _equal_bands(page: int, parts: int, *, uncertain: bool) -> PageBands:
    seams = [round(k * MAX_PER_MILLE / parts) for k in range(1, parts)]
    return PageBands(page=page, bands=_bands_from_seams(seams), seam_uncertain=uncertain)


def _bands_from_seams(seams: list[int]) -> list[Band]:
    boundaries = [MIN_PER_MILLE, *seams, MAX_PER_MILLE]
    return [Band(top=boundaries[i], bottom=boundaries[i + 1]) for i in range(len(boundaries) - 1)]
