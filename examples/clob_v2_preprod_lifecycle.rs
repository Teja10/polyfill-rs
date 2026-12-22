//! Sign, submit, look up and cancel one live post-only order on the V2 preprod exchange.
//!
//! Every setting comes from the environment variables in [`RequiredEnv::load`], and only the
//! exact preprod host is accepted.

use std::env::{self, VarError};
use std::future::Future;

use alloy_primitives::B256;
use anyhow::{anyhow, bail, ensure, Context, Result};
use polyfill_rs::time::now_millis;
use polyfill_rs::{
    ApiCredentials, CancelOutcome, CancelResponse, CancelScope, ClobClient, OpenOrder, OrderArgs,
    Side, SignedOrder, Submission, TimeInForce, Wallet,
};

const PREPROD_HOST: &str = "https://clob-v2.polymarket.com";

fn preprod_host(host: &str) -> Result<&'static str> {
    ensure!(
        host.strip_suffix('/').unwrap_or(host) == PREPROD_HOST,
        "Blocked: POLYMARKET_CLOB_HOST must be {PREPROD_HOST}"
    );
    Ok(PREPROD_HOST)
}

struct RequiredEnv {
    host: &'static str,
    private_key: String,
    api_creds: ApiCredentials,
    condition_id: String,
    token_id: String,
}

