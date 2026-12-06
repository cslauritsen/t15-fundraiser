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
