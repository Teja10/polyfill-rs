use std::borrow::Cow;
use std::env;
use std::future::Future;
use std::str::FromStr;

use alloy_primitives::B256;
use polyfill_rs::errors::OrderErrorKind;
use polyfill_rs::types::{ApiCredentials, CancelResponse, OpenOrder, PostOrder};
use polyfill_rs::{CancelScope, ClobClient, OrderArgs, OrderType, PolyfillError, Result, Side};
use serde_json::Value;

const CHAIN_ID: u64 = 137;
const PREPROD_HOST: &str = "https://clob-v2.polymarket.com";

fn preprod_host(host: &str) -> Result<&'static str> {
    if host.strip_suffix('/').unwrap_or(host) != PREPROD_HOST {
        return Err(PolyfillError::config(format!(
            "Blocked: POLYMARKET_CLOB_HOST must be {PREPROD_HOST}"
        )));
    }
    Ok(PREPROD_HOST)
}

struct RequiredEnv {
    host: &'static str,
    private_key: String,
    api_key: String,
    api_secret: String,
    api_passphrase: String,
    condition_id: String,
    token_id: String,
}

impl RequiredEnv {
    fn load() -> Result<Self> {
        let required_names = [
            "POLYMARKET_CLOB_HOST",
            "POLYMARKET_PRIVATE_KEY",
            "POLYMARKET_API_KEY",
            "POLYMARKET_API_SECRET",
            "POLYMARKET_API_PASSPHRASE",
            "POLYMARKET_CONDITION_ID",
            "POLYMARKET_TOKEN_ID",
        ];
        let missing = required_names
            .iter()
            .filter(|name| matches!(env::var(name), Err(env::VarError::NotPresent)))
            .copied()
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            return Err(PolyfillError::config(format!(
                "Blocked: missing required env vars {}",
                missing.join(", ")
            )));
        }

        Ok(Self {
            host: preprod_host(&required_env("POLYMARKET_CLOB_HOST")?)?,
            private_key: required_env("POLYMARKET_PRIVATE_KEY")?,
            api_key: required_env("POLYMARKET_API_KEY")?,
            api_secret: required_env("POLYMARKET_API_SECRET")?,
            api_passphrase: required_env("POLYMARKET_API_PASSPHRASE")?,
            condition_id: required_env("POLYMARKET_CONDITION_ID")?,
            token_id: required_env("POLYMARKET_TOKEN_ID")?,
        })
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let required_env = RequiredEnv::load()?;
    let api_creds = ApiCredentials {
        api_key: required_env.api_key,
        secret: required_env.api_secret,
        passphrase: required_env.api_passphrase,
    };
    let builder = match env::var("POLYMARKET_BUILDER") {
        Ok(value) => B256::from_str(&value)
            .map_err(|e| PolyfillError::config(format!("Invalid POLYMARKET_BUILDER: {}", e)))?,
        Err(env::VarError::NotPresent) => B256::ZERO,
        Err(e) => {
            return Err(PolyfillError::config(format!(
                "Invalid POLYMARKET_BUILDER: {}",
                e
            )))
        },
    };

    let owner = api_creds.api_key.clone();
    let client = ClobClient::with_l2_headers(
        required_env.host,
        &required_env.private_key,
        CHAIN_ID,
        polyfill_rs::Wallet::Eoa,
        api_creds,
    )?;

    let market = client
        .get_clob_market_info(&required_env.condition_id)
        .await?;
    let mut options = market.order_options(&required_env.condition_id, &required_env.token_id)?;
    options.builder = builder;
    println!(
        "market-info fetch: condition_id={} tokens={} minimum_tick_size={} minimum_order_size={} neg_risk={:?}",
        market.condition_id,
        market.tokens.len(),
        market.minimum_tick_size,
        market.minimum_order_size,
        market.neg_risk
    );

    let order_args = OrderArgs::new(
        &required_env.token_id,
        market.minimum_tick_size,
        market.minimum_order_size,
        Side::BUY,
    );
    let signed_order = client.create_order(&order_args, 0, &options).await?;
    let body = PostOrder::new(signed_order.order.clone(), owner, OrderType::GTC, true)?;
    verify_v2_body(&body)?;
    println!("V1-field absence check: taker=false nonce=false feeRateBps=false");

