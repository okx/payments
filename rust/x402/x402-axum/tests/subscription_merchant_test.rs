//! Valid payer proofs must authorize only the merchant selected for this request.
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::{SystemTime, UNIX_EPOCH};

use alloy_primitives::{eip191_hash_message, keccak256, Address, B256, U256};
use axum::{
    body::Body,
    http::{Request, StatusCode},
    routing::get,
    Router,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use k256::ecdsa::SigningKey;
use serde_json::json;
use tower::ServiceExt;
use wiremock::{
    matchers::{method, path},
    Mock, MockServer, ResponseTemplate,
};
use x402_axum::{
    AcceptConfig, InMemorySubscriptionStore, PaymentMiddlewareBuilder, ResolvedAccept,
    RoutePaymentConfig, SubscriptionRecord, SubscriptionStore, SubscriptionSupport,
};
use x402_core::{http::OkxHttpFacilitatorClient, server::X402ResourceServer};

#[tokio::test]
async fn change_quotes_can_be_paid_for_both_upgrades_and_downgrades() {
    use x402_core::{
        http::{
            decode_payment_required_header, encode_payment_signature_header, SubscriptionOperation,
        },
        types::PaymentPayload,
    };
    use x402_evm::PermitSubscriptionScheme;

    for (from_tier, to_tier) in [(1, 2), (2, 1)] {
        for retain_access_header in [false, true] {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let (proof, payer) = signed_proof(now);
            let mock = MockServer::start().await;
            Mock::given(method("GET")).and(path("/api/v6/pay/x402/supported"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "kinds":[{"x402Version":2,"scheme":"period","network":"eip155:196",
                    "extra":{"facilitatorAddress":MERCHANT_A,"subscriptionContract":MERCHANT_A,"permit2Contract":MERCHANT_B}}],
                "extensions":[],"signers":{}
            }))).mount(&mock).await;
            Mock::given(method("GET"))
                .and(path("/api/v6/pay/x402/subscriptions/detail"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "subId":SUB_ID,"payer":payer,"merchant":MERCHANT_A,"state":1,
                    "planId":format!("plan_{from_tier}"),"planTier":from_tier,
                    "periodSec":3600,"startAt":now-10,"elapsedPeriods":1,"lastChargedPeriod":1
                })))
                .expect(1)
                .mount(&mock)
                .await;
            Mock::given(method("POST"))
                .and(path("/api/v6/pay/x402/subscriptions/change"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "newSubId":"0xfixture","state":if from_tier > to_tier {0} else {1}
                })))
                .expect(1)
                .mount(&mock)
                .await;
            let client = || OkxHttpFacilitatorClient::with_url(&mock.uri(), "", "", "").unwrap();
            let mut server = X402ResourceServer::new(client())
                .register("eip155:196", PermitSubscriptionScheme::new());
            server.initialize().await.unwrap();
            let accepts = [1, 2]
                .into_iter()
                .map(|tier| AcceptConfig {
                    scheme: "period".into(),
                    price: "$0.001".into(),
                    network: "eip155:196".into(),
                    pay_to: MERCHANT_A.into(),
                    max_timeout_seconds: Some(300),
                    extra: Some(HashMap::from([
                        (
                            "plan".into(),
                            json!({"id":format!("plan_{tier}"),"tier":tier}),
                        ),
                        ("amountPerPeriod".into(), json!("1000")),
                        ("periodSec".into(), json!(3600)),
                        ("maxPeriods".into(), json!(12)),
                        (
                            "initialCharge".into(),
                            json!({"periodCount":1,"totalAmount":"1000"}),
                        ),
                    ])),
                })
                .collect();
            let layer = PaymentMiddlewareBuilder::new(
                HashMap::from([(
                    "GET /change".into(),
                    RoutePaymentConfig {
                        accepts,
                        operation: Some(SubscriptionOperation::Change),
                        ..Default::default()
                    },
                )]),
                server,
            )
            .subscription(SubscriptionSupport::new(Arc::new(client()), 300))
            .build();
            let hits = Arc::new(AtomicUsize::new(0));
            let handler_hits = hits.clone();
            let app = Router::new()
                .route(
                    "/change",
                    get(move || {
                        let hits = handler_hits.clone();
                        async move {
                            hits.fetch_add(1, Ordering::SeqCst);
                            "changed"
                        }
                    }),
                )
                .layer(layer);
            let quote = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/change")
                        .header("APP-Access", &proof)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(quote.status(), StatusCode::PAYMENT_REQUIRED);
            assert_eq!(hits.load(Ordering::SeqCst), 0);
            let mut offers = decode_payment_required_header(
                quote.headers()["payment-required"].to_str().unwrap(),
            )
            .unwrap()
            .accepts;
            assert_eq!(offers.len(), 1);
            let accepted = offers.remove(0);
            assert_eq!(accepted.extra["plan"]["tier"], to_tier);
            let downgrade = from_tier > to_tier;
            assert_eq!(accepted.extra.contains_key("initialCharge"), !downgrade);
            let payload = PaymentPayload {
            x402_version:2,resource:None,extensions:None,
            payload:serde_json::from_value(json!({
                "permitSingle":{"details":{"token":accepted.asset,"amount":"12000","expiration":9999999999u64,"nonce":0},"spender":MERCHANT_A,"sigDeadline":"9999999999"},
                "permitSingleSignature":"fixture","termsSignature":"fixture",
                "terms":{"payer":payer,"merchant":MERCHANT_A,"facilitator":MERCHANT_A,"token":accepted.asset,
                    "amountPerPeriod":"1000","periodSec":3600,"maxPeriods":12,"startAt":0,
                    "initialChargePeriods":if downgrade {0} else {1},"initialChargeAmount":if downgrade {"0"} else {"1000"},
                    "termsDeadline":9999999999u64,"permitHash":"0x00","salt":"0x00",
                    "planId":format!("plan_{to_tier}"),"planTier":to_tier,
                    "changeFromSubId":SUB_ID,"changeEffectiveAt":if downgrade {2} else {1},"periodMode":0}
            })).unwrap(),accepted,
        };
            let mut retry = Request::builder().uri("/change").header(
                "payment-signature",
                encode_payment_signature_header(&payload).unwrap(),
            );
            if retain_access_header {
                retry = retry.header("APP-Access", proof);
            }
            let paid = app
                .oneshot(retry.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(paid.status(), StatusCode::OK, "{from_tier} -> {to_tier}");
            assert!(paid.headers().contains_key("payment-response"));
            assert_eq!(hits.load(Ordering::SeqCst), 1);
        }
    }
}

