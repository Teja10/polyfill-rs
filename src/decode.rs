//! Data decoding utilities for Polymarket client
//!
//! This module provides high-performance decoding functions for various
//! data formats used in trading environments.

use crate::errors::{PolyfillError, Result};
use serde::{Deserialize, Deserializer};
use std::str::FromStr;

/// Fast string to number deserializers
pub mod deserializers {
    use super::*;
    use std::fmt::Display;

    /// Deserialize number from string or number
    pub fn number_from_string<'de, T, D>(deserializer: D) -> std::result::Result<T, D::Error>
    where
        D: Deserializer<'de>,
        T: FromStr + serde::Deserialize<'de> + Clone,
        <T as FromStr>::Err: Display,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        match value {
            serde_json::Value::Number(n) => {
                if let Some(v) = n.as_u64() {
                    T::deserialize(serde_json::Value::Number(serde_json::Number::from(v)))
                        .map_err(|_| serde::de::Error::custom("Failed to deserialize number"))
                } else if let Some(v) = n.as_f64() {
                    T::deserialize(serde_json::Value::Number(
                        serde_json::Number::from_f64(v).unwrap(),
                    ))
                    .map_err(|_| serde::de::Error::custom("Failed to deserialize number"))
                } else {
                    Err(serde::de::Error::custom("Invalid number format"))
                }
            },
            serde_json::Value::String(s) => s.parse::<T>().map_err(serde::de::Error::custom),
            _ => Err(serde::de::Error::custom("Expected number or string")),
        }
    }
}

/// Optimized parsers for common data types
pub mod fast_parse {
    use super::*;

    /// Fast JSON parsing using SIMD instructions when possible
    /// Falls back to serde_json if simd-json fails
    /// Note: This requires owned types (no borrowing from input)
    #[inline]
    pub fn parse_json_fast<T>(bytes: &mut [u8]) -> Result<T>
    where
        T: for<'de> serde::Deserialize<'de>,
    {
        // Try SIMD parsing first (2-3x faster)
        match simd_json::serde::from_slice(bytes) {
            Ok(val) => Ok(val),
            Err(_) => {
                // Fallback to standard serde_json for safety
                serde_json::from_slice(bytes)
                    .map_err(|e| PolyfillError::parse(format!("JSON parse error: {}", e), None))
            },
        }
    }
}
