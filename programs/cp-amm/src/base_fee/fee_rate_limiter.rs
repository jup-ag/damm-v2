use super::BaseFeeHandler;
use crate::{
    activation_handler::ActivationType,
    base_fee::{BaseFeeEnumReader, BorshBaseFeeSerde, PodAlignedBaseFeeSerde},
    constants::{
        fee::{
            get_max_fee_bps, get_max_fee_numerator, CURRENT_POOL_VERSION, FEE_DENOMINATOR,
            MIN_FEE_NUMERATOR,
        },
        MAX_RATE_LIMITER_DURATION_IN_SECONDS, MAX_RATE_LIMITER_DURATION_IN_SLOTS,
    },
    params::{
        fee_parameters::{to_numerator, BaseFeeParameters},
        swap::TradeDirection,
    },
    safe_math::SafeMath,
    state::{BaseFeeInfo, CollectFeeMode},
    u128x128_math::Rounding,
    utils_math::safe_mul_div_cast_u64,
    PoolError,
};
use anchor_lang::prelude::*;
use num::Integer;
use ruint::aliases::U256;

/// we denote reference_amount = x0, cliff_fee_numerator = c, fee_increment = i
/// if input_amount <= x0, then fee = input_amount * c
///
/// if input_amount > x0, then input_amount = x0 + (a * x0 + b)
/// if a < max_index
/// then fee = x0 * c + x0 * (c + i) + .... + x0 * (c + i*a) + b * (c + i * (a+1))
/// then fee = x0 * (c + c*a + i*a*(a+1)/2) + b * (c + i * (a+1))
///
/// if a >= max_index
/// if a = max_index + d, input_amount = x0 + max_index * x0 + (d * x0 + b)
/// then fee = x0 * (c + c*max_index + i*max_index*(max_index+1)/2) + (d * x0 + b) * MAX_FEE

#[derive(
    Copy, Clone, Debug, AnchorSerialize, AnchorDeserialize, InitSpace, Default, PartialEq, Eq,
)]
pub struct BorshFeeRateLimiter {
    pub cliff_fee_numerator: u64,
    pub fee_increment_bps: u16,
    pub max_limiter_duration: u32,
    pub max_fee_bps: u32,
    pub reference_amount: u64,
    // Must at offset 26 (without memory alignment padding)
    pub base_fee_mode: u8,
}
static_assertions::const_assert_eq!(
    BaseFeeParameters::INIT_SPACE,
    BorshFeeRateLimiter::INIT_SPACE
);

impl BorshBaseFeeSerde for BorshFeeRateLimiter {
    fn to_pod_aligned_bytes(&self) -> Result<[u8; BaseFeeInfo::INIT_SPACE]> {
        let pod_aligned_struct = PodAlignedFeeRateLimiter {
            cliff_fee_numerator: self.cliff_fee_numerator,
            base_fee_mode: self.base_fee_mode,
            fee_increment_bps: self.fee_increment_bps,
            max_limiter_duration: self.max_limiter_duration,
            max_fee_bps: self.max_fee_bps,
            reference_amount: self.reference_amount,
            ..Default::default()
        };
        let aligned_bytes = bytemuck::bytes_of(&pod_aligned_struct);
        // Shall not happen
        Ok(aligned_bytes
            .try_into()
            .map_err(|_| PoolError::UndeterminedError)?)
    }
}

#[account(zero_copy)]
#[derive(Default, Debug, InitSpace)]
pub struct PodAlignedFeeRateLimiter {
    pub cliff_fee_numerator: u64,
    pub base_fee_mode: u8,
    pub padding: [u8; 5],
    pub fee_increment_bps: u16,
    pub max_limiter_duration: u32,
    pub max_fee_bps: u32,
    pub reference_amount: u64,
}

static_assertions::const_assert_eq!(
    BaseFeeInfo::INIT_SPACE,
    PodAlignedFeeRateLimiter::INIT_SPACE
);

