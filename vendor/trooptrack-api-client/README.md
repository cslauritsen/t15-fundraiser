# trooptrack-api-client (vendored)

Copied from `troop15-mcp/crates/trooptrack-api-client` at commit `4cbf03c`. Don't edit the
source here; change it upstream and re-copy.

Only `Cargo.toml` differs from upstream: it has no workspace inheritance and uses
`rustls-tls` instead of `native-tls`.

Once the crate is published, drop this directory, remove it from the workspace `members`, and
point `backend/Cargo.toml` at the git or registry dependency instead.
