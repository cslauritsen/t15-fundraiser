#!/usr/bin/env python3
"""Download Ralph Patt's Vanilla Book and build one bookmarked PDF.

The script walks the song index on ralphpatt.com, downloads every song page
(politely: robots.txt is honoured, requests are sequential and delayed, and
every page is cached on disk), then renders each chord chart in a monospace
font and writes a single PDF with one bookmark per song, sorted by title.

The HTML structure of the site could not be inspected while this was written,
so the parsing is deliberately tolerant: it follows framesets, recognises
letter links by their text, and takes chord charts from <pre> blocks when
there are any, or from the page text otherwise. Run with --dry-run first to
see what the index parsing finds before downloading every song.
"""

from __future__ import annotations

import argparse
import hashlib
import logging
import re
import sys
import time
import unicodedata
from dataclasses import dataclass, field
from pathlib import Path
from urllib.parse import urldefrag, urljoin, urlparse
from urllib.robotparser import RobotFileParser

import requests
from bs4 import BeautifulSoup, NavigableString, Tag
from reportlab.lib.pagesizes import A4
from reportlab.pdfbase.pdfmetrics import stringWidth
from reportlab.pdfgen import canvas

log = logging.getLogger("vanilla_book")

DEFAULT_BASE_URL = "http://www.ralphpatt.com/"
INDEX_PATH = "Song.html"
USER_AGENT = (
    "VanillaBookPDF/1.0 (personal offline copy for ForScore; "
    "sequential requests with a delay; python-requests)"
)

# iPad screens are 4:3. 768 x 1024 points keeps that ratio and is close to A4.
PAGE_SIZES = {
    "ipad": (768.0, 1024.0),
    "a4": A4,
}

MONO_FONT = "Courier"
MONO_BOLD = "Courier-Bold"
TITLE_FONT = "Helvetica-Bold"

# Links whose text is one of these are navigation, not songs.
NAV_WORDS = {
    "home", "index", "back", "next", "previous", "prev", "top", "contents",
    "song index", "songs", "vanilla book", "main", "return", "up",
}

LETTER_TEXT = re.compile(r"^\s*([A-Z]|0-9|#|[A-Z]\s*-\s*[A-Z])\s*$", re.IGNORECASE)


# --------------------------------------------------------------------------
# Fetching
# --------------------------------------------------------------------------


class RobotsDisallowed(Exception):
    """robots.txt forbids fetching a URL the script needs."""


