//! Fixed-probability startup admission keyed by a caller-provided random source.
//!
//! No storage is involved: the decision is a pure function of the dimensions,
//! the probability, and the source, so it is stable across processes, runs,
//! platforms and Rust versions.

use crate::{ApplicationSession, SamplingStatus, protocol, registration, trace_weights};
use sha2::{Digest, Sha256};
use std::sync::Arc;

/// Domain separator for the selection hash; bump the version to reshuffle every pool.
const DOMAIN: &[u8] = b"dial9-sampling/startup-probability/v1";

/// Fixed-probability startup admission
///
/// Created with [`SamplingBuilder::startup_probability`](crate::SamplingBuilder::startup_probability).
/// Each process decides on its own, without storage, from a caller-provided
/// random source such as the instance id; see [`with_random_source`](Self::with_random_source).
#[derive(Clone, Debug)]
pub struct ProbabilitySampling {
    dimensions: Vec<(String, String)>,
    probability: f64,
}

impl ProbabilitySampling {
    pub(crate) fn new(dimensions: Vec<(String, String)>, probability: f64) -> Self {
        Self {
            dimensions,
            probability,
        }
    }

    /// Key the startup decision on `source`, for example the instance id.
    ///
    /// The source identifies the unit being sampled. It is hashed with SHA-256
    /// together with the dimensions, so the same source and dimensions always
    /// reach the same decision. Processes that share a source and dimensions are
    /// selected together: give several services on one instance a
    /// distinguishing dimension (such as the service name), and give several
    /// replicas of one service on one instance a per-process source (such as the
    /// container or task id), to sample them independently.
    ///
    /// Raising the probability only adds processes: every source selected at a
    /// lower probability stays selected.
    ///
    /// The bytes are hashed as given, including surrounding whitespace, so read
    /// the source the same way everywhere (for example, trim a trailing newline
    /// from a file you read the id from).
    ///
    /// A blank source (empty, or only whitespace, control or zero-width
    /// characters) is invalid configuration and disables sampling, because
    /// every process with a missing id would otherwise make the same decision.
    /// Bytes that are not UTF-8 are never blank. A probability of 0 or 1 needs
    /// no source; selecting everyone without one logs a warning.
    ///
    /// This is inert until [`ProbabilityStartup::start_application`] is called.
    pub fn with_random_source(&self, source: impl AsRef<[u8]>) -> ProbabilityStartup {
        let source = source.as_ref();
        ProbabilityStartup {
            sampling: self.clone(),
            draw: (!is_blank(source)).then(|| draw(&self.dimensions, source)),
        }
    }

    fn decide(&self, draw: Option<u64>) -> Decision {
        let invalid = |message: &str| Decision {
            enabled: false,
            reason: protocol::DecisionReason::invalid_configuration(message),
            expansion_weight: None,
        };
        if let Err(message) = protocol::validate_dimensions(&self.dimensions) {
            return invalid(&message);
        }
        // `contains` is false for NaN.
        if !(0.0..=1.0).contains(&self.probability) {
            return invalid("startup probability must be between 0 and 1");
        }
        // Zero is an off switch even where no source is available.
        if self.probability == 0.0 {
            return Decision {
                enabled: false,
                reason: protocol::DecisionReason::ProbabilityZero,
                expansion_weight: None,
            };
        }
        let cutoff = protocol::Cutoff::from_probability(self.probability);
        // Only an empty cutoff excludes the lowest draw: below 2^-64 nothing
        // could ever be selected, so treat it as a misconfiguration.
        if !cutoff.includes(0) {
            return invalid("a nonzero startup probability must be at least 2^-64");
        }
        let selected = match draw {
            Some(draw) => cutoff.includes(draw),
            // Every source is selected at probability one, so none is needed.
            None if self.probability == 1.0 => true,
            None => return invalid("random source must not be empty or whitespace"),
        };
        if selected {
            Decision {
                enabled: true,
                reason: protocol::DecisionReason::WithinProbability,
                // Weight by the probability as applied, like the coordinated
                // path; it equals `probability` for any `probability >= 2^-12`.
                // An included draw implies a nonzero cutoff, so the weight is
                // at most 2^64: finite and positive.
                expansion_weight: Some(1.0 / cutoff.probability()),
            }
        } else {
            Decision {
                enabled: false,
                reason: protocol::DecisionReason::OutsideProbability,
                expansion_weight: None,
            }
        }
    }
}

