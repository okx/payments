//! `MppAdapter` — MPP protocol adapter (spec §3 / §6.2).
//!
//! Thin shell. Delegates challenge construction / verify (HMAC + expiry
//! + SA-API roundtrip) to [`mpp_evm::EvmMpp`]; formats headers via
//! upstream `format_www_authenticate` / `format_receipt` pub helpers.
//! No custom crypto, no custom serialization.
//!
//! On request:
//! 1. Parse `Authorization: Payment <b64>` header.
//! 2. Require the credential intent to match the route, then dispatch:
//!    - `"charge"`  → [`EvmMpp::verify_charge`]
//!    - `"session"` → [`EvmMpp::verify_session`]
//!    Both verifiers run HMAC + expiry + SA verify internally.
//! 3. On success: return session management responses directly; charge and
//!    voucher requests call `inner`. Append `Payment-Receipt` in both cases.
//! 4. On failure / missing: return 402 with `WWW-Authenticate: Payment ...`
//!    built from upstream `format_www_authenticate`.

use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::Body;
use http::{header, request::Parts, HeaderMap, HeaderValue, Request, Response, StatusCode};
use mpp::protocol::core::headers::{
    format_receipt, format_www_authenticate, PAYMENT_RECEIPT_HEADER, WWW_AUTHENTICATE_HEADER,
};
use mpp_evm::{ChargeRouteParams, EvmMpp, SessionRouteParams};
use tower::util::BoxCloneSyncService;
use tower::{Service, ServiceExt};

use crate::adapter::{ChallengeFuture, ChallengeResponse, InnerService, ProtocolAdapter};
use crate::config::AdapterConfig;

/// Typed per-route config consumed by [`MppAdapter`].
///
/// `intent` selects which EVM method handles this route — `"charge"`
/// (one-shot) or `"session"` (channel-based pay-as-you-go).
///
/// Service-level state (chain id, recipient, secret key, realm) lives
/// on the [`EvmMpp`] facade; method-level state ([`mpp_evm::EvmCharge`]
/// configuration, [`mpp_evm::EvmSessionMethod`] state) is also held
/// there. This struct carries only what varies per route.
#[derive(Debug, Clone, Default)]
pub struct MppRouteConfig {
    /// Either `"charge"` or `"session"`. Defaults to `"charge"` when
    /// omitted (`""`).
    pub intent: String,
    /// Payment amount as a base-units integer string.
    pub amount: String,
    /// ERC-20 token contract address.
    pub currency: String,
    /// Optional human-readable description (echoed into the
    /// `WWW-Authenticate` challenge).
    pub description: Option<String>,
    /// Optional merchant reference id (charge only; session has no
    /// slot for it in the upstream `SessionRequest`).
    pub external_id: Option<String>,
    /// Session-only: billing unit (e.g. `"request"`, `"byte"`).
    pub unit_type: Option<String>,
    /// Session-only: suggested initial deposit (base units, stringified).
    pub suggested_deposit: Option<String>,
}

/// MPP adapter. Spec §9: built-in priority = 10 (tried before x402).
///
/// Wraps an [`EvmMpp`] facade which carries the service-level config
/// (`chain_id` / `recipient` / `secret_key` / `realm`) and both
/// charge + session method handlers. The adapter reads
/// [`MppRouteConfig::intent`] on every request to pick which method
/// handles the route.
#[derive(Clone)]
pub struct MppAdapter {
    mpp: Arc<EvmMpp>,
    priority: u32,
}

impl MppAdapter {
    /// Construct with the default priority (10).
    pub fn new(mpp: Arc<EvmMpp>) -> Self {
        Self { mpp, priority: 10 }
    }

    /// Override the default priority. User extensions should prefer 100+.
    pub fn with_priority(mut self, priority: u32) -> Self {
        self.priority = priority;
        self
    }
}

impl ProtocolAdapter for MppAdapter {
    fn name(&self) -> &str {
        "mpp"
    }

    fn priority(&self) -> u32 {
        self.priority
    }

    fn detect(&self, parts: &Parts) -> bool {
        parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .map(|v| {
                // Case-insensitive per RFC 7235. "Payment " prefix is the
                // scheme; trailing content is the credential.
                v.split(',')
                    .map(str::trim)
                    .any(|s| s.len() >= 8 && s[..8].eq_ignore_ascii_case("payment "))
            })
            .unwrap_or(false)
    }

