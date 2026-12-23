// Pure treasury logic: makes no EVM calls and is host-testable.
use alloy_primitives::U256;

/// Result of reading the active strategy balance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BalanceRead {
    /// No strategy is configured.
    NoStrategy,
    /// The strategy reported a valid balance.
    Measured(U256),
    /// The read failed or returned a short/invalid result.
    Unavailable,
}

impl BalanceRead {
    /// Decodes the return data of a strategy `balanceOf` call (`None`: the call
    /// reverted). A failed or short read is never treated as zero.
    pub fn from_return(data: Option<&[u8]>) -> Self {
        match data {
            Some(out) if out.len() >= 32 => Self::Measured(U256::from_be_slice(&out[..32])),
            _ => Self::Unavailable,
        }
    }
}

const BALANCE_UNAVAILABLE: &[u8] = b"strategy_balance_unavailable";

/// Amount that fully drains the strategy. Needs a readable balance.
pub fn drain_amount(read: BalanceRead) -> Result<U256, &'static [u8]> {
    match read {
        BalanceRead::Measured(balance) => Ok(balance),
        BalanceRead::NoStrategy => Ok(U256::ZERO),
        BalanceRead::Unavailable => Err(BALANCE_UNAVAILABLE),
    }
}

/// An admin withdrawal must accrue first, so an unreadable balance rejects it.
pub fn require_readable(read: BalanceRead) -> Result<(), &'static [u8]> {
    drain_amount(read).map(|_| ())
}

/// Decodes the amount returned by a strategy `withdraw`. Short data is never zero.
pub fn decode_withdrawn(out: &[u8]) -> Result<U256, &'static [u8]> {
    if out.len() < 32 {
        return Err(b"strategy_withdraw_bad_return");
    }
    Ok(U256::from_be_slice(&out[..32]))
}

pub fn deployed_after_withdraw(deployed: U256, received: U256) -> U256 {
    deployed.saturating_sub(received)
}

/// The strategy can only be replaced once nothing is left in it.
pub fn validate_strategy_change(deployed: U256, read: BalanceRead) -> Result<(), &'static [u8]> {
    let holds_balance = matches!(read, BalanceRead::Measured(balance) if !balance.is_zero());
    if !deployed.is_zero() || holds_balance {
        return Err(b"strategy_has_funds");
    }
    Ok(())
}

/// Total assets once the deployed amount of a dropped strategy is recorded as lost.
pub fn write_off(total_assets: U256, deployed: U256) -> U256 {
    total_assets.saturating_sub(deployed)
}

/// A strategy deposit counts only if both balance reads worked and it grew.
pub fn validate_credit(before: BalanceRead, after: BalanceRead) -> Result<(), &'static [u8]> {
    match (before, after) {
        (BalanceRead::Measured(before), BalanceRead::Measured(after)) if after > before => Ok(()),
        (BalanceRead::Measured(_), BalanceRead::Measured(_)) => Err(b"strategy_not_credited"),
        _ => Err(BALANCE_UNAVAILABLE),
    }
}

/// Direction and size of the accounting change recognised by an accrual.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YieldDelta {
    None,
    Gain(U256),
    Loss(U256),
}

/// New accounting values after reconciling against the measured strategy balance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reconciled {
    pub total_assets: U256,
    pub deployed: U256,
    pub delta: YieldDelta,
}

/// Reconciles total assets against the measured strategy balance, in both directions.
/// `deployed` becomes the measured value; shares are never touched.
pub fn reconcile(total_assets: U256, deployed: U256, measured: U256) -> Reconciled {
    if measured > deployed {
        let gain = measured - deployed;
        Reconciled {
            total_assets: total_assets.saturating_add(gain),
            deployed: measured,
            delta: YieldDelta::Gain(gain),
        }
    } else if measured < deployed {
        let loss = deployed - measured;
        Reconciled {
            total_assets: total_assets.saturating_sub(loss),
            deployed: measured,
            delta: YieldDelta::Loss(loss),
        }
    } else {
        Reconciled {
            total_assets,
            deployed,
            delta: YieldDelta::None,
        }
    }
}

