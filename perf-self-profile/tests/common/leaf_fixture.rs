//! Shared fixture for the two leaf-caller-recovery tests.
//!
//! Both backends run the same chain, the same backend check and the same
//! assertions, so a change to one applies to both. Each runs twice: with
//! `recover_leaf_callers(true)`, and then with it off as the control.
//!
//! Environment:
//! * `DIAL9_NO_SKIP=1` — a skip becomes a failure. In CI a skip reads as a
//!   pass, which is how an untested path looks green.
//! * `DIAL9_EXPECT_LEAVES=frameless|framed` — assert the build really is the
//!   one the caller intended. Under `-C force-frame-pointers=yes` the x29 chain
//!   already names the immediate caller, so a green run proves nothing about
//!   the recovery unless this is checked.
use std::sync::atomic::{AtomicU64, Ordering};

use super::leaf_probe::{RET, establishes_frame_pointer_aarch64, leaf_frame_pointers_present};
use dial9_perf_self_profile::{
    ActiveCpuBackend, EventSource, PerfSampler, Sample, SamplerConfig, SamplingMode, resolve_symbol,
};

static SINK: AtomicU64 = AtomicU64::new(0);

/// Frameless leaf under `non-leaf` frame pointers: makes no call.
#[inline(never)]
fn spin_leaf(rounds: u64) -> u64 {
    let mut s = SINK.load(Ordering::Relaxed) | 1;
    let mut i = 0u64;
    while i < rounds {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(i);
        i += 1;
    }
    s
}

/// The frame the x29 chain drops, and the one recovery must restore.
#[inline(never)]
fn mid_frame(rounds: u64) -> u64 {
    spin_leaf(rounds).wrapping_add(1)
}

#[inline(never)]
fn outer_frame(rounds: u64) -> u64 {
    mid_frame(rounds).wrapping_add(2)
}

/// Last `::`-separated segment of a demangled symbol, or `None` if the address
/// does not resolve.
fn leaf_segment(addr: u64) -> Option<String> {
    let name = resolve_symbol(addr).name?;
    Some(name.rsplit("::").next()?.to_string())
}

/// Skip, unless `DIAL9_NO_SKIP` says a skip is a failure.
fn skip_or_fail(reason: &str) {
    if std::env::var_os("DIAL9_NO_SKIP").is_some() {
        panic!("DIAL9_NO_SKIP is set but the test could not run: {reason}");
    }
    eprintln!("skipping: {reason} (set DIAL9_NO_SKIP=1 to make this a failure)");
}

/// `PerfSampler::start` picks a backend from the environment, so a test that
/// does not check which one it got can silently measure the wrong path.
/// Variants are `#[non_exhaustive]`, hence matched rather than constructed.
fn require_backend(got: &ActiveCpuBackend, want_perf: bool, how: &str) -> bool {
    let is_perf = matches!(got, ActiveCpuBackend::Perf { .. });
    if is_perf == want_perf {
        return true;
    }
    skip_or_fail(&format!("active backend is {got:?} - {how}"));
    false
}

/// Assert the build matches `DIAL9_EXPECT_LEAVES`, when it is set.
fn check_expected_framing() {
    let Some(want) = std::env::var_os("DIAL9_EXPECT_LEAVES") else {
        return;
    };
    let want = want.to_string_lossy().to_string();
    let got = leaf_frame_pointers_present();
    let expected = match want.as_str() {
        "frameless" => Some(false),
        "framed" => Some(true),
        other => panic!("DIAL9_EXPECT_LEAVES must be frameless|framed, got {other:?}"),
    };
    assert_eq!(
        got, expected,
        "DIAL9_EXPECT_LEAVES={want} but leaf_frame_pointers_present() is {got:?}; \
         the build's -C force-frame-pointers setting is not the one this run needs"
    );
}