    fn get_challenge<'a>(
        &'a self,
        _parts: &'a Parts,
        route_cfg: &'a AdapterConfig,
    ) -> ChallengeFuture<'a> {
        let mpp = self.mpp.clone();
        let cfg = route_cfg.downcast_ref::<MppRouteConfig>().cloned();
        Box::pin(async move {
            let cfg =
                cfg.ok_or_else(|| "mpp adapter: route config is not MppRouteConfig".to_string())?;
            if cfg.amount.is_empty() {
                return Err("mpp route config missing `amount`".to_string());
            }
            if cfg.currency.is_empty() {
                return Err("mpp route config missing `currency`".to_string());
            }

            let challenge = match resolve_intent(&cfg.intent)? {
                Intent::Charge => mpp
                    .charge_challenge(ChargeRouteParams {
                        amount: &cfg.amount,
                        currency: &cfg.currency,
                        description: cfg.description.as_deref(),
                        external_id: cfg.external_id.as_deref(),
                    })
                    .map_err(|e| format!("mpp charge challenge failed: {e}"))?,
                Intent::Session => mpp
                    .session_challenge(SessionRouteParams {
                        amount: &cfg.amount,
                        currency: &cfg.currency,
                        description: cfg.description.as_deref(),
                        external_id: cfg.external_id.as_deref(),
                        unit_type: cfg.unit_type.as_deref(),
                        suggested_deposit: cfg.suggested_deposit.as_deref(),
                        splits: None,
                    })
                    .map_err(|e| format!("mpp session challenge failed: {e}"))?,
            };
            let www = format_www_authenticate(&challenge)
                .map_err(|e| format!("mpp format_www_authenticate failed: {e}"))?;
            let mut map = HeaderMap::new();
            map.append(
                WWW_AUTHENTICATE_HEADER,
                HeaderValue::from_str(&www).map_err(|e| e.to_string())?,
            );
            Ok(Some(ChallengeResponse::headers_only(map)))
        })
    }

    fn enrich_request_extensions(
        &self,
        extensions: &mut http::Extensions,
        route: &crate::UnifiedRouteConfig,
    ) {
        if let Some(cfg) = route
            .adapter_configs
            .get("mpp")
            .and_then(|c| c.downcast_ref::<MppRouteConfig>())
        {
            extensions.insert(cfg.clone());
        }
    }

    fn make_service(&self, inner: InnerService) -> InnerService {
        BoxCloneSyncService::new(MppVerifyService {
            inner,
            mpp: self.mpp.clone(),
        })
    }
}

#[derive(Debug, Clone, Copy)]
enum Intent {
    Charge,
    Session,
}

fn resolve_intent(raw: &str) -> Result<Intent, String> {
    match raw {
        "" | "charge" => Ok(Intent::Charge),
        "session" => Ok(Intent::Session),
        other => Err(format!(
            "mpp adapter: unsupported intent {other:?} (expected \"charge\" or \"session\")"
        )),
    }
}

/// Tower Service that decodes the `Authorization: Payment …` header,
/// dispatches to charge or session verify on the `EvmMpp` facade by
/// reading the credential's challenge `intent`, calls the inner handler
/// on success, and appends `Payment-Receipt` to the response.
#[derive(Clone)]
struct MppVerifyService {
    inner: InnerService,
    mpp: Arc<EvmMpp>,
}

impl Service<Request<Body>> for MppVerifyService {
    type Response = Response<Body>;
    type Error = Infallible;
    type Future = Pin<
        Box<dyn std::future::Future<Output = Result<Response<Body>, Infallible>> + Send + 'static>,
    >;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        let mpp = self.mpp.clone();
        let inner = self.inner.clone();

