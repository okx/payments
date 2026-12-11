//! Local HTTP pipeline tests. Wiremock represents the facilitator; these tests
//! check seller-side binding and forwarding, not on-chain signature validation.
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    routing::get,
    Router,
};
use serde_json::{json, Value};
use tower::ServiceExt;
use wiremock::{
    matchers::{method, path},
    Mock, MockServer, ResponseTemplate,
};
use x402_axum::{AcceptConfig, PaymentMiddlewareBuilder, RoutePaymentConfig, SubscriptionSupport};
use x402_core::{
    http::{
        decode_payment_required_header, encode_payment_signature_header, OkxHttpFacilitatorClient,
        ResolvedAccept,
    },
    server::X402ResourceServer,
    types::{PaymentPayload, PaymentRequirements},
};
use x402_evm::{AggrDeferredEvmScheme, ExactEvmScheme, PermitSubscriptionScheme, UptoEvmScheme};

const MERCHANT: &str = "0x1111111111111111111111111111111111111111";
const OTHER: &str = "0x2222222222222222222222222222222222222222";

fn accept(scheme: &str, permit2: bool) -> AcceptConfig {
    let extra = if scheme == "period" {
        Some(HashMap::from([
            ("plan".into(), json!({"id":"pro", "tier":2})),
            ("amountPerPeriod".into(), json!("1000")),
            ("periodSec".into(), json!(3600)),
            ("maxPeriods".into(), json!(12)),
            (
                "initialCharge".into(),
                json!({"periodCount":1,"totalAmount":"1000"}),
            ),
        ]))
    } else if permit2 {
        Some(HashMap::from([(
            "assetTransferMethod".into(),
            json!("permit2"),
        )]))
    } else {
        None
    };
    AcceptConfig {
        scheme: scheme.into(),
        price: "$0.001".into(),
        network: "eip155:196".into(),
        pay_to: MERCHANT.into(),
        max_timeout_seconds: Some(300),
        extra,
    }
}

struct Harness {
    app: Router,
    mock: MockServer,
    hits: Arc<AtomicUsize>,
    resolves: Arc<AtomicUsize>,
}