class Fetcher:
    """Sequential, delayed, cached HTTP GETs that honour robots.txt."""

    def __init__(
        self,
        cache_dir: Path,
        delay: float = 1.0,
        retries: int = 4,
        timeout: float = 30.0,
        user_agent: str = USER_AGENT,
    ) -> None:
        self.cache_dir = cache_dir
        self.delay = delay
        self.retries = retries
        self.timeout = timeout
        self.user_agent = user_agent
        self.network_requests = 0
        self._session: requests.Session | None = None
        self._last_request = 0.0
        self._robots: dict[str, RobotFileParser] = {}
        cache_dir.mkdir(parents=True, exist_ok=True)

    # -- cache ------------------------------------------------------------

    def cache_path(self, url: str) -> Path:
        parsed = urlparse(url)
        stem = re.sub(r"[^A-Za-z0-9._-]+", "_", f"{parsed.netloc}{parsed.path}").strip("_")
        digest = hashlib.sha1(url.encode("utf-8")).hexdigest()[:10]
        return self.cache_dir / f"{stem[:120]}__{digest}"

    # -- network ----------------------------------------------------------

    def _http_get(self, url: str) -> bytes:
        if self._session is None:
            self._session = requests.Session()
            self._session.headers["User-Agent"] = self.user_agent
        wait = 2.0
        for attempt in range(1, self.retries + 1):
            pause = self.delay - (time.monotonic() - self._last_request)
            if pause > 0:
                time.sleep(pause)
            self._last_request = time.monotonic()
            self.network_requests += 1
            try:
                response = self._session.get(url, timeout=self.timeout)
                if response.status_code >= 500 or response.status_code == 429:
                    raise requests.HTTPError(f"HTTP {response.status_code}", response=response)
                response.raise_for_status()
                return response.content
            except requests.HTTPError as exc:
                status = exc.response.status_code if exc.response is not None else None
                if status is not None and status < 500 and status != 429:
                    raise
                error: Exception = exc
            except requests.RequestException as exc:
                error = exc
            if attempt == self.retries:
                raise error
            log.warning("Request for %s failed (%s); retrying in %.0f s", url, error, wait)
            time.sleep(wait)
            wait *= 2
        raise AssertionError("unreachable")

    def _robots_for(self, url: str) -> RobotFileParser:
        parsed = urlparse(url)
        origin = f"{parsed.scheme}://{parsed.netloc}"
        if origin not in self._robots:
            robots_url = origin + "/robots.txt"
            parser = RobotFileParser(robots_url)
            try:
                text = self.get(robots_url, check_robots=False).decode("utf-8", "replace")
                parser.parse(text.splitlines())
                log.info("Read %s", robots_url)
            except requests.HTTPError as exc:
                status = exc.response.status_code if exc.response is not None else None
                if status in (401, 403):
                    # Same rule as the standard library: an access-protected
                    # robots.txt means the whole site is off limits.
                    parser.disallow_all = True
                else:
                    parser.allow_all = True
                log.info("No usable robots.txt at %s (%s)", robots_url, exc)
            self._robots[origin] = parser
        return self._robots[origin]

    def get(self, url: str, check_robots: bool = True) -> bytes:
        """Return the body of url, from the cache when possible."""
        url = urldefrag(url)[0]
        path = self.cache_path(url)
        if path.exists():
            return path.read_bytes()
        if check_robots and not self._robots_for(url).can_fetch(self.user_agent, url):
            raise RobotsDisallowed(url)
        log.debug("GET %s", url)
        body = self._http_get(url)
        tmp = path.with_suffix(".part")
        tmp.write_bytes(body)
        tmp.replace(path)
        return body

    def get_html(self, url: str) -> BeautifulSoup:
        return BeautifulSoup(decode_html(self.get(url)), "html.parser")


def decode_html(body: bytes) -> str:
    """Decode a page using its declared charset, else UTF-8, else Windows-1252."""
    head = body[:2048].decode("ascii", "replace")
    match = re.search(r"charset=[\"']?([A-Za-z0-9_-]+)", head, re.IGNORECASE)
    candidates = [match.group(1)] if match else []
    candidates += ["utf-8", "cp1252"]
    for encoding in candidates:
        try:
            return body.decode(encoding)
        except (LookupError, UnicodeDecodeError):
            continue
    return body.decode("latin-1")


# --------------------------------------------------------------------------
# Parsing the index
# --------------------------------------------------------------------------


@dataclass
class SongLink:
    title: str
    url: str


@dataclass
class Song:
    title: str
    url: str
    chart: str
    sort_key: str = field(init=False)

    def __post_init__(self) -> None:
        self.sort_key = sort_key(self.title)


def clean_text(text: str) -> str:
    return re.sub(r"\s+", " ", text.replace("\xa0", " ")).strip()


def same_site(url: str, base_url: str) -> bool:
    host = urlparse(url).netloc.lower().removeprefix("www.")
    base = urlparse(base_url).netloc.lower().removeprefix("www.")
    return host == base and urlparse(url).scheme in ("http", "https")


def page_links(soup: BeautifulSoup, page_url: str, base_url: str) -> list[tuple[str, str]]:
    """(text, absolute url) for every same-site link on a page, in page order."""
    links = []
    for anchor in soup.find_all(["a", "area"], href=True):
        href = anchor["href"].strip()
        if not href or href.lower().startswith(("mailto:", "javascript:")):
            continue
        url = urldefrag(urljoin(page_url, href))[0]
        if not same_site(url, base_url):
            continue
        text = clean_text(anchor.get_text(" ")) or clean_text(anchor.get("alt", "") or anchor.get("title", ""))
        links.append((text, url))
    return links


def frame_sources(soup: BeautifulSoup, page_url: str) -> list[str]:
    return [urljoin(page_url, f["src"]) for f in soup.find_all(["frame", "iframe"], src=True)]