struct Decision {
    enabled: bool,
    reason: protocol::DecisionReason,
    expansion_weight: Option<f64>,
}

/// One application invocation admitted by a fixed startup probability.
///
/// Mirrors [`SamplingStartup`](crate::SamplingStartup) without storage, so both
/// paths hand the application the same [`SamplingStatus`].
#[must_use = "call start_application to decide sampling and run the application"]
#[derive(Debug)]
pub struct ProbabilityStartup {
    sampling: ProbabilitySampling,
    draw: Option<u64>,
}

impl ProbabilityStartup {
    /// Starts the application with the provided `SamplingStatus` decision available
    ///
    /// Recorders registered through [`SamplingStatus::register_recorder`] carry
    /// an expansion weight of `1 / probability` in their segment metadata and
    /// are disabled when this call returns, as on the coordinated path. Below
    /// `2^-12` the probability is rounded down to a multiple of `2^-64` before
    /// use, and the weight is the inverse of the rounded probability.
    ///
    /// # Panics
    ///
    /// Panics if called from an entered Tokio runtime, like
    /// [`SamplingStartup::start_application`](crate::SamplingStartup::start_application),
    /// so switching between the two paths never changes where this may be called.
    pub fn start_application<R>(self, application: impl FnOnce(SamplingStatus) -> R) -> R {
        assert!(
            tokio::runtime::Handle::try_current().is_err(),
            "start_application must be called outside an entered Tokio runtime"
        );
        let Self { sampling, draw } = self;
        let Decision {
            enabled,
            reason,
            expansion_weight,
        } = sampling.decide(draw);
        let source_provided = draw.is_some();
        // Same message and fields as the coordinated path; warn when profiling is
        // off by misconfiguration, or on only because no source was needed.
        if matches!(
            reason,
            protocol::DecisionReason::InvalidConfiguration { .. }
        ) || (enabled && !source_provided)
        {
            tracing::warn!(
                enabled,
                probability = sampling.probability,
                source_provided,
                ?reason,
                "sampling startup decision"
            );
        } else {
            tracing::info!(
                enabled,
                probability = sampling.probability,
                source_provided,
                ?reason,
                "sampling startup decision"
            );
        }
        let registration = Arc::new(registration::RecorderRegistrations::new(None));
        let status = SamplingStatus {
            enabled,
            changes: None,
            registration: Arc::downgrade(&registration),
            weights: expansion_weight.map(|weight| {
                trace_weights::TraceWeights::new(protocol::pool_path(&sampling.dimensions), weight)
            }),
        };
        // Dropped after the application returns or unwinds, disabling its recorders.
        let _session = ApplicationSession {
            registration: Some(registration),
            maintenance: None,
            runtime: None,
        };
        application(status)
    }
}

/// UTF-8 made only of whitespace, control or zero-width characters (including
/// a byte-order mark); bytes that are not UTF-8 are never blank.
fn is_blank(source: &[u8]) -> bool {
    std::str::from_utf8(source).is_ok_and(|text| {
        text.chars().all(|c| {
            c.is_whitespace()
                || c.is_control()
                || matches!(c, '\u{200b}'..='\u{200d}' | '\u{2060}' | '\u{feff}')
        })
    })
}

