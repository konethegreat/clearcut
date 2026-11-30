# Written by Kone Tshivhinda & Claude
"""Whitespace band detection and /v1/bands tests (long-invoice completeness, B.2)."""

from __future__ import annotations

import io
import json
import time

from fastapi.testclient import TestClient
from PIL import Image, ImageDraw

from clearcut_worker.bands import find_bands
from clearcut_worker.isolation import bands_isolated

from .conftest import AUTH, make_pdf


def _png_with_blocks(width: int, height: int, blocks: list[tuple[int, int]]) -> bytes:
    image = Image.new("RGB", (width, height), (255, 255, 255))
    draw = ImageDraw.Draw(image)
    for top, bottom in blocks:
        draw.rectangle([20, top, width - 20, bottom], fill=(0, 0, 0))
    out = io.BytesIO()
    image.save(out, "PNG")
    return out.getvalue()


def test_find_bands_places_seams_in_whitespace_gaps() -> None:
    # Three dark blocks separated by wide white gaps around y=350 and y=680.
    png = _png_with_blocks(400, 1000, [(50, 320), (380, 650), (710, 950)])
    result = find_bands(png, 1, parts=3, max_pages=5, deadline=time.monotonic() + 10)
    assert result.page == 1
    assert result.seam_uncertain is False
    assert len(result.bands) == 3
    assert result.bands[0].top == 0
    assert result.bands[-1].bottom == 1000
    assert result.bands[0].bottom == result.bands[1].top
    assert result.bands[1].bottom == result.bands[2].top
    assert 320 <= result.bands[0].bottom <= 380
    assert 650 <= result.bands[1].bottom <= 710


def test_find_bands_falls_back_to_equal_bands_when_no_safe_gap_exists() -> None:
    # Solid dark content from top to bottom: no internal whitespace rows.
    png = _png_with_blocks(400, 1000, [(50, 950)])
    result = find_bands(png, 1, parts=3, max_pages=5, deadline=time.monotonic() + 10)
    assert result.seam_uncertain is True
    assert [(b.top, b.bottom) for b in result.bands] == [(0, 333), (333, 667), (667, 1000)]


def test_find_bands_works_on_pdf_pages() -> None:
    pdf = make_pdf([None, None])
    result = find_bands(pdf, 2, parts=2, max_pages=5, deadline=time.monotonic() + 10)
    assert result.page == 2
    assert len(result.bands) == 2
    assert result.bands[0].top == 0
    assert result.bands[1].bottom == 1000
    assert result.bands[0].bottom == result.bands[1].top


def test_bands_isolated_validates_child_answer() -> None:
    png = _png_with_blocks(200, 600, [(30, 180), (220, 380), (420, 570)])
    result = bands_isolated(png, 1, parts=3, dpi=150, max_pages=5, timeout_seconds=10.0)
    assert result.page == 1
    assert result.seam_uncertain is False
    assert len(result.bands) == 3


def test_bands_endpoint_requires_auth_and_returns_bands(client: TestClient) -> None:
    png = _png_with_blocks(400, 1000, [(50, 320), (380, 650), (710, 950)])
    assert client.post("/v1/bands", content=png).status_code == 401

    response = client.post("/v1/bands?page=1&parts=3", content=png, headers=AUTH)
    assert response.status_code == 200
    body = response.json()
    assert body["page"] == 1
    assert body["seam_uncertain"] is False
    assert len(body["bands"]) == 3
    assert body["bands"][0]["top"] == 0
    assert body["bands"][-1]["bottom"] == 1000


def test_bands_endpoint_rejects_invalid_parts_or_out_of_range_page(client: TestClient) -> None:
    png = _png_with_blocks(200, 200, [(10, 190)])
    assert client.post("/v1/bands?parts=1", content=png, headers=AUTH).status_code == 400
    assert client.post("/v1/bands?parts=7", content=png, headers=AUTH).status_code == 400
    out_of_range = client.post("/v1/bands?page=2&parts=3", content=png, headers=AUTH)
    assert out_of_range.status_code == 422
    assert json.loads(out_of_range.content)["pages"] == 1
