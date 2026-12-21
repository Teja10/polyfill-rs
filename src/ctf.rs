//! CTF (Conditional Token Framework) operations: split, merge, redeem.

use std::borrow::Cow;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::{LazyLock, Mutex, MutexGuard};

use alloy_primitives::{hex, keccak256, Address, FixedBytes, U256};
use alloy_signer::Signer;
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::{sol, SolCall};
use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::client::Object;
use crate::errors::{AuthErrorKind, PolyfillError, Result};
use crate::http_config::signed_client_builder;
use crate::orders::{COLLATERAL_PUSD, CONDITIONAL_TOKENS};

sol! {
    function splitPosition(
        address collateralToken,
        bytes32 parentCollectionId,
        bytes32 conditionId,
        uint256[] partition,
        uint256 amount
    );

    function mergePositions(
        address collateralToken,
        bytes32 parentCollectionId,
        bytes32 conditionId,
        uint256[] partition,
        uint256 amount
    );

    function approve(address spender, uint256 amount);
}

const RELAYER_SUBMIT: &str = "https://relayer-v2.polymarket.com/submit";
const POLYGON_RPC: &str = "https://polygon-bor-rpc.publicnode.com";
const CTF_COLLATERAL_ADAPTER: &str = "0xAdA100Db00Ca00073811820692005400218FcE1f";
const NEG_RISK_CTF_COLLATERAL_ADAPTER: &str = "0xadA2005600Dec949baf300f4C6120000bDB6eAab";
const PARENT_COLLECTION_ID: FixedBytes<32> = FixedBytes::ZERO;
const BINARY_PARTITION: [u64; 2] = [1, 2];

// Observations must survive both outstanding submissions and the last client being dropped.
#[derive(Default)]
struct SafeNonce {
    highest: U256,
    pending: Option<Submission>,
    // A rejected or failed submission can be replaced at the same nonce.
    attempt: u64,
}

#[derive(PartialEq, Eq)]
enum Submission {
    // Set *before* dispatch. Cancellation or any uncertain outcome leaves it in place.
    Unconfirmed(U256),
    Accepted(U256, String),
}

impl SafeNonce {
    fn check_pending(&self, requested: Option<U256>) -> Result<()> {
        match self.pending {
            Some(Submission::Unconfirmed(nonce)) => return Err(indeterminate(nonce)),
            Some(Submission::Accepted(nonce, _)) if requested.is_some_and(|n| n <= nonce) => {
                return Err(PolyfillError::validation("Safe submission still pending"));
            },
            Some(Submission::Accepted(..)) | None => {},
        }
        if requested.is_some_and(|nonce| nonce < self.highest) {
            return Err(PolyfillError::validation("stale Safe nonce"));
        }
        Ok(())
    }

    fn observe(&mut self, current: U256) {
        self.highest = self.highest.max(current);
        if matches!(self.pending, Some(Submission::Accepted(n, _)) if current > n) {
            self.pending = None;
        }
    }
}

fn safe_nonces() -> MutexGuard<'static, HashMap<Address, SafeNonce>> {
    static NONCES: LazyLock<Mutex<HashMap<Address, SafeNonce>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    NONCES.lock().expect("Safe nonce registry poisoned")
}

fn parse_nonce(nonce: &str) -> Result<U256> {
    if nonce.is_empty() || !nonce.bytes().all(|b| b.is_ascii_digit()) {
        return Err(PolyfillError::validation("expected a decimal Safe nonce"));
    }
    U256::from_str_radix(nonce, 10)
        .map_err(|_| PolyfillError::validation("Safe nonce exceeds uint256"))
}

fn validate_safe_call(to: &str, data: &str, signature: &str) -> Result<()> {
    if !to.starts_with("0x") || Address::from_str(to).is_err() {
        return Err(PolyfillError::validation("invalid Safe destination"));
    }
    if !data
        .strip_prefix("0x")
        .is_some_and(|hex| hex.len() % 2 == 0 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return Err(PolyfillError::validation("invalid Safe calldata"));
    }

    // A single owner's packed r || s || v, with either EIP-712 or eth_sign recovery ID.
    let mut bytes = [0u8; 65];
    if !signature
        .strip_prefix("0x")
        .is_some_and(|hex| hex.len() == 130 && hex::decode_to_slice(hex, &mut bytes).is_ok())
        || !matches!(bytes[64], 27 | 28 | 31 | 32)
        || alloy_signer::k256::ecdsa::Signature::from_slice(&bytes[..64]).is_err()
    {
        return Err(PolyfillError::validation("invalid Safe signature"));
    }
    Ok(())
}

fn indeterminate(nonce: U256) -> PolyfillError {
    PolyfillError::IndeterminateSubmission {
        nonce: nonce.to_string(),
    }
}

#[derive(Deserialize)]
struct NonceResponse {
    jsonrpc: String,
    id: u64,
    result: String,
    #[serde(default, deserialize_with = "rpc_error_present")]
    error: bool,
}

// Even an explicit `error: null` invalidates a successful result.
fn rpc_error_present<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<bool, D::Error> {
    serde::de::IgnoredAny::deserialize(deserializer)?;
    Ok(true)
}

/// Relayer transaction request body.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RelayerSubmitRequest<'a> {
    from: &'a str,
    to: &'a str,
    proxy_wallet: String,
    data: &'a str,
    nonce: String,
    signature: &'a str,
    #[serde(rename = "type")]
    wallet_type: &'static str,
    signature_params: SignatureParams,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SignatureParams {
    gas_price: &'static str,
    operation: &'static str,
    safe_txn_gas: &'static str,
    base_gas: &'static str,
    gas_token: &'static str,
    refund_receiver: &'static str,
}

/// Relayer transaction response.
#[derive(Debug, Deserialize)]
pub struct RelayerSubmitResponse {
    #[serde(rename = "transactionID")]
    pub transaction_id: String,
    #[serde(rename = "transactionHash")]
    pub transaction_hash: Option<String>,
    pub state: String,
}

