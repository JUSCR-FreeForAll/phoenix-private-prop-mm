//! Price sources and the robust-median aggregation policy (PRD §8.3).
//!
//! v0 ships deterministic dev/test sources only (`static`, `jitter`, `file`).
//! Production market-data adapters (exchange WS feeds, aggregator APIs) are
//! deployment *configuration*, not code changes: they plug in as additional
//! [`Source`] variants sampled through the same [`aggregate`] policy, and the
//! wire format published on-chain does not change. `book:<orderbook>` is
//! intentionally not implemented — the Rise orderbook header carries no best
//! bid/ask, so there is no cheap mid to read; `feedfile:` is reserved.

use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use doppler_types::STATUS_DEGRADED_FOR_TRADING;
use serde::Deserialize;

/// Dispersion above this fraction of the median (in bps) marks the payload
/// degraded for trading (PRD §8.3).
pub const DEGRADED_DISPERSION_BPS: u128 = 50;

/// Period of the deterministic jitter sine wobble, in publish ticks.
const JITTER_PERIOD_TICKS: u64 = 64;

/// One price observation from a healthy source.
///
/// `half_spread_e6` is half the source's displayed bid/ask spread; the v0
/// synthetic sources have no book, so they report zero and confidence is
/// driven purely by cross-source dispersion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observation {
    pub price_e6: u64,
    pub half_spread_e6: u64,
}

/// A configured price source (one element of the `--source` list).
#[derive(Debug, Clone)]
pub enum Source {
    /// `static:<price_e6>` — fixed price.
    Static { price_e6: u64 },
    /// `jitter:<price_e6>:<bps>` — deterministic sine wobble of amplitude
    /// `bps` around the base price. No RNG: the value depends only on the
    /// tick index, so runs are reproducible.
    Jitter { base_e6: u64, amplitude_bps: u32 },
    /// `file:<path>` — JSON `{"price_e6": u64}`, re-read on every tick.
    File { path: PathBuf },
}

#[derive(Deserialize)]
struct FilePrice {
    price_e6: u64,
}

impl Source {
    /// Parse a comma-separated `--source` list.
    pub fn parse_list(spec: &str) -> Result<Vec<Self>> {
        let sources = spec
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(Self::parse)
            .collect::<Result<Vec<_>>>()?;
        if sources.is_empty() {
            bail!("--source must configure at least one source");
        }
        Ok(sources)
    }

    /// Parse a single source spec.
    pub fn parse(spec: &str) -> Result<Self> {
        let (kind, rest) = spec.split_once(':').unwrap_or((spec, ""));
        match kind {
            "static" => {
                let price_e6 = rest
                    .parse()
                    .with_context(|| format!("static spec `{spec}`: expected static:<price_e6>"))?;
                Ok(Self::Static { price_e6 })
            }
            "jitter" => {
                let (base, bps) = rest
                    .split_once(':')
                    .with_context(|| format!("jitter spec `{spec}`: expected jitter:<price_e6>:<bps>"))?;
                Ok(Self::Jitter {
                    base_e6: base
                        .parse()
                        .with_context(|| format!("jitter spec `{spec}`: bad price_e6"))?,
                    amplitude_bps: bps
                        .parse()
                        .with_context(|| format!("jitter spec `{spec}`: bad bps"))?,
                })
            }
            "file" => {
                if rest.is_empty() {
                    bail!("file spec `{spec}`: expected file:<path>");
                }
                Ok(Self::File {
                    path: PathBuf::from(rest),
                })
            }
            "book" => bail!(
                "book:<orderbook> is not implemented in v0: the Rise orderbook header \
                 exposes no best bid/ask, so there is no reliable mid to sample; \
                 production sources are deployment configuration (PRD §8.3)"
            ),
            "feedfile" => bail!("feedfile:<path> is reserved and not implemented in v0"),
            other => bail!(
                "unknown source kind `{other}` in `{spec}`; supported: \
                 static:<price_e6>, jitter:<price_e6>:<bps>, file:<path>"
            ),
        }
    }