/// Check every sample whose innermost frame is the frameless leaf.
fn count_leaf_samples(samples: &[Sample], recover: bool) {
    let framing = leaf_frame_pointers_present();
    // Only the framed control leaves samples out, so only it reads the code.
    let unframed = if is_framed_control(recover, framing) {
        leaf_unframed_pcs()
    } else {
        Vec::new()
    };
    let chains: Vec<(u64, &[u64])> = samples
        .iter()
        .map(|s| {
            let innermost = s.callchain.first().copied().unwrap_or(s.ip);
            (innermost, s.callchain.as_slice())
        })
        .collect();
    let report = check_leaf_chains(&chains, recover, framing, &unframed);
    if report.leaf == 0 {
        skip_or_fail(&format!(
            "no samples landed in spin_leaf ({} samples total)",
            samples.len()
        ));
        return;
    }
    println!("{}", report.summary);
    if let Err(e) = report.verdict {
        panic!("{e}");
    }
}

/// Recovery off, and a leaf that is framed (or of unknown framing): the run
/// where the x29 chain alone must name mid_frame.
fn is_framed_control(recover: bool, framing: Option<bool>) -> bool {
    !recover && framing != Some(false)
}

/// What [`check_leaf_chains`] found.
struct LeafReport {
    /// Samples whose innermost frame is the leaf.
    leaf: usize,
    /// One line for the log, printed whether or not the checks passed.
    summary: String,
    verdict: Result<(), String>,
}

/// The checks behind [`count_leaf_samples`], on `(innermost, callchain)` pairs,
/// an explicit `framing` (as `leaf_frame_pointers_present` reports it) and the
/// PCs the framed control leaves out (`leaf_unframed_pcs`), so a test can feed
/// it chains a sampler only rarely produces.
fn check_leaf_chains(
    chains: &[(u64, &[u64])],
    recover: bool,
    framing: Option<bool>,
    unframed: &[u64],
) -> LeafReport {
    // With recovery off and a framed leaf, the x29 chain names mid_frame,
    // except where the leaf's own frame record is not live. Such samples say
    // nothing about the setting, so only this check leaves them out.
    let framed_control = is_framed_control(recover, framing);
    let mut leaf = 0usize;
    let mut with_mid = 0usize;
    let mut left_out = 0usize;
    let mut duplicated: Option<Vec<String>> = None;
    let mut example: Option<Vec<String>> = None;

    for &(innermost, callchain) in chains {
        if leaf_segment(innermost).as_deref() != Some("spin_leaf") {
            continue;
        }
        leaf += 1;
        // The whole chain, not a prefix: a duplicate can land anywhere in it.
        let chain: Vec<String> = callchain
            .iter()
            .map(|&a| leaf_segment(a).unwrap_or_else(|| format!("{a:#x}")))
            .collect();
        let hits = chain.iter().skip(1).filter(|n| *n == "mid_frame").count();
        if framed_control && unframed.contains(&innermost) {
            left_out += 1;
        } else if chain.get(1).map(String::as_str) == Some("mid_frame") {
            // Position, not presence: the frame is inserted directly above the
            // sampled leaf, so anywhere else means the index was wrong.
            with_mid += 1;
        }
        if hits > 1 && duplicated.is_none() {
            duplicated = Some(chain.clone());
        }
        if example.is_none() {
            example = Some(chain);
        }
    }

    let checked = leaf - left_out;
    let summary = format!(
        "recover_leaf_callers={recover} leaf_samples={leaf} \
         reporting_immediate_caller={with_mid} leaf_frame_not_live={left_out} example={example:?}"
    );
    let left_out_note = if left_out > 0 {
        format!(" ({left_out} where the leaf's frame record is not live left out)")
    } else {
        String::new()
    };
    let verdict = if duplicated.is_some() {
        // Under `=yes` the chain already names mid_frame, so recovery must not
        // add a second copy.
        Err(format!("mid_frame appears more than once: {duplicated:?}"))
    } else if !recover && framing == Some(false) {
        // The control: with recovery off, a frameless leaf must still lose its
        // caller. Otherwise the setting does nothing and the "on" run proves
        // nothing about it.
        if with_mid == 0 {
            Ok(())
        } else {
            Err(format!(
                "recovery is off and the leaf is frameless, so the x29 chain must \
                 drop mid_frame; got {with_mid}/{leaf}. Example chain: {example:?}"
            ))
        }
    } else if checked == 0 {
        Err(format!(
            "all {leaf} leaf samples were where the leaf's frame record is not \
             live, so the framed control checked nothing"
        ))
    } else if with_mid == checked {
        Ok(())
    } else {
        Err(format!(
            "every sample in the frameless leaf must report mid_frame as its \
             immediate caller, directly above the leaf; got {with_mid}/{checked}{left_out_note}. \
             The x29 chain drops it, so the recorded LR must be re-inserted. Example \
             chain: {example:?}"
        ))
    };
    LeafReport {
        leaf,
        summary,
        verdict,
    }
}