impl Harness {
    async fn new(options: Vec<AcceptConfig>, dynamic: bool, actual: Option<&'static str>) -> Self {
        let mock = MockServer::start().await;
        let kinds: Vec<_> = ["exact", "upto", "aggr_deferred", "period"].iter().map(|scheme| json!({
            "x402Version":2, "scheme":scheme, "network":"eip155:196",
            "extra":{"facilitatorAddress":MERCHANT,"subscriptionContract":MERCHANT,"permit2Contract":OTHER}
        })).collect();
        Mock::given(method("GET"))
            .and(path("/api/v6/pay/x402/supported"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "kinds":kinds,"extensions":[],"signers":{}
            })))
            .mount(&mock)
            .await;
        for (endpoint, body) in [
            ("verify", json!({"isValid":true})),
            (
                "settle",
                json!({"success":true,"transaction":"0xfixture","network":"eip155:196","status":"success"}),
            ),
            ("subscriptions", json!({"subId":"0xfixture","state":1})),
            (
                "subscriptions/change",
                json!({"newSubId":"0xfixture","state":1}),
            ),
        ] {
            Mock::given(method("POST"))
                .and(path(format!("/api/v6/pay/x402/{endpoint}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .mount(&mock)
                .await;
        }
        let client = || OkxHttpFacilitatorClient::with_url(&mock.uri(), "", "", "").unwrap();
        let mut server = X402ResourceServer::new(client())
            .register("eip155:196", ExactEvmScheme::new())
            .register("eip155:196", AggrDeferredEvmScheme::new())
            .register("eip155:196", UptoEvmScheme::new())
            .register("eip155:196", PermitSubscriptionScheme::new());
        server.initialize().await.unwrap();
        let route = RoutePaymentConfig {
            accepts: options,
            ..Default::default()
        };
        let mut builder =
            PaymentMiddlewareBuilder::new(HashMap::from([("GET /paid".into(), route)]), server)
                .subscription(SubscriptionSupport::new(Arc::new(client()), 300));
        let resolves = Arc::new(AtomicUsize::new(0));
        if dynamic {
            let calls = resolves.clone();
            builder = builder.resolver(Box::new(move |ctx, option| {
                calls.fetch_add(1, Ordering::SeqCst);
                let tenant_b = ctx.headers.get("x-tenant").is_some_and(|v| v == "B");
                let resolved = ResolvedAccept {
                    scheme: option.scheme.clone(),
                    network: option.network.clone(),
                    price: if tenant_b {
                        "$0.002".into()
                    } else {
                        option.price.clone()
                    },
                    pay_to: if tenant_b {
                        OTHER.into()
                    } else {
                        option.pay_to.clone()
                    },
                    max_timeout_seconds: option.max_timeout_seconds,
                    extra: option.extra.clone(),
                };
                Box::pin(async move { resolved })
            }));
        }
        let hits = Arc::new(AtomicUsize::new(0));
        let handler_hits = hits.clone();
        let app = Router::new()
            .route(
                "/paid",
                get(move || {
                    let hits = handler_hits.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let mut response =
                            axum::response::Response::new(Body::from("paid content"));
                        if let Some(amount) = actual {
                            response.headers_mut().insert(
                                "settlement-overrides",
                                json!({"amount":amount}).to_string().parse().unwrap(),
                            );
                        }
                        response
                    }
                }),
            )
            .layer(builder.build());
        Self {
            app,
            mock,
            hits,
            resolves,
        }
    }

    async fn request(
        &self,
        payload: Option<&PaymentPayload>,
        tenant: &str,
    ) -> axum::response::Response {
        let mut req = Request::builder().uri("/paid").header("x-tenant", tenant);
        if let Some(payload) = payload {
            req = req.header(
                "payment-signature",
                encode_payment_signature_header(payload).unwrap(),
            );
        }
        self.app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn offer(&self, tenant: &str) -> Vec<PaymentRequirements> {
        let response = self.request(None, tenant).await;
        assert_eq!(response.status(), StatusCode::PAYMENT_REQUIRED);
        decode_payment_required_header(response.headers()["payment-required"].to_str().unwrap())
            .unwrap()
            .accepts
    }

    async fn writes(&self) -> Vec<wiremock::Request> {
        self.mock
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.method == "POST")
            .collect()
    }
}

fn payload(requirements: PaymentRequirements) -> PaymentPayload {
    PaymentPayload {
        x402_version: 2,
        resource: None,
        accepted: requirements,
        payload: HashMap::from([("signature".into(), json!("fixture"))]),
        extensions: None,
    }
}

#[tokio::test]
async fn all_per_request_modes_reject_changed_payment_fields_before_verify() {
    for (scheme, permit2) in [
        ("exact", false),
        ("exact", true),
        ("upto", true),
        ("aggr_deferred", false),
    ] {
        let h = Harness::new(vec![accept(scheme, permit2)], false, None).await;
        let canonical = h.offer("").await.remove(0);
        assert_eq!(canonical.amount, "1000");
        for amount in ["0", "1", "999"] {
            let mut p = payload(canonical.clone());
            p.accepted.amount = amount.into();
            assert_eq!(
                h.request(Some(&p), "").await.status(),
                StatusCode::BAD_REQUEST,
                "{scheme}/{permit2}: underpayment {amount}"
            );
            assert_eq!(h.hits.load(Ordering::SeqCst), 0);
            assert!(h.writes().await.is_empty());
        }
        for field in ["asset", "payTo", "timeout", "extra", "network", "scheme"] {
            let mut p = payload(canonical.clone());
            match field {
                "asset" => p.accepted.asset = OTHER.into(),
                "payTo" => p.accepted.pay_to = OTHER.into(),
                "timeout" => p.accepted.max_timeout_seconds += 1,
                "extra" => {
                    let key = p.accepted.extra.keys().next().unwrap().clone();
                    p.accepted.extra.insert(key, json!("changed"));
                }
                "network" => p.accepted.network = "eip155:1".into(),
                _ => p.accepted.scheme = "unsupported".into(),
            }
            assert_eq!(
                h.request(Some(&p), "").await.status(),
                StatusCode::BAD_REQUEST,
                "{scheme}/{permit2}: {field}"
            );
        }
        assert_eq!(h.hits.load(Ordering::SeqCst), 0);
        assert!(h.writes().await.is_empty());
    }
}

