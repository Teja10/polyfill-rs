//! Optional authenticated BTC/USD reference prices from [PolyBolt](https://docs.polymarket.com/api-reference/live-data/overview).
//! Poll continuously to service WebSocket heartbeats. Drop the stream to stop.
//! No credentials or network connection are needed unless you opt in via [`subscribe`].

use std::borrow::Cow;
use std::future::{poll_fn, Future};
use std::pin::pin;
use std::task::Poll;
use std::time::Duration;

use futures::{stream, Stream};
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::json;
use thiserror::Error;
use tokio::time::{sleep_until, timeout, Instant};
use tracing::warn;

use crate::errors::PolyfillError;
use crate::{ApiCredentials, RawMessage, WsTransport};

const URL: &str = "wss://ws-live-v2.polymarket.com/ws";
const SETUP: Duration = Duration::from_secs(10);
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
// Require a live update after more than two server heartbeat intervals.
const HEALTHY: Duration = Duration::from_secs(60);

/// Vendor pinned on the BTC spot subscription. Binance supplies USDT spot closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Pyth,
    Binance,
    Chainlink,
}

/// Nonempty subscription selection. TWAP is always Chainlink, never inferred from spot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channels {
    Spot(Provider),
    Twap60,
    SpotAndTwap60(Provider),
}

/// A single validated series, including the actual acknowledged vendor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    Spot(Provider),
    Twap60,
}

impl Channel {
    fn provider(self) -> Provider {
        match self {
            Self::Spot(provider) => provider,
            Self::Twap60 => Provider::Chainlink,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Spot(_) => "price.crypto",
            Self::Twap60 => "price.crypto.twap",
        }
    }

    fn subscription(self) -> serde_json::Value {
        let name = self.name();
        let mut request = json!({
            "op":"subscribe", "rid":name, "channel":name,
            "filter":{"symbol":"btcusd", "provider":self.provider()}
        });
        if self == Self::Twap60 {
            request["filter"]["window_seconds"] = json!(60);
        }
        request
    }
}

/// A BTC/USD observation. `timestamp` is the source time in Unix milliseconds.
#[derive(Debug, PartialEq, Eq, Deserialize)]
pub struct Point {
    pub timestamp: u64,
    /// Original decimal text, including trailing zeroes; never converted through `value`.
    pub full_accuracy_value: String,
}

impl Point {
    /// Test source age against `max_age` at Unix time `now_ms`; future points are not fresh.
    pub fn is_fresh(&self, now_ms: u64, max_age: Duration) -> bool {
        now_ms
            .checked_sub(self.timestamp)
            .is_some_and(|age| Duration::from_millis(age) <= max_age)
    }

    fn valid(&self) -> bool {
        let text = self.full_accuracy_value.as_str();
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        let decimal = match text.split_once('.') {
            Some((whole, fraction)) => digits(whole) && digits(fraction),
            None => digits(text),
        };
        decimal && text.bytes().any(|b| matches!(b, b'1'..=b'9'))
    }
}

/// Empty snapshots explicitly clear any previous price. Never use envelope time as point time.
#[derive(Debug, PartialEq, Eq)]
pub enum Prices {
    Snapshot(Vec<Point>),
    Update(Point),
}

/// One validated envelope; `seq` is scoped to `(connection, channel)`.
#[derive(Debug, PartialEq, Eq)]
pub struct Frame {
    pub connection: u64,
    pub channel: Channel,
    pub seq: u64,
    /// Producer event time in Unix milliseconds.
    pub ts: u64,
    pub prices: Prices,
}

/// Sanitized server rejections. Unknown text is never passed through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rejection {
    AuthRequired,
    AuthInvalid,
    AuthUnavailable,
    ChainlinkKeyRequired,
    ProviderRequired,
    BadFilter,
    RateLimited,
    SubLimit,
    AuthAttempts,
    #[serde(other)]
    Other,
}

/// A feed failure without credentials, frame bodies, or peer-supplied error text.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum Error {
    #[error("missing or blank PolyBolt credentials")]
    Credentials,
    /// Authentication was blocked because the WebSocket library could log credentials.
    #[error("disable tungstenite protocol and frame TRACE logging before using PolyBolt")]
    WireTraceEnabled,
    #[error("PolyBolt authentication rejected: {0:?}")]
    Authentication(Rejection),
    #[error("PolyBolt channel {0:?} rejected: {1:?}")]
    Rejected(Channel, Rejection),
    #[error("provider mismatch on {0:?}")]
    ProviderMismatch(Channel),
    #[error("invalid PolyBolt frame for {0:?}")]
    Protocol(Option<Channel>),
    #[error(
        "lost continuity on {channel:?}: previous {previous:?}, received {seq}, dropped {dropped}"
    )]
    Gap {
        channel: Channel,
        previous: Option<u64>,
        seq: u64,
        dropped: u64,
    },
    #[error("PolyBolt disconnected (close code {0:?})")]
    Disconnected(Option<u16>),
}

// Only the private initial request is serializable. It holds credentials, so it is not Debug.
#[derive(Serialize)]
struct Auth {
    op: &'static str,
    rid: &'static str,
    auth: ApiCredentials,
    #[serde(skip_serializing_if = "Option::is_none")]
    chainlink_api_key: Option<String>,
}