    /// Short label for logging (never contains secrets or file contents).
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Static { .. } => "static",
            Self::Jitter { .. } => "jitter",
            Self::File { .. } => "file",
        }
    }

    /// Sample the source at publish tick `tick`. `file:` re-reads the file
    /// each call; an unreadable/invalid file makes the source unhealthy for
    /// this tick only.
    pub fn sample(&self, tick: u64) -> Result<Observation> {
        let price_e6 = match self {
            Self::Static { price_e6 } => *price_e6,
            Self::Jitter {
                base_e6,
                amplitude_bps,
            } => jitter_price(*base_e6, *amplitude_bps, tick),
            Self::File { path } => {
                let bytes = std::fs::read(path)
                    .with_context(|| format!("read price file {}", path.display()))?;
                let parsed: FilePrice = serde_json::from_slice(&bytes)
                    .with_context(|| format!("parse price file {}", path.display()))?;
                parsed.price_e6
            }
        };
        Ok(Observation {
            price_e6,
            half_spread_e6: 0,
        })
    }
}

/// Deterministic sine wobble: `base * (1 + bps/10_000 * sin(2π·tick/period))`.
fn jitter_price(base_e6: u64, amplitude_bps: u32, tick: u64) -> u64 {
    let phase = (tick % JITTER_PERIOD_TICKS) as f64 / JITTER_PERIOD_TICKS as f64;
    let scale = 1.0 + f64::from(amplitude_bps) / 10_000.0 * (phase * std::f64::consts::TAU).sin();
    (base_e6 as f64 * scale).round().max(0.0) as u64
}

/// Aggregated payload fields computed by the PRD §8.3 robust-median policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Aggregate {
    pub price_e6: u64,
    pub confidence_e6: u64,
    pub source_count: u8,
    pub status_flags: u8,
}

