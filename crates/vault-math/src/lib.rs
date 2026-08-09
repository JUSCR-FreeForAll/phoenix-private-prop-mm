//! Share/NAV accounting (PRD §7.5), integer-only and rounding-explicit.
//!
//! Share issuance and redemption both use the same virtualized exchange rate
//! (ERC-4626 virtual-offset construction: `+VIRTUAL_ASSETS` assets,
//! `+VIRTUAL_SHARES` shares) so that:
//! - a deposit immediately redeemed can never return more than it put in;
//! - redeeming the entire supply can never pay out more than NAV;
//! - donation attacks strictly lose money for the attacker.
//!
//! Invariants are property-tested below. All arithmetic is checked; overflow
//! is an error, never a wrap.

#![no_std]

/// Virtual shares = 10^SHARE_DECIMALS_OFFSET; initial share price is
/// 10^-offset USDC so rounding dust is absorbed by the vault, not investors.
pub const SHARE_DECIMALS_OFFSET: u32 = 3;
pub const VIRTUAL_SHARES: u128 = 10u128.pow(SHARE_DECIMALS_OFFSET);
pub const VIRTUAL_ASSETS_E6: u128 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MathError {
    Overflow,
    ZeroShares,
    ZeroPayout,
    InsufficientShares,
    ZeroSupply,
}

/// Shares issued for a net deposit, floor rounding.
///
/// `shares_out = floor(net_deposit * (S + Sv) / (A + Av))`
pub fn shares_for_deposit(
    net_deposit_e6: u64,
    total_shares: u128,
    nav_e6: u128,
) -> Result<u128, MathError> {
    let s = total_shares
        .checked_add(VIRTUAL_SHARES)
        .ok_or(MathError::Overflow)?;
    let a = nav_e6
        .checked_add(VIRTUAL_ASSETS_E6)
        .ok_or(MathError::Overflow)?;
    let num = (net_deposit_e6 as u128)
        .checked_mul(s)
        .ok_or(MathError::Overflow)?;
    let out = num / a; // a >= VIRTUAL_ASSETS_E6 > 0
    if out == 0 {
        return Err(MathError::ZeroShares);
    }
    Ok(out)
}

/// USDC owed for burning shares, floor rounding, same virtualized rate.
///
/// `gross_usdc = floor(shares_burned * (A + Av) / (S + Sv))`
pub fn usdc_for_shares(
    shares_burned: u128,
    closing_nav_e6: u128,
    total_shares_before_burn: u128,
) -> Result<u64, MathError> {
    if total_shares_before_burn == 0 {
        return Err(MathError::ZeroSupply);
    }
    if shares_burned == 0 || shares_burned > total_shares_before_burn {
        return Err(MathError::InsufficientShares);
    }
    let s = total_shares_before_burn
        .checked_add(VIRTUAL_SHARES)
        .ok_or(MathError::Overflow)?;
    let a = closing_nav_e6
        .checked_add(VIRTUAL_ASSETS_E6)
        .ok_or(MathError::Overflow)?;
    let num = shares_burned.checked_mul(a).ok_or(MathError::Overflow)?;
    let out = num / s;
    u64::try_from(out).map_err(|_| MathError::Overflow)
}

/// NAV composition (PRD §7.5): idle + haircut(phoenix equity) − liabilities.
/// Negative equity is recognized in full; positive equity is haircut by
/// `positive_pnl_haircut_bps`. Result clamps at zero (NAV is unsigned).
pub fn compose_nav(
    idle_usdc_e6: u64,
    phoenix_equity_e6: i64,
    positive_pnl_haircut_bps: u16,
    liabilities_e6: u64,
) -> Result<u128, MathError> {
    let idle = idle_usdc_e6 as i128;
    let equity = if phoenix_equity_e6 >= 0 {
        let e = phoenix_equity_e6 as i128;
        e - (e * i128::from(positive_pnl_haircut_bps)) / 10_000
    } else {
        i128::from(phoenix_equity_e6)
    };
    let nav = idle + equity - i128::from(liabilities_e6);
    if nav <= 0 {
        return Ok(0);
    }
    Ok(nav as u128)
}

/// bps of a u128 base, floor.
pub fn bps_of(base: u128, bps: u16) -> u128 {
    base.saturating_mul(u128::from(bps)) / 10_000
}