impl RequiredEnv {
    fn load() -> Result<Self> {
        let missing = [
            "POLYMARKET_CLOB_HOST",
            "POLYMARKET_PRIVATE_KEY",
            "POLYMARKET_API_KEY",
            "POLYMARKET_API_SECRET",
            "POLYMARKET_API_PASSPHRASE",
            "POLYMARKET_CONDITION_ID",
            "POLYMARKET_TOKEN_ID",
        ]
        .into_iter()
        .filter(|name| matches!(env::var(name), Err(VarError::NotPresent)))
        .collect::<Vec<_>>();
        ensure!(
            missing.is_empty(),
            "Blocked: missing required env vars {}",
            missing.join(", ")
        );

        // A non-Unicode value is part of VarError's message and could be a secret.
        let required = |name| env::var(name).map_err(|_| anyhow!("Invalid {name}"));
        Ok(Self {
            host: preprod_host(&required("POLYMARKET_CLOB_HOST")?)?,
            private_key: required("POLYMARKET_PRIVATE_KEY")?,
            api_creds: ApiCredentials {
                api_key: required("POLYMARKET_API_KEY")?,
                secret: required("POLYMARKET_API_SECRET")?,
                passphrase: required("POLYMARKET_API_PASSPHRASE")?,
            },
            condition_id: required("POLYMARKET_CONDITION_ID")?,
            token_id: required("POLYMARKET_TOKEN_ID")?,
        })
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let required = RequiredEnv::load()?;
    let builder = match env::var("POLYMARKET_BUILDER") {
        Ok(value) => value.parse().context("Invalid POLYMARKET_BUILDER")?,
        Err(VarError::NotPresent) => B256::ZERO,
        Err(VarError::NotUnicode(_)) => bail!("Invalid POLYMARKET_BUILDER"),
    };
    let client = ClobClient::with_l2_headers(
        required.host,
        &required.private_key,
        Wallet::Eoa,
        required.api_creds,
    )?;

    let market = client.get_clob_market_info(&required.condition_id).await?;
    let mut rules = market.order_rules(&required.condition_id, &required.token_id)?;
    rules.builder = builder;
    println!(
        "market-info fetch: condition_id={} tokens={} rules={rules:?}",
        market.condition_id,
        market.tokens.len(),
    );

    let args = OrderArgs::new(
        &required.token_id,
        rules.tick_size,
        rules.minimum_order_size,
        Side::BUY,
    );
    let order = client.create_order(&args, &rules, now_millis())?;
    verify_v2_order(&order)?;
    println!("V1-field absence check: taker=false nonce=false feeRateBps=false");

    println!("posting signed order: order_id={}", order.id());
    let submission = client
        .submit(&order, TimeInForce::Gtc { post_only: true })
        .await
        .context("Order was not sent")?;
    finish_order(
        order.id(),
        submission,
        |id| client.get_order(id),
        |id| client.cancel(CancelScope::Order(id)),
    )
    .await
}

/// Look up an accepted order, then cancel it. The cancellation always runs and always targets
/// the signed `id`, because the order may be live whatever the exchange replied.
async fn finish_order<'a, Q, C>(
    id: &'a str,
    submission: Submission,
    query: impl FnOnce(&'a str) -> Q,
    cancel: impl FnOnce(&'a str) -> C,
) -> Result<()>
where
    Q: Future<Output = polyfill_rs::Result<OpenOrder>>,
    C: Future<Output = polyfill_rs::Result<CancelResponse>>,
{
    let placed = match submission {
        Submission::Accepted(status) => {
            println!("post response: order_id={id} status={status:?}");
            query(id).await.map(drop).context("Lookup failed")
        },
        Submission::Rejected(reason) => Err(anyhow!("Post rejected: {reason}")),
        Submission::Unknown(error) => Err(error).context("Post outcome unknown"),
    };
    if placed.is_ok() {
        println!("query response: order_id={id} confirmed=true");
    }

    let canceled = match cancel(id).await {
        Ok(response) => match response.outcome(id) {
            CancelOutcome::Canceled => Ok(()),
            CancelOutcome::Refused(reason) => Err(anyhow!("Cancellation refused: {reason}")),
            CancelOutcome::Unconfirmed => Err(anyhow!("Cancellation reply omits the order")),
        },
        Err(error) => Err(error).context("Cancellation not confirmed"),
    };
    if canceled.is_ok() {
        println!("cancel response: order_id={id} confirmed=true");
    }

    match (placed, canceled) {
        (Err(placed), Err(canceled)) => Err(anyhow!("{placed:#}; {canceled:#}")),
        (placed, canceled) => placed.and(canceled),
    }
    .with_context(|| format!("Order {id}"))
}

fn verify_v2_order(order: &SignedOrder) -> Result<()> {
    let wire = serde_json::to_value(order)?;
    for field in ["taker", "nonce", "feeRateBps"] {
        ensure!(
            wire.get(field).is_none(),
            "Serialized V2 order contains removed V1 field {field}"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use polyfill_rs::{ClobMarketDetails, OrderType, PlacementStatus, PolyfillError, Route};
    use serde::Deserialize;
    use serde_json::{json, Value};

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
    async fn unaccepted_posts_cancel_only_the_signed_id_and_still_fail() {
        for submission in [
            Submission::Unknown(PolyfillError::parse("lost response", None)),
            Submission::Rejected("insufficient balance".into()),
        ] {
            let mut target = None;
            let result = finish_order(
                "signed",
                submission,
                |_| async { panic!("unconfirmed order should not be queried") },
                |id| {
                    target = Some(id);
                    std::future::ready(Ok(CancelResponse {
                        canceled: [id.to_owned()].into(),
                        not_canceled: Default::default(),
                    }))
                },
            )
            .await;
            assert_eq!(target, Some("signed"));
            assert!(result.is_err());
        }
    }

    #[tokio::test]
    async fn lookup_and_cleanup_failures_are_both_reported() {
        let result = finish_order(
            "signed",
            Submission::Accepted(PlacementStatus::Live),
            |id| async move {
                assert_eq!(id, "signed");
                Err(PolyfillError::parse("lookup failed", None))
            },
            |id| async move {
                assert_eq!(id, "signed");
                Ok(CancelResponse {
                    canceled: ["unrelated".into()].into(),
                    not_canceled: [(id.to_owned(), "already filled".into())].into(),
                })
            },
        )
        .await;
        let message = format!("{:#}", result.unwrap_err());
        assert!(message.contains("lookup failed"));
        assert!(message.contains("already filled"));
    }

    #[tokio::test]
    async fn successful_lookup_does_not_hide_a_cleanup_transport_failure() {
        let result = finish_order(
            "signed",
            Submission::Accepted(PlacementStatus::Live),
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
            |_| async { Err(PolyfillError::api(503, "unavailable")) },
        )
        .await;
        let message = format!("{:#}", result.unwrap_err());
        assert!(message.contains("Order signed: Cancellation not confirmed"));
        assert!(message.contains("503"));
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
            ClobMarketDetails::deserialize(wire)?.order_rules("0xcondition", "0xyes")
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
        for (version, route) in [("v1", Route::Ctf { neg_risk: false }), ("v2", Route::V2)] {
            wire["v"] = json!(version);
            assert_eq!(parse(&wire).unwrap().route, route);
        }
    }

    #[test]
    fn signing_checks_market_membership_and_ctf_exchange() {
        let mut market: ClobMarketDetails = serde_json::from_str(include_str!(
            "../tests/fixtures/clob_market_info_fee_enabled.json"
        ))
        .unwrap();
        market.version = Some("v2".into());
        assert!(market.order_rules("0xother", "0xyes").is_err());
        assert!(market.order_rules("0xcondition", "0xother").is_err());
        let rules = market.order_rules("0xcondition", "0xno").unwrap();
        assert_eq!(rules.route, Route::V2);

        market.version = Some("v1".into());
        assert!(market.order_rules("0xcondition", "0xno").is_err());
        market.neg_risk = Some(true);
        let rules = market.order_rules("0xcondition", "0xno").unwrap();
        assert_eq!(rules.route, Route::Ctf { neg_risk: true });
    }
}
