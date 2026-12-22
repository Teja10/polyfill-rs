# Testing polyfill-rs

## Automated Tests

```bash
cargo test --all-features
```

This runs the unit tests in `src/`, the documentation and README examples and the tests inside
`examples/clob_v2_preprod_lifecycle.rs`. HTTP and WebSocket tests talk to local mock servers, so
they need no credentials and no network access.

To run one module or one test:

```bash
cargo test --lib orders::
cargo test --lib submission_outcome_follows_status_then_id
```

CI also runs:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo clippy --no-default-features --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --all-features
```

### Adding Tests

- Put unit tests in the module they cover, inside `#[cfg(test)] mod tests`.
- Mock HTTP endpoints with `mockito`. Never call the live exchange from a test.
- Use synthetic keys and credentials.
- Pass timestamps as arguments. Signing takes the current time, so a test can fix it.

## Live Checks

These examples call live services. None of them runs in CI. Set `RUST_LOG=info` to see their output.

| Command | Needs | Places orders |
|---------|-------|---------------|
| `cargo run --example quick_demo` | Network | No |
| `cargo run --example comprehensive_demo` | Network | No |
| `cargo run --example coinbase_btc` | Network; calls Coinbase, not Polymarket | No |
| `cargo run --example fee_test` | Network | No |
| `cargo run --example performance_benchmark --release` | Network | No |
| `cargo run --example clob_v2_preprod_lifecycle --release` | The variables below | Yes, one post-only order on preprod |

## CLOB V2 Preprod Lifecycle Verification

This gated command signs, submits, looks up and cancels one post-only order on the V2 preprod
exchange. It accepts only `https://clob-v2.polymarket.com` as its host. It does not read `.env`,
derive credentials, retry failed API calls, or fall back to another host. Once the order is sent, it
always cancels by the ID it signed, whatever the exchange replied.

Required environment variables:
- `POLYMARKET_CLOB_HOST`
- `POLYMARKET_PRIVATE_KEY`
- `POLYMARKET_API_KEY`
- `POLYMARKET_API_SECRET`
- `POLYMARKET_API_PASSPHRASE`
- `POLYMARKET_CONDITION_ID`
- `POLYMARKET_TOKEN_ID`

Optional environment variables:
- `POLYMARKET_BUILDER`

```bash
POLYMARKET_CLOB_HOST=https://clob-v2.polymarket.com POLYMARKET_PRIVATE_KEY=<private-key> POLYMARKET_API_KEY=<api-key> POLYMARKET_API_SECRET=<api-secret> POLYMARKET_API_PASSPHRASE=<passphrase> POLYMARKET_CONDITION_ID=<condition-id> POLYMARKET_TOKEN_ID=<token-id> cargo run --example clob_v2_preprod_lifecycle --release
```

Successful output includes these markers:
- `market-info fetch:`
- `post response:`
- `query response:`
- `cancel response:`

A failed run exits nonzero. It lists the missing environment variables, or reports the exchange's
reason together with the order ID and whether the cancellation was confirmed.

## Benchmarks

```bash
# Offline
cargo bench --bench comparison_benchmarks
cargo bench --bench book_updates
cargo bench --bench fill_processing

# Calls the live API
cargo bench --bench network_benchmarks
```