/// Robust-median aggregation (PRD §8.3).
///
/// * price = median of the healthy observations (mean of the two middle
///   values for an even count);
/// * confidence = `max(half_spread, dispersion)` where dispersion is the
///   maximum absolute deviation of any healthy source from the median;
/// * `STATUS_DEGRADED_FOR_TRADING` when fewer than 2 sources are healthy
///   while at least 2 are configured, or when dispersion exceeds
///   [`DEGRADED_DISPERSION_BPS`] of the median;
/// * single-source mode is allowed (`configured == 1`): `source_count = 1`,
///   confidence 0, no degradation flag.
///
/// Returns `None` when no source is healthy — there is nothing safe to
/// publish.
pub fn aggregate(healthy: &[Observation], configured: usize) -> Option<Aggregate> {
    if healthy.is_empty() {
        return None;
    }
    let mut prices: Vec<u64> = healthy.iter().map(|o| o.price_e6).collect();
    prices.sort_unstable();
    let n = prices.len();
    let median = if n % 2 == 1 {
        prices[n / 2]
    } else {
        u128::midpoint(u128::from(prices[n / 2 - 1]), u128::from(prices[n / 2])) as u64
    };
    let dispersion = prices.iter().map(|p| p.abs_diff(median)).max().unwrap_or(0);
    let half_spread = healthy.iter().map(|o| o.half_spread_e6).max().unwrap_or(0);

    let mut status_flags = 0u8;
    if configured >= 2 && n < 2 {
        status_flags |= STATUS_DEGRADED_FOR_TRADING;
    }
    if u128::from(dispersion) * 10_000 > u128::from(median) * DEGRADED_DISPERSION_BPS {
        status_flags |= STATUS_DEGRADED_FOR_TRADING;
    }

    Some(Aggregate {
        price_e6: median,
        confidence_e6: dispersion.max(half_spread),
        source_count: n.min(usize::from(u8::MAX)) as u8,
        status_flags,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs(price_e6: u64) -> Observation {
        Observation {
            price_e6,
            half_spread_e6: 0,
        }
    }

    #[test]
    fn parses_source_specs() {
        let list = Source::parse_list("static:150000000, jitter:150000000:20 ,file:/tmp/p.json")
            .expect("valid list");
        assert_eq!(list.len(), 3);
        assert!(matches!(
            list[0],
            Source::Static {
                price_e6: 150_000_000
            }
        ));
        assert!(matches!(
            list[1],
            Source::Jitter {
                base_e6: 150_000_000,
                amplitude_bps: 20
            }
        ));
        assert!(matches!(list[2], Source::File { .. }));

        assert!(Source::parse("static:abc").is_err());
        assert!(Source::parse("jitter:150").is_err());
        assert!(Source::parse("book:SomePubkey").is_err());
        assert!(Source::parse("feedfile:/tmp/x").is_err());
        assert!(Source::parse("wat:1").is_err());
        assert!(Source::parse_list(" , ").is_err());
    }

    #[test]
    fn static_source_is_constant() {
        let s = Source::Static { price_e6: 42 };
        assert_eq!(s.sample(0).unwrap().price_e6, 42);
        assert_eq!(s.sample(999).unwrap().price_e6, 42);
    }

    #[test]
    fn jitter_is_deterministic_and_bounded() {
        let base = 150_000_000u64;
        let bps = 20u32;
        let s = Source::Jitter {
            base_e6: base,
            amplitude_bps: bps,
        };
        // sin(0) == 0 → tick 0 is exactly the base price.
        assert_eq!(s.sample(0).unwrap().price_e6, base);
        let bound = u64::from(bps) * base / 10_000 + 1; // +1 for rounding
        for tick in 0..200 {
            let a = s.sample(tick).unwrap().price_e6;
            let b = s.sample(tick).unwrap().price_e6;
            assert_eq!(a, b, "same tick must give same price");
            assert!(a.abs_diff(base) <= bound, "tick {tick}: {a} out of band");
        }
        // The wobble actually moves the price.
        assert_ne!(s.sample(JITTER_PERIOD_TICKS / 4).unwrap().price_e6, base);
    }

    #[test]
    fn file_source_rereads_each_tick() {
        let path = std::env::temp_dir().join(format!(
            "oracle-publisher-file-source-{}.json",
            std::process::id()
        ));
        std::fs::write(&path, r#"{"price_e6": 151000000}"#).unwrap();
        let s = Source::File { path: path.clone() };
        assert_eq!(s.sample(0).unwrap().price_e6, 151_000_000);
        std::fs::write(&path, r#"{"price_e6": 152000000}"#).unwrap();
        assert_eq!(s.sample(1).unwrap().price_e6, 152_000_000);
        std::fs::remove_file(&path).unwrap();
        assert!(s.sample(2).is_err(), "missing file is unhealthy");
    }

    #[test]
    fn aggregate_single_source() {
        let a = aggregate(&[obs(150_000_000)], 1).unwrap();
        assert_eq!(a.price_e6, 150_000_000);
        assert_eq!(a.confidence_e6, 0);
        assert_eq!(a.source_count, 1);
        assert_eq!(a.status_flags, 0, "single-source mode is not degraded");
    }

    #[test]
    fn aggregate_median_and_dispersion() {
        // Odd count: middle value; dispersion = max |p - median|.
        let a = aggregate(&[obs(149_000_000), obs(150_000_000), obs(150_200_000)], 3).unwrap();
        assert_eq!(a.price_e6, 150_000_000);
        assert_eq!(a.confidence_e6, 1_000_000);
        assert_eq!(a.source_count, 3);
        // 1_000_000 / 150_000_000 ≈ 66 bps > 50 bps → degraded.
        assert_eq!(a.status_flags, STATUS_DEGRADED_FOR_TRADING);

        // Even count: mean of the two middle values.
        let b = aggregate(&[obs(100), obs(200), obs(300), obs(400)], 4).unwrap();
        assert_eq!(b.price_e6, 250);
    }

    #[test]
    fn aggregate_tight_sources_not_degraded() {
        // 20 bps of 150 USDC is 0.30 USDC; keep dispersion below 50 bps.
        let a = aggregate(
            &[obs(150_000_000), obs(150_300_000), obs(149_900_000)],
            3,
        )
        .unwrap();
        assert_eq!(a.price_e6, 150_000_000);
        assert_eq!(a.confidence_e6, 300_000);
        assert_eq!(a.status_flags, 0);
    }

    #[test]
    fn aggregate_flags_source_loss() {
        // 3 configured, 1 healthy → degraded even with zero dispersion.
        let a = aggregate(&[obs(150_000_000)], 3).unwrap();
        assert_eq!(a.status_flags, STATUS_DEGRADED_FOR_TRADING);
        assert_eq!(a.source_count, 1);
        // 0 healthy → nothing to publish.
        assert!(aggregate(&[], 3).is_none());
    }

    #[test]
    fn confidence_takes_max_of_spread_and_dispersion() {
        let a = aggregate(
            &[
                Observation {
                    price_e6: 150_000_000,
                    half_spread_e6: 500_000,
                },
                Observation {
                    price_e6: 150_100_000,
                    half_spread_e6: 0,
                },
            ],
            2,
        )
        .unwrap();
        // dispersion = 50_000 (median = 150_050_000), half-spread = 500_000.
        assert_eq!(a.confidence_e6, 500_000);
    }
}