/// Client for CTF contract operations via the Polymarket relayer.
///
/// Nonce reservations are shared by all clients for a Safe in this process only.
/// Coordinate other processes separately and reconcile outstanding writes after a restart.
/// A `STATE_FAILED` receipt returns [`PolyfillError::Api`] with the Safe nonce only.
/// Obtain the transaction ID independently from the relayer for reconciliation.
/// For this or a later failure, see [`Self::reconcile_failed_submission`] before resubmitting.
pub struct CtfClient {
    http: Client,
    submit_url: Cow<'static, str>,
    rpc_url: Cow<'static, str>,
    signer: PrivateKeySigner,
    relayer_api_key: String,
    relayer_api_key_address: String,
    signer_address: String,
    proxy_wallet: Address,
}

impl CtfClient {
    /// Create a client for `proxy_wallet` using the owner's `private_key` and the
    /// `relayer_api_key` issued for `relayer_api_key_address`.
    ///
    /// Returns a configuration error for an invalid key, Safe address or HTTP setup.
    pub fn new(
        private_key: &str,
        relayer_api_key: String,
        relayer_api_key_address: String,
        proxy_wallet: String,
    ) -> Result<Self> {
        let key = private_key.strip_prefix("0x").unwrap_or(private_key);
        let signer = PrivateKeySigner::from_str(key)
            .map_err(|_| PolyfillError::config("invalid private key"))?;
        let signer_address = signer.address().to_checksum(None);
        let proxy_wallet = Address::from_str(&proxy_wallet)
            .map_err(|_| PolyfillError::config("invalid Safe address"))?;
        let http = signed_client_builder()
            .build()
            .map_err(|_| PolyfillError::config("could not initialize CTF HTTP client"))?;
        Ok(Self {
            http,
            submit_url: RELAYER_SUBMIT.into(),
            rpc_url: POLYGON_RPC.into(),
            signer,
            relayer_api_key,
            relayer_api_key_address,
            signer_address,
            proxy_wallet,
        })
    }

    /// Encode a splitPosition calldata for the CTF contract.
    pub fn encode_split(
        condition_id: &str,
        amount: u64,
        neg_risk: bool,
    ) -> Result<(String, String)> {
        let collateral = Address::from_str(COLLATERAL_PUSD)
            .map_err(|e| PolyfillError::config(format!("invalid collateral address: {e}")))?;
        let cond_id = FixedBytes::<32>::from_str(condition_id)
            .map_err(|e| PolyfillError::config(format!("invalid condition_id: {e}")))?;
        let partition: Vec<U256> = BINARY_PARTITION.iter().map(|&v| U256::from(v)).collect();
        let amt = U256::from(amount) * U256::from(1_000_000); // pUSD has 6 decimals

        let call = splitPositionCall {
            collateralToken: collateral,
            parentCollectionId: PARENT_COLLECTION_ID,
            conditionId: cond_id,
            partition,
            amount: amt,
        };
        let calldata = format!("0x{}", hex::encode(call.abi_encode()));

        let target = if neg_risk {
            NEG_RISK_CTF_COLLATERAL_ADAPTER
        } else {
            CTF_COLLATERAL_ADAPTER
        };

        Ok((target.to_string(), calldata))
    }

    /// Encode an ERC20 approve calldata for pUSD.
    pub fn encode_approve(spender: &str, amount: u64) -> Result<String> {
        let spender_addr = Address::from_str(spender)
            .map_err(|e| PolyfillError::config(format!("invalid spender address: {e}")))?;
        let amt = U256::from(amount) * U256::from(1_000_000);

        let call = approveCall {
            spender: spender_addr,
            amount: amt,
        };
        Ok(format!("0x{}", hex::encode(call.abi_encode())))
    }

    /// Submit `data` to `to` using a Safe `signature` over the decimal `nonce`.
    ///
    /// Use a `0x`-prefixed address, hex calldata and 65-byte owner signature.
    /// Returns the relayer acknowledgement, not a guarantee of execution. Invalid
    /// encodings, RPC errors and nonces other than the current available on-chain
    /// nonce fail before dispatch. A connection failure before dispatch can be retried.
    /// HTTP 401/403 returns [`PolyfillError::Auth`] and releases this attempt's nonce.
    ///
    /// On [`PolyfillError::IndeterminateSubmission`] or cancellation during dispatch,
    /// do not replay the operation. See [`Self::reconcile_submission`].
    pub async fn submit_to_relayer(
        &self,
        to: &str,
        data: &str,
        nonce: &str,
        signature: &str,
    ) -> Result<RelayerSubmitResponse> {
        let nonce = parse_nonce(nonce)?;
        validate_safe_call(to, data, signature)?;
        self.submission_nonce(Some(nonce)).await?;
        self.submit_signed(to, data, nonce, signature).await
    }

    async fn submission_nonce(&self, requested: Option<U256>) -> Result<U256> {
        if let Some(state) = safe_nonces().get(&self.proxy_wallet) {
            state.check_pending(requested)?;
        }
        let current = self.observe_nonce().await?;
        if requested.is_some_and(|nonce| nonce != current) {
            return Err(PolyfillError::validation("Safe nonce does not match chain"));
        }
        Ok(current)
    }

    fn reserve_nonce(&self, nonce: U256) -> Result<u64> {
        let mut nonces = safe_nonces();
        let state = nonces
            .get_mut(&self.proxy_wallet)
            .expect("submission requires an observed Safe nonce");
        // Another client may have observed a newer block or reserved while we signed.
        state.check_pending(Some(nonce))?;
        if nonce != state.highest {
            return Err(PolyfillError::validation("Safe nonce does not match chain"));
        }
        state.attempt += 1;
        state.pending = Some(Submission::Unconfirmed(nonce));
        Ok(state.attempt)
    }

    fn finish_submission(&self, attempt: u64, outcome: Option<Submission>) -> bool {
        // Explicit reconciliation may already have advanced past this request.
        let mut nonces = safe_nonces();
        let Some(state) = nonces.get_mut(&self.proxy_wallet) else {
            return false;
        };
        if state.attempt != attempt || !matches!(state.pending, Some(Submission::Unconfirmed(_))) {
            return false;
        }
        state.pending = outcome;
        true
    }