def expand_frames(fetcher: Fetcher, url: str, depth: int = 0) -> list[tuple[str, BeautifulSoup]]:
    """The page at url plus, recursively, the pages of any frames it contains."""
    soup = fetcher.get_html(url)
    pages = [(url, soup)]
    if depth < 2:
        for src in frame_sources(soup, url):
            pages += expand_frames(fetcher, src, depth + 1)
    return pages


def is_nav_text(text: str) -> bool:
    lowered = text.lower().strip(" .:<>|[]()")
    return not lowered or lowered in NAV_WORDS or bool(LETTER_TEXT.match(text))


def find_letter_pages(fetcher: Fetcher, index_url: str, base_url: str) -> list[str]:
    """URLs of the per-letter song lists reachable from the index page."""
    letter_urls: list[str] = []
    for page_url, soup in expand_frames(fetcher, index_url):
        for text, url in page_links(soup, page_url, base_url):
            if LETTER_TEXT.match(text) and url not in letter_urls:
                letter_urls.append(url)
    return letter_urls


def extract_song_links(soup: BeautifulSoup, page_url: str, base_url: str, skip: set[str]) -> list[SongLink]:
    songs = []
    for text, url in page_links(soup, page_url, base_url):
        if url in skip or is_nav_text(text):
            continue
        if not urlparse(url).path.lower().endswith((".html", ".htm", ".txt", "/")):
            continue
        songs.append(SongLink(title=text, url=url))
    return songs


def collect_song_links(fetcher: Fetcher, base_url: str) -> list[SongLink]:
    """Every song title and link in the index, without duplicates."""
    index_url = urljoin(base_url, INDEX_PATH)
    letter_urls = find_letter_pages(fetcher, index_url, base_url)
    log.info("Found %d letter pages in the index", len(letter_urls))

    # Pages that are part of the index itself are never songs.
    skip = {index_url, urljoin(base_url, "/"), urljoin(base_url, "index.html"),
            urljoin(base_url, "VBook.html"), *letter_urls}
    pages = letter_urls or [index_url]

    found: dict[str, SongLink] = {}
    for letter_url in pages:
        for page_url, soup in expand_frames(fetcher, letter_url):
            skip.add(page_url)
            for link in extract_song_links(soup, page_url, base_url, skip):
                found.setdefault(link.url, link)
        log.info("%s: %d songs so far", letter_url, len(found))
    return list(found.values())


# --------------------------------------------------------------------------
# Parsing a song page
# --------------------------------------------------------------------------

BLOCK_TAGS = {"p", "div", "br", "tr", "li", "h1", "h2", "h3", "h4", "h5", "h6",
              "table", "ul", "ol", "center", "hr", "pre", "blockquote"}


def _text_with_breaks(node: Tag) -> str:
    """Text of node with <br> and block elements turned into line breaks."""
    parts: list[str] = []
    for child in node.descendants:
        if isinstance(child, NavigableString):
            if child.parent is not None and child.parent.name in ("script", "style", "title"):
                continue
            parts.append(str(child))
        elif isinstance(child, Tag) and child.name in BLOCK_TAGS:
            parts.append("\n")
    return "".join(parts)


def normalise_chart(text: str) -> str:
    text = text.replace("\r\n", "\n").replace("\r", "\n").replace("\xa0", " ").expandtabs(8)
    lines = [line.rstrip() for line in text.split("\n")]
    while lines and not lines[0].strip():
        lines.pop(0)
    while lines and not lines[-1].strip():
        lines.pop()
    # Collapse runs of more than two blank lines.
    out: list[str] = []
    blank = 0
    for line in lines:
        blank = blank + 1 if not line else 0
        if blank <= 2:
            out.append(line)
    return "\n".join(out)


def extract_chart(html: str, title: str) -> str:
    """The chord chart text of a song page, layout preserved."""
    soup = BeautifulSoup(html, "html.parser")
    pres = [p for p in soup.find_all(["pre", "xmp", "plaintext"]) if p.get_text().strip()]
    if pres:
        text = "\n\n".join(p.get_text() for p in pres)
    else:
        body = soup.body or soup
        for tag in body.find_all(["script", "style"]):
            tag.decompose()
        text = _text_with_breaks(body)
    chart = normalise_chart(text)
    # The title is printed above the chart; drop it if the page repeats it first.
    lines = chart.split("\n")
    if lines and clean_text(lines[0]).lower() == clean_text(title).lower():
        chart = normalise_chart("\n".join(lines[1:]))
    return chart


