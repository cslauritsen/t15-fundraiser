# trooptrack-api-client (vendored)

Copied from `troop15-mcp/crates/trooptrack-api-client` at commit `4cbf03c`. Don't edit the
source here; change it upstream and re-copy.

Differences from upstream:

- `Cargo.toml` has no workspace inheritance and uses `rustls-tls` instead of `native-tls`.
- `src/models.rs` decodes fields leniently (`models::lenient`) and fixes types that didn't match
  what TroopTrack sends: event ids, nights and miles are numbers, and the registration/guest
  flags are booleans. The same change for troop15-mcp is in
  `../t15-fundraiser-patches/troop15-mcp-lenient-models.patch` (apply it there with `git apply`);
  once it's upstream, this copy matches again.

- `src/lib.rs` retries requests (`RetryPolicy`, `RetryHook`, `ApiError::RetryAfterTooLong`): a
  429 for any method, and 502/503/504, connection failures and timeouts for idempotent methods,
  waiting as `Retry-After` says or backing off with jitter. `Cargo.toml` adds `tokio` (time) and
  `httpdate` for it. The same change for troop15-mcp is
  `../t15-fundraiser-patches/troop15-mcp-retry.patch` (`git apply` there; troop15-mcp already
  depends on tokio, so only `httpdate` needs adding to its manifest).

Once the crate is published, drop this directory, remove it from the workspace `members`, and
point `backend/Cargo.toml` at the git or registry dependency instead.