        Box::pin(async move {
            let auth = match req
                .headers()
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string())
            {
                Some(a) => a,
                None => {
                    return Ok(error_response(
                        StatusCode::UNAUTHORIZED,
                        "missing Authorization header",
                    ));
                }
            };

            let route = match req.extensions().get::<MppRouteConfig>() {
                Some(cfg) => cfg.clone(),
                None => {
                    return Ok(error_response(
                        StatusCode::PAYMENT_REQUIRED,
                        "missing MPP route payment requirements",
                    ))
                }
            };
            let expected_intent = match resolve_intent(&route.intent) {
                Ok(Intent::Charge) => "charge",
                Ok(Intent::Session) => "session",
                Err(e) => return Ok(error_response(StatusCode::PAYMENT_REQUIRED, &e)),
            };
            let credential = match mpp::protocol::core::parse_authorization(&auth) {
                Ok(credential) => credential,
                Err(e) => return Ok(error_response(StatusCode::PAYMENT_REQUIRED, &e.to_string())),
            };
            if credential.challenge.intent.to_string() != expected_intent {
                return Ok(error_response(
                    StatusCode::PAYMENT_REQUIRED,
                    "credential intent does not match current route",
                ));
            }

            let (receipt, management_response) = if expected_intent == "session" {
                let result = match mpp
                    .verify_session(&auth, &route.amount, &route.currency)
                    .await
                {
                    Ok(result) => result,
                    Err(e) => return Ok(error_response(StatusCode::PAYMENT_REQUIRED, &e)),
                };
                let management = matches!(
                    credential.payload.get("action").and_then(|v| v.as_str()),
                    Some("open" | "topUp" | "close")
                );
                if management && result.management_response.is_none() {
                    return Ok(error_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "missing session management response",
                    ));
                }
                // Voucher responses also carry accounting metadata. Only
                // management actions short-circuit the paid business handler.
                (
                    result.receipt,
                    if management {
                        result.management_response
                    } else {
                        None
                    },
                )
            } else {
                match mpp
                    .verify_charge(&auth, &route.amount, &route.currency)
                    .await
                {
                    Ok(receipt) => (receipt, None),
                    Err(e) => return Ok(error_response(StatusCode::PAYMENT_REQUIRED, &e)),
                }
            };

            let mut resp = if let Some(body) = management_response {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&body).expect("JSON value serializes"),
                    ))
                    .expect("static management response")
            } else {
                inner.oneshot(req).await?
            };
            match format_receipt(&receipt) {
                Ok(header_str) => match HeaderValue::from_str(&header_str) {
                    Ok(hv) => {
                        if !resp.headers().contains_key(PAYMENT_RECEIPT_HEADER) {
                            resp.headers_mut().insert(PAYMENT_RECEIPT_HEADER, hv);
                        }
                    }
                    Err(e) => tracing::error!(err=%e, "invalid Payment-Receipt header"),
                },
                Err(e) => tracing::error!(err=%e, "format_receipt failed"),
            }
            Ok(resp)
        })
    }
}

