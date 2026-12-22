//! Estimate taker fees for active 15-minute Bitcoin markets.
//!
//! Read-only: the client has no signing key or API credentials, so it cannot place an order.

use polyfill_rs::{calculate_fee, ClobClient, FeeRole, Market, Result};
use rust_decimal_macros::dec;
use tracing::{info, warn};

const MAX_ESTIMATES: usize = 10;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt::init();

    let client = ClobClient::new("https://clob.polymarket.com");
    let markets = client.get_sampling_markets(None).await?;

    let mut estimates = 0;
    for market in markets.data.iter().filter(|market| is_15_minute(market)) {
        let details = client.get_clob_market_info(&market.condition_id).await?;
        for token in &market.tokens {
            if token.price <= dec!(0) || token.price >= dec!(1) {
                continue;
            }
            // A market without a schedule charges no fees.
            let fee = match &details.fee_details {
                Some(schedule) => calculate_fee(dec!(100), token.price, schedule, FeeRole::Taker)?,
                None => dec!(0),
            };
            info!(
                "{} {}: price={} fee={fee} for 100 shares",
                market.question, token.outcome, token.price
            );
            estimates += 1;
        }
        if estimates >= MAX_ESTIMATES {
            break;
        }
    }

    if estimates == 0 {
        warn!("No 15-minute markets found for estimation");
    }
    Ok(())
}

fn is_15_minute(market: &Market) -> bool {
    let question = market.question.to_lowercase();
    market.active
        && !market.closed
        && question.contains("bitcoin")
        && question.contains("up or down")
        && [
            (":00", ":15"),
            (":15", ":30"),
            (":30", ":45"),
            (":45", ":00"),
        ]
        .iter()
        .any(|(start, end)| question.contains(start) && question.contains(end))
}