/// The instruction at `pc`.
///
/// # Safety
///
/// `pc` must be an instruction of a function in our own executable text,
/// which is mapped readable for the life of the process.
unsafe fn insn_at(pc: u64) -> u32 {
    // SAFETY: the caller's contract.
    unsafe { (pc as *const u32).read_unaligned() }
}

/// `LDP x29, x30, [..]` in any addressing mode: restores the caller's frame
/// record.
fn restores_frame_record_aarch64(insn: u32) -> bool {
    // 64-bit LDP/LDNP: opc=10, 101, V=0, L=1; then Rt=x29, Rt2=x30.
    const LDP_X_MASK: u32 = 0xFC40_0000;
    const LDP_X: u32 = 0xA840_0000;
    insn & LDP_X_MASK == LDP_X && insn & 0x1F == 29 && (insn >> 10) & 0x1F == 30
}

/// The leaf's PCs where its own frame record is not live, decoded from its
/// code: from its entry through the instruction that points x29 at the record,
/// and after each `ldp x29, x30` that restores the caller's through the next
/// `ret`. An x29 walk from any of them starts at mid_frame's record and skips
/// mid_frame. Empty if the leaf never sets x29, as when it is frameless.
fn leaf_unframed_pcs() -> Vec<u64> {
    let entry = spin_leaf as fn(u64) -> u64 as usize as u64;
    let mut pcs = Vec::new();
    let mut fp_set = false;
    let mut restored = false;
    // The leaf's own instructions: stop at the first address that symbolizes
    // to anything else.
    let leaf_pcs = (0..1024u64)
        .map(|i| entry + 4 * i)
        .take_while(|&pc| leaf_segment(pc).as_deref() == Some("spin_leaf"));
    for pc in leaf_pcs {
        // SAFETY: `pc` symbolizes into spin_leaf, in our own executable text.
        let insn = unsafe { insn_at(pc) };
        if !fp_set {
            pcs.push(pc);
            fp_set = establishes_frame_pointer_aarch64(insn);
        } else if restored {
            pcs.push(pc);
            restored = insn != RET;
        } else {
            restored = restores_frame_record_aarch64(insn);
        }
    }
    if fp_set { pcs } else { Vec::new() }
}

/// Run the fixture on the wanted backend with recovery on, then again with it
/// off. `how` explains what the caller must set for that backend.
///
/// "On" first: by the time "off" runs the function table already exists, so
/// the control checks the setting itself, not just whether a table was built.
pub fn run(want_perf: bool, how: &str) {
    check_expected_framing();
    for recover in [true, false] {
        if !run_once(want_perf, recover, how) {
            return;
        }
    }
}

/// One sampling run. Returns `false` if it was skipped.
fn run_once(want_perf: bool, recover: bool, how: &str) -> bool {
    let Ok(mut sampler) = PerfSampler::start(
        SamplerConfig::default()
            .event_source(EventSource::SwCpuClock)
            .sampling(SamplingMode::FrequencyHz(999))
            .recover_leaf_callers(recover),
    ) else {
        skip_or_fail("no CPU sampling backend available");
        return false;
    };
    if !require_backend(&sampler.active_backend(), want_perf, how) {
        return false;
    }

    drive();
    sampler.disable();
    count_leaf_samples(&sampler.drain_samples(), recover);
    true
}