    async fn submit_signed(
        &self,
        to: &str,
        data: &str,
        nonce: U256,
        signature: &str,
    ) -> Result<RelayerSubmitResponse> {
        let request = self
            .http
            .post(self.submit_url.as_ref())
            .header("RELAYER_API_KEY", &self.relayer_api_key)
            .header("RELAYER_API_KEY_ADDRESS", &self.relayer_api_key_address)
            .json(&RelayerSubmitRequest {
                from: &self.signer_address,
                to,
                proxy_wallet: self.proxy_wallet.to_checksum(None),
                data,
                nonce: nonce.to_string(),
                signature,
                wallet_type: "SAFE",
                signature_params: SignatureParams {
                    gas_price: "0",
                    operation: "0",
                    safe_txn_gas: "0",
                    base_gas: "0",
                    gas_token: "0x0000000000000000000000000000000000000000",
                    refund_receiver: "0x0000000000000000000000000000000000000000",
                },
            })
            .build()
            .map_err(|_| PolyfillError::config("invalid relayer request"))?;

        let attempt = self.reserve_nonce(nonce)?;
        let response = self.http.execute(request).await.map_err(|error| {
            // A connect timeout precedes dispatch; other timeouts may follow a write.
            if error.is_connect() {
                self.finish_submission(attempt, None);
                PolyfillError::network("relayer connection failed", error)
            } else {
                indeterminate(nonce)
            }
        })?;
        let status = response.status();
        if !status.is_success() {
            let kind = match status {
                reqwest::StatusCode::UNAUTHORIZED => AuthErrorKind::InvalidCredentials,
                reqwest::StatusCode::FORBIDDEN => AuthErrorKind::InsufficientPermissions,
                _ => return Err(indeterminate(nonce)),
            };
            self.finish_submission(attempt, None);
            return Err(PolyfillError::Auth {
                message: format!("relayer authorization rejected (HTTP {})", status.as_u16()),
                kind,
            });
        }
        let Object(receipt) = response
            .json::<Object<RelayerSubmitResponse>>()
            .await
            .map_err(|_| indeterminate(nonce))?;
        if receipt.transaction_id.trim().is_empty() {
            return Err(indeterminate(nonce));
        }

        match receipt.state.as_str() {
            "STATE_NEW" | "STATE_EXECUTED" | "STATE_MINED" | "STATE_CONFIRMED" => {
                let accepted = Submission::Accepted(nonce, receipt.transaction_id.clone());
                self.finish_submission(attempt, Some(accepted));
                Ok(receipt)
            },
            "STATE_FAILED" => {
                // A named failure acknowledges the attempt but does not prove nonexecution.
                // The relayer could echo credentials in the ID. Keep it out of diagnostics.
                let accepted = Submission::Accepted(nonce, receipt.transaction_id);
                self.finish_submission(attempt, Some(accepted));
                Err(PolyfillError::api(
                    status.as_u16(),
                    format!("STATE_FAILED at Safe nonce {nonce}; reconcile before retrying"),
                ))
            },
            _ => Err(indeterminate(nonce)),
        }
    }