static_assertions::const_assert_eq!(
    BaseFeeInfo::BASE_FEE_MODE_OFFSET,
    std::mem::offset_of!(PodAlignedFeeRateLimiter, base_fee_mode)
);

impl PodAlignedBaseFeeSerde for PodAlignedFeeRateLimiter {
    fn to_borsh_bytes(&self) -> Result<[u8; BaseFeeParameters::INIT_SPACE]> {
        let borsh_struct = BorshFeeRateLimiter {
            cliff_fee_numerator: self.cliff_fee_numerator,
            fee_increment_bps: self.fee_increment_bps,
            max_limiter_duration: self.max_limiter_duration,
            max_fee_bps: self.max_fee_bps,
            reference_amount: self.reference_amount,
            base_fee_mode: self.base_fee_mode,
            ..Default::default()
        };
        let mut bytes = [0u8; BaseFeeParameters::INIT_SPACE];
        // Shall not happen
        borsh::to_writer(&mut bytes[..], &borsh_struct)
            .map_err(|_| PoolError::UndeterminedError)?;
        Ok(bytes)
    }
}

impl PodAlignedFeeRateLimiter {
    fn is_zero_rate_limiter(&self) -> bool {
        self.reference_amount == 0
            && self.max_limiter_duration == 0
            && self.max_fee_bps == 0
            && self.fee_increment_bps == 0
    }

    fn is_non_zero_rate_limiter(&self) -> bool {
        self.reference_amount != 0
            && self.max_limiter_duration != 0
            && self.max_fee_bps != 0
            && self.fee_increment_bps != 0
    }

    pub fn get_max_index(&self) -> Result<u64> {
        let max_fee_numerator = to_numerator(self.max_fee_bps.into(), FEE_DENOMINATOR.into())?;
        let delta_numerator = max_fee_numerator.safe_sub(self.cliff_fee_numerator)?;
        let fee_increment_numerator =
            to_numerator(self.fee_increment_bps.into(), FEE_DENOMINATOR.into())?;
        let max_index = delta_numerator.safe_div(fee_increment_numerator)?;
        Ok(max_index)
    }

    // export function for testing
    pub fn get_fee_numerator_from_included_fee_amount(&self, input_amount: u64) -> Result<u64> {
        let fee_numerator = if input_amount <= self.reference_amount {
            self.cliff_fee_numerator
        } else {
            let max_fee_numerator = to_numerator(self.max_fee_bps.into(), FEE_DENOMINATOR.into())?;

            let c = U256::from(self.cliff_fee_numerator);
            let (a, b) = input_amount
                .safe_sub(self.reference_amount)?
                .div_rem(&self.reference_amount);
            let a = U256::from(a);
            let b = U256::from(b);
            let max_index = U256::from(self.get_max_index()?);
            let i = U256::from(to_numerator(
                self.fee_increment_bps.into(),
                FEE_DENOMINATOR.into(),
            )?);
            let x0 = U256::from(self.reference_amount);
            let one = U256::ONE;
            let two = U256::from(2);
            // because we all calculate in U256, so it is safe to avoid safe math
            let trading_fee_numerator = if a < max_index {
                let numerator_1 = c + c * a + i * a * (a + one) / two;
                let numerator_2 = c + i * (a + one);
                let first_fee = x0 * numerator_1;
                let second_fee = b * numerator_2;
                first_fee + second_fee
            } else {
                let numerator_1 = c + c * max_index + i * max_index * (max_index + one) / two;
                let numerator_2 = U256::from(max_fee_numerator);
                let first_fee = x0 * numerator_1;

                let d = a - max_index;
                let left_amount = d * x0 + b;
                let second_fee = left_amount * numerator_2;
                first_fee + second_fee
            };

            let denominator = U256::from(FEE_DENOMINATOR);
            let trading_fee = (trading_fee_numerator + denominator - one) / denominator;
            let trading_fee = trading_fee
                .try_into()
                .map_err(|_| PoolError::TypeCastFailed)?;

            // reverse to fee numerator
            // input_amount * numerator / FEE_DENOMINATOR = trading_fee
            // then numerator = trading_fee * FEE_DENOMINATOR / input_amount
            let fee_numerator =
                safe_mul_div_cast_u64(trading_fee, FEE_DENOMINATOR, input_amount, Rounding::Up)?;
            fee_numerator
        };

        Ok(fee_numerator)
    }
}