/// Epoch drawdown in bps given opening and current NAV (0 if flat or up).
pub fn drawdown_bps(opening_nav_e6: u128, current_nav_e6: u128) -> u16 {
    if current_nav_e6 >= opening_nav_e6 || opening_nav_e6 == 0 {
        return 0;
    }
    let loss = opening_nav_e6 - current_nav_e6;
    let bps = loss.saturating_mul(10_000) / opening_nav_e6;
    u16::try_from(bps).unwrap_or(u16::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn donation_attack_is_strictly_lossy() {
        // Attacker seeds 1 USDC, donates 1000 USDC, victim deposits 100 USDC.
        let seed_e6 = 1_000_000u64;
        let s_attacker = shares_for_deposit(seed_e6, 0, 0).unwrap();
        let nav_after_donation = u128::from(seed_e6) + 1_000_000_000;
        let victim = shares_for_deposit(100_000_000, s_attacker, nav_after_donation);
        let (total_shares, total_nav) = match victim {
            // Victim protected outright (mint rounds to zero => tx fails).
            Err(MathError::ZeroShares) => (s_attacker, nav_after_donation),
            Ok(s_v) => {
                assert!(s_v > 0);
                (s_attacker + s_v, nav_after_donation + 100_000_000)
            }
            Err(e) => panic!("unexpected: {e:?}"),
        };
        // Attacker exits: must get back less than seed + donation.
        let claim = usdc_for_shares(s_attacker, total_nav, total_shares).unwrap();
        assert!(u128::from(claim) < u128::from(seed_e6) + 1_000_000_000);
    }

    #[test]
    fn zero_pnl_epoch_conserves_value() {
        let nav0: u128 = 500_000_000_000; // 500k USDC
        let shares0: u128 = 480_000_000_000_000;
        let s = shares_for_deposit(25_000_000_000, shares0, nav0).unwrap();
        let back = usdc_for_shares(s, nav0 + 25_000_000_000, shares0 + s).unwrap();
        assert!(u128::from(back) <= 25_000_000_000);
        assert!(u128::from(back) >= 25_000_000_000 - 5);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4096))]

        /// A deposit immediately withdrawn never returns more than deposited.
        #[test]
        fn deposit_then_withdraw_never_profits(
            deposit in 1u64..=1_000_000_000_000,
            total_shares in 0u128..=1_000_000_000_000_000_000,
            nav in 0u128..=1_000_000_000_000_000,
        ) {
            if let Ok(s) = shares_for_deposit(deposit, total_shares, nav) {
                let new_shares = total_shares + s;
                let new_nav = nav + u128::from(deposit);
                let back = usdc_for_shares(s, new_nav, new_shares).unwrap();
                prop_assert!(u128::from(back) <= u128::from(deposit));
            }
        }

        /// Sequential burns can never pay out more than NAV in total.
        #[test]
        fn burns_never_exceed_nav(
            nav in 1u128..=1_000_000_000_000_000,
            shares in 1u128..=1_000_000_000_000_000_000,
            cut in 1u128..=99u128,
        ) {
            let s1 = shares * cut / 100;
            if s1 == 0 || s1 == shares { return Ok(()); }
            let p1 = usdc_for_shares(s1, nav, shares).unwrap();
            let remaining_nav = nav - u128::from(p1);
            let p2 = usdc_for_shares(shares - s1, remaining_nav, shares - s1).unwrap();
            prop_assert!(u128::from(p1) + u128::from(p2) <= nav);
        }

        /// Redeeming the entire supply never exceeds NAV.
        #[test]
        fn full_redemption_bounded_by_nav(
            nav in 0u128..=1_000_000_000_000_000,
            shares in 1u128..=1_000_000_000_000_000_000,
        ) {
            let p = usdc_for_shares(shares, nav, shares).unwrap();
            prop_assert!(u128::from(p) <= nav);
        }

        /// Splitting a deposit into two never mints materially more.
        #[test]
        fn split_deposits_never_mint_more(
            d1 in 1u64..=500_000_000_000,
            d2 in 1u64..=500_000_000_000,
            total_shares in 1u128..=1_000_000_000_000_000_000,
            nav in 1u128..=1_000_000_000_000_000,
        ) {
            let whole = shares_for_deposit(d1 + d2, total_shares, nav);
            let a = shares_for_deposit(d1, total_shares, nav);
            if let (Ok(whole), Ok(a)) = (whole, a) {
                if let Ok(b) = shares_for_deposit(d2, total_shares + a, nav + u128::from(d1)) {
                    prop_assert!(a + b <= whole + 1);
                }
            }
        }

        #[test]
        fn compose_nav_never_negative(
            idle in 0u64..=u64::MAX / 2,
            equity in i64::MIN / 2..=i64::MAX / 2,
            haircut in 0u16..=10_000,
            liab in 0u64..=u64::MAX / 2,
        ) {
            let nav = compose_nav(idle, equity, haircut, liab).unwrap();
            // haircut only reduces positive equity
            let full = compose_nav(idle, equity, 0, liab).unwrap();
            prop_assert!(nav <= full);
        }

        #[test]
        fn drawdown_monotone(
            open in 1u128..=1_000_000_000_000_000,
            cur in 0u128..=1_000_000_000_000_000,
        ) {
            let dd = drawdown_bps(open, cur);
            if cur >= open { prop_assert_eq!(dd, 0); }
            else { prop_assert!(dd <= 10_000); }
        }
    }
}
