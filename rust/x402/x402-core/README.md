# x402-core

Core types, server logic, facilitator client, and HTTP utilities for the
[x402 payment protocol](https://x402.org).

## Most users want a higher-level crate

If you're building an axum HTTP service, depend on
[`x402-axum`](../x402-axum) instead — it re-exports the public surface
of `x402-core` you'll need (`RoutesConfig`, `X402ResourceServer`, hook
types, etc.) and adds the Tower middleware. Direct dependence on
`x402-core` is for:

- Implementing protocol extensions (custom schemes, custom mechanisms).
- Building middleware for non-axum frameworks (actix, warp, etc.).
- Embedding x402 verification into a non-HTTP context.

## Install

Published as `okxweb3-app-x402-core`; `use` path is `x402_core::*`.

```toml
[dependencies]
okxweb3-app-x402-core = "0.4.1"
```

```rust
use x402_core::server::X402ResourceServer;
```

## Upgrading to 0.4.1

Update the dependency to at least 0.4.1 and refresh the application lockfile.
Public API signatures and the minimum Rust version are unchanged. Applications
with custom settlement integrations should validate those flows before rollout.

## What's inside

- `types` — `PaymentRequirements`, `PaymentPayload`, `Scheme`, `Network`,
  and the rest of the wire-format types from the x402 spec.
- `error` — Unified `X402Error` enum with all protocol-defined error codes.
- `schemas` — Validation logic (Rust equivalent of the TypeScript Zod
  schemas from upstream x402).
- `server` — `X402ResourceServer`: the per-call API for verifying and
  settling payments against a facilitator.
- `http` — Per-route configuration types and lifecycle hooks shared with
  HTTP-framework adapters (`x402-axum`).
- `http_facilitator_client` — HTTP client to a remote facilitator service.

See [`docs.rs`](https://docs.rs/x402-core) (when published) or
`cargo doc --open -p x402-core` for the full module tree.

## Subscription cache compatibility

When upgrading to 0.4, update any direct x402 core, evm, and axum dependencies
together; types from 0.3 and 0.4 are not interchangeable.

`SubscriptionRecord` includes the authoritative `merchant`. Custom stores must
persist this field, and Rust struct literals must initialize it. Existing JSON
records without it still deserialize, but the axum access flow refreshes them
from the facilitator before granting access. An unknown merchant cannot
authorize a resource; do not populate it from the requested route's `pay_to`.

## License

Apache-2.0. See [LICENSE](../../LICENSE).
