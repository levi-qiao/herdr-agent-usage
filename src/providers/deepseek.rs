//! DeepSeek platform balance, for panes that spend the API key in DSH's store.
//!
//! `GET https://api.deepseek.com/user/balance` is DeepSeek's documented
//! balance endpoint for an API key. The host is pinned: a configured
//! `DEEPSEEK_BASE_URL` points DSH at another host, and such a pane is never
//! routed here (see [`crate::dsh::official_key_in_use`]).
//!
//! A balance is money with no allowance attached. It is stored as the
//! provider's decimal strings and never becomes a usage window, a headroom,
//! or a low-quota alert.

use super::{http_agent, http_error_status, ProviderError};
use crate::cache::CacheStore;
use crate::model::{AccountBalance, BalanceWallet, Provider, ProviderSnapshot};
use anyhow::{Context, Result};
use serde_json::Value;

const BALANCE_URL: &str = "https://api.deepseek.com/user/balance";
/// Bounds what a malformed answer can put in the cache.
const MAX_WALLETS: usize = 8;

pub fn fetch(key: &str) -> Result<ProviderSnapshot> {
    let key = key.trim();
    if key.is_empty() {
        return Err(ProviderError::MissingCredentials.into());
    }
    let response = http_agent()
        .get(BALANCE_URL)
        .set("Authorization", &format!("Bearer {key}"))
        .set("Accept", "application/json")
        .call()
        .map_err(|error| ProviderError::Request(http_error_status(&error)))?;
    let value: Value = response
        .into_json()
        .context("decode DeepSeek balance response")?;
    let balance = parse_balance(&value)?;
    let mut snapshot =
        ProviderSnapshot::new(Provider::DeepSeek, Vec::new(), CacheStore::now_unix())
            .with_account_id(Some(super::credential_id(key)));
    snapshot.balance = Some(balance);
    Ok(snapshot)
}

/// `{"is_available":true,"balance_infos":[{"currency":"CNY","total_balance":"73.57",...}]}`
fn parse_balance(value: &Value) -> Result<AccountBalance, ProviderError> {
    let available = value
        .get("is_available")
        .and_then(Value::as_bool)
        .ok_or_else(|| ProviderError::UnsupportedResponse("missing is_available".to_string()))?;
    let infos = value
        .get("balance_infos")
        .and_then(Value::as_array)
        .ok_or_else(|| ProviderError::UnsupportedResponse("missing balance_infos".to_string()))?;
    let wallets = infos
        .iter()
        .take(MAX_WALLETS)
        .filter_map(|info| {
            let currency = info.get("currency")?.as_str()?.trim();
            let total = info.get("total_balance")?.as_str()?.trim();
            (is_currency(currency) && is_decimal(total)).then(|| BalanceWallet {
                currency: currency.to_string(),
                total: total.to_string(),
            })
        })
        .collect::<Vec<_>>();
    if wallets.is_empty() {
        // An answer that names no readable wallet says nothing about the
        // account; it must not read as an empty one.
        return Err(ProviderError::UnsupportedResponse(
            "no readable balance wallet".to_string(),
        ));
    }
    Ok(AccountBalance { available, wallets })
}

fn is_currency(value: &str) -> bool {
    (1..=8).contains(&value.len()) && value.chars().all(|c| c.is_ascii_alphabetic())
}

fn is_decimal(value: &str) -> bool {
    let digits = value.strip_prefix('-').unwrap_or(value);
    !digits.is_empty()
        && digits.len() <= 24
        && digits.chars().filter(|c| *c == '.').count() <= 1
        && digits.chars().all(|c| c.is_ascii_digit() || c == '.')
        && !digits.starts_with('.')
        && !digits.ends_with('.')
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_every_readable_wallet() {
        let balance = parse_balance(&json!({
            "is_available": true,
            "balance_infos": [
                {"currency": "USD", "total_balance": "0.00", "granted_balance": "0.00", "topped_up_balance": "0.00"},
                {"currency": "CNY", "total_balance": "73.57", "granted_balance": "0.00", "topped_up_balance": "73.57"},
                {"currency": "CNY", "total_balance": "1e9"},
                {"currency": "<b>", "total_balance": "1.00"}
            ]
        }))
        .unwrap();
        assert!(balance.available);
        assert_eq!(
            balance.wallets,
            vec![
                BalanceWallet {
                    currency: "USD".into(),
                    total: "0.00".into()
                },
                BalanceWallet {
                    currency: "CNY".into(),
                    total: "73.57".into()
                },
            ]
        );
    }

    #[test]
    fn an_answer_without_a_readable_wallet_is_an_error_not_an_empty_balance() {
        assert!(parse_balance(&json!({"is_available": true, "balance_infos": []})).is_err());
        assert!(
            parse_balance(&json!({"balance_infos": [{"currency":"CNY","total_balance":"1"}]}))
                .is_err()
        );
        assert!(parse_balance(&json!({"is_available": false})).is_err());
    }

    #[test]
    fn decimals_are_plain_provider_strings() {
        assert!(is_decimal("73.57"));
        assert!(is_decimal("-0.10"));
        assert!(is_decimal("0"));
        assert!(!is_decimal("1e9"));
        assert!(!is_decimal("1.2.3"));
        assert!(!is_decimal(".5"));
        assert!(!is_decimal(""));
    }
}
