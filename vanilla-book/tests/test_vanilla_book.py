"""Tests against a copy of tests/sample_site served on localhost.

No test talks to ralphpatt.com.
"""

from __future__ import annotations

import functools
import shutil
import sys
import threading
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest
from pypdf import PdfReader

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import vanilla_book as vb  # noqa: E402

SAMPLE_SITE = Path(__file__).parent / "sample_site"
SONG_COUNT = 7


class LoggingHandler(SimpleHTTPRequestHandler):
    requests_seen: list[str]

    def do_GET(self):  # noqa: N802 (http.server naming)
        self.requests_seen.append(self.path)
        super().do_GET()

    def log_message(self, *args):
        pass


@pytest.fixture
def site(tmp_path):
    """Serve a writable copy of the sample site; yield (base_url, root, request log)."""
    root = tmp_path / "site"
    shutil.copytree(SAMPLE_SITE, root)
    seen: list[str] = []
    handler = functools.partial(
        type("Handler", (LoggingHandler,), {"requests_seen": seen}), directory=str(root)
    )
    server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    yield f"http://127.0.0.1:{server.server_port}/", root, seen
    server.shutdown()


def run(base_url, tmp_path, *extra):
    out = tmp_path / "book.pdf"
    code = vb.main(["--base-url", base_url, "-o", str(out), "-c", str(tmp_path / "cache"),
                    "--delay", "0", *extra])
    return code, out


def song_titles(reader: PdfReader) -> list[str]:
    titles = []
    for entry in reader.outline:
        if isinstance(entry, list):
            titles += [child.title for child in entry]
        else:
            titles.append(entry.title)
    return titles


def test_builds_pdf_with_one_bookmark_per_song(site, tmp_path):
    base_url, _, _ = site
    code, out = run(base_url, tmp_path, "--flat-bookmarks")
    assert code == 0
    reader = PdfReader(out)
    titles = [entry.title for entry in reader.outline]
    assert titles == [
        "All The Things You Are",
        "Autumn Leaves",
        "Blue Bossa",
        "Body And Soul",
        "A Night In Tunisia",   # sorted under N
        "The Song Is You",       # sorted under S, before Stella
        "Stella By Starlight",
    ]
    assert reader.metadata.title == "The Vanilla Book"
    # Each bookmark points at the first page of its song, and pages hold the chart.
    for entry in reader.outline:
        page = reader.pages[reader.get_destination_page_number(entry)]
        assert page.extract_text().startswith(entry.title)


def test_grouped_bookmarks_by_letter(site, tmp_path):
    base_url, _, _ = site
    code, out = run(base_url, tmp_path)
    assert code == 0
    reader = PdfReader(out)
    letters = [e.title for e in reader.outline if not isinstance(e, list)]
    assert letters == ["A", "B", "N", "S"]
    assert len(song_titles(reader)) - len(letters) == SONG_COUNT


def test_chart_text_and_layout_are_kept(site, tmp_path):
    base_url, _, _ = site
    run(base_url, tmp_path, "--flat-bookmarks")
    reader = PdfReader(out := tmp_path / "book.pdf")
    by_title = {e.title: reader.get_destination_page_number(e) for e in reader.outline}

    text = reader.pages[by_title["All The Things You Are"]].extract_text(extraction_mode="layout")
    assert "| Fm7    | Bbm7   | Eb7    | AbMaj7 |" in text
    assert text.count("All The Things You Are") == 1  # repeated title dropped

    # A chart built from <br> lines instead of <pre>
    assert "| Dm7b5 | G7 |" in reader.pages[by_title["Blue Bossa"]].extract_text()
    # Windows-1252 page: the diminished sign survives
    assert "C°7" in reader.pages[by_title["The Song Is You"]].extract_text()
    assert out.exists()


def test_long_chart_continues_on_next_page(site, tmp_path):
    base_url, _, _ = site
    run(base_url, tmp_path, "--flat-bookmarks")
    reader = PdfReader(tmp_path / "book.pdf")
    start = {e.title: reader.get_destination_page_number(e) for e in reader.outline}
    stella = start["Stella By Starlight"]
    assert stella < len(reader.pages) - 1
    assert "Stella By Starlight (cont.)" in reader.pages[stella + 1].extract_text()
    assert len(reader.pages) > SONG_COUNT


def test_page_size(site, tmp_path):
    base_url, _, _ = site
    _, out = run(base_url, tmp_path, "--page-size", "ipad")
    box = PdfReader(out).pages[0].mediabox
    assert (float(box.width), float(box.height)) == (768.0, 1024.0)


def test_rerun_uses_cache_only(site, tmp_path):
    base_url, _, seen = site
    run(base_url, tmp_path)
    first = len(seen)
    assert first == 1 + 1 + 3 + SONG_COUNT  # robots, index, letters, songs
    assert seen.count("/robots.txt") == 1
    code, _ = run(base_url, tmp_path)
    assert code == 0
    assert len(seen) == first


def test_stops_when_robots_forbids_songs(site, tmp_path):
    base_url, root, seen = site
    (root / "robots.txt").write_text("User-agent: *\nDisallow: /songs/\n")
    code, out = run(base_url, tmp_path)
    assert code == 2
    assert not out.exists()
    assert not any(path.startswith("/songs/") for path in seen)


def test_dry_run_lists_songs_without_downloading_them(site, tmp_path, capsys):
    base_url, _, seen = site
    code, out = run(base_url, tmp_path, "--dry-run")
    assert code == 0
    assert not out.exists()
    assert len(capsys.readouterr().out.strip().splitlines()) == SONG_COUNT
    assert not any(path.startswith("/songs/") for path in seen)


def test_frameset_index_is_followed(site, tmp_path):
    base_url, root, _ = site
    (root / "Letters.html").write_text((root / "Song.html").read_text())
    (root / "Song.html").write_text(
        '<html><frameset cols="20%,80%"><frame src="Letters.html">'
        '<frame src="A.html"></frameset></html>'
    )
    code, out = run(base_url, tmp_path, "--flat-bookmarks")
    assert code == 0
    assert len(PdfReader(out).outline) == SONG_COUNT


def test_delay_floor_for_the_real_site():
    with pytest.raises(SystemExit):
        vb.parse_args(["--delay", "0.2"])


@pytest.mark.parametrize("title,key", [
    ("The Song Is You", "song is you"),
    ("A Night In Tunisia", "night in tunisia"),
    ("An Affair To Remember", "affair to remember"),
    ("Anthropology", "anthropology"),
    ("'Round Midnight", "round midnight"),
])
def test_sort_key(title, key):
    assert vb.sort_key(title) == key