    /// Get the CTF contract address.
    pub fn ctf_address() -> &'static str {
        CONDITIONAL_TOKENS
    }

    /// Get the pUSD collateral address.
    pub fn collateral_address() -> &'static str {
        COLLATERAL_PUSD
    }

    /// Get the appropriate adapter address for a market.
    pub fn adapter_address(neg_risk: bool) -> &'static str {
        if neg_risk {
            NEG_RISK_CTF_COLLATERAL_ADAPTER
        } else {
            CTF_COLLATERAL_ADAPTER
        }
    }

    /// Return the Safe's on-chain decimal nonce, or an RPC or decoding error.
    ///
    /// Advancement reconciles acknowledged submissions, never ambiguous ones.
    pub async fn get_nonce(&self) -> Result<String> {
        Ok(self.observe_nonce().await?.to_string())
    }

    async fn observe_nonce(&self) -> Result<U256> {
        let current = self.read_nonce().await?;
        safe_nonces()
            .entry(self.proxy_wallet)
            .or_default()
            .observe(current);
        Ok(current)
    }

    /// Reconcile an ambiguous submission at the exact decimal `nonce` after independently
    /// checking its outcome with the relayer and on-chain. A nonce advance alone does
    /// not prove that the intended operation succeeded. Never replay it blindly.
    ///
    /// Returns `Ok(())` only if this Safe still has that uncertain reservation and the
    /// chain has consumed its nonce. A mismatch, RPC error or unchanged nonce leaves
    /// the reservation intact. This method never submits a transaction.
    pub async fn reconcile_submission(&self, nonce: &str) -> Result<()> {
        let nonce = parse_nonce(nonce)?;
        let expected = Some(Submission::Unconfirmed(nonce));
        let attempt = safe_nonces()
            .get(&self.proxy_wallet)
            .filter(|state| state.pending == expected)
            .map(|state| state.attempt)
            .ok_or_else(|| PolyfillError::validation("no matching uncertain submission"))?;
        if self.observe_nonce().await? <= nonce {
            return Err(indeterminate(nonce));
        }
        if !self.finish_submission(attempt, None) {
            return Err(PolyfillError::validation("Safe reservation changed"));
        }
        Ok(())
    }

    /// Release an acknowledged submission after independently verifying terminal failure.
    ///
    /// Only call this after confirming with the relayer that `transaction_id` cannot
    /// execute and verifying nonexecution on-chain. An unchanged decimal Safe `nonce`
    /// alone is not evidence of failure. This method never retries the operation.
    ///
    /// Returns `Ok(())` only when the exact accepted attempt was released. An invalid
    /// nonce, mismatched ID, changed reservation, RPC error or changed nonce fails
    /// without releasing it. For an uncertain write use [`Self::reconcile_submission`].
    pub async fn reconcile_failed_submission(
        &self,
        nonce: &str,
        transaction_id: &str,
    ) -> Result<()> {
        let nonce = parse_nonce(nonce)?;
        let attempt = safe_nonces()
            .get(&self.proxy_wallet)
            .and_then(|state| match &state.pending {
                Some(Submission::Accepted(n, id)) if *n == nonce && id == transaction_id => {
                    Some(state.attempt)
                },
                _ => None,
            })
            .ok_or_else(|| PolyfillError::validation("no matching accepted submission"))?;

        // Do not let a late RPC result reconcile a replacement, even if its ID is reused.
        let current = self.read_nonce().await?;
        let mut nonces = safe_nonces();
        let state = nonces
            .get_mut(&self.proxy_wallet)
            .ok_or_else(|| PolyfillError::validation("Safe reservation changed"))?;
        state.highest = state.highest.max(current);
        if state.attempt != attempt || state.pending.is_none() {
            return Err(PolyfillError::validation("Safe reservation changed"));
        }
        if current != nonce || state.highest != nonce {
            return Err(PolyfillError::validation("Safe nonce changed"));
        }
        state.pending = None;
        Ok(())
    }

    async fn read_nonce(&self) -> Result<U256> {
        // Call nonce() on the Safe contract directly (selector: 0xaffed0e0)
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "eth_call",
            "params": [{
                "to": self.proxy_wallet.to_checksum(None),
                "data": "0xaffed0e0"
            }, "latest"],
            "id": 1
        });

        let response = self
            .http
            .post(self.rpc_url.as_ref())
            .json(&body)
            .send()
            .await
            .map_err(|e| PolyfillError::network("nonce RPC failed", e))?;
        if !response.status().is_success() {
            return Err(PolyfillError::api(
                response.status().as_u16(),
                "nonce RPC failed",
            ));
        }

        let bytes = response
            .bytes()
            .await
            .map_err(|_| PolyfillError::parse("invalid nonce RPC response", None))?;
        let invalid_result = || PolyfillError::parse("invalid Safe nonce result", None);
        let Object(rpc) = serde_json::from_slice::<Object<NonceResponse>>(&bytes).map_err(|e| {
            if e.is_data() {
                invalid_result()
            } else {
                PolyfillError::parse("invalid nonce RPC response", None)
            }
        })?;
        if rpc.error || rpc.id != 1 || rpc.jsonrpc != "2.0" || !rpc.result.starts_with("0x") {
            return Err(invalid_result());
        }
        let nonce = FixedBytes::<32>::from_str(&rpc.result).map_err(|_| invalid_result())?;
        Ok(U256::from_be_bytes(nonce.0))
    }

    /// Sign a Gnosis Safe transaction hash for relayer submission.
    /// Uses the pre-image: keccak256(0x19 || 0x01 || domainSeparator || safeTxHash)
    async fn sign_safe_tx(&self, to: &str, data: &str, nonce: U256) -> Result<String> {
        let to_addr = Address::from_str(to)
            .map_err(|e| PolyfillError::config(format!("invalid to address: {e}")))?;
        let data_bytes = hex::decode(data.strip_prefix("0x").unwrap_or(data))
            .map_err(|e| PolyfillError::config(format!("invalid data hex: {e}")))?;

        // Gnosis Safe domain separator
        let domain_separator = self.compute_domain_separator(self.proxy_wallet);

        // Safe transaction type hash
        let safe_tx_hash = self.compute_safe_tx_hash(to_addr, &data_bytes, nonce);

        // EIP-712 encoding: keccak256(0x19 || 0x01 || domainSeparator || safeTxHash)
        let mut encoded = Vec::with_capacity(66);
        encoded.push(0x19);
        encoded.push(0x01);
        encoded.extend_from_slice(domain_separator.as_slice());
        encoded.extend_from_slice(safe_tx_hash.as_slice());
        let struct_hash = keccak256(&encoded);

        // Polymarket signs the struct hash with signMessage (eth_sign / personal_sign)
        // which prefixes: keccak256("\x19Ethereum Signed Message:\n32" || hash)
        let mut prefixed = Vec::with_capacity(60);
        prefixed.extend_from_slice(b"\x19Ethereum Signed Message:\n32");
        prefixed.extend_from_slice(struct_hash.as_slice());
        let msg_hash = keccak256(&prefixed);

        let signature = self
            .signer
            .sign_hash(&msg_hash)
            .await
            .map_err(|e| PolyfillError::config(format!("signing failed: {e}")))?;

        // Adjust v for Gnosis Safe format
        let mut sig_bytes = signature.as_bytes().to_vec();
        let v = sig_bytes[64];
        sig_bytes[64] = if v < 2 { v + 31 } else { v + 4 };

        Ok(format!("0x{}", hex::encode(&sig_bytes)))
    }

    fn compute_domain_separator(&self, safe_address: Address) -> FixedBytes<32> {
        let domain_type_hash =
            keccak256(b"EIP712Domain(uint256 chainId,address verifyingContract)");
        let chain_id = U256::from(137u64);
        let mut padded_addr = [0u8; 32];
        padded_addr[12..].copy_from_slice(safe_address.as_slice());

        let mut encoded = Vec::with_capacity(96);
        encoded.extend_from_slice(domain_type_hash.as_slice());
        encoded.extend_from_slice(&chain_id.to_be_bytes::<32>());
        encoded.extend_from_slice(&padded_addr);
        keccak256(&encoded)
    }

    fn compute_safe_tx_hash(&self, to: Address, data: &[u8], nonce: U256) -> FixedBytes<32> {
        // SAFE_TX_TYPEHASH = keccak256("SafeTx(address to,uint256 value,bytes data,uint8 operation,uint256 safeTxGas,uint256 baseGas,uint256 gasPrice,address gasToken,address refundReceiver,uint256 nonce)")
        let type_hash = keccak256(b"SafeTx(address to,uint256 value,bytes data,uint8 operation,uint256 safeTxGas,uint256 baseGas,uint256 gasPrice,address gasToken,address refundReceiver,uint256 nonce)");
        let data_hash = keccak256(data);
        let zero = U256::ZERO;
        let zero_addr = Address::ZERO;

        let mut padded_to = [0u8; 32];
        padded_to[12..].copy_from_slice(to.as_slice());
        let mut padded_gas_token = [0u8; 32];
        padded_gas_token[12..].copy_from_slice(zero_addr.as_slice());
        let mut padded_refund = [0u8; 32];
        padded_refund[12..].copy_from_slice(zero_addr.as_slice());

        let mut encoded = Vec::with_capacity(352);
        encoded.extend_from_slice(type_hash.as_slice()); // typehash
        encoded.extend_from_slice(&padded_to); // to
        encoded.extend_from_slice(&zero.to_be_bytes::<32>()); // value = 0
        encoded.extend_from_slice(data_hash.as_slice()); // keccak256(data)
        encoded.extend_from_slice(&zero.to_be_bytes::<32>()); // operation = 0 (CALL)
        encoded.extend_from_slice(&zero.to_be_bytes::<32>()); // safeTxGas = 0
        encoded.extend_from_slice(&zero.to_be_bytes::<32>()); // baseGas = 0
        encoded.extend_from_slice(&zero.to_be_bytes::<32>()); // gasPrice = 0
        encoded.extend_from_slice(&padded_gas_token); // gasToken = 0x0
        encoded.extend_from_slice(&padded_refund); // refundReceiver = 0x0
        encoded.extend_from_slice(&nonce.to_be_bytes::<32>()); // nonce

        keccak256(&encoded)
    }

    async fn sign_and_submit(&self, to: &str, data: &str) -> Result<RelayerSubmitResponse> {
        let nonce = self.submission_nonce(None).await?;
        let signature = self.sign_safe_tx(to, data, nonce).await?;
        self.submit_signed(to, data, nonce, &signature).await
    }

    /// Split `amount_pusd` into complete sets for `condition_id` using the `neg_risk`
    /// adapter when requested. Assumes pUSD is already approved to the adapter.
    ///
    /// Returns a relayer acknowledgement or an encoding, RPC, signing or submission
    /// error. For uncertain outcomes follow [`Self::reconcile_submission`].
    pub async fn split_position(
        &self,
        condition_id: &str,
        amount_pusd: u64,
        neg_risk: bool,
    ) -> Result<RelayerSubmitResponse> {
        let (split_target, split_data) = Self::encode_split(condition_id, amount_pusd, neg_risk)?;
        self.sign_and_submit(&split_target, &split_data).await
    }

    /// Merge `amount` complete sets for `condition_id` back into pUSD using the
    /// `neg_risk` adapter when requested.
    ///
    /// Returns a relayer acknowledgement or an encoding, RPC, signing or submission
    /// error. For uncertain outcomes follow [`Self::reconcile_submission`].
    pub async fn merge_positions(
        &self,
        condition_id: &str,
        amount: u64,
        neg_risk: bool,
    ) -> Result<RelayerSubmitResponse> {
        let collateral = Address::from_str(COLLATERAL_PUSD)
            .map_err(|e| PolyfillError::config(format!("invalid collateral address: {e}")))?;
        let cond_id = FixedBytes::<32>::from_str(condition_id)
            .map_err(|e| PolyfillError::config(format!("invalid condition_id: {e}")))?;
        let partition: Vec<U256> = BINARY_PARTITION.iter().map(|&v| U256::from(v)).collect();
        let amt = U256::from(amount) * U256::from(1_000_000);

        let call = mergePositionsCall {
            collateralToken: collateral,
            parentCollectionId: PARENT_COLLECTION_ID,
            conditionId: cond_id,
            partition,
            amount: amt,
        };
        let data = format!("0x{}", hex::encode(call.abi_encode()));
        let target = Self::adapter_address(neg_risk);

        self.sign_and_submit(target, &data).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mockito::{Matcher, Server};
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    const ACCEPTED: &str = r#"{"transactionID":"tx","state":"STATE_NEW"}"#;
    const CONDITION: &str = "0x1111111111111111111111111111111111111111111111111111111111111111";

    fn client(url: &str, safe: &str) -> CtfClient {
        let mut client = CtfClient::new(
            &format!("{:064x}", 1),
            "test".into(),
            "test".into(),
            safe.into(),
        )
        .expect("valid test client");
        client.submit_url = format!("{url}/submit").into();
        client.rpc_url = format!("{url}/rpc").into();
        client
    }

    fn safe(tag: u8) -> String {
        Address::from([tag; 20]).to_checksum(None)
    }

    async fn mock_nonce(server: &mut Server, nonce: u64, count: usize) -> mockito::Mock {
        server
            .mock("POST", "/rpc")
            .with_body(format!(
                r#"{{"jsonrpc":"2.0","id":1,"result":"0x{nonce:064x}"}}"#
            ))
            .expect(count)
            .create_async()
            .await
    }

    async fn submit(client: &CtfClient, nonce: &str) -> Result<RelayerSubmitResponse> {
        let signature = client
            .sign_safe_tx(CTF_COLLATERAL_ADAPTER, "0x00", parse_nonce(nonce)?)
            .await?;
        client
            .submit_to_relayer(CTF_COLLATERAL_ADAPTER, "0x00", nonce, &signature)
            .await
    }

    fn assert_uncertain(error: PolyfillError, expected: &str) {
        assert!(!error.is_retryable());
        assert!(matches!(
            error,
            PolyfillError::IndeterminateSubmission { nonce } if nonce == expected
        ));
    }

    #[tokio::test]
    async fn concurrent_split_and_merge_share_one_reservation_across_clients() {
        let mut server = Server::new_async().await;
        let rpc = mock_nonce(&mut server, 9, 2).await;
        let post = server
            .mock("POST", "/submit")
            .match_body(Matcher::PartialJson(serde_json::json!({"nonce":"9"})))
            .with_body(ACCEPTED)
            .expect(1)
            .create_async()
            .await;
        let a = client(&server.url(), &safe(0xab));
        let b = client(&server.url(), &safe(0xab).to_ascii_lowercase());
        let (split, merge) = tokio::join!(
            a.split_position(CONDITION, 1, false),
            b.merge_positions(CONDITION, 1, true)
        );
        assert_ne!(split.is_ok(), merge.is_ok());
        let rejected = split.err().or_else(|| merge.err()).expect("one rejection");
        assert!(!rejected.is_retryable());
        rpc.assert_async().await;
        post.assert_async().await;
    }

    #[tokio::test]
    async fn acknowledged_nonce_requires_chain_progress_and_never_rewinds() {
        let mut server = Server::new_async().await;
        let rpc = mock_nonce(&mut server, 10, 2).await;
        let post = server
            .mock("POST", "/submit")
            .with_body(ACCEPTED)
            .expect(2)
            .create_async()
            .await;
        let a = client(&server.url(), &safe(0xac));
        let mut b = client(&server.url(), &safe(0xac).to_ascii_lowercase());
        a.split_position(CONDITION, 2, false).await.unwrap();
        drop(a);
        assert!(submit(&b, "010").await.is_err());
        assert!(submit(&b, "9").await.is_err());
        assert!(submit(&b, "11").await.is_err());
        rpc.assert_async().await;
        let mut next_block = Server::new_async().await;
        b.rpc_url = format!("{}/rpc", next_block.url()).into();
        let advanced = mock_nonce(&mut next_block, 11, 2).await;
        assert_eq!(b.get_nonce().await.unwrap(), "11");
        assert!(submit(&b, "10").await.is_err());
        b.merge_positions(CONDITION, 2, false).await.unwrap();
        advanced.assert_async().await;
        post.assert_async().await;
    }

    #[tokio::test]
    async fn cancellation_after_dispatch_survives_client_drop_and_nonce_advance() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let mut first_block = Server::new_async().await;
        let initial = mock_nonce(&mut first_block, 7, 1).await;
        let mut a = client(&first_block.url(), &safe(0xad));
        a.submit_url = format!("{url}/submit").into();
        let mut server = Server::new_async().await;
        let b = client(&server.url(), &safe(0xad).to_ascii_lowercase());
        let rpc = mock_nonce(&mut server, 8, 3).await;
        let post = server
            .mock("POST", "/submit")
            .match_body(Matcher::PartialJson(serde_json::json!({"nonce":"8"})))
            .with_body(ACCEPTED)
            .expect(1)
            .create_async()
            .await;
        {
            let first = submit(&a, "7");
            tokio::pin!(first);
            tokio::select! {
                result = &mut first => panic!("unexpected result: {result:?}"),
                () = async {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    socket.read_exact(&mut [0; 1]).await.unwrap();
                    assert!(b.reconcile_failed_submission("7", "tx").await.is_err());
                    assert_uncertain(submit(&b, "7").await.unwrap_err(), "7");
                } => {}
            }
        }
        drop(a);
        initial.assert_async().await;
        assert_eq!(b.get_nonce().await.unwrap(), "8");
        assert_uncertain(submit(&b, "6").await.unwrap_err(), "7");
        assert_uncertain(submit(&b, "8").await.unwrap_err(), "7");
        assert!(b.reconcile_submission("6").await.is_err());
        b.reconcile_submission("7").await.unwrap();
        assert!(submit(&b, "7").await.is_err());
        submit(&b, "8").await.unwrap();
        rpc.assert_async().await;
        post.assert_async().await;
    }

    #[tokio::test]
    async fn stalled_relayer_response_keeps_nonce_reserved() {
        use tokio::time::{advance, pause, timeout, Duration};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut server = Server::new_async().await;
        let rpc = mock_nonce(&mut server, 3, 1).await;
        let mut a = client(&server.url(), &safe(0xcb));
        a.submit_url = format!("http://{}/submit", listener.local_addr().unwrap()).into();

        let submission = submit(&a, "3");
        tokio::pin!(submission);
        let _socket = tokio::select! {
            result = &mut submission => panic!("submission ended before dispatch: {result:?}"),
            socket = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                socket.read_exact(&mut [0; 1]).await.unwrap();
                socket
            } => socket,
        };
        // Keep the socket open and advance only after the write reached the server.
        pause();
        advance(Duration::from_secs(31)).await;
        let result = timeout(Duration::from_secs(1), submission)
            .await
            .expect("relayer must enforce its own deadline");
        assert_uncertain(result.unwrap_err(), "3");
        assert_uncertain(submit(&a, "3").await.unwrap_err(), "3");
        rpc.assert_async().await;
    }

    #[tokio::test]
    async fn disconnect_after_dispatch_is_not_retryable() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let mut server = Server::new_async().await;
        let rpc = mock_nonce(&mut server, 3, 1).await;
        let mut a = client(&server.url(), &safe(0xae));
        a.submit_url = format!("{url}/submit").into();
        let (result, ()) = tokio::join!(submit(&a, "3"), async {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.read_exact(&mut [0; 1]).await.unwrap();
        });
        assert_uncertain(result.unwrap_err(), "3");
        drop(listener);
        assert_uncertain(submit(&a, "3").await.unwrap_err(), "3");
        rpc.assert_async().await;
    }

    #[tokio::test]
    async fn local_failures_do_not_reserve_or_block_other_safes() {
        let mut server = Server::new_async().await;
        let rpc = mock_nonce(&mut server, 0, 3).await;
        let post = server
            .mock("POST", "/submit")
            .match_body(Matcher::PartialJson(serde_json::json!({"nonce":"0"})))
            .with_body(ACCEPTED)
            .expect(2)
            .create_async()
            .await;
        let mut a = client(&server.url(), &safe(0xbd));
        let b = client(&server.url(), &safe(0xbe));
        let to = CTF_COLLATERAL_ADAPTER;
        let signature = a.sign_safe_tx(to, "0x00", U256::ZERO).await.unwrap();
        let invalid_v = format!("{}00", &signature[..130]);
        let zero_s = format!("{}{}1f", &signature[..66], "00".repeat(32));
        let out_of_range = format!("0x{}1b", "ff".repeat(64));
        for (target, data, nonce, sig) in [
            (to, "0x00", "", signature.as_str()),
            (to, "0x00", "-1", &signature),
            ("0x01", "0x00", "0", &signature),
            (to, "0xgg", "0", &signature),
            (to, "0x0", "0", &signature),
            (to, "00", "0", &signature),
            (to, "0x00", "0", ""),
            (to, "0x00", "0", "0x01"),
            (to, "0x00", "0", &invalid_v),
            (to, "0x00", "0", &zero_s),
            (to, "0x00", "0", &out_of_range),
        ] {
            assert!(a.submit_to_relayer(target, data, nonce, sig).await.is_err());
        }
        a.relayer_api_key = "bad\nheader".into();
        assert!(submit(&a, "0").await.is_err());
        a.relayer_api_key = "test".into();
        submit(&a, "0").await.unwrap();
        submit(&b, "0").await.unwrap();
        rpc.assert_async().await;
        post.assert_async().await;
    }

    #[tokio::test]
    async fn raw_nonce_must_match_current_chain_on_cold_and_warm_clients() {
        let mut server = Server::new_async().await;
        let rpc = mock_nonce(&mut server, 7, 3).await;
        let post = server
            .mock("POST", "/submit")
            .match_body(Matcher::PartialJson(serde_json::json!({"nonce":"7"})))
            .with_body(ACCEPTED)
            .expect(1)
            .create_async()
            .await;
        let a = client(&server.url(), &safe(0xc0));
        assert!(submit(&a, "9").await.is_err());
        assert!(submit(&a, "6").await.is_err());
        assert!(submit(&a, "8").await.is_err());
        submit(&a, "7").await.unwrap();
        rpc.assert_async().await;
        post.assert_async().await;
    }

    #[tokio::test]
    async fn stale_reconciliation_cannot_rewind_observations_during_uncertainty() {
        let mut server = Server::new_async().await;
        let initial = mock_nonce(&mut server, 5, 1).await;
        let failure = server
            .mock("POST", "/submit")
            .with_status(503)
            .create_async()
            .await;
        let wallet = safe(0xc1);
        let a = client(&server.url(), &wallet);
        assert_uncertain(submit(&a, "5").await.unwrap_err(), "5");
        initial.assert_async().await;
        failure.assert_async().await;

        let mut latest = Server::new_async().await;
        let advanced = mock_nonce(&mut latest, 9, 2).await;
        let post = latest
            .mock("POST", "/submit")
            .match_body(Matcher::PartialJson(serde_json::json!({"nonce":"9"})))
            .with_body(ACCEPTED)
            .create_async()
            .await;
        let b = client(&latest.url(), &wallet);
        assert_eq!(b.get_nonce().await.unwrap(), "9");
        assert_uncertain(submit(&b, "9").await.unwrap_err(), "5");

        let mut lagging = Server::new_async().await;
        let stale = mock_nonce(&mut lagging, 6, 2).await;
        let c = client(&lagging.url(), &wallet);
        c.reconcile_submission("5").await.unwrap();
        assert!(submit(&c, "6").await.is_err());
        assert!(c.split_position(CONDITION, 1, false).await.is_err());
        submit(&b, "9").await.unwrap();
        stale.assert_async().await;
        advanced.assert_async().await;
        post.assert_async().await;
    }

    #[tokio::test]
    async fn malformed_rpc_result_cannot_release_an_uncertain_submission() {
        let mut server = Server::new_async().await;
        let rpc = mock_nonce(&mut server, 7, 1).await;
        let post = server
            .mock("POST", "/submit")
            .with_status(503)
            .create_async()
            .await;
        let wallet = safe(0xc2);
        let a = client(&server.url(), &wallet);
        assert_uncertain(submit(&a, "7").await.unwrap_err(), "7");
        let advanced = format!(r#""result":"0x{:064x}""#, 8);
        for fields in [
            r#""result":"0xff""#.to_string(),
            format!(r#""result":"0x{}""#, "f".repeat(65)),
            format!(r#""result":"0x{}""#, "g".repeat(64)),
            format!(r#""result":"0x{:064x}",{advanced}"#, 7),
            format!(r#""id":1,{advanced}"#),
            format!(r#""jsonrpc":"2.0",{advanced}"#),
            format!(r#""error":null,{advanced}"#),
            format!(r#""error":null,"error":null,{advanced}"#),
        ] {
            let mut invalid = Server::new_async().await;
            let response = invalid
                .mock("POST", "/rpc")
                .with_body(format!(r#"{{"jsonrpc":"2.0","id":1,{fields}}}"#))
                .create_async()
                .await;
            let b = client(&invalid.url(), &wallet);
            assert!(b.reconcile_submission("7").await.is_err());
            assert_eq!(safe_nonces()[&a.proxy_wallet].highest, U256::from(7));
            assert_uncertain(submit(&a, "7").await.unwrap_err(), "7");
            response.assert_async().await;
        }
        rpc.assert_async().await;
        post.assert_async().await;
    }

    #[tokio::test]
    async fn late_completion_cannot_clear_a_new_attempt_at_the_same_nonce() {
        let mut server = Server::new_async().await;
        let rpc = mock_nonce(&mut server, 4, 1).await;
        let a = client(&server.url(), &safe(0xc4));
        let nonce = a.observe_nonce().await.unwrap();
        let first = a.reserve_nonce(nonce).unwrap();
        assert!(a.finish_submission(first, None));
        a.reserve_nonce(nonce).unwrap();
        // A reconciliation started during the failed connection returns after a retry.
        assert!(!a.finish_submission(first, None));
        assert_uncertain(submit(&a, "4").await.unwrap_err(), "4");
        rpc.assert_async().await;
    }

    #[tokio::test]
    async fn connection_refused_leaves_the_same_nonce_available() {
        // Keep the local port bound but not listening so another test cannot claim it.
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let mut server = Server::new_async().await;
        let rpc = mock_nonce(&mut server, 4, 2).await;
        let post = server
            .mock("POST", "/submit")
            .with_body(ACCEPTED)
            .create_async()
            .await;
        let wallet = safe(0xc3);
        let mut a = client(&server.url(), &wallet);
        a.submit_url = format!("http://{}/submit", socket.local_addr().unwrap()).into();
        assert!(matches!(
            submit(&a, "4").await,
            Err(PolyfillError::Network { .. })
        ));
        let b = client(&server.url(), &wallet);
        submit(&b, "4").await.unwrap();
        rpc.assert_async().await;
        post.assert_async().await;
    }

    #[tokio::test]
    async fn authorization_rejection_releases_nonce_without_replaying_or_leaking_body() {
        for (tag, status, expected) in [
            (0xc5, 401, AuthErrorKind::InvalidCredentials),
            (0xc6, 403, AuthErrorKind::InsufficientPermissions),
        ] {
            let mut server = Server::new_async().await;
            let rpc = mock_nonce(&mut server, 5, 2).await;
            let rejected = server
                .mock("POST", "/submit")
                .match_header("relayer_api_key", "old")
                .with_status(status)
                .with_body("private response")
                .expect(1)
                .create_async()
                .await;
            let accepted = server
                .mock("POST", "/submit")
                .match_header("relayer_api_key", "test")
                .with_body(ACCEPTED)
                .expect(1)
                .create_async()
                .await;
            let mut a = client(&server.url(), &safe(tag));
            a.relayer_api_key = "old".into();
            let error = submit(&a, "5").await.unwrap_err();
            assert!(!error.is_retryable());
            assert!(!format!("{error:?}").contains("private response"));
            assert!(matches!(error, PolyfillError::Auth { kind, .. } if kind == expected));
            let b = client(&server.url(), &safe(tag));
            submit(&b, "5").await.unwrap();
            rejected.assert_async().await;
            accepted.assert_async().await;
            rpc.assert_async().await;
        }
    }

    #[tokio::test]
    async fn terminal_failure_release_is_bound_to_the_exact_accepted_attempt() {
        let mut server = Server::new_async().await;
        let rpc = mock_nonce(&mut server, 5, 4).await;
        let failed = server
            .mock("POST", "/submit")
            .match_header("relayer_api_key", "tx")
            .with_body(r#"{"transactionID":"tx","state":"STATE_FAILED"}"#)
            .expect(1)
            .create_async()
            .await;
        let post = server
            .mock("POST", "/submit")
            .with_body(ACCEPTED)
            .expect(1)
            .create_async()
            .await;
        let mut a = client(&server.url(), &safe(0xc7));
        a.relayer_api_key = "tx".into();
        let b = client(&server.url(), &safe(0xc7));
        let error = submit(&a, "5").await.unwrap_err();
        assert!(!error.is_retryable());
        let display = error.to_string();
        assert!(display.contains("STATE_FAILED at Safe nonce 5"));
        assert!(!display.contains(a.relayer_api_key.as_str()));
        assert!(!format!("{error:?}").contains(a.relayer_api_key.as_str()));
        failed.assert_async().await;
        assert!(b.reconcile_failed_submission("5", "other").await.is_err());
        assert!(b.reconcile_failed_submission("6", "tx").await.is_err());
        assert!(submit(&b, "5").await.is_err());

        // Suspend one reconciliation at its RPC while a second releases and replaces it.
        let late = a.reconcile_failed_submission("5", "tx");
        tokio::pin!(late);
        assert!(futures::poll!(&mut late).is_pending());
        b.reconcile_failed_submission("5", "tx").await.unwrap();
        submit(&b, "5").await.unwrap();
        assert!(late.await.is_err());
        assert!(submit(&a, "5").await.is_err());
        rpc.assert_async().await;
        post.assert_async().await;
    }

    #[tokio::test]
    async fn late_failure_reconciliation_records_progress_without_releasing_a_replacement() {
        let mut lagging = Server::new_async().await;
        let stale = mock_nonce(&mut lagging, 5, 7).await;
        let post = lagging
            .mock("POST", "/submit")
            .with_body(ACCEPTED)
            .expect(3)
            .create_async()
            .await;
        let mut advanced = Server::new_async().await;
        let newer = mock_nonce(&mut advanced, 6, 2).await;

        for (tag, replace) in [(0xc9, false), (0xca, true)] {
            let wallet = safe(tag);
            let a = client(&lagging.url(), &wallet);
            let b = client(&advanced.url(), &wallet);
            submit(&a, "5").await.unwrap();
            let late = b.reconcile_failed_submission("5", "tx");
            tokio::pin!(late);
            assert!(futures::poll!(&mut late).is_pending());
            a.reconcile_failed_submission("5", "tx").await.unwrap();
            if replace {
                submit(&a, "5").await.unwrap();
            }
            assert!(late.await.is_err());

            assert_eq!(a.get_nonce().await.unwrap(), "5");
            assert!(a.reserve_nonce(U256::from(5)).is_err());
            if replace {
                assert!(matches!(
                    &safe_nonces()[&a.proxy_wallet].pending,
                    Some(Submission::Accepted(n, id)) if *n == U256::from(5) && id == "tx"
                ));
            }
        }
        stale.assert_async().await;
        newer.assert_async().await;
        post.assert_async().await;
    }

    #[tokio::test]
    async fn terminal_failure_requires_unchanged_chain_nonce() {
        let mut server = Server::new_async().await;
        let rpc = mock_nonce(&mut server, 5, 1).await;
        let post = server
            .mock("POST", "/submit")
            .with_body(ACCEPTED)
            .expect(1)
            .create_async()
            .await;
        let a = client(&server.url(), &safe(0xc8));
        submit(&a, "5").await.unwrap();
        for nonce in [4, 6] {
            let mut other = Server::new_async().await;
            let changed = mock_nonce(&mut other, nonce, 1).await;
            let b = client(&other.url(), &safe(0xc8));
            assert!(b.reconcile_failed_submission("5", "tx").await.is_err());
            assert!(submit(&a, "5").await.is_err());
            changed.assert_async().await;
        }
        rpc.assert_async().await;
        post.assert_async().await;
    }

    #[tokio::test]
    async fn accepted_status_with_named_receipt_acknowledges_submission() {
        let mut server = Server::new_async().await;
        let rpc = mock_nonce(&mut server, 5, 1).await;
        let post = server
            .mock("POST", "/submit")
            .with_status(202)
            .with_body(ACCEPTED)
            .expect(1)
            .create_async()
            .await;
        let a = client(&server.url(), &safe(0xcd));

        let receipt = submit(&a, "5").await.unwrap();
        assert_eq!(receipt.transaction_id, "tx");
        rpc.assert_async().await;
        post.assert_async().await;
    }

    #[tokio::test]
    async fn ambiguous_status_and_invalid_acknowledgements_stay_reserved() {
        for (tag, status, body) in [
            (0xaf, 503, "private response"),
            (0xba, 200, "malformed"),
            (0xcc, 200, r#"["tx",null,"STATE_NEW"]"#),
            (0xce, 202, r#"["tx",null,"STATE_NEW"]"#),
            (0xbb, 200, r#"{"transactionID":" ","state":"STATE_NEW"}"#),
            (0xbc, 200, r#"{"transactionID":" ","state":"STATE_FAILED"}"#),
            (
                0xcf,
                200,
                r#"{"transactionID":"tx","state":"STATE_UNKNOWN"}"#,
            ),
        ] {
            let mut server = Server::new_async().await;
            let rpc = mock_nonce(&mut server, 5, 2).await;
            let post = server
                .mock("POST", "/submit")
                .with_status(status)
                .with_body(body)
                .expect(1)
                .create_async()
                .await;
            let a = client(&server.url(), &safe(tag));
            let b = client(&server.url(), &safe(tag).to_ascii_lowercase());
            assert_uncertain(submit(&a, "5").await.unwrap_err(), "5");
            assert_uncertain(b.reconcile_submission("5").await.unwrap_err(), "5");
            assert!(b.reconcile_failed_submission("5", "tx").await.is_err());
            assert_uncertain(submit(&b, "5").await.unwrap_err(), "5");
            assert_uncertain(
                b.merge_positions(CONDITION, 1, false).await.unwrap_err(),
                "5",
            );
            rpc.assert_async().await;
            post.assert_async().await;
        }
    }
}