const SUB_ID: &str = "0x1111111111111111111111111111111111111111111111111111111111111111";
const MERCHANT_A: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const MERCHANT_B: &str = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

// Ephemeral OS-random signer. All HTTP traffic stays on the local mock server.
fn signed_proof(now: u64) -> (String, String) {
    let key = SigningKey::random(&mut k256::elliptic_curve::rand_core::OsRng);
    let public = key.verifying_key().to_encoded_point(false);
    let payer = Address::from_slice(&keccak256(&public.as_bytes()[1..])[12..]);
    let mut packed = Vec::new();
    packed.extend_from_slice(SUB_ID.parse::<B256>().unwrap().as_slice());
    packed.extend_from_slice(payer.as_slice());
    packed.extend_from_slice(&U256::from(now).to_be_bytes::<32>());
    let hash = eip191_hash_message(keccak256(packed));
    let (sig, recovery) = key.sign_prehash_recoverable(hash.as_slice()).unwrap();
    let mut bytes = sig.to_bytes().to_vec();
    bytes.push(27 + recovery.to_byte());
    let payer = format!("{payer:#x}");
    let proof = STANDARD.encode(
        serde_json::to_vec(&json!({
            "kind": "subscription-id", "subId": SUB_ID, "payer": payer,
            "timestamp": now, "signature": format!("0x{}", alloy_primitives::hex::encode(bytes)),
        }))
        .unwrap(),
    );
    (proof, payer)
}

async fn request(app: &Router, proof: &str, tenant: &str) -> StatusCode {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/content")
                .header("APP-Access", proof)
                .header("x-tenant", tenant)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    if status == StatusCode::PAYMENT_REQUIRED {
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let message = String::from_utf8_lossy(&body);
        assert!(
            message.contains("merchant"),
            "expected merchant denial, got {message}"
        );
    }
    status
}