impl Auth {
    fn new(channels: Channels, auth: ApiCredentials, key: Option<String>) -> Result<Self, Error> {
        if [&auth.api_key, &auth.secret, &auth.passphrase]
            .iter()
            .any(|s| s.trim().is_empty())
        {
            return Err(Error::Credentials);
        }
        let key = key.filter(|s| !s.trim().is_empty());
        let chainlink_api_key = match channels {
            Channels::Spot(Provider::Pyth | Provider::Binance) => None,
            Channels::SpotAndTwap60(Provider::Pyth | Provider::Binance) => key,
            Channels::Spot(Provider::Chainlink)
            | Channels::SpotAndTwap60(Provider::Chainlink)
            | Channels::Twap60 => Some(key.ok_or(Error::Credentials)?),
        };
        Ok(Self {
            op: "auth",
            rid: "auth",
            auth,
            chainlink_api_key,
        })
    }
}

// Serde borrows a directly annotated Cow, but not one nested inside Option.
#[derive(Deserialize)]
struct WireStr<'a>(#[serde(borrow)] Cow<'a, str>);

impl std::ops::Deref for WireStr<'_> {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

#[derive(Deserialize)]
struct Route<'a> {
    #[serde(borrow)]
    channel: Option<WireStr<'a>>,
}

#[derive(Deserialize)]
struct Message<'a> {
    #[serde(borrow)]
    op: Option<WireStr<'a>>,
    #[serde(borrow)]
    rid: Option<WireStr<'a>>,
    #[serde(borrow)]
    channel: Option<WireStr<'a>>,
    #[serde(borrow)]
    provider: Option<WireStr<'a>>,
    code: Option<Rejection>,
    v: Option<u8>,
    seq: Option<u64>,
    ts: Option<u64>,
    #[serde(default)]
    snapshot: bool,
    #[serde(default)]
    dropped: u64,
    #[serde(borrow)]
    payload: Option<Payload<'a>>,
}

#[derive(Deserialize)]
struct Payload<'a> {
    #[serde(borrow)]
    symbol: Cow<'a, str>,
    #[serde(borrow)]
    source: Cow<'a, str>,
    window_seconds: Option<u64>,
    data: Option<Vec<Point>>,
    timestamp: Option<u64>,
    full_accuracy_value: Option<String>,
}

impl Payload<'_> {
    fn prices(self, snapshot: bool) -> Option<Prices> {
        match (
            snapshot,
            self.data,
            self.timestamp,
            self.full_accuracy_value,
        ) {
            (true, Some(points), None, None) if points.iter().all(Point::valid) => {
                Some(Prices::Snapshot(points))
            },
            (false, None, Some(timestamp), Some(full_accuracy_value)) => {
                let point = Point {
                    timestamp,
                    full_accuracy_value,
                };
                point.valid().then_some(Prices::Update(point))
            },
            _ => None,
        }
    }
}