/// Run the fixture hard enough that samples land inside the leaf.
fn drive() {
    let mut acc = 0u64;
    for _ in 0..200 {
        acc = acc.wrapping_add(outer_frame(2_000_000));
    }
    SINK.store(acc, Ordering::Relaxed);
}

/// The checks on hand-built chains, including ones a sampler only rarely
/// produces: a sample where the leaf's frame record is not live.
mod checks {
    use super::*;

    /// Two PCs inside the leaf: one the framed control is told to leave out,
    /// one it is not. Any PC that symbolizes to spin_leaf will do, so these
    /// cases do not depend on this build's code.
    fn pcs() -> (u64, u64) {
        let entry = spin_leaf as fn(u64) -> u64 as usize as u64;
        (entry, entry + 4)
    }

    /// `(innermost, callchain)` for a sample at `pc`, with `callers` above it.
    fn chain(pc: u64, callers: &[fn(u64) -> u64]) -> (u64, Vec<u64>) {
        let mut v = vec![pc];
        // Inside each caller, as a return address is.
        v.extend(callers.iter().map(|&f| f as usize as u64 + 4));
        (pc, v)
    }

    const MID: fn(u64) -> u64 = mid_frame;
    const OUTER: fn(u64) -> u64 = outer_frame;

    /// Which hand-built samples a case feeds the checks.
    #[derive(Clone, Copy)]
    enum Samples {
        /// One sample at the left-out PC that skips mid_frame.
        LeftOutSkipsMid,
        /// One at the left-out PC that names mid_frame.
        LeftOutNamesMid,
        /// One at the left-out PC naming mid_frame twice.
        LeftOutDuplicate,
        /// One at the left-out PC that skips mid_frame, one elsewhere naming it.
        LeftOutSkipsAndOtherNames,
        /// One elsewhere that skips mid_frame.
        OtherSkipsMid,
        /// One elsewhere that names mid_frame.
        OtherNamesMid,
    }