impl BaseFeeHandler for PodAlignedFeeRateLimiter {
    fn validate(
        &self,
        collect_fee_mode: CollectFeeMode,
        activation_type: ActivationType,
    ) -> Result<()> {
        // can only be applied in OnlyB collect fee mode
        require!(
            collect_fee_mode == CollectFeeMode::OnlyB,
            PoolError::InvalidFeeRateLimiter
        );
        let max_fee_numerator_from_bps =
            to_numerator(self.max_fee_bps.into(), FEE_DENOMINATOR.into())?;

        require!(
            self.cliff_fee_numerator >= MIN_FEE_NUMERATOR
                && self.cliff_fee_numerator <= max_fee_numerator_from_bps,
            PoolError::InvalidFeeRateLimiter
        );

        if self.is_zero_rate_limiter() {
            return Ok(());
        }

        require!(
            self.is_non_zero_rate_limiter(),
            PoolError::InvalidFeeRateLimiter
        );

        let max_limiter_duration = match activation_type {
            ActivationType::Slot => MAX_RATE_LIMITER_DURATION_IN_SLOTS,
            ActivationType::Timestamp => MAX_RATE_LIMITER_DURATION_IN_SECONDS,
        };

        require!(
            self.max_limiter_duration <= max_limiter_duration,
            PoolError::InvalidFeeRateLimiter
        );

        let fee_increment_numerator =
            to_numerator(self.fee_increment_bps.into(), FEE_DENOMINATOR.into())?;
        require!(
            fee_increment_numerator < FEE_DENOMINATOR,
            PoolError::InvalidFeeRateLimiter
        );

        let max_fee_bps_u64 =
            u64::try_from(self.max_fee_bps).map_err(|_| PoolError::TypeCastFailed)?;
        require!(
            max_fee_bps_u64 <= get_max_fee_bps(CURRENT_POOL_VERSION)?,
            PoolError::InvalidFeeRateLimiter
        );

        // validate max fee (more amount, then more fee)
        let min_fee_numerator = self.get_fee_numerator_from_included_fee_amount(0)?;
        let max_fee_numerator = self.get_fee_numerator_from_included_fee_amount(u64::MAX)?;
        require!(
            min_fee_numerator >= MIN_FEE_NUMERATOR
                && max_fee_numerator <= get_max_fee_numerator(CURRENT_POOL_VERSION)?,
            PoolError::InvalidFeeRateLimiter
        );

        Ok(())
    }

    fn get_base_fee_numerator_from_included_fee_amount(
        &self,
        _current_point: u64,
        _activation_point: u64,
        _trade_direction: TradeDirection,
        _included_fee_amount: u64,
        _init_sqrt_price: u128,
        _current_sqrt_price: u128,
    ) -> Result<u64> {
        Ok(self.cliff_fee_numerator)
    }

    fn get_base_fee_numerator_from_excluded_fee_amount(
        &self,
        _current_point: u64,
        _activation_point: u64,
        _trade_direction: TradeDirection,
        _excluded_fee_amount: u64,
        _init_sqrt_price: u128,
        _current_sqrt_price: u128,
    ) -> Result<u64> {
        Ok(self.cliff_fee_numerator)
    }

    fn validate_base_fee_is_static(
        &self,
        _current_point: u64,
        _activation_point: u64,
    ) -> Result<bool> {
        Ok(true)
    }

    fn get_min_fee_numerator(&self) -> Result<u64> {
        Ok(self.cliff_fee_numerator)
    }

    fn get_max_fee_numerator(&self) -> Result<u64> {
        Ok(self.cliff_fee_numerator)
    }
}