fn matches_provider(name: &str, provider: Provider) -> bool {
    name == match provider {
        Provider::Pyth => "pyth",
        Provider::Binance => "binance",
        Provider::Chainlink => "chainlink",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    AwaitAck,
    AwaitSnapshot,
    Live(u64),
    Failed,
}

struct Series {
    channel: Channel,
    phase: Phase,
}

impl Series {
    fn accept(&mut self, msg: Message<'_>, connection: u64) -> Result<Option<Frame>, Error> {
        let channel = self.channel;
        let invalid = || Error::Protocol(Some(channel));
        if let Some(op) = msg.op.as_deref() {
            if msg.rid.as_deref() != Some(channel.name()) {
                return Err(invalid());
            }
            if op == "error" {
                return Err(Error::Rejected(channel, msg.code.ok_or_else(invalid)?));
            }
            if op != "subscribed" || self.phase != Phase::AwaitAck {
                return Err(invalid());
            }
            let provider = msg.provider.as_deref().ok_or_else(invalid)?;
            if !matches_provider(provider, channel.provider()) {
                return Err(Error::ProviderMismatch(channel));
            }
            self.phase = Phase::AwaitSnapshot;
            return Ok(None);
        }
        let previous = match self.phase {
            Phase::AwaitSnapshot if msg.snapshot => None,
            Phase::Live(seq) if !msg.snapshot => Some(seq),
            _ => return Err(invalid()),
        };
        let seq = msg.seq.ok_or_else(invalid)?;
        if msg.dropped != 0 || previous.is_some_and(|last| last.checked_add(1) != Some(seq)) {
            return Err(Error::Gap {
                channel,
                previous,
                seq,
                dropped: msg.dropped,
            });
        }
        let payload = msg.payload.ok_or_else(invalid)?;
        if msg.v != Some(1)
            || payload.symbol != "btcusd"
            || payload
                .window_seconds
                .is_some_and(|w| channel != Channel::Twap60 || w != 60)
        {
            return Err(invalid());
        }
        if !matches_provider(&payload.source, channel.provider()) {
            return Err(Error::ProviderMismatch(channel));
        }
        let prices = payload.prices(msg.snapshot).ok_or_else(invalid)?;
        let ts = msg.ts.ok_or_else(invalid)?;
        self.phase = Phase::Live(seq);
        Ok(Some(Frame {
            connection,
            channel,
            seq,
            ts,
            prices,
        }))
    }
}

/// Log why an open connection failed, because the public error only says that it did.
fn connection_lost(cause: impl std::fmt::Display) -> Error {
    warn!("PolyBolt connection lost: {cause}");
    Error::Disconnected(None)
}

struct Feed {
    socket: WsTransport,
    auth: Auth,
    series: Vec<Series>,
    connection: u64,
    subscribed_at: Instant,
    retry: Duration,
    attempts: u32,
}

impl Feed {
    fn new(channels: Channels, auth: Auth, socket: WsTransport) -> Self {
        let pending = |channel| Series {
            channel,
            phase: Phase::AwaitAck,
        };
        let series = match channels {
            Channels::Spot(provider) => vec![pending(Channel::Spot(provider))],
            Channels::Twap60 => vec![pending(Channel::Twap60)],
            Channels::SpotAndTwap60(provider) => {
                vec![pending(Channel::Spot(provider)), pending(Channel::Twap60)]
            },
        };
        Self {
            socket,
            auth,
            series,
            connection: 0,
            subscribed_at: Instant::now(),
            retry: Duration::ZERO,
            attempts: 0,
        }
    }

    async fn receive(&mut self) -> Result<String, Error> {
        match self.socket.recv().await {
            Some(Ok(RawMessage::Text(text))) => Ok(text),
            Some(Ok(RawMessage::Close(close))) => Err(Error::Disconnected(close.code)),
            Some(Ok(RawMessage::Binary(_))) => Err(Error::Protocol(None)),
            Some(Err(error)) => Err(connection_lost(error)),
            None => Err(connection_lost("the server sent no close frame")),
        }
    }

    async fn open(&mut self) -> Result<(), Error> {
        if let Err(error) = self.socket.handshake().await {
            let retry_after = match &error {
                PolyfillError::Api {
                    status: 429 | 503,
                    retry_after,
                    ..
                } => *retry_after,
                _ => None,
            };
            // The transport already removed the URL, headers and response body.
            warn!(?retry_after, "PolyBolt connection failed: {error}");
            if let PolyfillError::Api {
                status: 401 | 403, ..
            } = error
            {
                return Err(Error::Authentication(Rejection::AuthInvalid));
            }
            self.retry = retry_after.unwrap_or_default();
            return Err(Error::Disconnected(None));
        }
        self.socket
            .send_private(&self.auth)
            .await
            .map_err(|error| match error {
                PolyfillError::Config { .. } => Error::WireTraceEnabled,
                error => connection_lost(error),
            })?;
        let text = self.receive().await?;
        let ack: Message<'_> = serde_json::from_str(&text).map_err(|_| Error::Protocol(None))?;
        match (ack.op.as_deref(), ack.rid.as_deref()) {
            (Some("authed"), Some("auth")) if ack.channel.is_none() => (),
            (Some("error"), Some("auth")) => {
                return Err(Error::Authentication(ack.code.unwrap_or(Rejection::Other)))
            },
            _ => return Err(Error::Protocol(None)),
        }
        for series in &mut self.series {
            if series.phase == Phase::Failed {
                continue;
            }
            series.phase = Phase::AwaitAck;
            self.socket
                .send(&series.channel.subscription())
                .await
                .map_err(connection_lost)?;
        }
        self.connection += 1;
        self.subscribed_at = Instant::now();
        Ok(())
    }

    async fn receive_before(&mut self, deadline: Instant) -> Option<Result<String, Error>> {
        let mut timer = pin!(sleep_until(deadline));
        let mut receive = pin!(self.receive());
        poll_fn(|cx| {
            // timeout_at polls its inner future first. A buffered ping or update must
            // not refresh activity on a late wake, even before the timer ticks.
            if Instant::now() >= deadline || timer.as_mut().poll(cx).is_ready() {
                return Poll::Ready(None);
            }
            receive.as_mut().poll(cx).map(Some)
        })
        .await
    }

    async fn timeout_error(&mut self) -> Error {
        // The deadline can race an acknowledgement of a permanent peer close.
        Error::Disconnected(
            self.socket
                .finish_close()
                .await
                .and_then(|close| close.code),
        )
    }

    async fn next_frame(&mut self) -> Result<Frame, Error> {
        if self.socket.is_closing() {
            return Err(self.timeout_error().await);
        }
        if !self.socket.is_connected() {
            // Recovery retires unauthorized TWAP just like a server-side rejection.
            if self.auth.chainlink_api_key.is_none()
                && self
                    .series
                    .iter()
                    .any(|s| s.channel == Channel::Twap60 && s.phase != Phase::Failed)
            {
                return Err(Error::Rejected(
                    Channel::Twap60,
                    Rejection::ChainlinkKeyRequired,
                ));
            }
            match timeout(SETUP, self.open()).await {
                Ok(result) => result?,
                Err(_) => {
                    warn!("PolyBolt connection was not set up within {SETUP:?}");
                    return Err(self.timeout_error().await);
                },
            }
        }
        loop {
            let waiting = self
                .series
                .iter()
                .any(|s| matches!(s.phase, Phase::AwaitAck | Phase::AwaitSnapshot));
            let deadline = if waiting {
                self.subscribed_at + SETUP
            } else {
                let last = self
                    .socket
                    .last_activity()
                    .expect("a connected socket records its handshake time");
                Instant::from_std(last) + IDLE_TIMEOUT
            };
            if Instant::now() >= deadline {
                if waiting {
                    warn!("PolyBolt sent no snapshot within {SETUP:?} of the subscription");
                } else {
                    warn!("PolyBolt sent nothing for {IDLE_TIMEOUT:?}");
                }
                return Err(self.timeout_error().await);
            }
            // Control frames update activity inside recv. Recompute the deadline
            // from that timestamp, never from the time this wait expired.
            let Some(result) = self.receive_before(deadline).await else {
                continue;
            };
            let text = result?;
            // Route before decoding payload fields so a malformed series cannot stop its sibling.
            let route: Route<'_> =
                serde_json::from_str(&text).map_err(|_| Error::Protocol(None))?;
            let series = self
                .series
                .iter_mut()
                .find(|s| Some(s.channel.name()) == route.channel.as_deref());
            if series.as_ref().is_some_and(|s| s.phase == Phase::Failed) {
                continue;
            }
            let msg: Message<'_> = serde_json::from_str(&text)
                .map_err(|_| Error::Protocol(series.as_ref().map(|s| s.channel)))?;
            if msg.op.as_deref() == Some("pong") {
                continue;
            }
            let series = series.ok_or(Error::Protocol(None))?;
            let Some(frame) = series.accept(msg, self.connection)? else {
                continue;
            };
            if matches!(frame.prices, Prices::Update(_)) && self.subscribed_at.elapsed() >= HEALTHY
            {
                self.attempts = 0;
            }
            return Ok(frame);
        }
    }

    fn recover(&mut self, error: &Error, jitter_ms: impl FnOnce(u64) -> u64) -> bool {
        let cap_ms = match error {
            Error::Disconnected(Some(4001 | 4008))
            | Error::Credentials
            | Error::WireTraceEnabled
            | Error::Protocol(None) => return false,
            Error::Rejected(channel, _)
            | Error::ProviderMismatch(channel)
            | Error::Protocol(Some(channel)) => {
                // Keep the failed slot to ignore in-flight messages on the surviving socket.
                let mut survivor = None;
                for series in &mut self.series {
                    if series.channel == *channel {
                        series.phase = Phase::Failed;
                    } else if series.phase != Phase::Failed {
                        survivor = Some(series.channel);
                    }
                }
                if survivor.is_some_and(|s| s.provider() != Provider::Chainlink) {
                    self.auth.chainlink_api_key = None;
                }
                return survivor.is_some();
            },
            Error::Disconnected(Some(4003)) => 10_000,
            Error::Disconnected(_)
            | Error::Gap { .. }
            | Error::Authentication(Rejection::AuthUnavailable) => {
                (1000_u64 << self.attempts.min(5)).min(30_000)
            },
            Error::Authentication(_) => return false,
        };
        self.socket.disconnect();
        self.attempts = self.attempts.saturating_add(1);
        self.retry = self
            .retry
            .saturating_add(Duration::from_millis(jitter_ms(cap_ms)));
        true
    }

    fn stream(self) -> impl Stream<Item = Result<Frame, Error>> {
        stream::unfold(Some(self), |state| async move {
            let mut feed = state?;
            if !feed.retry.is_zero() {
                // The disconnect was already yielded. End rather than retry before the floor.
                let deadline = Instant::now().checked_add(std::mem::take(&mut feed.retry))?;
                sleep_until(deadline).await;
            }
            let result = feed.next_frame().await;
            let keep = match &result {
                Ok(_) => true,
                Err(error) => feed.recover(error, |cap| rand::thread_rng().gen_range(0..=cap)),
            };
            Some((result, keep.then_some(feed)))
        })
    }
}

/// Create a lazy BTC stream for `channels` with CLOB `credentials` and an optional Chainlink key.
/// Returns [`Error::Credentials`] before connecting if CLOB credentials are missing or all
/// requested channels require a missing Chainlink key. With Pyth or Binance spot and no key,
/// a requested TWAP yields [`Rejection::ChainlinkKeyRequired`] once without disabling spot.
/// The key is discarded for spot-only Pyth/Binance. Pin the stream before calling `next`.
///
/// Keep `TRACE` logging off for `tungstenite::protocol` and `tungstenite::protocol::frame`:
/// those targets can log unmasked credentials. If either is enabled before authentication,
/// the stream ends with [`Error::WireTraceEnabled`] without sending the auth frame.
///
/// A rejected or mismatched channel stops producing prices; keep polling for unaffected channels.
/// On a gap or transient disconnect invalidate all prices and keep polling to reauthenticate and
/// receive fresh snapshots. Permanent failures end the stream after the error.
pub fn subscribe(
    channels: Channels,
    credentials: ApiCredentials,
    chainlink_api_key: Option<String>,
) -> Result<impl Stream<Item = Result<Frame, Error>>, Error> {
    let auth = Auth::new(channels, credentials, chainlink_api_key)?;
    Ok(Feed::new(channels, auth, WsTransport::new(URL)).stream())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::tests::{accept as accept_peer, reject_upgrade, run, Logs, WireTrace};
    use futures::{SinkExt, StreamExt};
    use serde_json::Value;
    use std::sync::Arc;
    use std::task::{Context, Wake, Waker};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::{tungstenite::Message as WsMessage, WebSocketStream};

    fn credentials() -> ApiCredentials {
        ApiCredentials {
            api_key: "fixture-id".into(),
            secret: "fixture-secret".into(),
            passphrase: "fixture-pass".into(),
        }
    }

    #[test]
    fn credentials_are_required_only_for_selected_feeds() {
        for provider in [Provider::Binance, Provider::Pyth] {
            let channels = Channels::Spot(provider);
            let auth = Auth::new(channels, credentials(), Some("unused".into())).unwrap();
            assert_eq!(
                serde_json::to_value(auth).unwrap(),
                json!({
                    "op":"auth","rid":"auth","auth":credentials()
                })
            );
            assert!(subscribe(channels, ApiCredentials::default(), None).is_err());
        }
        for channels in [
            Channels::Spot(Provider::Chainlink),
            Channels::Twap60,
            Channels::SpotAndTwap60(Provider::Chainlink),
        ] {
            assert!(subscribe(channels, credentials(), None).is_err());
            assert!(subscribe(channels, credentials(), Some("  ".into())).is_err());
            let auth = Auth::new(channels, credentials(), Some("fixture-key".into())).unwrap();
            assert_eq!(
                serde_json::to_value(auth).unwrap()["chainlink_api_key"],
                "fixture-key"
            );
        }
        assert_eq!(
            Channel::Twap60.subscription(),
            json!({
                "op":"subscribe","rid":"price.crypto.twap","channel":"price.crypto.twap",
                "filter":{"symbol":"btcusd","provider":"chainlink","window_seconds":60}
            })
        );
    }

    fn accept(series: &mut Series, msg: Value) -> Result<Option<Frame>, Error> {
        let text = msg.to_string();
        series.accept(serde_json::from_str(&text).unwrap(), 1)
    }

    fn snapshot() -> Value {
        json!({"v":1,"channel":"price.crypto","seq":1,"ts":200,"snapshot":true,
            "payload":{"source":"pyth","symbol":"btcusd","data":[]}})
    }

    #[test]
    fn rejects_early_data_wrong_rid_and_vendor_changes() {
        let channel = Channel::Spot(Provider::Pyth);
        let mut series = Series {
            channel,
            phase: Phase::AwaitAck,
        };
        assert_eq!(
            accept(&mut series, snapshot()),
            Err(Error::Protocol(Some(channel)))
        );
        let mut ack =
            json!({"op":"subscribed","channel":"price.crypto","rid":"other","provider":"pyth"});
        assert_eq!(
            accept(&mut series, ack.clone()),
            Err(Error::Protocol(Some(channel)))
        );
        ack["rid"] = json!("price.crypto");
        ack["provider"] = json!("chainlink");
        assert_eq!(
            accept(&mut series, ack.clone()),
            Err(Error::ProviderMismatch(channel))
        );
        ack["provider"] = json!("pyth");
        assert_eq!(accept(&mut series, ack), Ok(None));
        let mut wrong = snapshot();
        wrong["payload"]["source"] = json!("binance");
        assert_eq!(
            accept(&mut series, wrong),
            Err(Error::ProviderMismatch(channel))
        );
        let mut dropped = snapshot();
        dropped["dropped"] = json!(1);
        assert!(matches!(
            accept(&mut series, dropped),
            Err(Error::Gap {
                previous: None,
                dropped: 1,
                ..
            })
        ));
        assert_eq!(
            accept(&mut series, snapshot()).unwrap().unwrap().prices,
            Prices::Snapshot(vec![])
        );
    }

    #[test]
    fn independent_sequences_exact_prices_and_source_age() {
        let mut spot = Series {
            channel: Channel::Spot(Provider::Pyth),
            phase: Phase::AwaitSnapshot,
        };
        let mut twap = Series {
            channel: Channel::Twap60,
            phase: Phase::AwaitSnapshot,
        };
        let mut batch = snapshot();
        let exact = "61234.123456789012345678901234567890";
        batch["payload"]["data"] =
            json!([{"timestamp":10,"value":61234.12,"full_accuracy_value":exact}]);
        let Prices::Snapshot(points) = accept(&mut spot, batch).unwrap().unwrap().prices else {
            panic!()
        };
        assert_eq!(points[0].full_accuracy_value, exact);
        assert!(!points[0].is_fresh(200, Duration::from_millis(189)));
        assert!(points[0].is_fresh(200, Duration::from_millis(190)));
        assert!(!points[0].is_fresh(9, Duration::from_secs(10)));
        let mut seed = snapshot();
        seed["channel"] = json!("price.crypto.twap");
        seed["payload"]["source"] = json!("chainlink");
        seed["payload"]["window_seconds"] = json!(60);
        assert_eq!(accept(&mut twap, seed).unwrap().unwrap().seq, 1);
        let mut live = json!({"v":1,"channel":"price.crypto","seq":2,"ts":205,
            "payload":{"symbol":"btcusd","source":"pyth","timestamp":10,"value":61234.12,
                       "full_accuracy_value":exact}});
        for (seq, dropped) in [(1, 0), (0, 0), (3, 0), (2, 1)] {
            live["seq"] = json!(seq);
            live["dropped"] = json!(dropped);
            assert!(matches!(
                accept(&mut spot, live.clone()),
                Err(Error::Gap {
                    previous: Some(1),
                    ..
                })
            ));
        }
        live["dropped"] = json!(0);
        assert_eq!(
            accept(&mut spot, live.clone()).unwrap().unwrap().prices,
            Prices::Update(Point {
                timestamp: 10,
                full_accuracy_value: exact.into()
            })
        );
        live["channel"] = json!("price.crypto.twap");
        assert_eq!(
            accept(&mut twap, live.clone()),
            Err(Error::ProviderMismatch(Channel::Twap60))
        );
        live["payload"]["source"] = json!("chainlink");
        assert_eq!(
            accept(&mut twap, live).unwrap().unwrap().channel,
            Channel::Twap60
        );
    }

    async fn read_request(peer: &mut WebSocketStream<TcpStream>) -> Value {
        let text = peer.next().await.unwrap().unwrap().into_text().unwrap();
        serde_json::from_str(&text).unwrap()
    }

    async fn send(peer: &mut WebSocketStream<TcpStream>, msg: Value) {
        peer.send(WsMessage::Text(msg.to_string())).await.unwrap();
    }

    async fn local(channels: Channels, key: Option<&str>) -> (TcpListener, Feed) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let transport = WsTransport::new(&format!("ws://{}", listener.local_addr().unwrap()));
        let auth = Auth::new(channels, credentials(), key.map(str::to_owned)).unwrap();
        (listener, Feed::new(channels, auth, transport))
    }

    #[tokio::test]
    async fn wire_trace_blocks_auth_without_retrying() {
        for (target, blocked) in [
            ("tungstenite::protocol", true),
            ("tungstenite::protocol::frame", true),
            ("unrelated", false),
        ] {
            let (listener, mut feed) = local(Channels::Twap60, Some("fixture-key")).await;
            let server = async {
                let mut peer = accept_peer(&listener).await;
                if blocked {
                    assert!(!matches!(peer.next().await, Some(Ok(WsMessage::Text(_)))));
                } else {
                    assert_eq!(read_request(&mut peer).await["op"], "auth");
                    send(&mut peer, json!({"op":"authed","rid":"auth"})).await;
                    assert_eq!(
                        read_request(&mut peer).await,
                        Channel::Twap60.subscription()
                    );
                }
            };
            let client = async move {
                let _trace = WireTrace::enable(target);
                let result = feed.open().await;
                if blocked {
                    let error = result.unwrap_err();
                    assert_eq!(error, Error::WireTraceEnabled);
                    assert!(!feed.recover(&error, |_| unreachable!()));
                } else {
                    result.unwrap();
                }
            };
            run(server, client).await;
        }
    }

    #[tokio::test]
    async fn missing_chainlink_key_disables_only_twap_before_connecting() {
        for (provider, key) in [(Provider::Pyth, None), (Provider::Binance, Some("  "))] {
            let channels = Channels::SpotAndTwap60(provider);
            assert!(matches!(
                subscribe(channels, ApiCredentials::default(), None),
                Err(Error::Credentials)
            ));
            let (listener, feed) = local(channels, key).await;
            let frames = feed.stream();
            futures::pin_mut!(frames);
            assert_eq!(
                frames.next().await,
                Some(Err(Error::Rejected(
                    Channel::Twap60,
                    Rejection::ChainlinkKeyRequired
                )))
            );
            let server = async {
                let mut peer = accept_peer(&listener).await;
                assert_eq!(
                    read_request(&mut peer).await,
                    json!({"op":"auth","rid":"auth","auth":credentials()})
                );
                send(&mut peer, json!({"op":"authed","rid":"auth"})).await;
                assert_eq!(
                    read_request(&mut peer).await,
                    Channel::Spot(provider).subscription()
                );
                // A second subscription would arrive before this pong.
                peer.send(WsMessage::Ping(vec![42])).await.unwrap();
                assert_eq!(
                    peer.next().await.unwrap().unwrap(),
                    WsMessage::Pong(vec![42])
                );
                send(
                    &mut peer,
                    json!({"op":"subscribed","rid":"price.crypto",
                    "channel":"price.crypto","provider":provider}),
                )
                .await;
                let mut seed = snapshot();
                seed["payload"]["source"] = json!(provider);
                send(&mut peer, seed).await;
            };
            let client = async {
                let frame = frames.next().await.unwrap().unwrap();
                assert_eq!(frame.channel, Channel::Spot(provider));
            };
            run(server, client).await;
        }
    }

    #[tokio::test]
    async fn denied_upgrades_end_the_feed_without_replaying_credentials() {
        for status in [401, 403] {
            let (listener, feed) = local(Channels::Spot(Provider::Pyth), None).await;
            let client = async {
                let frames = feed.stream();
                futures::pin_mut!(frames);
                assert_eq!(
                    frames.next().await,
                    Some(Err(Error::Authentication(Rejection::AuthInvalid)))
                );
                assert!(frames.next().await.is_none());
            };
            run(reject_upgrade(&listener, status, 60), client).await;
        }
    }

    async fn live_spot() -> (Feed, WebSocketStream<TcpStream>) {
        let (listener, mut feed) = local(Channels::Spot(Provider::Pyth), None).await;
        let (connected, peer) = tokio::join!(feed.socket.connect(), accept_peer(&listener));
        connected.unwrap();
        feed.series[0].phase = Phase::Live(1);
        (feed, peer)
    }

    #[tokio::test]
    async fn escaped_protocol_strings_preserve_channel_isolation() {
        let (mut feed, mut peer) = live_spot().await;
        feed.series[0].phase = Phase::AwaitAck;
        feed.series.push(Series {
            channel: Channel::Twap60,
            phase: Phase::Live(1),
        });
        for text in [
            r#"{"channel":"price\u002ecrypto.twap","seq":"invalid"}"#,
            r#"{"op":"subscr\u0069bed","rid":"price\u002ecrypto",
                "channel":"price\u002ecrypto","provider":"py\u0074h"}"#,
            r#"{"v":1,"channel":"price\u002ecrypto","seq":1,"ts":201,"snapshot":true,
                "payload":{"symbol":"btc\u0075sd","source":"py\u0074h","data":[]}}"#,
        ] {
            peer.send(WsMessage::Text(text.into())).await.unwrap();
        }

        let frames = feed.stream();
        futures::pin_mut!(frames);
        assert_eq!(
            frames.next().await,
            Some(Err(Error::Protocol(Some(Channel::Twap60))))
        );
        let frame = frames.next().await.unwrap().unwrap();
        assert_eq!(frame.channel, Channel::Spot(Provider::Pyth));
        assert_eq!(frame.prices, Prices::Snapshot(vec![]));
    }

    #[tokio::test]
    async fn malformed_live_twap_does_not_interrupt_spot_updates() {
        let (mut feed, mut peer) = live_spot().await;
        feed.series.push(Series {
            channel: Channel::Twap60,
            phase: Phase::Live(1),
        });
        send(
            &mut peer,
            json!({"v":1,"channel":"price.crypto.twap","seq":2,"ts":201,
                "payload":{"symbol":"btcusd","source":"chainlink","timestamp":201,
                           "window_seconds":60,"full_accuracy_value":61234}}),
        )
        .await;
        send(
            &mut peer,
            json!({"v":1,"channel":"price.crypto","seq":2,"ts":201,
                "payload":{"symbol":"btcusd","source":"pyth","timestamp":201,
                           "full_accuracy_value":"61234.00"}}),
        )
        .await;

        let frames = feed.stream();
        futures::pin_mut!(frames);
        assert_eq!(
            frames.next().await,
            Some(Err(Error::Protocol(Some(Channel::Twap60))))
        );
        let frame = frames.next().await.unwrap().unwrap();
        assert_eq!(
            (frame.channel, frame.seq),
            (Channel::Spot(Provider::Pyth), 2)
        );
    }

    #[tokio::test]
    async fn resumed_receive_expires_before_reading_a_buffered_ping_or_update() {
        struct Readable(tokio::sync::Notify);

        impl Wake for Readable {
            fn wake(self: Arc<Self>) {
                self.0.notify_one();
            }
        }

        let update = json!({"v":1,"channel":"price.crypto","seq":2,"ts":201,
            "payload":{"symbol":"btcusd","source":"pyth","timestamp":201,
                       "full_accuracy_value":"61234.00"}});
        for message in [
            WsMessage::Ping(vec![42]),
            WsMessage::Text(update.to_string()),
        ] {
            let (mut feed, mut peer) = live_spot().await;
            let mut next = pin!(feed.next_frame());
            // Wait for socket readiness without polling the pending receive again.
            let readable = Arc::new(Readable(tokio::sync::Notify::new()));
            let waker = Waker::from(Arc::clone(&readable));
            let mut cx = Context::from_waker(&waker);
            assert!(next.as_mut().poll(&mut cx).is_pending());
            peer.send(message).await.unwrap();
            timeout(Duration::from_secs(3), readable.0.notified())
                .await
                .unwrap();

            tokio::time::pause();
            tokio::time::advance(IDLE_TIMEOUT + Duration::from_secs(1)).await;
            assert_eq!(
                futures::poll!(&mut next),
                Poll::Ready(Err(Error::Disconnected(None)))
            );
            tokio::time::resume();
        }
    }

    #[tokio::test]
    async fn control_ping_moves_the_silence_deadline_only_to_the_last_activity_plus_timeout() {
        let (mut feed, mut peer) = live_spot().await;
        let mut next = pin!(feed.next_frame());
        assert!(futures::poll!(&mut next).is_pending());

        // Advance the clock between the original wait and the ping. Keep real
        // socket I/O outside paused time so automatic timer jumps cannot race it.
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(5)).await;
        tokio::time::resume();
        peer.send(WsMessage::Ping(vec![42])).await.unwrap();
        tokio::select! {
            reply = peer.next() => assert_eq!(reply.unwrap().unwrap(), WsMessage::Pong(vec![42])),
            result = &mut next => panic!("unexpected feed result: {result:?}"),
        }
        tokio::time::pause();
        tokio::time::advance(IDLE_TIMEOUT - Duration::from_secs(2)).await;
        assert!(futures::poll!(&mut next).is_pending());
        assert_eq!(
            timeout(Duration::from_secs(3), next).await.unwrap(),
            Err(Error::Disconnected(None))
        );
    }

    #[tokio::test]
    async fn handshake_retry_minimum_is_added_to_backoff_without_echoing_response() {
        let (listener, mut feed) = local(Channels::Spot(Provider::Pyth), None).await;
        let server = reject_upgrade(&listener, 429, 60);
        let client = async {
            let error = feed.next_frame().await.unwrap_err();
            assert_eq!(error, Error::Disconnected(None));
            assert!(!error.to_string().contains("untrusted body"));
            assert!(feed.recover(&error, |cap| cap));
            assert_eq!(feed.retry, Duration::from_secs(61));
        };
        run(server, client).await;
    }

    #[tokio::test]
    async fn refused_connections_log_their_status_and_wait() {
        for (status, wait) in [
            (429, Some(60)),
            (503, Some(60)),
            (404, None),
            (401, None),
            (403, None),
        ] {
            let (listener, mut feed) = local(Channels::Spot(Provider::Pyth), None).await;
            let client = async {
                let logs = Logs::capture();
                let expected = match status {
                    401 | 403 => Error::Authentication(Rejection::AuthInvalid),
                    _ => Error::Disconnected(None),
                };
                assert_eq!(feed.open().await, Err(expected));
                let wait = wait.map(Duration::from_secs);
                assert_eq!(feed.retry, wait.unwrap_or_default());
                let text = logs.text();
                assert!(text.contains(&format!("({status})")), "{text}");
                assert!(text.contains(&format!("retry_after={wait:?}")), "{text}");
                assert!(!text.contains("untrusted"), "{text}");
            };
            run(reject_upgrade(&listener, status, 60), client).await;
        }
    }

    #[tokio::test]
    async fn timeouts_are_logged() {
        let logs = Logs::capture();
        // The listener never answers the upgrade, so the paused clock jumps to the timeout.
        let (_listener, mut feed) = local(Channels::Spot(Provider::Pyth), None).await;
        tokio::time::pause();
        assert_eq!(feed.next_frame().await, Err(Error::Disconnected(None)));
        assert!(logs.text().contains("not set up within 10s"));
        tokio::time::resume();

        for (phase, cause) in [
            (Phase::AwaitSnapshot, "no snapshot within 10s"),
            (Phase::Live(1), "sent nothing for 60s"),
        ] {
            let (mut feed, _peer) = live_spot().await;
            feed.series[0].phase = phase;
            tokio::time::pause();
            assert_eq!(feed.next_frame().await, Err(Error::Disconnected(None)));
            assert!(logs.text().contains(cause));
            tokio::time::resume();
        }
    }

    #[tokio::test]
    async fn dropped_connections_log_their_cause() {
        let logs = Logs::capture();
        let (mut feed, peer) = live_spot().await;
        drop(peer);
        assert_eq!(feed.next_frame().await, Err(Error::Disconnected(None)));
        let text = logs.text();
        assert!(text.contains("PolyBolt connection lost: "), "{text}");
        assert!(text.contains("without closing handshake"), "{text}");
    }

    #[tokio::test]
    async fn unrepresentable_retry_deadline_ends_the_stream_after_disconnect() {
        let (listener, feed) = local(Channels::Spot(Provider::Pyth), None).await;
        let client = async {
            let frames = feed.stream();
            futures::pin_mut!(frames);
            assert_eq!(frames.next().await, Some(Err(Error::Disconnected(None))));
            assert_eq!(frames.next().await, None);
        };
        run(reject_upgrade(&listener, 503, u64::MAX), client).await;
    }

    #[tokio::test]
    async fn wrong_auth_rid_stops_before_subscribing_without_echoing_secrets() {
        let (listener, feed) = local(Channels::Spot(Provider::Binance), Some("fixture-key")).await;
        let server = async {
            let mut peer = accept_peer(&listener).await;
            assert_eq!(
                read_request(&mut peer).await,
                json!({"op":"auth","rid":"auth","auth":credentials()})
            );
            send(&mut peer, json!({"op":"authed","rid":"fixture-secret"})).await;
            assert!(!matches!(peer.next().await, Some(Ok(WsMessage::Text(_)))));
        };
        let client = async {
            let frames = feed.stream();
            futures::pin_mut!(frames);
            assert_eq!(frames.next().await, Some(Err(Error::Protocol(None))));
            assert!(frames.next().await.is_none());
        };
        run(server, client).await;
    }

    #[tokio::test]
    async fn disconnect_and_gap_resubscribe_only_the_surviving_series() {
        let (listener, mut feed) =
            local(Channels::SpotAndTwap60(Provider::Pyth), Some("fixture-key")).await;
        let server = async {
            for connection in 1..=3 {
                let mut peer = accept_peer(&listener).await;
                let mut auth = json!({"op":"auth","rid":"auth","auth":credentials()});
                if connection == 1 {
                    auth["chainlink_api_key"] = json!("fixture-key");
                }
                assert_eq!(read_request(&mut peer).await, auth);
                peer.send(WsMessage::Ping(vec![42])).await.unwrap();
                assert_eq!(
                    peer.next().await.unwrap().unwrap(),
                    WsMessage::Pong(vec![42])
                );
                send(&mut peer, json!({"op":"authed","rid":"auth"})).await;
                assert_eq!(
                    read_request(&mut peer).await,
                    json!({
                        "op":"subscribe","rid":"price.crypto","channel":"price.crypto",
                        "filter":{"symbol":"btcusd","provider":"pyth"}
                    })
                );
                if connection == 1 {
                    assert_eq!(
                        read_request(&mut peer).await,
                        Channel::Twap60.subscription()
                    );
                    send(
                        &mut peer,
                        json!({"op":"error","rid":"price.crypto.twap",
                        "channel":"price.crypto.twap","code":"chainlink_key_required","status":4010}),
                    )
                    .await;
                    send(
                        &mut peer,
                        json!({"channel":"price.crypto.twap","payload":{
                            "symbol":"btcusd","source":"chainlink","timestamp":201,
                            "full_accuracy_value":61234
                        }}),
                    )
                    .await;
                } else {
                    // A replayed TWAP subscription would precede the pong.
                    peer.send(WsMessage::Ping(vec![43])).await.unwrap();
                    assert_eq!(
                        peer.next().await.unwrap().unwrap(),
                        WsMessage::Pong(vec![43])
                    );
                }
                send(
                    &mut peer,
                    json!({"op":"subscribed","rid":"price.crypto","channel":"price.crypto",
                    "provider":"pyth"}),
                )
                .await;
                send(&mut peer, snapshot()).await;
                if connection == 2 {
                    send(&mut peer, json!({"channel":"price.crypto","seq":3})).await;
                    continue;
                }
                if connection == 3 {
                    send(
                        &mut peer,
                        json!({"v":1,"channel":"price.crypto","seq":2,"ts":201,
                        "payload":{"symbol":"btcusd","source":"pyth","timestamp":201,
                        "full_accuracy_value":"61234.00"}}),
                    )
                    .await;
                }
                peer.close(None).await.unwrap();
            }
        };
        let client = async {
            for connection in 1..=3 {
                if connection == 1 {
                    let error = feed.next_frame().await.unwrap_err();
                    assert_eq!(
                        error,
                        Error::Rejected(Channel::Twap60, Rejection::ChainlinkKeyRequired)
                    );
                    assert!(feed.recover(&error, |_| unreachable!()));
                }
                let frame = feed.next_frame().await.unwrap();
                assert_eq!((frame.connection, frame.seq), (connection, 1));
                if connection == 3 {
                    feed.subscribed_at -= HEALTHY;
                    assert_eq!(feed.next_frame().await.unwrap().seq, 2);
                }
                let error = feed.next_frame().await.unwrap_err();
                if connection == 2 {
                    assert!(matches!(error, Error::Gap { seq: 3, .. }));
                } else {
                    assert_eq!(error, Error::Disconnected(None));
                }
                assert!(feed.recover(&error, |cap| cap));
                let seconds = if connection == 2 { 2 } else { 1 };
                assert_eq!(feed.retry, Duration::from_secs(seconds));
                feed.retry = Duration::ZERO;
            }
        };
        run(server, client).await;
    }
}