/// Accrual policy: skipped (`None`) when there is no strategy or the read failed,
/// so the previous accounting and share price are kept.
pub fn accrue(total_assets: U256, deployed: U256, read: BalanceRead) -> Option<Reconciled> {
    match read {
        BalanceRead::Measured(measured) => Some(reconcile(total_assets, deployed, measured)),
        BalanceRead::NoStrategy | BalanceRead::Unavailable => None,
    }
}

/// Shares minted for a deposit: 1:1 only when no shares exist, otherwise
/// `assets * total_shares / total_assets` rounded down.
pub fn shares_for_deposit(
    assets: U256,
    total_assets: U256,
    total_shares: U256,
) -> Result<U256, &'static [u8]> {
    if total_shares.is_zero() {
        return Ok(assets);
    }
    if total_assets.is_zero() {
        return Err(b"zero_share_price");
    }
    let shares = assets
        .checked_mul(total_shares)
        .ok_or(&b"math_overflow"[..])?
        / total_assets;
    if shares.is_zero() {
        return Err(b"zero_shares_minted");
    }
    Ok(shares)
}

/// Assets paid for a redeem: `shares * total_assets / total_shares` rounded down.
pub fn assets_for_redeem(
    shares: U256,
    total_assets: U256,
    total_shares: U256,
) -> Result<U256, &'static [u8]> {
    if total_shares.is_zero() {
        return Ok(U256::ZERO);
    }
    let product = shares.checked_mul(total_assets);
    Ok(product.ok_or(&b"math_overflow"[..])? / total_shares)
}

/// USDC que falta retirar de la estrategia para cubrir un monto a pagar.
pub fn withdraw_shortfall(assets: U256, idle: U256) -> U256 {
    assets.saturating_sub(idle)
}

