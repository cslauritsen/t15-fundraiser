# Vanilla Book to PDF

`vanilla_book.py` downloads every song page of Ralph Patt's
[Vanilla Book](http://www.ralphpatt.com/VBook.html) and builds one PDF for
ForScore. Each song starts on a new page, in a monospace font so bar lines
stay aligned. The PDF has one bookmark per song, sorted alphabetically. A
leading "The", "A" or "An" is ignored when sorting.

The content is Ralph Patt's work, offered free on his site. Keep the PDF for
personal offline use and do not redistribute it.

## Install

```sh
python3 -m venv .venv
source .venv/bin/activate
pip install -r requirements.txt
```

## Run

First check that the index parses. This downloads only robots.txt and the
index pages, then lists the songs it found:

```sh
python vanilla_book.py --dry-run
```

Then build the PDF:

```sh
python vanilla_book.py -o VanillaBook.pdf -c cache --delay 1.5
```

| Option | Default | Meaning |
| --- | --- | --- |
| `-o`, `--output` | `VanillaBook.pdf` | PDF to write |
| `-c`, `--cache` | `cache` | Folder for downloaded pages |
| `-d`, `--delay` | `1.0` | Seconds between requests (at least 1) |
| `--page-size` | `ipad` | `ipad` (768 x 1024 pt, 4:3) or `a4` |
| `--flat-bookmarks` | off | One flat list instead of grouping by first letter |
| `--dry-run` | off | List the songs found, download nothing else |
| `-v` | off | Log every request |

With about 400 songs and a 1 second delay, the first run takes about 7
minutes. Reruns read the cache and make no network requests. Delete the cache
folder to download everything again.

## How it behaves on the site

- It reads robots.txt first and stops (exit code 2) if robots.txt forbids a
  page it needs.
- Requests run one at a time, at least `--delay` seconds apart, with a
  descriptive User-Agent.
- Failed requests (connection errors, HTTP 429 and 5xx) are retried 4 times
  with exponential backoff. A song page that returns 404 is skipped and logged.

## If the PDF looks wrong

The parser was written without seeing the real site, so it guesses:

- Letter pages are links on `Song.html` whose text is a single letter, such
  as "A". Framesets are followed.
- Song links are the other links on those letter pages, minus navigation
  such as "Home" or "Back".
- The chart is the text of the `<pre>` blocks on a song page. If a page has
  none, the chart is the page text, with `<br>` and block elements turned into
  line breaks.

If the song count or a chart is off, look at the cached pages in `cache/`
and adjust `find_letter_pages`, `extract_song_links` or `extract_chart`.

## Tests

The tests serve the sample pages in `tests/sample_site` on localhost. They
never contact ralphpatt.com.

```sh
python -m pytest tests
```

## Check the result

- Open the PDF in Preview. The sidebar's table of contents lists every song.
- The log's last line gives the song count. A warning appears if it differs
  from the number of songs in the index.
- Compare five songs with the website.
- Import the PDF into ForScore. The bookmarks appear in its table of contents.
