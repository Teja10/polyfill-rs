//! CTF (Conditional Token Framework) operations: split, merge, redeem.

use alloy_primitives::{hex, keccak256, Address, FixedBytes, U256};
use alloy_signer::Signer;
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::{sol, SolCall};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::str::FromStr;

use crate::errors::{PolyfillError, Result};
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

const RELAYER_URL: &str = "https://relayer-v2.polymarket.com";
const POLYGON_RPC: &str = "https://polygon-bor-rpc.publicnode.com";
const CTF_COLLATERAL_ADAPTER: &str = "0xAdA100Db00Ca00073811820692005400218FcE1f";
const NEG_RISK_CTF_COLLATERAL_ADAPTER: &str = "0xadA2005600Dec949baf300f4C6120000bDB6eAab";
const PARENT_COLLECTION_ID: FixedBytes<32> = FixedBytes::ZERO;
const BINARY_PARTITION: [u64; 2] = [1, 2];

/// Relayer transaction request body.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RelayerSubmitRequest {
    from: String,
    to: String,
    proxy_wallet: String,
    data: String,
    nonce: String,
    signature: String,
    #[serde(rename = "type")]
    wallet_type: String,
    signature_params: SignatureParams,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SignatureParams {
    gas_price: String,
    operation: String,
    safe_txn_gas: String,
    base_gas: String,
    gas_token: String,
    refund_receiver: String,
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
pub struct CtfClient {
    http: Client,
    signer: PrivateKeySigner,
    relayer_api_key: String,
    relayer_api_key_address: String,
    signer_address: String,
    proxy_wallet: String,
}

impl CtfClient {
    /// Create a new CTF client for relayer-sponsored operations.
    pub fn new(
        private_key: &str,
        relayer_api_key: String,
        relayer_api_key_address: String,
        proxy_wallet: String,
    ) -> Result<Self> {
        let key = private_key.strip_prefix("0x").unwrap_or(private_key);
        let signer = PrivateKeySigner::from_str(key)
            .map_err(|e| PolyfillError::config(format!("invalid private key: {e}")))?;
        let signer_address = signer.address().to_checksum(None);
        Ok(Self {
            http: Client::new(),
            signer,
            relayer_api_key,
            relayer_api_key_address,
            signer_address,
            proxy_wallet,
        })
    }

    /// Encode a splitPosition calldata for the CTF contract.
    pub fn encode_split(condition_id: &str, amount: u64, neg_risk: bool) -> Result<(String, String)> {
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

    /// Submit a transaction to the Polymarket relayer (gasless).
    pub async fn submit_to_relayer(
        &self,
        to: &str,
        data: &str,
        nonce: &str,
        signature: &str,
    ) -> Result<RelayerSubmitResponse> {
        let body = RelayerSubmitRequest {
            from: self.signer_address.clone(),
            to: to.to_string(),
            proxy_wallet: self.proxy_wallet.clone(),
            data: data.to_string(),
            nonce: nonce.to_string(),
            signature: signature.to_string(),
            wallet_type: "SAFE".to_string(),
            signature_params: SignatureParams {
                gas_price: "0".to_string(),
                operation: "0".to_string(),
                safe_txn_gas: "0".to_string(),
                base_gas: "0".to_string(),
                gas_token: "0x0000000000000000000000000000000000000000".to_string(),
                refund_receiver: "0x0000000000000000000000000000000000000000".to_string(),
            },
        };

        let body_json = serde_json::to_string_pretty(&body)
            .unwrap_or_else(|_| "serialization failed".to_string());
        tracing::debug!("Relayer submit body: {}", body_json);

        let response = self
            .http
            .post(format!("{RELAYER_URL}/submit"))
            .header("RELAYER_API_KEY", &self.relayer_api_key)
            .header("RELAYER_API_KEY_ADDRESS", &self.relayer_api_key_address)
            .json(&body)
            .send()
            .await
            .map_err(|e| PolyfillError::network(format!("relayer request failed: {e}"), e))?;

        let status = response.status();
        let text = response.text().await.unwrap_or_default();

        if !status.is_success() {
            return Err(PolyfillError::config(format!(
                "relayer returned {status}: {text}"
            )));
        }

        tracing::info!("Relayer response: {text}");
        serde_json::from_str::<RelayerSubmitResponse>(&text)
            .map_err(|e| PolyfillError::parse(format!("failed to parse relayer response: {e} body={text}"), None))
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

    /// Get the current on-chain nonce for the Safe contract.
    pub async fn get_nonce(&self) -> Result<String> {
        // Call nonce() on the Safe contract directly (selector: 0xaffed0e0)
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "eth_call",
            "params": [{
                "to": self.proxy_wallet,
                "data": "0xaffed0e0"
            }, "latest"],
            "id": 1
        });

        let response = self
            .http
            .post(POLYGON_RPC)
            .json(&body)
            .send()
            .await
            .map_err(|e| PolyfillError::network(format!("nonce RPC failed: {e}"), e))?;

        let rpc_result: serde_json::Value = response
            .json()
            .await
            .map_err(|e| PolyfillError::parse(format!("nonce RPC parse failed: {e}"), None))?;

        let hex_nonce = rpc_result
            .get("result")
            .and_then(|r| r.as_str())
            .ok_or_else(|| PolyfillError::config(format!("bad nonce RPC response: {rpc_result}")))?;

        let nonce = u64::from_str_radix(hex_nonce.trim_start_matches("0x"), 16)
            .map_err(|e| PolyfillError::config(format!("bad nonce hex {hex_nonce}: {e}")))?;

        tracing::info!(nonce, "Safe on-chain nonce");
        Ok(nonce.to_string())
    }

    /// Sign a Gnosis Safe transaction hash for relayer submission.
    /// Uses the pre-image: keccak256(0x19 || 0x01 || domainSeparator || safeTxHash)
    async fn sign_safe_tx(&self, to: &str, data: &str, nonce: &str) -> Result<String> {
        let safe_addr = Address::from_str(&self.proxy_wallet)
            .map_err(|e| PolyfillError::config(format!("invalid proxy wallet: {e}")))?;
        let to_addr = Address::from_str(to)
            .map_err(|e| PolyfillError::config(format!("invalid to address: {e}")))?;
        let data_bytes = hex::decode(data.strip_prefix("0x").unwrap_or(data))
            .map_err(|e| PolyfillError::config(format!("invalid data hex: {e}")))?;
        let nonce_val = U256::from_str(nonce).unwrap_or(U256::ZERO);

        // Gnosis Safe domain separator
        let domain_separator = self.compute_domain_separator(safe_addr);

        // Safe transaction type hash
        let safe_tx_hash = self.compute_safe_tx_hash(
            to_addr,
            &data_bytes,
            nonce_val,
        );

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
        let domain_type_hash = keccak256(b"EIP712Domain(uint256 chainId,address verifyingContract)");
        let chain_id = U256::from(137u64);
        let mut padded_addr = [0u8; 32];
        padded_addr[12..].copy_from_slice(safe_address.as_slice());

        let mut encoded = Vec::with_capacity(96);
        encoded.extend_from_slice(domain_type_hash.as_slice());
        encoded.extend_from_slice(&chain_id.to_be_bytes::<32>());
        encoded.extend_from_slice(&padded_addr);
        keccak256(&encoded)
    }

    fn compute_safe_tx_hash(
        &self,
        to: Address,
        data: &[u8],
        nonce: U256,
    ) -> FixedBytes<32> {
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
        encoded.extend_from_slice(type_hash.as_slice());          // typehash
        encoded.extend_from_slice(&padded_to);                     // to
        encoded.extend_from_slice(&zero.to_be_bytes::<32>());      // value = 0
        encoded.extend_from_slice(data_hash.as_slice());           // keccak256(data)
        encoded.extend_from_slice(&zero.to_be_bytes::<32>());      // operation = 0 (CALL)
        encoded.extend_from_slice(&zero.to_be_bytes::<32>());      // safeTxGas = 0
        encoded.extend_from_slice(&zero.to_be_bytes::<32>());      // baseGas = 0
        encoded.extend_from_slice(&zero.to_be_bytes::<32>());      // gasPrice = 0
        encoded.extend_from_slice(&padded_gas_token);              // gasToken = 0x0
        encoded.extend_from_slice(&padded_refund);                 // refundReceiver = 0x0
        encoded.extend_from_slice(&nonce.to_be_bytes::<32>());     // nonce

        keccak256(&encoded)
    }

    /// Split pUSD into complete sets (UP + DOWN tokens) via the relayer.
    /// Assumes pUSD is already approved to the adapter (Polymarket UI does this).
    pub async fn split_position(
        &self,
        condition_id: &str,
        amount_pusd: u64,
        neg_risk: bool,
    ) -> Result<RelayerSubmitResponse> {
        let (split_target, split_data) = Self::encode_split(condition_id, amount_pusd, neg_risk)?;
        let nonce = self.get_nonce().await?;
        let split_sig = self
            .sign_safe_tx(&split_target, &split_data, &nonce)
            .await?;
        let result = self
            .submit_to_relayer(&split_target, &split_data, &nonce, &split_sig)
            .await?;
        tracing::info!(tx_id = %result.transaction_id, "splitPosition submitted");
        Ok(result)
    }

    /// Merge complete sets (UP + DOWN tokens) back into pUSD via the relayer.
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

        let nonce = self.get_nonce().await?;
        let sig = self.sign_safe_tx(target, &data, &nonce).await?;
        self.submit_to_relayer(target, &data, &nonce, &sig).await
    }
}
