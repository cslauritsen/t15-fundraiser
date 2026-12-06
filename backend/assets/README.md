# Admin stylesheet

`admin.src.css` is the Tailwind CSS v4 source; `admin.css` is the built, minified output. Both
are committed, and `backend/src/admin.rs` embeds `admin.css` with `include_str!` and serves it at
`/admin/admin.css`. Cargo and the Dockerfile do not need Tailwind: it is only needed when you
change `admin.src.css`.

Rebuild with the [Tailwind standalone CLI](https://github.com/tailwindlabs/tailwindcss/releases)
(no Node needed; v4.x), from the repository root:

    tailwindcss -i backend/assets/admin.src.css -o backend/assets/admin.css --minify

Add `--watch` while iterating. Commit both files together. The source uses `@apply` on the
existing HTML elements and a few semantic classes (`btn-primary`, `btn-danger`, `btn-subtle`,
`btn-sm`, `.btn` on links, `.alert`, `.notice`, `.dup`), so the Rust markup needs no utility
classes and Tailwind does not scan the Rust sources (`source(none)`).

## Phone layout

Everything at or below 700px wide (`max-[700px]:` in `admin.src.css`) is the phone layout: the
navigation collapses behind a "Menu" bar (see `admin_nav()` in `backend/src/admin.rs`), wide tables
scroll sideways inside their own box with a button column pinned to the right edge, fields are
full width with 16px text (iOS zooms into smaller fields), and buttons and links are at least
40px tall. Check a change at about 390px wide; the viewport meta tag in `ADMIN_STYLE` is what makes
any of it apply.

If you only have npm, `npm i @tailwindcss/cli@4.3.5 tailwindcss@4.3.5` in a scratch folder and run
the CLI there on a copy of `admin.src.css` (the npm CLI resolves `@import "tailwindcss"` next to
the input file, which the standalone binary doesn't need). The same version reproduces the
committed `admin.css` byte for byte.