#[tokio::test]
async fn dynamic_merchant_is_bound_on_cold_warm_and_legacy_cache_access() {
    for legacy in [false, true] {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let (proof, payer) = signed_proof(now);
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v6/pay/x402/subscriptions/detail"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "code": 0, "data": {"subId": SUB_ID, "payer": payer, "merchant": MERCHANT_A,
                    "state": 1, "planId": "pro", "planTier": 2, "periodSec": 3600,
                    "startAt": now - 10, "elapsedPeriods": 1, "lastChargedPeriod": 1}
            })))
            .expect(1)
            .mount(&mock)
            .await;
        let store = Arc::new(InMemorySubscriptionStore::new());
        if legacy {
            // The pre-fix JSON schema is intentionally missing merchant.
            let record: SubscriptionRecord = serde_json::from_value(json!({
                "subId": SUB_ID, "state": 1, "payer": payer, "planId": "pro", "planTier": 2,
                "startAt": now - 10, "periodSec": 3600, "lastChargedPeriod": 1, "updatedAt": now
            }))
            .unwrap();
            assert!(record.merchant.is_empty());
            store.put(record).await;
        }
        let client = OkxHttpFacilitatorClient::with_url(&mock.uri(), "", "", "").unwrap();
        let support = SubscriptionSupport::new(
            Arc::new(OkxHttpFacilitatorClient::with_url(&mock.uri(), "", "", "").unwrap()),
            300,
        )
        .with_store(store.clone());
        let routes = HashMap::from([(
            "GET /content".to_string(),
            RoutePaymentConfig {
                accepts: vec![AcceptConfig {
                    scheme: "period".into(),
                    price: "0".into(),
                    network: "eip155:196".into(),
                    pay_to: MERCHANT_A.into(),
                    max_timeout_seconds: None,
                    extra: Some(HashMap::from([(
                        "plan".into(),
                        json!({"id": "pro", "tier": 2}),
                    )])),
                }],
                description: String::new(),
                mime_type: "application/json".into(),
                sync_settle: None,
                resource: None,
                operation: None,
            },
        )]);
        let calls = Arc::new(AtomicUsize::new(0));
        let resolver_calls = calls.clone();
        let layer = PaymentMiddlewareBuilder::new(routes, X402ResourceServer::new(client))
            .subscription(support)
            .resolver(Box::new(move |context, accept| {
                resolver_calls.fetch_add(1, Ordering::SeqCst);
                let pay_to = if context.headers.get("x-tenant").map(String::as_str) == Some("B") {
                    MERCHANT_B
                } else {
                    MERCHANT_A
                };
                let resolved = ResolvedAccept {
                    scheme: accept.scheme.clone(),
                    price: accept.price.clone(),
                    network: accept.network.clone(),
                    pay_to: pay_to.into(),
                    max_timeout_seconds: accept.max_timeout_seconds,
                    extra: accept.extra.clone(),
                };
                Box::pin(async move { resolved })
            }))
            .build();
        let app = Router::new()
            .route("/content", get(|| async { "paid content" }))
            .layer(layer);
        assert_eq!(
            request(&app, &proof, "B").await,
            StatusCode::PAYMENT_REQUIRED
        );
        assert_eq!(store.get(SUB_ID).await.unwrap().merchant, MERCHANT_A);
        assert_eq!(request(&app, &proof, "A").await, StatusCode::OK);
        assert_eq!(
            request(&app, &proof, "B").await,
            StatusCode::PAYMENT_REQUIRED
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "resolve exactly once per request"
        );
    }
}

#[tokio::test]
async fn authoritative_status_without_merchant_cannot_authorize_access() {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let (proof, payer) = signed_proof(now);
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v6/pay/x402/subscriptions/detail"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "code": 0, "data": {"subId": SUB_ID, "payer": payer, "state": 1,
                "planId": "pro", "elapsedPeriods": 1, "lastChargedPeriod": 1}
        })))
        .expect(1)
        .mount(&mock)
        .await;
    let client = OkxHttpFacilitatorClient::with_url(&mock.uri(), "", "", "").unwrap();
    let routes = HashMap::from([(
        "GET /content".into(),
        RoutePaymentConfig {
            accepts: vec![AcceptConfig {
                scheme: "period".into(),
                price: "0".into(),
                network: "eip155:196".into(),
                pay_to: MERCHANT_A.into(),
                max_timeout_seconds: None,
                extra: None,
            }],
            description: String::new(),
            mime_type: "application/json".into(),
            sync_settle: None,
            resource: None,
            operation: None,
        },
    )]);
    let layer = PaymentMiddlewareBuilder::new(
        routes,
        X402ResourceServer::new(
            OkxHttpFacilitatorClient::with_url(&mock.uri(), "", "", "").unwrap(),
        ),
    )
    .subscription(SubscriptionSupport::new(Arc::new(client), 300))
    .build();
    let app = Router::new()
        .route("/content", get(|| async { "paid content" }))
        .layer(layer);
    assert_eq!(
        request(&app, &proof, "A").await,
        StatusCode::PAYMENT_REQUIRED
    );
}