    // The exchange may accept the order even if the POST response never arrives.
    let expected_id = signed_order.expected_order_id;
    println!("posting signed order: order_id={expected_id}");
    let post = client
        .post_order_with_options(signed_order.order, OrderType::GTC, true)
        .await;
    finish_order(
        &expected_id,
        post,
        |id| client.get_order(id),
        |id| client.cancel(CancelScope::Order(id)),
    )
    .await
}

// Exchange messages can echo signed requests. Report only known, static descriptions.
fn rejection_reason(message: &str) -> &'static str {
    let message = message.to_ascii_lowercase();
    if message.trim() == "matched" {
        return "matched";
    }
    if message.contains("not enough balance / allowance")
        || message.contains("insufficient balance / allowance")
    {
        return "insufficient balance / allowance";
    }
    if message.contains("not enough balance") || message.contains("insufficient balance") {
        return "insufficient balance";
    }
    if message.contains("not enough allowance") || message.contains("insufficient allowance") {
        return "insufficient allowance";
    }
    [
        "insufficient funds",
        "funding",
        "invalid signature",
        "already filled",
        "already matched",
        "already canceled or matched",
        "already canceled",
        "not found",
    ]
    .into_iter()
    .find(|reason| message.contains(*reason))
    .unwrap_or("exchange rejection (details withheld)")
}

fn request_failure(error: PolyfillError) -> Cow<'static, str> {
    match error {
        PolyfillError::Api {
            status, message, ..
        } => format!("HTTP {status}: {}", rejection_reason(&message)).into(),
        PolyfillError::Parse { .. } => "response decoding failed".into(),
        PolyfillError::Order { kind, .. } => format!("{kind:?}").into(),
        _ => error.category().into(),
    }
}

fn verify_post(response: &Value, expected_id: &str) -> Result<()> {
    let error_msg = response.get("errorMsg");
    if response
        .get("success")
        .is_some_and(|value| value.as_bool() != Some(true))
        || error_msg.is_some_and(|value| value.as_str() != Some(""))
    {
        let reason = error_msg
            .and_then(Value::as_str)
            .map_or("success not confirmed", rejection_reason);
        return Err(PolyfillError::order(
            format!("Post rejected for {expected_id}: {reason}"),
            OrderErrorKind::ExecutionFailed,
        ));
    }
    if response.get("orderID").and_then(Value::as_str) != Some(expected_id) {
        return Err(PolyfillError::validation(format!(
            "Post response missing or mismatched orderID; expected {expected_id}"
        )));
    }
    Ok(())
}