    #[rstest::rstest]
    // The framed control leaves out a sample where the frame is not live...
    #[case::framed_off_left_out_skips(Some(true), false, Samples::LeftOutSkipsMid, false)]
    #[case::framed_off_left_out_and_other(
        Some(true),
        false,
        Samples::LeftOutSkipsAndOtherNames,
        true
    )]
    #[case::unknown_off_left_out_and_other(None, false, Samples::LeftOutSkipsAndOtherNames, true)]
    // ...but fails on any other sample that skips mid_frame...
    #[case::framed_off_other_skips(Some(true), false, Samples::OtherSkipsMid, false)]
    #[case::unknown_off_other_skips(None, false, Samples::OtherSkipsMid, false)]
    #[case::framed_off_other_names(Some(true), false, Samples::OtherNamesMid, true)]
    // ...and still runs the duplicate check on a left-out sample.
    #[case::framed_off_left_out_duplicate(Some(true), false, Samples::LeftOutDuplicate, false)]
    // With recovery on, nothing is left out.
    #[case::framed_on_left_out_skips(Some(true), true, Samples::LeftOutSkipsMid, false)]
    #[case::frameless_on_left_out_skips(Some(false), true, Samples::LeftOutSkipsMid, false)]
    #[case::framed_on_left_out_names(Some(true), true, Samples::LeftOutNamesMid, true)]
    // The frameless control leaves nothing out either.
    #[case::frameless_off_left_out_skips(Some(false), false, Samples::LeftOutSkipsMid, true)]
    #[case::frameless_off_left_out_names(Some(false), false, Samples::LeftOutNamesMid, false)]
    #[case::frameless_off_other_names(Some(false), false, Samples::OtherNamesMid, false)]
    fn framed_control_leaves_out_only_the_given_pcs(
        #[case] framing: Option<bool>,
        #[case] recover: bool,
        #[case] samples: Samples,
        #[case] passes: bool,
    ) {
        let (left_out, other) = pcs();
        let samples = match samples {
            Samples::LeftOutSkipsMid => vec![chain(left_out, &[OUTER])],
            Samples::LeftOutNamesMid => vec![chain(left_out, &[MID, OUTER])],
            Samples::LeftOutDuplicate => vec![chain(left_out, &[MID, MID, OUTER])],
            Samples::LeftOutSkipsAndOtherNames => {
                vec![chain(left_out, &[OUTER]), chain(other, &[MID, OUTER])]
            }
            Samples::OtherSkipsMid => vec![chain(other, &[OUTER])],
            Samples::OtherNamesMid => vec![chain(other, &[MID, OUTER])],
        };
        let chains: Vec<(u64, &[u64])> = samples.iter().map(|(i, c)| (*i, c.as_slice())).collect();
        let report = check_leaf_chains(&chains, recover, framing, &[left_out]);
        assert_eq!(
            report.leaf,
            samples.len(),
            "every hand-built sample is in the leaf"
        );
        assert_eq!(
            report.verdict.is_ok(),
            passes,
            "{}: {:?}",
            report.summary,
            report.verdict
        );
    }

    /// `leaf_unframed_pcs` decodes this build's code; check it found the shape
    /// it assumes, so a change in codegen fails here instead of leaving out the
    /// wrong samples. In a framed build: a run from the entry through the
    /// instruction that sets x29, then for every `ret` in the leaf, the
    /// instructions after an `ldp x29, x30` up to and including it. In a
    /// frameless build: nothing.
    #[test]
    fn leaf_unframed_pcs_match_this_builds_code() {
        let entry = spin_leaf as fn(u64) -> u64 as usize as u64;
        let pcs = leaf_unframed_pcs();
        let leaf: Vec<u64> = (0..1024u64)
            .map(|i| entry + 4 * i)
            .take_while(|&pc| leaf_segment(pc).as_deref() == Some("spin_leaf"))
            .collect();
        // SAFETY: every PC in `leaf` symbolizes into spin_leaf, in our own
        // executable text.
        let insn = |pc: u64| unsafe { insn_at(pc) };
        let shown: Vec<String> = leaf
            .iter()
            .map(|&pc| format!("{:#x}:{:#010x}", pc - entry, insn(pc)))
            .collect();
        let offsets: Vec<String> = pcs.iter().map(|&pc| format!("{:#x}", pc - entry)).collect();
        println!("spin_leaf left out by the framed control: {offsets:?}");
        match leaf_frame_pointers_present() {
            Some(true) => {
                assert_eq!(
                    pcs.first(),
                    Some(&entry),
                    "the entry is left out; code: {shown:?}"
                );
                let prologue_end = pcs
                    .iter()
                    .position(|&pc| establishes_frame_pointer_aarch64(insn(pc)));
                let Some(prologue_end) = prologue_end else {
                    panic!("no instruction sets x29; code: {shown:?}");
                };
                assert!(
                    pcs[..=prologue_end].windows(2).all(|w| w[1] == w[0] + 4),
                    "the prologue run is contiguous; left out {pcs:x?}, code: {shown:?}"
                );
                for &ret in leaf.iter().filter(|&&pc| insn(pc) == RET) {
                    assert!(
                        pcs.contains(&ret),
                        "ret at {:#x} is not left out; code: {shown:?}",
                        ret - entry
                    );
                    // The run that ends at this ret starts after an ldp x29, x30.
                    let mut pc = ret;
                    while pcs.contains(&(pc - 4)) && pc - 4 > pcs[prologue_end] {
                        pc -= 4;
                    }
                    assert!(
                        restores_frame_record_aarch64(insn(pc - 4)),
                        "the run ending at {:#x} does not follow an ldp x29, x30; code: {shown:?}",
                        ret - entry
                    );
                }
            }
            Some(false) => assert!(
                pcs.is_empty(),
                "a frameless leaf leaves nothing out: {pcs:x?}"
            ),
            None => {}
        }
    }
}
