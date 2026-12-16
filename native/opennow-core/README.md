# CloudMatch conflict diagnostics

POPSW-21 and POPCTL-20 cover core logging and delivery. On a recognized session creation conflict the core writes a warning to stderr. The device fixture produces this example.

```
[rasbari:warn] cloudmatch_conflict: category=device_limit http=403
```

Search ingest for cloudmatch_conflict and the session ID after the box goes idle and its backlog drains. The controller attaches session context separately. The line contains only a fixed category and HTTP status.

The first word of the description must explicitly name the device, account or user limit for device_limit, account_limit or user_limit. The account and user cases are synthetic. Otherwise code_4af1201e, session_limit and status_11 identify the evidence without guessing the scope. HTTP 401 stays on the authentication path. The caller still gets the same session_conflict error for conflicts.

Run `cargo test --offline --locked --manifest-path native/opennow-core/Cargo.toml` from the repo root. Filter to `create_conflicts_preserve_resumable_details_for_one_discovery` to see five example warnings. Delivery needs a POP release with this core. Older generic errors cannot be reclassified.
