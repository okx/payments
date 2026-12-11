# payment-router-axum

Dual-protocol (MPP + x402) payment router Tower Layer for axum. Lets a single
axum app serve both protocols on the same URL via the **Adapter pattern**:

- `Authorization: Payment <b64>` → MPP flow (handled by `MppAdapter`).
- `X-Payment: <b64>` → x402 flow (handled by `X402Adapter`).
- Neither header → 402 with multi-row `WWW-Authenticate` + `PAYMENT-REQUIRED`
  challenges generated in parallel.

The business handler is registered **once** and is protocol-agnostic. Each
adapter wraps the inner service with its own native middleware (no MPP /
x402 SDK is patched or duplicated).

See the crate-level docs (`cargo doc --open -p payment-router-axum`) for the
trait surface and route-matching contract.

## Install

Published as `okxweb3-app-payment-router-axum`; `use` path is `payment_router_axum::*`.
Requires Rust 1.91 or newer.

```toml
[dependencies]
okxweb3-app-payment-router-axum = "0.4.1"
```

```rust
use payment_router_axum::PaymentRouterLayer;
```

`okxweb3-app-mpp`, `okxweb3-app-x402-axum`, `okxweb3-app-x402-core`, and `mpp` are pulled in transitively.

### Upgrading to 0.4.1

Update `okxweb3-app-payment-router-axum` and any direct x402 core or axum
dependencies to at least 0.4.1, then refresh the application lockfile. MPP 0.3 and
EVM 0.4 remain compatible. Public API signatures and the minimum Rust version
are unchanged. Applications with custom protocol routing or MPP session handlers
should validate those integrations before rollout.

### Upgrading from 0.3

This release depends on MPP 0.3. If the application also directly constructs
`mpp_evm::EvmMpp` for `MppAdapter::new`, update its dependency to
`okxweb3-app-mpp = "0.3"`; an MPP 0.2 value cannot be passed to the new adapter.
`MppRouteConfig` fields and adapter constructor arguments are unchanged.
Direct calls to the MPP facade must follow the
[MPP migration notes](../mpp/README.md#route-amount-and-currency-verification-migration).

The x402 dependencies are now 0.4. Update any direct x402 core, evm, and axum
dependencies to 0.4 as well; types from 0.3 and 0.4 are not interchangeable.
Custom subscription stores must follow the
[subscription cache migration notes](../x402/x402-core/README.md#subscription-cache-compatibility).

## Runnable example

[`examples/dual_protocol_server.rs`](examples/dual_protocol_server.rs) —
matches the TypeScript `payment-router/demo/dual.ts` shape: one route,
two adapters, single-source per-route typed configs.

```bash
export MPP_SA_URL=... MPP_SA_KEY=... MPP_SA_SECRET=... MPP_SA_PASSPHRASE=...
export MPP_SECRET_KEY=... MPP_REALM=... MPP_CURRENCY=0x... MPP_RECIPIENT=0x...
export X402_API_KEY=... X402_SECRET_KEY=... X402_PASSPHRASE=... X402_PAY_TO=0x...

cargo run -p payment-router-axum --example dual_protocol_server
```

## API shape (Go-aligned)

- **Service-level** (one `EvmMpp` per merchant): `chain_id`,
  `recipient`, `secret_key`, `realm` — set on `EvmConfig`.
- **Method-level** (on `EvmCharge` / `EvmSessionMethod`): SA client,
  `fee_payer`, `splits`, `resource_url`, session signer / store.
- **Per-route** (typed structs on `UnifiedRouteConfig`):
  - `MppRouteConfig { intent, amount, currency, description, ... }`
  - `X402RouteConfig { accepts, description, mime_type, ... }`

`intent: "charge"` or `"session"` picks the EVM method that handles
the route. Add session support by chaining
`.with_session(EvmSessionMethod::new(sa).with_signer(signer))` on the
`EvmMpp` builder.

## Testing

```bash
cargo test -p payment-router-axum
```

Adapter / detector / router / merger / conformance coverage. No external
services required.

## License

Apache-2.0. See [LICENSE](../LICENSE).