/// Valida un monto a desplegar en la estrategia contra el saldo inactivo.
pub fn validate_deploy_amount(amount: U256, idle: U256) -> Result<(), &'static [u8]> {
    if amount.is_zero() {
        return Err(b"zero_amount");
    }
    if amount > idle {
        return Err(b"insufficient_idle");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::U256;

    fn u(v: u64) -> U256 {
        U256::from(v)
    }

    #[test]
    fn shortfall_computed_when_idle_insufficient() {
        assert_eq!(withdraw_shortfall(u(150), u(100)), u(50));
    }

    #[test]
    fn shortfall_zero_when_idle_sufficient() {
        assert_eq!(withdraw_shortfall(u(80), u(100)), U256::ZERO);
    }

    #[test]
    fn shortfall_equal_when_no_idle() {
        assert_eq!(withdraw_shortfall(u(60), U256::ZERO), u(60));
    }

    #[test]
    fn deploy_amount_zero_rejected() {
        assert!(validate_deploy_amount(U256::ZERO, u(100)).is_err());
    }

    #[test]
    fn deploy_amount_above_idle_rejected() {
        assert!(validate_deploy_amount(u(101), u(100)).is_err());
    }

    #[test]
    fn deploy_amount_ok() {
        assert!(validate_deploy_amount(u(50), u(100)).is_ok());
    }

    #[test]
    fn reconcile_gain() {
        let r = reconcile(u(100), u(100), u(110));
        assert_eq!(r.total_assets, u(110));
        assert_eq!(r.deployed, u(110));
        assert_eq!(r.delta, YieldDelta::Gain(u(10)));
    }

    #[test]
    fn reconcile_loss() {
        let r = reconcile(u(100), u(100), u(95));
        assert_eq!(r.total_assets, u(95));
        assert_eq!(r.deployed, u(95));
        assert_eq!(r.delta, YieldDelta::Loss(u(5)));
    }

    #[test]
    fn reconcile_equal() {
        let r = reconcile(u(100), u(100), u(100));
        assert_eq!(r.total_assets, u(100));
        assert_eq!(r.deployed, u(100));
        assert_eq!(r.delta, YieldDelta::None);
    }

    #[test]
    fn reconcile_loss_above_total_saturates_to_zero() {
        let r = reconcile(u(3), u(100), u(90));
        assert_eq!(r.total_assets, U256::ZERO);
        assert_eq!(r.deployed, u(90));
        assert_eq!(r.delta, YieldDelta::Loss(u(10)));
    }

    #[test]
    fn accrue_skips_without_strategy() {
        assert_eq!(accrue(u(100), u(100), BalanceRead::NoStrategy), None);
    }

    #[test]
    fn accrue_skips_when_read_unavailable() {
        assert_eq!(accrue(u(100), u(100), BalanceRead::Unavailable), None);
    }

    #[test]
    fn accrue_reconciles_when_measured() {
        let r = accrue(u(100), u(100), BalanceRead::Measured(u(110))).unwrap();
        assert_eq!(r.delta, YieldDelta::Gain(u(10)));
        assert_eq!(r.total_assets, u(110));
    }

    #[test]
    fn shares_one_to_one_when_no_shares() {
        assert_eq!(
            shares_for_deposit(u(100), U256::ZERO, U256::ZERO),
            Ok(u(100))
        );
    }

    #[test]
    fn shares_one_to_one_ignores_assets_when_no_shares() {
        assert_eq!(shares_for_deposit(u(100), u(7), U256::ZERO), Ok(u(100)));
    }

    #[test]
    fn shares_fair_split_after_yield() {
        // 100 deposited at 110 assets / 100 shares (6 decimals).
        let r = shares_for_deposit(u(100_000_000), u(110_000_000), u(100_000_000));
        assert_eq!(r, Ok(u(90_909_090)));
    }

    #[test]
    fn shares_reject_zero_share_price() {
        assert_eq!(
            shares_for_deposit(u(100), U256::ZERO, u(50)),
            Err(&b"zero_share_price"[..])
        );
    }

    #[test]
    fn shares_reject_zero_minted() {
        assert_eq!(
            shares_for_deposit(u(1), u(1000), u(100)),
            Err(&b"zero_shares_minted"[..])
        );
    }

    #[test]
    fn redeem_floors() {
        assert_eq!(assets_for_redeem(u(1), u(10), u(3)), Ok(u(3)));
    }

    #[test]
    fn redeem_after_loss() {
        assert_eq!(assets_for_redeem(u(100), u(95), u(100)), Ok(u(95)));
    }

    #[test]
    fn redeem_zero_assets_after_total_loss() {
        assert_eq!(assets_for_redeem(u(10), U256::ZERO, u(10)), Ok(U256::ZERO));
    }

    #[test]
    fn redeem_zero_total_shares_is_zero() {
        assert_eq!(assets_for_redeem(u(10), u(5), U256::ZERO), Ok(U256::ZERO));
    }

    #[test]
    fn failed_call_is_unavailable_not_zero() {
        assert_eq!(BalanceRead::from_return(None), BalanceRead::Unavailable);
    }

    #[test]
    fn short_return_data_is_unavailable_not_zero() {
        assert_eq!(
            BalanceRead::from_return(Some(&[0u8; 31])),
            BalanceRead::Unavailable
        );
        assert_eq!(
            BalanceRead::from_return(Some(&[])),
            BalanceRead::Unavailable
        );
    }

    #[test]
    fn full_word_is_measured() {
        let word = u(110).to_be_bytes::<32>();
        assert_eq!(
            BalanceRead::from_return(Some(&word)),
            BalanceRead::Measured(u(110))
        );
    }

    #[test]
    fn drain_requires_a_measured_balance() {
        assert_eq!(
            drain_amount(BalanceRead::Unavailable),
            Err(&b"strategy_balance_unavailable"[..])
        );
        assert_eq!(drain_amount(BalanceRead::Measured(u(110))), Ok(u(110)));
        assert_eq!(drain_amount(BalanceRead::NoStrategy), Ok(U256::ZERO));
    }

    #[test]
    fn partial_withdraw_needs_a_readable_balance() {
        // Without a balance nothing can be accrued first, whatever the amount.
        assert_eq!(
            require_readable(BalanceRead::Unavailable),
            Err(&b"strategy_balance_unavailable"[..])
        );
        assert_eq!(require_readable(BalanceRead::Measured(u(80))), Ok(()));
        assert_eq!(require_readable(BalanceRead::NoStrategy), Ok(()));
    }

    #[test]
    fn short_withdraw_return_data_is_an_error_not_zero() {
        let bad = Err(&b"strategy_withdraw_bad_return"[..]);
        assert_eq!(decode_withdrawn(&[]), bad);
        assert_eq!(decode_withdrawn(&[0u8; 31]), bad);
        assert_eq!(decode_withdrawn(&u(50).to_be_bytes::<32>()), Ok(u(50)));
    }

    #[test]
    fn partial_withdraw_after_gain_or_loss() {
        for (measured, total) in [(110, 110), (80, 80)] {
            let r = reconcile(u(100), u(100), u(measured));
            assert_eq!(r.total_assets, u(total));
            assert_eq!(deployed_after_withdraw(r.deployed, u(50)), u(measured - 50));
        }
    }

    #[test]
    fn withdraw_all_after_loss_leaves_nothing_deployed() {
        let read = BalanceRead::Measured(u(80));
        let all = drain_amount(read).unwrap();
        let r = accrue(u(100), u(100), read).unwrap();
        assert_eq!(r.total_assets, u(80));
        assert_eq!(deployed_after_withdraw(r.deployed, all), U256::ZERO);
    }

    #[test]
    fn strategy_change_rejected_while_funds_remain() {
        let has_funds = Err(&b"strategy_has_funds"[..]);
        let measured = |v| BalanceRead::Measured(u(v));
        assert_eq!(validate_strategy_change(u(100), measured(110)), has_funds);
        assert_eq!(validate_strategy_change(u(100), measured(0)), has_funds);
        assert_eq!(
            validate_strategy_change(u(100), BalanceRead::Unavailable),
            has_funds
        );
        assert_eq!(validate_strategy_change(U256::ZERO, measured(1)), has_funds);
    }

    #[test]
    fn strategy_change_allowed_when_nothing_is_left() {
        for read in [
            BalanceRead::Measured(U256::ZERO),
            BalanceRead::NoStrategy,
            BalanceRead::Unavailable,
        ] {
            assert_eq!(validate_strategy_change(U256::ZERO, read), Ok(()));
        }
    }

    #[test]
    fn dropping_a_strategy_writes_off_what_was_deployed() {
        assert_eq!(write_off(u(130), u(100)), u(30));
        assert_eq!(write_off(u(90), u(100)), U256::ZERO);
    }

    #[test]
    fn deploy_credit_needs_both_reads() {
        let unavailable = Err(&b"strategy_balance_unavailable"[..]);
        let read = |v| BalanceRead::Measured(u(v));
        assert_eq!(
            validate_credit(BalanceRead::Unavailable, read(10)),
            unavailable
        );
        assert_eq!(
            validate_credit(read(10), BalanceRead::Unavailable),
            unavailable
        );
        assert_eq!(
            validate_credit(read(10), read(10)),
            Err(&b"strategy_not_credited"[..])
        );
        assert_eq!(validate_credit(read(10), read(20)), Ok(()));
    }

    #[test]
    fn shares_reject_overflow_instead_of_saturating() {
        assert_eq!(
            shares_for_deposit(U256::MAX, u(3), u(2)),
            Err(&b"math_overflow"[..])
        );
    }

    #[test]
    fn redeem_rejects_overflow_instead_of_saturating() {
        assert_eq!(
            assets_for_redeem(U256::MAX, u(2), U256::MAX),
            Err(&b"math_overflow"[..])
        );
    }

    #[test]
    fn earlier_depositor_keeps_the_yield_and_price_never_drops() {
        // S2 / SDD 7.2 example: A deposits 100, +10 yield, B deposits 100.
        let price = |assets: U256, shares: U256| assets * u(1_000_000) / shares;
        let a = shares_for_deposit(u(100_000_000), U256::ZERO, U256::ZERO).unwrap();
        let r = reconcile(u(100_000_000), u(100_000_000), u(110_000_000));
        let b = shares_for_deposit(u(100_000_000), r.total_assets, a).unwrap();
        let (total, shares) = (r.total_assets + u(100_000_000), a + b);
        assert!(price(total, shares) >= price(r.total_assets, a));
        let paid_a = assets_for_redeem(a, total, shares).unwrap();
        assert!(price(total - paid_a, b) >= price(total, shares));
        let paid_b = assets_for_redeem(b, total - paid_a, b).unwrap();
        // Floor rounding leaves at most dust in favour of the later redeemer.
        assert!(paid_a >= u(109_999_999) && paid_a <= u(110_000_000));
        assert!(paid_b >= u(99_999_999) && paid_b <= u(100_000_001));
        assert_eq!(paid_a + paid_b, total);
    }
}