async fn finish_order<'a, Q, C>(
    expected_id: &'a str,
    post: Result<Value>,
    query: impl FnOnce(&'a str) -> Q,
    cancel: impl FnOnce(&'a str) -> C,
) -> Result<()>
where
    Q: Future<Output = Result<OpenOrder>>,
    C: Future<Output = Result<CancelResponse>>,
{
    // Keep early returns inside this block so every POST attempt reaches cleanup.
    let outcome = async {
        let response = post.map_err(|error| {
            PolyfillError::order(
                format!("Post failed for {expected_id}: {}", request_failure(error)),
                OrderErrorKind::ExecutionFailed,
            )
        })?;
        verify_post(&response, expected_id)?;
        let order = query(expected_id).await.map_err(|error| {
            PolyfillError::order(
                format!(
                    "Order {expected_id} lookup failed: {}",
                    request_failure(error)
                ),
                OrderErrorKind::ExecutionFailed,
            )
        })?;
        if order.id != expected_id {
            return Err(PolyfillError::validation(format!(
                "Query returned a different order; expected {expected_id}"
            )));
        }
        Ok(())
    }
    .await;

    let reason = match cancel(expected_id).await {
        Ok(response) if response.is_canceled(expected_id) => {
            outcome?;
            println!("post response: order_id={expected_id} confirmed=true");
            println!("query response: order_id={expected_id} confirmed=true");
            println!("cancel response: order_id={expected_id} confirmed=true");
            return Ok(());
        },
        Ok(response) => response
            .not_canceled
            .get(expected_id)
            .map_or("missing confirmation", |reason| rejection_reason(reason))
            .into(),
        Err(error) => request_failure(error),
    };
    let cleanup = format!("Cancellation not confirmed for {expected_id}: {reason}");
    Err(PolyfillError::order(
        match outcome {
            Ok(()) => cleanup,
            Err(error) => format!("{error}; {cleanup}"),
        },
        OrderErrorKind::CancellationFailed,
    ))
}

fn required_env(name: &str) -> Result<String> {
    match env::var(name) {
        Ok(value) => Ok(value),
        Err(env::VarError::NotPresent) => Err(PolyfillError::config(format!(
            "Blocked: missing required env var {}",
            name
        ))),
        Err(env::VarError::NotUnicode(_)) => Err(PolyfillError::config(format!("Invalid {name}"))),
    }
}

fn verify_v2_body(body: &PostOrder) -> Result<()> {
    let value = serde_json::to_value(body)?;
    let order = value
        .get("order")
        .ok_or_else(|| PolyfillError::parse("Serialized PostOrder missing order", None))?;

    for field in ["taker", "nonce", "feeRateBps"] {
        if order.get(field).is_some() {
            return Err(PolyfillError::validation(format!(
                "Serialized V2 order contains removed V1 field {}",
                field
            )));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use polyfill_rs::{ClobMarketDetails, OrderProtocol};
    use serde::Deserialize;
    use serde_json::json;

    #[test]
    fn only_the_exact_preprod_origin_is_allowed() {
        for host in [
            "https://clob-v2.polymarket.com",
            "https://clob-v2.polymarket.com/",
        ] {
            assert_eq!(preprod_host(host).unwrap(), PREPROD_HOST);
        }
        for host in [
            "https://clob.polymarket.com",
            "http://clob-v2.polymarket.com",
            "https://clob-v2.polymarket.com.example.org",
            "https://clob-v2.polymarket.com@other.example",
            "https://user@clob-v2.polymarket.com",
            "https://clob-v2.polymarket.com:443",
            "https://clob-v2.polymarket.com//",
            "https://clob-v2.polymarket.com/order",
            "https://clob-v2.polymarket.com?query",
            "https://clob-v2.polymarket.com#fragment",
        ] {
            assert!(preprod_host(host).is_err(), "{host}");
        }
    }

    #[tokio::test]
    async fn ambiguous_posts_cancel_only_the_signed_id_and_still_fail() {
        for post in [
            Err(PolyfillError::parse("lost response", None)),
            Ok(json!({})),
            Ok(json!({"orderID": 42})),
            Ok(json!({"orderID": "unrelated"})),
            Ok(json!({"orderID": "signed", "success": false})),
            Ok(json!({"orderID": "signed", "errorMsg": "rejected"})),
        ] {
            let mut canceled = None;
            let result = finish_order(
                "signed",
                post,
                |_| async { panic!("unconfirmed order should not be queried") },
                |id| {
                    canceled = Some(id);
                    std::future::ready(Ok(CancelResponse {
                        canceled: vec![id.to_owned()],
                        not_canceled: Default::default(),
                    }))
                },
            )
            .await;
            assert_eq!(canceled, Some("signed"));
            assert!(result.is_err());
        }
    }

    #[tokio::test]
    async fn lookup_and_cleanup_failures_are_both_reported() {
        let result = finish_order(
            "signed",
            Ok(json!({"orderID": "signed", "success": true, "errorMsg": ""})),
            |id| async move {
                assert_eq!(id, "signed");
                Err(PolyfillError::parse("lookup failed", None))
            },
            |id| async move {
                assert_eq!(id, "signed");
                Ok(CancelResponse {
                    canceled: vec!["unrelated".into()],
                    not_canceled: [(id.to_owned(), "already filled".into())].into(),
                })
            },
        )
        .await;
        let message = result.unwrap_err().to_string();
        assert!(message.contains("lookup failed"));
        assert!(message.contains("already filled"));
    }

    #[tokio::test]
    async fn successful_lookup_does_not_hide_a_cleanup_transport_failure() {
        let result = finish_order(
            "signed",
            Ok(json!({"orderID": "signed"})),
            |_| async {
                Ok(OpenOrder {
                    id: "signed".into(),
                    status: "LIVE".into(),
                    market: "market".into(),
                    original_size: 5.into(),
                    outcome: "YES".into(),
                    maker_address: "maker".into(),
                    owner: "owner".into(),
                    price: rust_decimal_macros::dec!(0.5),
                    side: Side::BUY,
                    size_matched: 0.into(),
                    asset_id: "asset".into(),
                    expiration: 0,
                    created_at: 1,
                    associate_trades: Vec::new(),
                    order_type: OrderType::GTC,
                })
            },
            |_| async {
                Err(PolyfillError::Network {
                    message: "sensitive request".into(),
                    source: None,
                })
            },
        )
        .await;
        let error = result.unwrap_err();
        assert!(error
            .to_string()
            .contains("Cancellation not confirmed for signed: network"));
        assert!(!format!("{error:?}").contains("sensitive"));
    }

    #[test]
    fn balance_and_allowance_metadata_do_not_imply_insufficiency() {
        assert_eq!(
            rejection_reason("already matched; balance updated"),
            "already matched"
        );
        assert_eq!(
            rejection_reason(r#"{"error":"invalid signature","balance":"100"}"#),
            "invalid signature"
        );
        assert_eq!(
            rejection_reason("allowance updated: sensitive"),
            "exchange rejection (details withheld)"
        );
    }

    #[tokio::test]
    async fn funding_and_cleanup_failures_exclude_response_payloads() {
        let result = finish_order(
            "signed",
            Ok(json!({
                "success": false, "errorMsg": "not enough balance / allowance: sensitive"
            })),
            |_| async { panic!("rejected order should not be queried") },
            |_| async { Err(PolyfillError::api(503, "sensitive response")) },
        )
        .await;
        let error = result.unwrap_err();
        let message = error.to_string();
        assert!(message.contains("balance / allowance"));
        assert!(message.contains("Cancellation not confirmed for signed: HTTP 503"));
        assert!(!format!("{error:?}").contains("sensitive"));
    }

    #[test]
    fn signing_requires_exact_market_version() {
        let mut wire: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/clob_market_info_fee_enabled.json"
        ))
        .unwrap();
        wire.as_object_mut().unwrap().remove("v");
        wire["nr"] = json!(false);
        let parse = |wire: &Value| {
            ClobMarketDetails::deserialize(wire)?.order_options("0xcondition", "0xyes")
        };

        assert!(matches!(
            parse(&wire),
            Err(PolyfillError::Validation { .. })
        ));
        wire["v"] = Value::Null;
        assert!(matches!(
            parse(&wire),
            Err(PolyfillError::Validation { .. })
        ));
        wire["v"] = json!(2);
        assert!(ClobMarketDetails::deserialize(&wire).is_err());
        for version in ["", "V1", "v2 ", "v3"] {
            wire["v"] = json!(version);
            assert!(
                matches!(parse(&wire), Err(PolyfillError::UnsupportedProtocolVersion(value)) if value == version)
            );
        }
        for (version, protocol) in [("v1", OrderProtocol::Ctf), ("v2", OrderProtocol::V2)] {
            wire["v"] = json!(version);
            let options = parse(&wire).unwrap();
            assert_eq!(options.protocol, protocol);
            assert_eq!(options.neg_risk, Some(false));
        }
    }

    #[test]
    fn signing_checks_market_membership_and_ctf_exchange() {
        let mut market: ClobMarketDetails = serde_json::from_str(include_str!(
            "../tests/fixtures/clob_market_info_fee_enabled.json"
        ))
        .unwrap();
        market.version = Some("v2".into());
        assert!(market.order_options("0xother", "0xyes").is_err());
        assert!(market.order_options("0xcondition", "0xother").is_err());
        let options = market.order_options("0xcondition", "0xno").unwrap();
        assert_eq!(options.neg_risk, None);

        market.version = Some("v1".into());
        assert!(market.order_options("0xcondition", "0xno").is_err());
        market.neg_risk = Some(true);
        let options = market.order_options("0xcondition", "0xno").unwrap();
        assert_eq!(options.neg_risk, Some(true));
    }
}