fn error_response(status: StatusCode, msg: &str) -> Response<Body> {
    let body = serde_json::json!({
        "type": "about:blank",
        "title": status.canonical_reason().unwrap_or(""),
        "status": status.as_u16(),
        "detail": msg,
    });
    let bytes = serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/problem+json")
        .body(Body::from(bytes))
        .unwrap_or_else(|_| {
            Response::builder()
                .status(status)
                .body(Body::empty())
                .expect("static error response")
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::Request;
    use mpp_evm::sa_client::SaApiClient;
    use mpp_evm::types::{
        ChannelStatus, ChargeReceipt, CloseRequestPayload, SessionReceipt, SettleRequestPayload,
    };
    use mpp_evm::{EvmCharge, EvmConfig, EvmMpp, EvmSessionMethod, SaApiError};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn parts_with_header(name: &str, val: &str) -> Parts {
        let req = Request::builder()
            .header(name, val)
            .body(Body::empty())
            .unwrap();
        let (parts, _) = req.into_parts();
        parts
    }

    fn parts_no_auth() -> Parts {
        let (parts, _) = Request::new(Body::empty()).into_parts();
        parts
    }

    /// Minimal `SaApiClient` stub. Detect/get_challenge tests never reach
    /// the SA backend; methods are wired only to fail loudly so a future
    /// mistake doesn't silently exercise them.
    #[derive(Debug, Default)]
    struct StubSa {
        calls: AtomicUsize,
        allow_top_up: bool,
    }

    impl StubSa {
        fn unexpected_call(&self, operation: &str) -> ! {
            self.calls.fetch_add(1, Ordering::SeqCst);
            panic!("StubSa: unexpected {operation}")
        }
    }

    #[async_trait::async_trait]
    impl SaApiClient for StubSa {
        async fn charge_settle(&self, _: &serde_json::Value) -> Result<ChargeReceipt, SaApiError> {
            self.unexpected_call("charge_settle")
        }
        async fn charge_verify_hash(
            &self,
            _: &serde_json::Value,
        ) -> Result<ChargeReceipt, SaApiError> {
            self.unexpected_call("charge_verify_hash")
        }
        async fn session_open(&self, _: &serde_json::Value) -> Result<SessionReceipt, SaApiError> {
            self.unexpected_call("session_open")
        }
        async fn session_top_up(
            &self,
            body: &serde_json::Value,
        ) -> Result<SessionReceipt, SaApiError> {
            if self.allow_top_up {
                self.calls.fetch_add(1, Ordering::SeqCst);
                return Ok(serde_json::from_value(serde_json::json!({
                    "method":"evm", "intent":"session", "status":"success",
                    "timestamp":"2026-04-01T12:00:00Z", "chainId":196,
                    "channelId":body["payload"]["channelId"], "reference":"fixture"
                }))
                .unwrap());
            }
            self.unexpected_call("session_top_up")
        }
        async fn session_settle(
            &self,
            _: &SettleRequestPayload,
        ) -> Result<SessionReceipt, SaApiError> {
            self.unexpected_call("session_settle")
        }
        async fn session_close(
            &self,
            _: &CloseRequestPayload,
        ) -> Result<SessionReceipt, SaApiError> {
            self.unexpected_call("session_close")
        }
        async fn session_status(&self, _: &str) -> Result<ChannelStatus, SaApiError> {
            self.unexpected_call("session_status")
        }
    }

    fn fixture_mpp(with_session: bool) -> Arc<EvmMpp> {
        fixture_mpp_with_sa(with_session).0
    }

    fn fixture_mpp_with_sa(with_session: bool) -> (Arc<EvmMpp>, Arc<StubSa>) {
        let sa = Arc::new(StubSa::default());
        (fixture_mpp_with_client(with_session, sa.clone()), sa)
    }

    fn fixture_mpp_with_client(with_session: bool, sa: Arc<StubSa>) -> Arc<EvmMpp> {
        let mut builder = EvmMpp::builder(EvmConfig {
            chain_id: 196,
            recipient: "0x4b22fdbc399bd422b6fefcbce95f76642ea29df1".into(),
            secret_key: "test-secret".into(),
            realm: "test.local".into(),
        })
        .with_charge(EvmCharge::new(sa.clone()).with_fee_payer(true));
        if with_session {
            builder = builder.with_session(EvmSessionMethod::new(sa.clone()));
        }
        Arc::new(builder.build().expect("build EvmMpp"))
    }

    fn adapter() -> MppAdapter {
        MppAdapter::new(fixture_mpp(false))
    }

    #[tokio::test]
    async fn management_short_circuits_but_vouchers_still_bill_and_serve() {
        use mpp::protocol::core::{format_authorization, PaymentCredential};
        let sa = Arc::new(StubSa {
            allow_top_up: true,
            ..Default::default()
        });
        let mpp = fixture_mpp_with_client(true, sa.clone());
        let store = mpp.session_method().unwrap().store();
        let currency = "0x74b7F16337b8972027F6196A17a631aC6dE26d22";
        let channel_id = format!("0x{}", "ab".repeat(32));
        let account = mpp.config().recipient.parse().unwrap();
        // An already-accepted voucher isolates HTTP dispatch/accounting from
        // cryptographic verification, which is tested in mpp-evm's own suite.
        store
            .put(mpp_evm::ChannelRecord {
                channel_id: channel_id.clone(),
                chain_id: 196,
                escrow_contract: mpp_evm::DEFAULT_ESCROW_CONTRACT.parse().unwrap(),
                payer: account,
                payee: account,
                authorized_signer: account,
                deposit: 1000,
                highest_voucher_amount: 1000,
                highest_voucher_signature: Some(vec![1u8; 65].into()),
                min_voucher_delta: None,
                spent: 0,
                units: 0,
            })
            .await;
        let challenge = mpp
            .session_challenge(SessionRouteParams {
                amount: "100",
                currency,
                description: None,
                external_id: None,
                unit_type: None,
                suggested_deposit: None,
                splits: None,
            })
            .unwrap();
        let auth = |payload| {
            format_authorization(&PaymentCredential::new(challenge.to_echo(), payload)).unwrap()
        };
        let mut routes = Vec::new();
        for (path, intent) in [("/session", "session"), ("/charge", "charge")] {
            routes.push((
                format!("POST {path}"),
                crate::UnifiedRouteConfig::builder()
                    .adapter(
                        "mpp",
                        MppRouteConfig {
                            intent: intent.into(),
                            amount: "100".into(),
                            currency: currency.into(),
                            ..Default::default()
                        },
                    )
                    .build(),
            ));
        }
        let layer = crate::PaymentRouterLayer::new(crate::PaymentRouterConfig {
            routes,
            protocols: vec![Arc::new(MppAdapter::new(mpp))],
            on_error: None,
        })
        .unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let handler_hits = hits.clone();
        let handler = axum::routing::post(move || {
            let hits = handler_hits.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                "business"
            }
        });
        let app = axum::Router::new()
            .route("/session", handler.clone())
            .route("/charge", handler)
            .layer(layer);
        let request = |path: &str, auth: String| {
            Request::builder()
                .method("POST")
                .uri(path)
                .header(header::AUTHORIZATION, auth)
                .body(Body::empty())
                .unwrap()
        };
        let topup = auth(
            serde_json::json!({"action":"topUp","channelId":channel_id,"additionalDeposit":"100"}),
        );
        let mut forged = mpp::protocol::core::parse_authorization(&topup).unwrap();
        forged.challenge.id.push('x');
        let response = app
            .clone()
            .oneshot(request("/session", format_authorization(&forged).unwrap()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYMENT_REQUIRED);
        assert_eq!(sa.calls.load(Ordering::SeqCst), 0);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert_eq!(store.get(&channel_id).await.unwrap().deposit, 1000);

        let response = app
            .clone()
            .oneshot(request("/session", topup))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().contains_key(PAYMENT_RECEIPT_HEADER));
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()["action"],
            "topUp"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        let channel = store.get(&channel_id).await.unwrap();
        assert_eq!(
            (channel.deposit, channel.spent, channel.units),
            (1100, 0, 0)
        );

        let voucher = auth(
            serde_json::json!({"action":"voucher","channelId":channel_id,
            "cumulativeAmount":"1000","signature":format!("0x{}","01".repeat(65))}),
        );
        let response = app
            .clone()
            .oneshot(request("/session", voucher.clone()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().contains_key(PAYMENT_RECEIPT_HEADER));
        assert_eq!(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()[..],
            b"business"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let channel = store.get(&channel_id).await.unwrap();
        assert_eq!((channel.spent, channel.units), (100, 1));

        let response = app.oneshot(request("/charge", voucher)).await.unwrap();
        assert_eq!(response.status(), StatusCode::PAYMENT_REQUIRED);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(store.get(&channel_id).await.unwrap(), channel);
        assert_eq!(sa.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn x402_headers_cannot_bypass_mpp_only_routes() {
        use crate::adapters::{X402Adapter, X402RouteConfig};
        use mpp::protocol::core::parse_www_authenticate;
        use x402_core::{http::OkxHttpFacilitatorClient, server::X402ResourceServer};

        // These requests must not reach a facilitator or the SA client.
        let facilitator =
            OkxHttpFacilitatorClient::with_url("http://127.0.0.1:9", "", "", "").unwrap();
        let x402 = X402Adapter::new(X402ResourceServer::new(facilitator)).build();
        let (mpp, sa) = fixture_mpp_with_sa(false);
        let currency = "0x74b7F16337b8972027F6196A17a631aC6dE26d22";
        let mpp_route = crate::UnifiedRouteConfig::builder()
            .adapter(
                "mpp",
                MppRouteConfig {
                    intent: "charge".into(),
                    amount: "100".into(),
                    currency: currency.into(),
                    ..Default::default()
                },
            )
            .build();
        let layer = crate::PaymentRouterLayer::new(crate::PaymentRouterConfig {
            routes: vec![
                ("GET /paid".into(), mpp_route.clone()),
                ("GET /paid/:id".into(), mpp_route),
                (
                    "GET /x402-only".into(),
                    crate::UnifiedRouteConfig::builder()
                        .adapter("x402", X402RouteConfig::default())
                        .build(),
                ),
            ],
            protocols: vec![Arc::new(MppAdapter::new(mpp)), Arc::new(x402)],
            on_error: None,
        })
        .unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let handler_hits = hits.clone();
        let paid = axum::routing::get(move || {
            let hits = handler_hits.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                "paid business response"
            }
        });
        let app = axum::Router::new()
            .route("/paid", paid.clone())
            .route("/paid/{id}", paid)
            .route("/health", axum::routing::get(|| async { "healthy" }))
            .layer(layer);

        for path in ["/paid", "/paid/42"] {
            for payment_header in ["x-payment", "payment-signature"] {
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .uri(path)
                            .header(payment_header, "invalid")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::PAYMENT_REQUIRED);
                assert!(!response.headers().contains_key("payment-required"));
                let challenge = parse_www_authenticate(
                    response.headers()[header::WWW_AUTHENTICATE]
                        .to_str()
                        .unwrap(),
                )
                .unwrap();
                assert_eq!(challenge.intent.to_string(), "charge");
                assert_eq!(hits.load(Ordering::SeqCst), 0);
                assert_eq!(sa.calls.load(Ordering::SeqCst), 0);
            }
        }

        let free_response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header("x-payment", "invalid")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(free_response.status(), StatusCode::OK);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    /// Real loopback HTTP requests through PaymentRouterLayer and EvmMpp.
    /// Seed an already-accepted voucher fixture to exercise the existing reuse
    /// and accounting path without wallet keys, signing, an RPC, or a live SA backend.
    #[tokio::test]
    async fn session_http_amount_currency_regression() {
        use mpp::protocol::core::{
            format_authorization, parse_www_authenticate, PaymentCredential,
        };
        use mpp_evm::ChannelRecord;

        let (mpp, sa) = fixture_mpp_with_sa(true);
        let store = mpp.session_method().unwrap().store();
        let channel_id = format!("0x{}", "ab".repeat(32));
        let account = mpp.config().recipient.parse().unwrap();
        store
            .put(ChannelRecord {
                channel_id: channel_id.clone(),
                chain_id: 196,
                escrow_contract: mpp_evm::DEFAULT_ESCROW_CONTRACT.parse().unwrap(),
                payer: account,
                payee: account,
                authorized_signer: account,
                deposit: 1_000,
                highest_voucher_amount: 1_000,
                highest_voucher_signature: Some(vec![1u8; 65].into()),
                min_voucher_delta: None,
                spent: 0,
                units: 0,
            })
            .await;

        let hits = Arc::new(AtomicUsize::new(0));
        let mut app = axum::Router::new();
        let mut routes = Vec::new();
        for (path, amount, currency) in [
            (
                "/session/base",
                "100",
                "0x74b7F16337b8972027F6196A17a631aC6dE26d22",
            ),
            (
                "/session/expensive",
                "200",
                "0x74b7F16337b8972027F6196A17a631aC6dE26d22",
            ),
            (
                "/session/other-token",
                "100",
                "0x1111111111111111111111111111111111111111",
            ),
            (
                "/session/token-case",
                "100",
                "0x74b7f16337b8972027f6196a17a631ac6de26d22",
            ),
            (
                "/session/leading-zero",
                "000100",
                "0x74b7F16337b8972027F6196A17a631aC6dE26d22",
            ),
        ] {
            let handler_hits = hits.clone();
            app = app.route(
                path,
                axum::routing::post(move || {
                    let handler_hits = handler_hits.clone();
                    async move {
                        handler_hits.fetch_add(1, Ordering::SeqCst);
                        axum::Json(serde_json::json!({ "service": "local fixture resource" }))
                    }
                }),
            );
            routes.push((
                format!("POST {path}"),
                crate::UnifiedRouteConfig::builder()
                    .adapter(
                        "mpp",
                        MppRouteConfig {
                            intent: "session".into(),
                            amount: amount.into(),
                            currency: currency.into(),
                            ..Default::default()
                        },
                    )
                    .build(),
            ));
        }
        let layer = crate::PaymentRouterLayer::new(crate::PaymentRouterConfig {
            routes,
            protocols: vec![Arc::new(MppAdapter::new(mpp))],
            on_error: None,
        })
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app.layer(layer)).await.unwrap();
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();

        // Obtain a fresh, HMAC-authenticated challenge over HTTP. Its contents
        // stay unchanged for all price/token cases below.
        let response = client
            .post(format!("{base_url}/session/base"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYMENT_REQUIRED);
        let challenge = parse_www_authenticate(
            response
                .headers()
                .get(header::WWW_AUTHENTICATE)
                .unwrap()
                .to_str()
                .unwrap(),
        )
        .unwrap();
        let credential = PaymentCredential::new(
            challenge.to_echo(),
            serde_json::json!({
                "action": "voucher", "channelId": channel_id,
                "cumulativeAmount": "1000", "signature": format!("0x{}", "01".repeat(65))
            }),
        );
        let auth = format_authorization(&credential).unwrap();
        println!("PASS challenge: HTTP=402; isolated server={base_url}");

        // The same credential must fail for amount/token mismatches before
        // business execution, voucher accounting, or any SA call.
        for (name, path, expected_error) in [
            ("wrong_amount", "/session/expensive", "amount mismatch"),
            (
                "wrong_currency",
                "/session/other-token",
                "currency mismatch",
            ),
        ] {
            let before = store.get(&channel_id).await.unwrap();
            let response = client
                .post(format!("{base_url}{path}"))
                .header(header::AUTHORIZATION, &auth)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::PAYMENT_REQUIRED);
            let body: serde_json::Value = response.json().await.unwrap();
            let detail = body["detail"].as_str().unwrap();
            assert!(detail.contains(expected_error), "{body}");
            assert_eq!(store.get(&channel_id).await.unwrap(), before);
            assert_eq!(hits.load(Ordering::SeqCst), 0);
            assert_eq!(sa.calls.load(Ordering::SeqCst), 0);
            println!("PASS {name}: HTTP=402; detail={detail}; spent=0; units=0; handler_calls=0; sa_calls=0");
        }

        let mut forged = credential.clone();
        forged.challenge.id.push('x');
        let response = client
            .post(format!("{base_url}/session/base"))
            .header(
                header::AUTHORIZATION,
                format_authorization(&forged).unwrap(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYMENT_REQUIRED);
        let body: serde_json::Value = response.json().await.unwrap();
        assert!(
            body["detail"]
                .as_str()
                .unwrap()
                .contains("Challenge ID mismatch"),
            "{body}"
        );
        assert_eq!(store.get(&channel_id).await.unwrap().spent, 0);
        assert_eq!(store.get(&channel_id).await.unwrap().units, 0);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        println!(
            "PASS forged_challenge: HTTP=402; HMAC rejection; spent=0; units=0; handler_calls=0"
        );

        // Positive controls also prove the fixture can access the resource;
        // the negative cases did not merely hit an invalid/closed channel.
        for (name, path, expected_spent, expected_units) in [
            ("matching_currency", "/session/base", 100, 1),
            ("currency_case", "/session/token-case", 200, 2),
            ("leading_zero_amount", "/session/leading-zero", 300, 3),
            ("voucher_reuse", "/session/base", 400, 4),
        ] {
            let response = client
                .post(format!("{base_url}{path}"))
                .header(header::AUTHORIZATION, &auth)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert!(response.headers().contains_key(PAYMENT_RECEIPT_HEADER));
            let body: serde_json::Value = response.json().await.unwrap();
            assert_eq!(body["service"], "local fixture resource");
            let channel = store.get(&channel_id).await.unwrap();
            assert_eq!(channel.spent, expected_spent);
            assert_eq!(channel.units, expected_units);
            assert_eq!(channel.highest_voucher_amount, 1_000);
            assert_eq!(channel.deposit, 1_000);
            assert_eq!(hits.load(Ordering::SeqCst), expected_units as usize);
            assert_eq!(sa.calls.load(Ordering::SeqCst), 0);
            println!(
                "PASS {name}: HTTP=200; spent={expected_spent}; units={expected_units}; sa_calls=0"
            );
        }
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn matched_route_currency_rejects_other_tokens_before_the_handler() {
        use mpp::protocol::core::{format_authorization, PaymentCredential};
        use std::sync::atomic::{AtomicUsize, Ordering};

        for intent in ["charge", "session"] {
            let mpp = fixture_mpp(true);
            let currency = "0x74b7F16337b8972027F6196A17a631aC6dE26d22";
            let challenge = if intent == "charge" {
                mpp.charge_challenge(ChargeRouteParams {
                    amount: "100",
                    currency,
                    description: None,
                    external_id: None,
                })
                .unwrap()
            } else {
                mpp.session_challenge(SessionRouteParams {
                    amount: "100",
                    currency,
                    description: None,
                    external_id: None,
                    unit_type: None,
                    suggested_deposit: None,
                    splits: None,
                })
                .unwrap()
            };
            let auth = format_authorization(&PaymentCredential::new(
                challenge.to_echo(),
                serde_json::json!({ "type": "hash", "action": "voucher" }),
            ))
            .unwrap();
            let hits = Arc::new(AtomicUsize::new(0));
            let handler_hits = hits.clone();
            let route = crate::UnifiedRouteConfig::builder()
                .adapter(
                    "mpp",
                    MppRouteConfig {
                        intent: intent.into(),
                        amount: "100".into(),
                        currency: "0x1111111111111111111111111111111111111111".into(),
                        ..Default::default()
                    },
                )
                .build();
            let layer = crate::PaymentRouterLayer::new(crate::PaymentRouterConfig {
                routes: vec![("GET /paid".into(), route)],
                protocols: vec![Arc::new(MppAdapter::new(mpp))],
                on_error: None,
            })
            .unwrap();
            let app = axum::Router::new()
                .route(
                    "/paid",
                    axum::routing::get(move || {
                        let hits = handler_hits.clone();
                        async move {
                            hits.fetch_add(1, Ordering::SeqCst);
                            "paid"
                        }
                    }),
                )
                .layer(layer);
            let response = app
                .oneshot(
                    Request::builder()
                        .uri("/paid")
                        .header(header::AUTHORIZATION, auth)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::PAYMENT_REQUIRED);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert!(String::from_utf8_lossy(&body).contains("currency mismatch"));
            assert_eq!(hits.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn detect_true_on_payment_scheme() {
        assert!(adapter().detect(&parts_with_header("authorization", "Payment abc123")));
    }

    #[test]
    fn detect_case_insensitive() {
        assert!(adapter().detect(&parts_with_header("authorization", "payment ABC")));
        assert!(adapter().detect(&parts_with_header("authorization", "PAYMENT xyz")));
    }

    #[test]
    fn detect_mixed_schemes() {
        // RFC 9110: comma-separated schemes are allowed.
        assert!(adapter().detect(&parts_with_header(
            "authorization",
            "Bearer tok, Payment abc"
        )));
    }

    #[test]
    fn detect_false_on_bearer_only() {
        assert!(!adapter().detect(&parts_with_header("authorization", "Bearer token")));
    }

    #[test]
    fn detect_false_on_missing() {
        assert!(!adapter().detect(&parts_no_auth()));
    }

    #[test]
    fn name_and_priority() {
        let a = adapter();
        assert_eq!(a.name(), "mpp");
        assert_eq!(a.priority(), 10);
    }

    #[tokio::test]
    async fn get_challenge_charge_intent_produces_www_authenticate() {
        let adapter = MppAdapter::new(fixture_mpp(false));
        let cfg = AdapterConfig::new(MppRouteConfig {
            intent: "charge".into(),
            amount: "100".into(),
            currency: "0x74b7F16337b8972027F6196A17a631aC6dE26d22".into(),
            description: Some("One photo".into()),
            external_id: None,
            unit_type: None,
            suggested_deposit: None,
        });
        let resp = adapter
            .get_challenge(&parts_no_auth(), &cfg)
            .await
            .expect("challenge ok")
            .expect("non-empty challenge");
        assert!(
            resp.headers.contains_key(WWW_AUTHENTICATE_HEADER),
            "challenge must contain WWW-Authenticate"
        );
    }

    #[tokio::test]
    async fn get_challenge_session_intent_succeeds_when_session_registered() {
        let adapter = MppAdapter::new(fixture_mpp(true));
        let cfg = AdapterConfig::new(MppRouteConfig {
            intent: "session".into(),
            amount: "100".into(),
            currency: "0x74b7F16337b8972027F6196A17a631aC6dE26d22".into(),
            description: Some("API access".into()),
            external_id: None,
            unit_type: Some("request".into()),
            suggested_deposit: Some("10000".into()),
        });
        let resp = adapter
            .get_challenge(&parts_no_auth(), &cfg)
            .await
            .expect("session challenge ok")
            .expect("non-empty challenge");
        assert!(resp.headers.contains_key(WWW_AUTHENTICATE_HEADER));
    }

    #[tokio::test]
    async fn get_challenge_session_intent_errors_when_session_missing() {
        let adapter = MppAdapter::new(fixture_mpp(false));
        let cfg = AdapterConfig::new(MppRouteConfig {
            intent: "session".into(),
            amount: "100".into(),
            currency: "0x74b7F16337b8972027F6196A17a631aC6dE26d22".into(),
            description: None,
            external_id: None,
            unit_type: None,
            suggested_deposit: None,
        });
        let err = adapter
            .get_challenge(&parts_no_auth(), &cfg)
            .await
            .expect_err("session intent without session method must error");
        assert!(err.contains("session method not registered"), "got: {err}");
    }

    #[tokio::test]
    async fn get_challenge_unsupported_intent_errors() {
        let adapter = MppAdapter::new(fixture_mpp(false));
        let cfg = AdapterConfig::new(MppRouteConfig {
            intent: "topup".into(),
            amount: "100".into(),
            currency: "0xtoken".into(),
            description: None,
            external_id: None,
            unit_type: None,
            suggested_deposit: None,
        });
        let err = adapter
            .get_challenge(&parts_no_auth(), &cfg)
            .await
            .expect_err("unsupported intent must error");
        assert!(err.contains("unsupported intent"), "got: {err}");
    }
}