# --------------------------------------------------------------------------
# Sorting
# --------------------------------------------------------------------------

LEADING_ARTICLE = re.compile(r"^(the|a|an)\s+", re.IGNORECASE)


def sort_key(title: str) -> str:
    plain = unicodedata.normalize("NFKD", title).encode("ascii", "ignore").decode()
    plain = re.sub(r"^[^A-Za-z0-9]+", "", plain)
    plain = LEADING_ARTICLE.sub("", plain)
    return plain.casefold()


def group_letter(song: Song) -> str:
    first = song.sort_key[:1].upper()
    return first if first.isalpha() else "#"


# --------------------------------------------------------------------------
# PDF rendering
# --------------------------------------------------------------------------

# Characters the built-in PDF fonts lack, mapped to close equivalents.
CHAR_MAP = str.maketrans({
    "‘": "'", "’": "'", "“": '"', "”": '"',
    "–": "-", "—": "-", "…": "...", "♭": "b", "♯": "#",
    "♮": "", "Δ": "^", "∆": "^",
})


def pdf_safe(text: str) -> str:
    """Text the standard Latin-1 PDF fonts can draw."""
    text = text.translate(CHAR_MAP)
    return "".join(
        ch if ord(ch) < 256 else (unicodedata.normalize("NFKD", ch).encode("latin-1", "ignore").decode("latin-1") or "?")
        for ch in text
    )


@dataclass
class Layout:
    page_size: tuple[float, float]
    margin: float = 36.0
    title_size: float = 26.0
    max_font: float = 24.0
    min_font: float = 11.0
    leading: float = 1.25


def chart_font_size(lines: list[str], layout: Layout) -> float:
    width = layout.page_size[0] - 2 * layout.margin
    longest = max((len(line) for line in lines), default=1) or 1
    char_width = stringWidth("M", MONO_FONT, 1.0)  # Courier: 0.6 em
    return max(layout.min_font, min(layout.max_font, width / (longest * char_width)))


def wrap_line(line: str, max_chars: int) -> list[str]:
    """Split a line that is too wide, preferring a break at a space or bar line."""
    pieces = []
    while len(line) > max_chars:
        cut = max(line.rfind(" ", 0, max_chars), line.rfind("|", 0, max_chars) + 1)
        if cut <= max_chars // 2:
            cut = max_chars
        pieces.append(line[:cut].rstrip())
        line = line[cut:]
    pieces.append(line)
    return pieces


def draw_song(c: canvas.Canvas, song: Song, layout: Layout) -> int:
    """Draw one song starting on a new page; return the number of pages used."""
    page_w, page_h = layout.page_size
    lines = pdf_safe(song.chart).split("\n") or [""]
    size = chart_font_size(lines, layout)
    max_chars = int((page_w - 2 * layout.margin) / stringWidth("M", MONO_FONT, size))
    lines = [piece for line in lines for piece in wrap_line(line, max_chars)]
    step = size * layout.leading

    pages = 0
    i = 0
    while True:
        pages += 1
        y = page_h - layout.margin
        title = pdf_safe(song.title) + ("" if pages == 1 else " (cont.)")
        title_size = layout.title_size
        while title_size > 12 and stringWidth(title, TITLE_FONT, title_size) > page_w - 2 * layout.margin:
            title_size -= 1
        y -= title_size
        c.setFont(TITLE_FONT, title_size)
        c.drawString(layout.margin, y, title)
        y -= title_size * 0.9
        c.setLineWidth(0.75)
        c.line(layout.margin, y, page_w - layout.margin, y)
        y -= step * 1.2

        c.setFont(MONO_FONT, size)
        while i < len(lines) and y >= layout.margin:
            c.drawString(layout.margin, y, lines[i])
            y -= step
            i += 1
        if i >= len(lines):
            return pages
        c.showPage()


