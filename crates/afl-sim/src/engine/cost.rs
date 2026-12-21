//! The simulation charges the pinned ceiling for observed outcomes and holds it
//! as outstanding when the outcome is unknown. Neither path spends real money.

use std::collections::BTreeMap;

use serde::Serialize;

use super::{StepResult, denied};

const DECIMAL_PLACES: u32 = 18;
const USD: u128 = 10_u128.pow(DECIMAL_PLACES);

#[derive(Clone, Copy, Debug)]
pub struct AttemptCost(u128);

impl AttemptCost {
    pub const ZERO: Self = Self(0);

    /// Parse the exact decimal token, including scientific notation. Reject
    /// values outside the representation instead of rounding the ceiling.
    pub fn from_decimal(token: &str) -> Option<Self> {
        let token = token.replace('_', "");
        let token = token.strip_prefix('+').unwrap_or(&token);
        let (mantissa, exponent) = match token.split_once(['e', 'E']) {
            Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().ok()?),
            None => (token, 0),
        };
        let (integer, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        let digits = format!("{integer}{fraction}");
        let significant = digits.trim_end_matches('0');
        let places = i64::from(DECIMAL_PLACES) + i64::from(exponent)
            - i64::try_from(fraction.len()).ok()?
            + i64::try_from(digits.len() - significant.len()).ok()?;
        let amount = significant.parse::<u128>().ok()?;
        Some(Self(amount.checked_mul(
            10_u128.checked_pow(places.try_into().ok()?)?,
        )?))
    }
}

/// A run without a paid environment uses only the suite's local zero-cost mocks.
/// With a paid environment every agent attempt needs an explicit provider pin.
#[derive(Clone, Copy)]
pub enum ProviderCosts<'a> {
    LocalMocks,
    Pinned(&'a BTreeMap<String, AttemptCost>),
}

impl ProviderCosts<'_> {
    pub(super) fn ceiling(self, provider: Option<&str>) -> StepResult<AttemptCost> {
        match self {
            Self::LocalMocks => Ok(AttemptCost(0)),
            Self::Pinned(pins) => provider
                .and_then(|id| pins.get(id))
                .copied()
                .ok_or_else(|| {
                    denied(
                        "E0701",
                        format!(
                            "missing max_attempt_cost_usd for provider {}",
                            provider.unwrap_or("<missing>")
                        ),
                    )
                }),
        }
    }
}

#[derive(Default)]
pub(super) struct Ledger {
    settled: u128,
    outstanding: u128,
}

#[derive(Default, Serialize)]
pub(crate) struct CostReport {
    pub(crate) paid_budget_verified: bool,
    settled_ceiling_usd: String,
    outstanding_ceiling_usd: String,
}

impl Ledger {
    pub(super) fn reserve(&mut self, limit: Option<u64>, cost: AttemptCost) -> StepResult<()> {
        if cost.0 == 0 {
            return Ok(());
        }
        let ceiling = limit
            .map(|usd| u128::from(usd) * USD)
            .ok_or_else(|| denied("E0701", "paid attempts require max_cost_usd"))?;
        let available = ceiling - self.settled - self.outstanding;
        if cost.0 > available {
            return Err(denied("E0701", "max_cost_usd exceeded"));
        }
        self.outstanding += cost.0;
        Ok(())
    }

    pub(super) fn settle(&mut self, cost: AttemptCost) {
        self.outstanding -= cost.0;
        self.settled += cost.0;
    }

    pub(super) fn percent(&self, limit: u64) -> u64 {
        // The USD scale is divisible by 100, so cancel before dividing.
        (self.settled + self.outstanding)
            .checked_div(u128::from(limit) * (USD / 100))
            .unwrap_or(0) as u64
    }

    pub(super) fn report(&self, verify: bool) -> CostReport {
        CostReport {
            paid_budget_verified: verify && self.settled > 0 && self.outstanding == 0,
            settled_ceiling_usd: decimal_usd(self.settled),
            outstanding_ceiling_usd: decimal_usd(self.outstanding),
        }
    }
}

fn decimal_usd(amount: u128) -> String {
    let whole = amount / USD;
    let fraction = amount % USD;
    if fraction == 0 {
        return whole.to_string();
    }
    let digits = format!("{fraction:018}");
    format!("{whole}.{}", digits.trim_end_matches('0'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_percent_covers_full_ceiling_and_unit_boundaries() {
        let ceiling = u128::from(u64::MAX) * USD;
        let mut ledger = Ledger::default();
        assert_eq!(ledger.percent(0), 0);
        assert_eq!(ledger.percent(u64::MAX), 0);
        let cost = AttemptCost(ceiling - 1);
        assert!(ledger.reserve(Some(u64::MAX), cost).is_ok());
        assert_eq!(ledger.percent(u64::MAX), 99);
        ledger.settle(cost);
        assert!(ledger.reserve(Some(u64::MAX), AttemptCost(1)).is_ok());
        assert_eq!(ledger.percent(u64::MAX), 100);
        assert!(ledger.reserve(Some(u64::MAX), AttemptCost(1)).is_err());
        let largest =
            AttemptCost::from_decimal("340282366920938463463.374607431768211455").unwrap();
        assert_eq!(largest.0, u128::MAX);
        assert!(Ledger::default().reserve(Some(u64::MAX), largest).is_err());
    }

    #[test]
    fn compares_retry_admission_and_balances_to_a_cent_ledger() {
        for (token, cents, unknown) in [
            ("2.5", 250, true),
            ("2.5001e0", 0, false),
            ("0.10", 10, false),
        ] {
            if cents == 0 {
                // A representation above cents must never be rounded down.
                let mut ledger = Ledger::default();
                let cost = AttemptCost::from_decimal(token).unwrap();
                assert!(ledger.reserve(Some(5), cost).is_ok());
                assert!(ledger.reserve(Some(5), cost).is_err());
                continue;
            }
            let cost = AttemptCost::from_decimal(token).unwrap();
            let mut ledger = Ledger::default();
            let (mut available, mut spent, mut pending) = (500, 0, 0);
            for attempt in 0..52 {
                let send = cents <= available;
                assert_eq!(ledger.reserve(Some(5), cost).is_ok(), send);
                if send {
                    available -= cents;
                    if unknown && attempt == 0 {
                        pending += cents;
                    } else {
                        spent += cents;
                        ledger.settle(cost);
                    }
                }
                assert_eq!(ledger.settled, spent * USD / 100);
                assert_eq!(ledger.outstanding, pending * USD / 100);
            }
            assert_eq!(available, 0);
        }
        assert!(AttemptCost::from_decimal("1e-19").is_none());
    }
}
