use crate::utils::*;
use anyhow::{ensure, Error, Ok, Result};
use cp_amm::{
    params::swap::TradeDirection,
    state::{fee::FeeMode, CollectFeeMode, Pool, PoolQuoteSnapshot, SwapResult2},
};

pub fn get_quote(
    pool: &Pool,
    current_timestamp: u64,
    current_slot: u64,
    actual_amount_in: u64,
    a_to_b: bool,
    has_referral: bool,
) -> Result<SwapResult2> {
    ensure!(actual_amount_in > 0, "amount is zero");

    let current_point = get_current_point(pool.activation_type, current_slot, current_timestamp)?;

    ensure!(is_swap_enable(pool, current_point)?, "Swap is disabled");

    ensure!(pool.sqrt_price > 0, "sqrt_price is zero");
    ensure!(pool.liquidity > 0, "liquidity is zero");

    let trade_direction = if a_to_b {
        TradeDirection::AtoB
    } else {
        TradeDirection::BtoA
    };

    let collect_fee_mode = CollectFeeMode::try_from(pool.collect_fee_mode)
        .map_err(|_| Error::msg("Invalid collect fee mode"))?;
    let fee_mode = FeeMode::get_fee_mode(collect_fee_mode, trade_direction, has_referral);

    let mut swap_result = pool.get_swap_result_from_exact_input(
        actual_amount_in,
        &fee_mode,
        trade_direction,
        current_point,
    )?;

    swap_result.next_sqrt_price = apply_next_sqrt_price(
        pool,
        &swap_result,
        &fee_mode,
        trade_direction,
        collect_fee_mode,
    )?;

    Ok(swap_result)
}

/// Like [`get_quote`], but reads only the quote-relevant fields directly from raw account bytes
/// (including the 8-byte Anchor discriminator) without copying the full 1,104-byte `Pool` struct.
pub fn get_quote_from_account_data(
    account_data: &[u8],
    current_timestamp: u64,
    current_slot: u64,
    actual_amount_in: u64,
    a_to_b: bool,
    has_referral: bool,
) -> Result<SwapResult2> {
    ensure!(actual_amount_in > 0, "amount is zero");

    let snapshot = PoolQuoteSnapshot::from_account_data(account_data)
        .ok_or_else(|| Error::msg("pool account data too small"))?;

    let current_point =
        get_current_point(snapshot.activation_type, current_slot, current_timestamp)?;

    ensure!(
        is_swap_enable_fields(snapshot.pool_status, snapshot.activation_point, current_point)?,
        "Swap is disabled"
    );

    ensure!(snapshot.sqrt_price > 0, "sqrt_price is zero");
    ensure!(snapshot.liquidity > 0, "liquidity is zero");

    let trade_direction = if a_to_b {
        TradeDirection::AtoB
    } else {
        TradeDirection::BtoA
    };

    let collect_fee_mode = CollectFeeMode::try_from(snapshot.collect_fee_mode)
        .map_err(|_| Error::msg("Invalid collect fee mode"))?;
    let fee_mode = FeeMode::get_fee_mode(collect_fee_mode, trade_direction, has_referral);

    let mut swap_result = snapshot.get_swap_result_from_exact_input(
        actual_amount_in,
        &fee_mode,
        trade_direction,
        current_point,
    )?;

    swap_result.next_sqrt_price = apply_next_sqrt_price_fields(
        snapshot.token_a_amount,
        snapshot.token_b_amount,
        snapshot.liquidity,
        &swap_result,
        &fee_mode,
        trade_direction,
        collect_fee_mode,
    )?;

    Ok(swap_result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cp_amm::{
        base_fee::{fee_time_scheduler::BorshFeeTimeScheduler, BorshBaseFeeSerde},
        state::{
            fee::{BaseFeeMode, BaseFeeStruct, PoolFeesStruct},
            BaseFeeInfo, PoolStatus,
        },
        ActivationType,
    };

    #[test]
    fn get_quote_from_account_data_matches_get_quote_unaligned() {
        let base_fee_bytes = BorshFeeTimeScheduler {
            cliff_fee_numerator: 2_500_000,
            number_of_period: 0,
            period_frequency: 0,
            reduction_factor: 0,
            base_fee_mode: BaseFeeMode::FeeTimeSchedulerLinear.into(),
        }
        .to_pod_aligned_bytes()
        .unwrap();

        for collect_fee_mode in [
            CollectFeeMode::BothToken,
            CollectFeeMode::OnlyB,
            CollectFeeMode::Compounding,
        ] {
            let mut pool = Pool::default();
            pool.pool_fees = PoolFeesStruct {
                base_fee: BaseFeeStruct {
                    base_fee_info: BaseFeeInfo {
                        data: base_fee_bytes,
                    },
                    padding_1: 0,
                },
                protocol_fee_percent: 20,
                referral_fee_percent: 20,
                compounding_fee_bps: if collect_fee_mode == CollectFeeMode::Compounding {
                    500
                } else {
                    0
                },
                init_sqrt_price: 1u128 << 64,
                ..Default::default()
            };
            pool.sqrt_min_price = 1u128 << 60;
            pool.sqrt_max_price = 1u128 << 68;
            pool.sqrt_price = 1u128 << 64;
            pool.liquidity = 1_000_000_000_000u128 << 64;
            pool.token_a_amount = 1_000_000_000_000;
            pool.token_b_amount = 1_000_000_000_000;
            pool.activation_type = ActivationType::Slot.into();
            pool.activation_point = 10;
            pool.pool_status = PoolStatus::Enable.into();
            pool.collect_fee_mode = collect_fee_mode.into();

            // Build account data with 8-byte discriminator + Pool bytes, plus an extra leading
            // offset of 1 byte to guarantee unaligned access is exercised.
            let mut raw = Vec::with_capacity(1 + 8 + core::mem::size_of::<Pool>());
            raw.push(0xAA);
            raw.extend_from_slice(&[0u8; 8]);
            raw.extend_from_slice(bytemuck::bytes_of(&pool));
            let account_data = &raw[1..];

            for a_to_b in [true, false] {
                for has_referral in [false, true] {
                    let expected = get_quote(&pool, 1000, 100, 1_000_000, a_to_b, has_referral)
                        .expect("get_quote");
                    let actual = get_quote_from_account_data(
                        account_data,
                        1000,
                        100,
                        1_000_000,
                        a_to_b,
                        has_referral,
                    )
                    .expect("get_quote_from_account_data");
                    assert_eq!(actual, expected);
                }
            }
        }
    }
}