/// First 8 bytes (big-endian) of SHA-256 over a length-prefixed encoding of the
/// domain, the sorted dimensions and the source.
fn draw(dimensions: &[(String, String)], source: &[u8]) -> u64 {
    let mut dimensions = dimensions.to_vec();
    dimensions.sort();
    let mut hasher = Sha256::new();
    let mut field = |bytes: &[u8]| {
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(bytes);
    };
    field(DOMAIN);
    field(&(dimensions.len() as u64).to_be_bytes());
    for (name, value) in &dimensions {
        field(name.as_bytes());
        field(value.as_bytes());
    }
    field(source);
    u64::from_be_bytes(
        hasher.finalize()[..8]
            .try_into()
            .expect("digest is 32 bytes"),
    )
}

#[cfg(all(test, not(shuttle)))]
mod tests {
    use super::*;

    fn dims(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).into(), (*value).into()))
            .collect()
    }

    fn source(index: u64) -> String {
        format!("i-{index:017x}")
    }

    /// Pins the hash encoding: a change here reshuffles every deployed pool.
    /// The expected values were computed independently (Python `hashlib`).
    #[test]
    fn draw_is_pinned_across_builds() {
        assert_eq!(draw(&[], b"i-0123456789abcdef0"), 0xd198_7a36_5a1a_4125);
        for order in [
            [("service", "checkout"), ("cell", "1")],
            [("cell", "1"), ("service", "checkout")],
        ] {
            assert_eq!(
                draw(&dims(&order), b"i-0123456789abcdef0"),
                0x2c78_b3a3_d31d_31a3,
                "dimension order does not matter"
            );
        }
    }

    #[test]
    fn same_source_reaches_the_same_decision() {
        let sampling = ProbabilitySampling::new(dims(&[("service", "checkout")]), 0.5);
        for index in 0..1000 {
            let first = sampling.with_random_source(source(index));
            let second = sampling
                .clone()
                .with_random_source(source(index).as_bytes());
            assert_eq!(first.draw, second.draw);
            assert_eq!(
                sampling.decide(first.draw).enabled,
                sampling.decide(second.draw).enabled
            );
        }
    }

    #[test]
    fn length_prefixes_keep_fields_apart() {
        assert_ne!(
            draw(&dims(&[("a", "bc")]), b"d"),
            draw(&dims(&[("ab", "c")]), b"d")
        );
        assert_ne!(
            draw(&dims(&[("a", "b")]), b"cd"),
            draw(&dims(&[("a", "bc")]), b"d")
        );
    }

    /// Selection over 100,000 sources stays within five standard deviations of
    /// `n * p`. The inputs are fixed, so this cannot flake.
    #[rstest::rstest]
    #[case(0.001)]
    #[case(0.01)]
    #[case(0.05)]
    #[case(0.5)]
    #[case(0.99)]
    #[case(1.0)]
    fn selected_fraction_tracks_probability(#[case] probability: f64) {
        const SOURCES: u64 = 100_000;
        let sampling = ProbabilitySampling::new(dims(&[("service", "checkout")]), probability);
        let selected = (0..SOURCES)
            .filter(|index| {
                sampling
                    .decide(sampling.with_random_source(source(*index)).draw)
                    .enabled
            })
            .count() as f64;
        let n = SOURCES as f64;
        let tolerance = 5.0 * (n * probability * (1.0 - probability)).sqrt();
        assert!(
            (selected - n * probability).abs() <= tolerance,
            "selected {selected} of {n} at p={probability}, tolerance {tolerance}"
        );
    }

    #[test]
    fn raising_probability_only_adds_sources() {
        let low = ProbabilitySampling::new(Vec::new(), 0.05);
        let high = ProbabilitySampling::new(Vec::new(), 0.2);
        for index in 0..10_000 {
            let draw = low.with_random_source(source(index)).draw;
            if low.decide(draw).enabled {
                assert!(high.decide(draw).enabled);
            }
        }
    }

    /// Distinct dimensions act as a salt: two services see independent
    /// selections of one fleet, so their overlap is close to `p^2`.
    #[test]
    fn distinct_dimensions_select_independently() {
        const SOURCES: u64 = 100_000;
        let probability = 0.1;
        let checkout = ProbabilitySampling::new(dims(&[("service", "checkout")]), probability);
        let search = ProbabilitySampling::new(dims(&[("service", "search")]), probability);
        let both = (0..SOURCES)
            .filter(|index| {
                [&checkout, &search].iter().all(|sampling| {
                    sampling
                        .decide(sampling.with_random_source(source(*index)).draw)
                        .enabled
                })
            })
            .count() as f64;
        let expected = SOURCES as f64 * probability * probability;
        let tolerance = 5.0 * (expected * (1.0 - probability * probability)).sqrt();
        assert!(
            (both - expected).abs() <= tolerance,
            "{both} sources in both services, expected {expected} +/- {tolerance}"
        );
    }

    #[rstest::rstest]
    #[case(0.5)]
    #[case(0.25)]
    #[case(0.05)]
    #[case(1.0)]
    #[case(0.001)]
    #[case(2f64.powi(-12))]
    fn selected_weight_is_inverse_probability(#[case] probability: f64) {
        let sampling = ProbabilitySampling::new(Vec::new(), probability);
        // The lowest draw is inside every nonzero cutoff.
        let decision = sampling.decide(Some(0));
        assert_eq!(decision.reason, protocol::DecisionReason::WithinProbability);
        assert_eq!(decision.expansion_weight, Some(1.0 / probability));
    }

    /// Below 2^-12 the cutoff truncates; the weight follows the probability as
    /// applied (`2^64 / cutoff`), so unsampling stays unbiased.
    #[rstest::rstest]
    #[case(1e-6, 18_446_744_073_709)]
    #[case(1.5e-19, 2)]
    #[case(2f64.powi(-64), 1)]
    fn tiny_probability_weight_follows_applied_cutoff(
        #[case] probability: f64,
        #[case] cutoff: u64,
    ) {
        let sampling = ProbabilitySampling::new(Vec::new(), probability);
        let applied = cutoff as f64 / 2f64.powi(64);
        assert!(sampling.decide(Some(cutoff - 1)).enabled);
        assert!(!sampling.decide(Some(cutoff)).enabled);
        assert_eq!(
            sampling.decide(Some(0)).expansion_weight,
            Some(1.0 / applied)
        );
    }

    #[rstest::rstest]
    #[case(f64::NAN)]
    #[case(-0.1)]
    #[case(1.000_000_1)]
    #[case(f64::INFINITY)]
    #[case(f64::NEG_INFINITY)]
    fn out_of_range_probability_is_invalid(#[case] probability: f64) {
        let sampling = ProbabilitySampling::new(Vec::new(), probability);
        let decision = sampling.decide(sampling.with_random_source("i-1").draw);
        assert!(!decision.enabled);
        assert!(decision.expansion_weight.is_none());
        assert!(matches!(
            decision.reason,
            protocol::DecisionReason::InvalidConfiguration { .. }
        ));
    }

    #[rstest::rstest]
    #[case(0.0)]
    #[case(-0.0)]
    fn zero_probability_disables_every_source(#[case] probability: f64) {
        let sampling = ProbabilitySampling::new(Vec::new(), probability);
        for index in 0..1000 {
            let decision = sampling.decide(sampling.with_random_source(source(index)).draw);
            assert!(!decision.enabled);
            assert_eq!(decision.reason, protocol::DecisionReason::ProbabilityZero);
        }
    }

    /// Probabilities below 2^-64 round to an empty cutoff that could never
    /// select anything, so they are rejected rather than silently inert; no
    /// infinite weight is ever computed.
    #[rstest::rstest]
    #[case(1e-20)]
    #[case(f64::MIN_POSITIVE)]
    #[case(5e-324)]
    fn vanishing_probability_is_invalid(#[case] probability: f64) {
        let sampling = ProbabilitySampling::new(Vec::new(), probability);
        for draw in [None, Some(0), Some(1), Some(u64::MAX)] {
            let decision = sampling.decide(draw);
            assert!(!decision.enabled);
            assert!(decision.expansion_weight.is_none());
            assert!(matches!(
                decision.reason,
                protocol::DecisionReason::InvalidConfiguration { .. }
            ));
        }
    }

    #[rstest::rstest]
    #[case::empty("")]
    #[case::space(" ")]
    #[case::ascii_whitespace("\t\r\n\x0b\x0c ")]
    #[case::nbsp("\u{a0}")]
    #[case::next_line("\u{85}")]
    #[case::ideographic_space("\u{3000}")]
    #[case::nul("\0\0")]
    #[case::byte_order_mark("\u{feff}")]
    #[case::zero_width("\u{200b}\u{200d}\u{2060}")]
    fn blank_source_is_invalid(#[case] source: &str) {
        let sampling = ProbabilitySampling::new(Vec::new(), 0.5);
        let startup = sampling.with_random_source(source);
        assert!(startup.draw.is_none());
        let decision = sampling.decide(startup.draw);
        assert!(!decision.enabled);
        assert!(matches!(
            decision.reason,
            protocol::DecisionReason::InvalidConfiguration { .. }
        ));
    }

    #[rstest::rstest]
    #[case::invalid_utf8(&[0xff])]
    #[case::invalid_utf8_padded(&[b' ', 0xff, b' '])]
    #[case::invalid_utf8_only_high_bytes(&[0x80, 0xff])]
    #[case::padded_id(b" i-1\n")]
    fn nonblank_bytes_are_a_source(#[case] source: &[u8]) {
        let sampling = ProbabilitySampling::new(Vec::new(), 0.5);
        assert!(sampling.with_random_source(source).draw.is_some());
    }

    #[test]
    fn one_probability_needs_no_source() {
        let sampling = ProbabilitySampling::new(Vec::new(), 1.0);
        let decision = sampling.decide(sampling.with_random_source("").draw);
        assert!(decision.enabled);
        assert_eq!(decision.expansion_weight, Some(1.0));
        // Just below one still needs a source.
        let below = ProbabilitySampling::new(Vec::new(), 1.0 - f64::EPSILON / 2.0);
        assert!(matches!(
            below.decide(below.with_random_source("").draw).reason,
            protocol::DecisionReason::InvalidConfiguration { .. }
        ));
    }

    #[test]
    fn source_whitespace_is_hashed_as_given() {
        let sampling = ProbabilitySampling::new(Vec::new(), 1.0);
        assert_ne!(
            sampling.with_random_source(" i-1").draw,
            sampling.with_random_source("i-1").draw
        );
    }

    #[test]
    fn zero_probability_is_an_off_switch_without_a_source() {
        let sampling = ProbabilitySampling::new(Vec::new(), 0.0);
        assert_eq!(
            sampling.decide(sampling.with_random_source("").draw).reason,
            protocol::DecisionReason::ProbabilityZero
        );
    }

    #[rstest::rstest]
    #[case::blank_value(&[("service", " ")])]
    #[case::blank_name(&[(" ", "checkout")])]
    #[case::duplicate_name(&[("service", "a"), ("service", "b")])]
    fn invalid_dimensions_are_invalid_even_at_zero(#[case] pairs: &[(&str, &str)]) {
        for probability in [0.0, 1.0] {
            let sampling = ProbabilitySampling::new(dims(pairs), probability);
            let decision = sampling.decide(sampling.with_random_source("i-1").draw);
            assert!(!decision.enabled);
            assert!(matches!(
                decision.reason,
                protocol::DecisionReason::InvalidConfiguration { .. }
            ));
        }
    }
}