def build_pdf(songs: list[Song], output: Path, layout: Layout, group_bookmarks: bool = True) -> None:
    output.parent.mkdir(parents=True, exist_ok=True)
    c = canvas.Canvas(str(output), pagesize=layout.page_size)
    c.setTitle("The Vanilla Book")
    c.setAuthor("Ralph Patt")
    c.setSubject("Chord changes for jazz standards, from ralphpatt.com")
    c.setCreator("vanilla_book.py")
    c.showOutline()

    current_letter = None
    for n, song in enumerate(songs):
        if n:
            c.showPage()
        key = f"song{n}"
        c.bookmarkPage(key)
        level = 0
        if group_bookmarks:
            letter = group_letter(song)
            if letter != current_letter:
                c.bookmarkPage(f"letter{letter}")
                c.addOutlineEntry(letter, f"letter{letter}", level=0, closed=True)
                current_letter = letter
            level = 1
        c.addOutlineEntry(pdf_safe(song.title), key, level=level)
        draw_song(c, song, layout)
    c.save()


# --------------------------------------------------------------------------
# Main
# --------------------------------------------------------------------------


def download_songs(fetcher: Fetcher, links: list[SongLink]) -> list[Song]:
    songs = []
    for n, link in enumerate(links, 1):
        try:
            html = decode_html(fetcher.get(link.url))
        except requests.HTTPError as exc:
            log.error("Skipping %s (%s): %s", link.title, link.url, exc)
            continue
        chart = extract_chart(html, link.title)
        if not chart.strip():
            log.warning("No chart text found for %s (%s)", link.title, link.url)
        songs.append(Song(title=link.title, url=link.url, chart=chart))
        if n % 25 == 0 or n == len(links):
            log.info("Songs: %d/%d (%d network requests so far)", n, len(links), fetcher.network_requests)
    return songs


def parse_args(argv: list[str] | None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("-o", "--output", type=Path, default=Path("VanillaBook.pdf"),
                        help="PDF to write (default: %(default)s)")
    parser.add_argument("-c", "--cache", type=Path, default=Path("cache"),
                        help="folder for downloaded pages (default: %(default)s)")
    parser.add_argument("-d", "--delay", type=float, default=1.0,
                        help="seconds between requests, at least 1 (default: %(default)s)")
    parser.add_argument("--page-size", choices=sorted(PAGE_SIZES), default="ipad",
                        help="ipad = 4:3 portrait, a4 = A4 portrait (default: %(default)s)")
    parser.add_argument("--flat-bookmarks", action="store_true",
                        help="one flat bookmark list instead of grouping by first letter")
    parser.add_argument("--dry-run", action="store_true",
                        help="only parse the index and list the songs found")
    parser.add_argument("--base-url", default=DEFAULT_BASE_URL, help=argparse.SUPPRESS)
    parser.add_argument("-v", "--verbose", action="store_true", help="log every request")
    args = parser.parse_args(argv)
    if args.delay < 1.0 and urlparse(args.base_url).netloc.endswith("ralphpatt.com"):
        parser.error("--delay must be at least 1 second for ralphpatt.com")
    return args


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    logging.basicConfig(level=logging.DEBUG if args.verbose else logging.INFO,
                        format="%(levelname)s %(message)s")
    logging.getLogger("urllib3").setLevel(logging.WARNING)
    fetcher = Fetcher(args.cache, delay=args.delay)

    try:
        links = collect_song_links(fetcher, args.base_url)
        if not links:
            log.error("No song links found in the index. The site layout may have changed; "
                      "look at the cached index pages in %s.", args.cache)
            return 1
        log.info("Found %d songs in the index", len(links))
        if args.dry_run:
            for link in sorted(links, key=lambda l: sort_key(l.title)):
                print(f"{link.title}\t{link.url}")
            return 0
        songs = download_songs(fetcher, links)
    except RobotsDisallowed as exc:
        log.error("robots.txt does not allow fetching %s. Stopping.", exc)
        return 2

    songs.sort(key=lambda s: (s.sort_key, s.title))
    build_pdf(songs, args.output, Layout(PAGE_SIZES[args.page_size]),
              group_bookmarks=not args.flat_bookmarks)
    log.info("Wrote %s: %d songs, %d bookmarks; %d network requests this run",
             args.output, len(songs), len(songs), fetcher.network_requests)
    if len(songs) != len(links):
        log.warning("%d songs in the index but %d in the PDF", len(links), len(songs))
    return 0


if __name__ == "__main__":
    sys.exit(main())