#[tokio::test]
async fn canonical_payments_and_additive_metadata_keep_the_full_pipeline() {
    for (scheme, permit2) in [
        ("exact", false),
        ("exact", true),
        ("upto", true),
        ("aggr_deferred", false),
    ] {
        let h = Harness::new(vec![accept(scheme, permit2)], false, None).await;
        let canonical = h.offer("").await.remove(0);
        let mut p = payload(canonical.clone());
        p.accepted
            .extra
            .insert("sessionCert".into(), json!({"fixture":true}));
        p.accepted.pay_to = p.accepted.pay_to.to_uppercase();
        let response = h.request(Some(&p), "").await;
        assert_eq!(response.status(), StatusCode::OK, "{scheme}/{permit2}");
        assert!(response.headers().contains_key("payment-response"));
        assert_eq!(
            &to_bytes(response.into_body(), usize::MAX).await.unwrap()[..],
            b"paid content"
        );
        let writes = h.writes().await;
        assert_eq!(writes.len(), 2);
        for request in writes {
            let body: Value = request.body_json().unwrap();
            assert_eq!(
                body["paymentRequirements"],
                serde_json::to_value(&canonical).unwrap()
            );
            assert!(body["paymentPayload"]["accepted"]["extra"]["sessionCert"].is_object());
        }
        assert_eq!(h.hits.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn dynamic_price_and_recipient_bind_once_per_request() {
    let h = Harness::new(vec![accept("exact", false)], true, None).await;
    let canonical = h.offer("B").await.remove(0);
    assert_eq!(canonical.amount, "2000");
    assert_eq!(canonical.pay_to, OTHER);
    let p = payload(canonical);
    assert_eq!(
        h.request(Some(&p), "A").await.status(),
        StatusCode::BAD_REQUEST
    );
    assert!(h.writes().await.is_empty());
    assert_eq!(h.request(Some(&p), "B").await.status(), StatusCode::OK);
    assert_eq!(h.resolves.load(Ordering::SeqCst), 3);
    assert_eq!(h.hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dynamic_low_price_cannot_pay_high_price_even_with_matching_recipient() {
    let h = Harness::new(vec![accept("exact", false)], true, None).await;
    let cheap = h.offer("A").await.remove(0);
    let expensive = h.offer("B").await.remove(0);
    assert_eq!(cheap.amount, "1000");
    assert_eq!(expensive.amount, "2000");

    let mut underpaid = payload(expensive.clone());
    // Keep recipient, asset and metadata correct for B so amount alone must
    // reject A's lower price. A recipient mismatch cannot mask a price bug.
    underpaid.accepted.amount = cheap.amount;
    assert_eq!(
        h.request(Some(&underpaid), "B").await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(h.hits.load(Ordering::SeqCst), 0);
    assert!(h.writes().await.is_empty());

    assert_eq!(
        h.request(Some(&payload(expensive)), "B").await.status(),
        StatusCode::OK
    );
    assert_eq!(h.hits.load(Ordering::SeqCst), 1);
    assert_eq!(h.writes().await.len(), 2);
    assert_eq!(h.resolves.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn upto_keeps_partial_settlement_but_refuses_more_than_the_cap() {
    for actual in ["500", "50%", "$0.0005", "0", "1001"] {
        let h = Harness::new(vec![accept("upto", true)], false, Some(actual)).await;
        let p = payload(h.offer("").await.remove(0));
        let response = h.request(Some(&p), "").await;
        let writes = h.writes().await;
        assert_eq!(h.hits.load(Ordering::SeqCst), 1);
        if actual == "1001" {
            assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
            assert_eq!(writes.len(), 1); // verified, but never submitted an excessive settlement
        } else {
            assert_eq!(response.status(), StatusCode::OK);
            assert!(!response.headers().contains_key("settlement-overrides"));
            assert_eq!(writes.len(), 2);
            let settle: Value = writes[1].body_json().unwrap();
            assert_eq!(
                settle["paymentRequirements"]["amount"],
                if actual == "0" { "0" } else { "500" }
            );
            assert_eq!(settle["paymentPayload"]["accepted"]["amount"], "1000");
        }
    }
}

fn subscription_payload(requirements: PaymentRequirements, change: bool) -> PaymentPayload {
    let mut p = payload(requirements.clone());
    p.payload = serde_json::from_value(json!({
        "permitSingle":{"details":{"token":requirements.asset,"amount":"12000","expiration":9999999999u64,"nonce":0},"spender":MERCHANT,"sigDeadline":"9999999999"},
        "permitSingleSignature":"fixture", "termsSignature":"fixture",
        "terms":{
            "payer":OTHER,"merchant":requirements.pay_to,"facilitator":MERCHANT,"token":requirements.asset,
            "amountPerPeriod":"1000","periodSec":3600,"maxPeriods":12,"startAt":0,
            "initialChargePeriods":if change {0} else {1},"initialChargeAmount":if change {"0"} else {"1000"},
            "termsDeadline":9999999999u64,"permitHash":"0x00","salt":"0x00","planId":"pro","planTier":2,
            "changeFromSubId":if change {"0x1234"} else {"0x00"},"changeEffectiveAt":if change {2} else {0},"periodMode":0
        }
    })).unwrap();
    p
}

#[tokio::test]
async fn subscriptions_keep_each_legitimate_option_on_multi_token_routes() {
    let first = accept("period", false);
    let mut second = first.clone();
    second.price = json!({"asset":OTHER,"amount":"1000"}).to_string();
    let h = Harness::new(vec![first, second], false, None).await;
    let offers = h.offer("").await;
    assert_eq!(offers.len(), 2);
    assert_ne!(offers[0].asset, offers[1].asset);

    let mut mixed = subscription_payload(offers[0].clone(), false);
    mixed.payload.get_mut("terms").unwrap()["token"] = json!(offers[1].asset);
    assert_eq!(
        h.request(Some(&mixed), "").await.status(),
        StatusCode::PAYMENT_REQUIRED
    );
    assert!(h.writes().await.is_empty());
    assert_eq!(h.hits.load(Ordering::SeqCst), 0);

    for option in offers {
        let response = h
            .request(Some(&subscription_payload(option, false)), "")
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().contains_key("payment-response"));
    }
    assert_eq!(h.hits.load(Ordering::SeqCst), 2);
    assert_eq!(h.writes().await.len(), 2);
}

#[tokio::test]
async fn subscriptions_bind_selected_server_asset_and_terms_and_still_create_or_change() {
    for change in [false, true] {
        let h = Harness::new(vec![accept("period", false)], false, None).await;
        let canonical = h.offer("").await.remove(0);
        for field in [
            "accepted_asset",
            "terms_token",
            "merchant",
            "amountPerPeriod",
            "planId",
            "planTier",
        ] {
            let mut p = subscription_payload(canonical.clone(), change);
            if field == "accepted_asset" {
                p.accepted.asset = OTHER.into();
                p.payload.get_mut("terms").unwrap()["token"] = json!(OTHER);
            } else {
                p.payload.get_mut("terms").unwrap()[if field == "terms_token" {
                    "token"
                } else {
                    field
                }] = if field == "planTier" {
                    json!(1)
                } else {
                    json!(OTHER)
                };
            }
            let response = h.request(Some(&p), "").await;
            assert!(
                response.status().is_client_error(),
                "{field}, change={change}"
            );
            assert_eq!(h.hits.load(Ordering::SeqCst), 0);
            assert!(h.writes().await.is_empty());
        }
        let response = h
            .request(Some(&subscription_payload(canonical, change)), "")
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().contains_key("payment-response"));
        assert_eq!(h.hits.load(Ordering::SeqCst), 1);
        let writes = h.writes().await;
        assert_eq!(writes.len(), 1);
        assert!(writes[0].url.path().ends_with(if change {
            "/subscriptions/change"
        } else {
            "/subscriptions"
        }));
    }
}
