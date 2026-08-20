use ethers::prelude::*;
use ethers::contract::abigen;
use std::sync::Arc;
use serde::Deserialize;
use tracing::{info, warn, error};

abigen!(
    IUniswapV2Factory,
    r#"[
        function getPair(address tokenA, address tokenB) external view returns (address pair)
    ]"#
);

#[derive(Debug, Clone)]
pub struct DexDef {
    pub name: &'static str,
    pub factory: Address,
    pub router: Address,
}

fn addr(s: &str) -> Address {
    s.parse().expect("Invalid address")
}

pub fn known_dexes() -> Vec<DexDef> {
    vec![
        DexDef {
            name: "quickswap",
            factory: addr("0x5757371414417b8C6CAad45bAeF941aBc7d3Ab32"),
            router: addr("0xa5E0829CaCEd8fFDD4De3c43696c57F7D7A678ff"),
        },
        DexDef {
            name: "sushiswap",
            factory: addr("0xc35DADB65012eC5796536bD9864eD8773aBc74C4"),
            router: addr("0x1b02dA8Cb0d097eB8D57A175b88c7D8b47997506"),
        },
    ]
}

pub fn router_for_name(name: &str) -> Option<Address> {
    known_dexes()
        .into_iter()
        .find(|d| d.name.eq_ignore_ascii_case(name))
        .map(|d| d.router)
}

#[derive(Debug, Clone, Deserialize)]
pub struct TokenPairDef {
    pub label: String,
    pub token0: Address,
    pub token1: Address,
    pub token0_decimals: u32,
    pub token1_decimals: u32,
}

/// Polygon multi-pair universe. token0 = preferred flash/borrow asset (USDC.e).
pub fn token_pairs() -> Vec<TokenPairDef> {
    let chain_id: u64 = std::env::var("CHAIN_ID")
        .unwrap_or_else(|_| "137".into())
        .parse()
        .unwrap_or(137);

    if chain_id == 80002 {
        return vec![TokenPairDef {
            label: "USDC/WMATIC".into(),
            token0: addr("0x41E94Eb019C0762f9Bfcf9Fb1E58725BfB0e7582"),
            token1: addr("0x360ad4f9a9A8EFe9A8DCB5f461c4Cc1047E1Dcf9"),
            token0_decimals: 6,
            token1_decimals: 18,
        }];
    }

    // Polygon mainnet – USDC.e as token0 (Aave flash-friendly)
    let usdc = "0x2791Bca1f2de4661ED88A30C99A7a9449Aa84174";
    let weth = "0x7ceB23fD6bC0adD59E62ac25578270cFf1b9f619";
    let wmatic = "0x0d500B1d8E8eF31E21C99d1Db9A6444d3ADf1270";
    let usdt = "0xc2132D05D31c914a87C6611C10748AEb04B58e8F";
    let dai = "0x8f3Cf7ad23Cd3CaDbD9735AFf958023239c6A063";
    let wbtc = "0x1bfd67037b42cf73acF2047067bd4F2C47D9BfD6";

    vec![
        TokenPairDef {
            label: "USDC/WETH".into(),
            token0: addr(usdc),
            token1: addr(weth),
            token0_decimals: 6,
            token1_decimals: 18,
        },
        TokenPairDef {
            label: "USDC/WMATIC".into(),
            token0: addr(usdc),
            token1: addr(wmatic),
            token0_decimals: 6,
            token1_decimals: 18,
        },
        TokenPairDef {
            label: "USDC/USDT".into(),
            token0: addr(usdc),
            token1: addr(usdt),
            token0_decimals: 6,
            token1_decimals: 6,
        },
        TokenPairDef {
            label: "USDC/DAI".into(),
            token0: addr(usdc),
            token1: addr(dai),
            token0_decimals: 6,
            token1_decimals: 18,
        },
        TokenPairDef {
            label: "USDC/WBTC".into(),
            token0: addr(usdc),
            token1: addr(wbtc),
            token0_decimals: 6,
            token1_decimals: 8,
        },
    ]
}

pub async fn resolve_all_pools<M: Middleware + 'static>(
    provider: Arc<M>,
    dexes: &[DexDef],
    pairs: &[TokenPairDef],
) -> Vec<crate::scanner::TrackedPair> {
    let mut resolved = Vec::new();

    for pair_def in pairs {
        let mut pools = Vec::new();
        let mut routers = Vec::new();

        for dex in dexes {
            let factory = IUniswapV2Factory::new(dex.factory, provider.clone());
            let call = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                factory.get_pair(pair_def.token0, pair_def.token1).call(),
            )
            .await;

            match call {
                Ok(Ok(pool_addr)) if pool_addr != Address::zero() => {
                    info!(
                        pair = %pair_def.label,
                        dex = dex.name,
                        ?pool_addr,
                        "pool found"
                    );
                    pools.push((dex.name.to_string(), pool_addr));
                    routers.push((dex.name.to_string(), dex.router));
                }
                Ok(Ok(_)) => warn!(pair = %pair_def.label, dex = dex.name, "no pool"),
                Ok(Err(e)) => error!(pair = %pair_def.label, dex = dex.name, error = ?e, "getPair"),
                Err(_) => error!(pair = %pair_def.label, dex = dex.name, "getPair timeout"),
            }
        }

        if pools.len() >= 2 {
            info!(pair = %pair_def.label, n = pools.len(), "pair ready");
            resolved.push(crate::scanner::TrackedPair {
                label: pair_def.label.clone(),
                pools,
                token0: pair_def.token0,
                token1: pair_def.token1,
                routers,
                token0_decimals: pair_def.token0_decimals,
                token1_decimals: pair_def.token1_decimals,
            });
        } else {
            warn!(pair = %pair_def.label, n = pools.len(), "need 2+ DEXes – skipped");
        }
    }
    resolved
}
