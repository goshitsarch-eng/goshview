//! Differential tests against the C estimator.
//!
//! Each scenario is a closed loop: a video sender driven by the estimator, a
//! bottleneck link, and a receiver running [`TwccFeedbackGenerator`]. Every
//! call into the estimator is logged. The expected values in
//! `golden_traces.rs` come from replaying those logs into `tailrtc/src/bwe.c`,
//! built with `-ffp-contract=off` so that both sides round alike.
//!
//! To regenerate them after changing a scenario or the generator:
//!
//! 1. `GOSHVIEW_BWE_TRACE_DIR=<dir> cargo test -p goshview-rtc dump_scenarios -- --ignored`
//!    writes `<name>.log` (the calls) and `<name>.state` (this port's state
//!    after each one).
//! 2. A C harness replays each log, printing the same state lines, which must
//!    match the `.state` file exactly, and the entry for `golden_traces.rs`:
//!    the FNV-1a of the log, the FNV-1a of all state words (little-endian),
//!    and the target after every tenth feedback.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;

use super::*;

include!("golden_traces.rs");

struct Golden {
    name: &'static str,
    /// Hash of the calls made, so that a changed scenario is noticed.
    log_hash: u64,
    /// Hash of the estimator's state after every call but packet sends.
    state_hash: u64,
    /// Target after every tenth feedback message.
    trace: &'static [u32],
}

const STATE_WORDS: usize = 33;

fn state_words(e: &BandwidthEstimator, rc: i64, out: u32) -> [u64; STATE_WORDS] {
    [
        rc as u64,
        out.into(),
        e.target_bps.into(),
        e.delay_target_bps.into(),
        e.loss_target_bps.into(),
        e.min_bps.into(),
        e.max_bps.into(),
        e.last_notified_bps.into(),
        e.last_notify_us as u64,
        e.rate_state as u64,
        e.trend.bw_state as u64,
        e.had_overuse.into(),
        e.last_decrease_us as u64,
        e.qdelay_ms.to_bits(),
        e.acked_bps.to_bits(),
        e.fast_acked_bps.to_bits(),
        e.sent_bps.to_bits(),
        e.last_loss_rate.to_bits(),
        e.trend.threshold_ms.to_bits(),
        e.min_rtt_ms.to_bits(),
        e.rtt_ms.to_bits(),
        e.burst_delivery_bps.to_bits(),
        e.loss_win_recv.into(),
        e.loss_win_lost.into(),
        e.ref_time_base_us as u64,
        e.trend.num_deltas.into(),
        e.last_min_q_ms.to_bits(),
        e.owd_win_cur_us as u64,
        e.owd_win_prev_us as u64,
        e.last_delay_max_bps.into(),
        e.overuse_ep_start_us as u64,
        e.roam_pause_until_us as u64,
        e.burst_ramp_until_us as u64,
    ]
}

fn fnv1a(hash: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(hash, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01B3)
    })
}

const FNV_OFFSET: u64 = 0xCBF2_9CE4_8422_2325;

/// The estimator together with the record of what was done to it.
struct Recorder {
    bwe: BandwidthEstimator,
    log: String,
    states: Vec<[u64; STATE_WORDS]>,
    feedbacks: usize,
    trace: Vec<u32>,
}

impl Recorder {
    fn new(min_bps: u32, max_bps: u32) -> Self {
        Self {
            bwe: BandwidthEstimator::new(min_bps, max_bps),
            log: format!("I {min_bps} {max_bps}\n"),
            states: Vec::new(),
            feedbacks: 0,
            trace: Vec::new(),
        }
    }

    fn snapshot(&mut self, rc: i64, out: u32) {
        self.states.push(state_words(&self.bwe, rc, out));
    }

    fn sent(&mut self, seq: u16, now_us: i64, size: u16) {
        writeln!(self.log, "S {seq} {now_us} {size}").unwrap();
        self.bwe.on_packet_sent(seq, now_us, size);
    }

    fn feedback(&mut self, pkt: &[u8], now_us: i64) {
        write!(self.log, "F {now_us} ").unwrap();
        for byte in pkt {
            write!(self.log, "{byte:02x}").unwrap();
        }
        self.log.push('\n');
        match self.bwe.on_twcc_feedback(pkt, now_us) {
            Ok(Some(bps)) => self.snapshot(1, bps),
            Ok(None) => self.snapshot(0, 0),
            Err(_) => self.snapshot(-1, 0),
        }
        self.feedbacks += 1;
        if self.feedbacks.is_multiple_of(10) {
            self.trace.push(self.bwe.target_bps());
        }
    }

    fn rtt(&mut self, rtt_ms: f64, now_us: i64) {
        writeln!(self.log, "R {:x} {now_us}", rtt_ms.to_bits()).unwrap();
        self.bwe.on_rtt(rtt_ms, now_us);
        self.snapshot(0, 0);
    }

    fn initial_rtt(&mut self, rtt_ms: f64) {
        writeln!(self.log, "N {:x}", rtt_ms.to_bits()).unwrap();
        let out = self.bwe.on_initial_rtt(rtt_ms);
        self.snapshot(out.is_some().into(), out.unwrap_or(0));
    }

    fn act(&mut self, action: Action, now_us: i64) {
        match action {
            Action::Limits(min, max) => {
                writeln!(self.log, "L {min} {max}").unwrap();
                self.bwe.set_limits(min, max);
                self.snapshot(0, 0);
                writeln!(self.log, "M {now_us}").unwrap();
                self.bwe.mark_notified(now_us);
                self.snapshot(0, 0);
            }
            Action::StepDown => {
                writeln!(self.log, "D {now_us}").unwrap();
                let out = self.bwe.step_down(now_us);
                self.snapshot(out.is_some().into(), out.unwrap_or(0));
            }
            // These act on the simulation, not on the estimator.
            Action::ReceiverStall(_) => {}
        }
    }
}

#[derive(Clone, Copy)]
enum Action {
    Limits(u32, u32),
    StepDown,
    /// The receiver sees nothing for this many milliseconds, then everything.
    ReceiverStall(u32),
}

/// Conditions over one stretch of a scenario.
#[derive(Clone, Copy)]
struct Phase {
    seconds: f64,
    capacity_mbps: f64,
    /// What the encoder would send if unrestricted; 0 stops it altogether.
    demand_mbps: f64,
    loss: f64,
    forward_ms: f64,
    reverse_ms: f64,
    jitter_ms: f64,
    feedback_loss: f64,
    /// Chance of also delivering a corrupted copy of a feedback message.
    hostile: f64,
    /// Whether jitter keeps packets in order, as a queue would.
    in_order: bool,
    rtt_every_s: f64,
}

const CALM: Phase = Phase {
    seconds: 10.0,
    capacity_mbps: 100.0,
    demand_mbps: 60.0,
    loss: 0.0,
    forward_ms: 2.0,
    reverse_ms: 2.0,
    jitter_ms: 0.3,
    feedback_loss: 0.0,
    hostile: 0.0,
    in_order: false,
    rtt_every_s: 0.5,
};

struct Scenario {
    name: &'static str,
    seed: u64,
    min_bps: u32,
    max_bps: u32,
    queue_ms: f64,
    first_seq: u16,
    /// Offset of the receiver's clock from the sender's.
    receiver_clock_us: i64,
    phases: Vec<Phase>,
    /// (seconds from the start, what happens), in order.
    actions: Vec<(f64, Action)>,
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// Uniform in [0, 1).
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    fn chance(&mut self, p: f64) -> bool {
        p > 0.0 && self.unit() < p
    }
}

fn corrupt(pkt: &[u8], rng: &mut Rng) -> Vec<u8> {
    let mut bad = pkt.to_vec();
    match rng.next() % 7 {
        0 => bad.truncate(rng.next() as usize % bad.len()),
        1 => {
            // Anything after the fixed header.
            for b in bad.iter_mut().skip(20) {
                *b = rng.next() as u8;
            }
        }
        2 => {
            // A different base or count.
            let at = 12 + rng.next() as usize % 4;
            bad[at] ^= 1 << (rng.next() % 8);
        }
        3 => bad[0] |= 0x20,
        4 => {
            // A run of any symbol, including the reserved one, or of nothing.
            let run = (rng.next() % 4) as u16 * 40;
            let chunk = ((rng.next() % 4) as u16) << 13 | run;
            bad[20..22].copy_from_slice(&chunk.to_be_bytes());
        }
        5 => {
            // Seven of the reserved symbol.
            bad[20..22].copy_from_slice(&0xFFFFu16.to_be_bytes());
        }
        _ => {
            for _ in 0..1 + rng.next() % 4 {
                let at = rng.next() as usize % bad.len();
                bad[at] ^= 1 << (rng.next() % 8);
            }
        }
    }
    bad
}

struct Run {
    log: String,
    states: Vec<[u64; STATE_WORDS]>,
    trace: Vec<u32>,
}

fn simulate(sc: &Scenario) -> Run {
    const TICK_US: i64 = 500;
    const FRAME_US: i64 = 16_667;

    let mut rng = Rng(sc.seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut rec = Recorder::new(sc.min_bps, sc.max_bps);
    let mut generator = TwccFeedbackGenerator::new(1, 2);

    let start_us = 1_000_000i64;
    let first = sc.phases[0];
    rec.initial_rtt(first.forward_ms + first.reverse_ms);

    let mut send_queue: VecDeque<(i64, u16)> = VecDeque::new();
    let mut arrivals: BTreeMap<(i64, u64), u16> = BTreeMap::new();
    let mut feedback_in_flight: BTreeMap<(i64, u64), Vec<u8>> = BTreeMap::new();
    let mut order = 0u64;
    let mut seq = sc.first_seq;
    let mut link_free_us = start_us;
    let mut stall_until_us = 0i64;
    let mut next_frame_us = start_us;
    let mut next_rtt_us = start_us + 1_000_000;
    let mut last_arrival_us = 0i64;
    let mut frame = 0u64;
    let mut byte_credit = 0.0f64;
    let mut actions = sc.actions.iter().peekable();

    let mut now = start_us;
    let mut phase_end_us = start_us;
    for phase in &sc.phases {
        phase_end_us += (phase.seconds * 1e6) as i64;
        while now < phase_end_us {
            while let Some(&&(at, action)) = actions.peek() {
                if now < start_us + (at * 1e6) as i64 {
                    break;
                }
                actions.next();
                if let Action::ReceiverStall(ms) = action {
                    stall_until_us = now + i64::from(ms) * 1000;
                }
                rec.act(action, now);
            }

            while let Some(entry) = feedback_in_flight.first_entry() {
                if entry.key().0 > now {
                    break;
                }
                let pkt = entry.remove();
                rec.feedback(&pkt, now);
            }

            if now >= next_frame_us {
                next_frame_us += FRAME_US;
                frame += 1;
                let demand = phase.demand_mbps * 1e6;
                let rate = demand.min(f64::from(rec.bwe.target_bps()));
                byte_credit += rate * (FRAME_US as f64 / 1e6) / 8.0;
                let mut bytes = byte_credit as u32;
                byte_credit -= f64::from(bytes);
                // A keyframe now and then, when there is video at all.
                if frame.is_multiple_of(180) && demand > 1e6 {
                    bytes *= 4;
                }
                let packets = bytes.div_ceil(1200);
                for k in 0..packets {
                    let size = bytes.min(1200) as u16;
                    bytes -= u32::from(size);
                    let at = now + i64::from(k) * 6000 / i64::from(packets);
                    send_queue.push_back((at, size));
                }
            }

            while send_queue.front().is_some_and(|&(at, _)| at <= now) {
                let (_, size) = send_queue.pop_front().unwrap();
                let this_seq = seq;
                seq = seq.wrapping_add(1);
                rec.sent(this_seq, now, size);

                if rng.chance(phase.loss) {
                    continue;
                }
                let serialization_us =
                    (f64::from(size) * 8.0 / phase.capacity_mbps).max(1.0) as i64;
                link_free_us = link_free_us.max(now);
                if (link_free_us - now + serialization_us) as f64 > sc.queue_ms * 1000.0 {
                    continue;
                }
                link_free_us += serialization_us;
                let jitter_us = (rng.unit() * phase.jitter_ms * 1000.0) as i64;
                let mut at = (link_free_us + (phase.forward_ms * 1000.0) as i64 + jitter_us)
                    .max(stall_until_us);
                if phase.in_order {
                    at = at.max(last_arrival_us);
                }
                last_arrival_us = last_arrival_us.max(at);
                order += 1;
                arrivals.insert((at, order), this_seq);
                if rng.chance(0.002) {
                    order += 1;
                    arrivals.insert((at + 700, order), this_seq);
                }
            }

            while let Some(entry) = arrivals.first_entry() {
                let at = entry.key().0;
                if at > now {
                    break;
                }
                let arrived = entry.remove();
                generator.on_packet_received(arrived, at + sc.receiver_clock_us);
            }

            for msg in generator.poll(now + sc.receiver_clock_us) {
                if rng.chance(phase.feedback_loss) {
                    continue;
                }
                let jitter_us = (rng.unit() * phase.jitter_ms * 1000.0) as i64;
                let at = now + (phase.reverse_ms * 1000.0) as i64 + jitter_us;
                if rng.chance(phase.hostile) {
                    order += 1;
                    feedback_in_flight.insert((at, order), corrupt(&msg, &mut rng));
                }
                order += 1;
                feedback_in_flight.insert((at, order), msg);
            }

            if now >= next_rtt_us {
                next_rtt_us += (phase.rtt_every_s * 1e6) as i64;
                let queue_ms = (link_free_us - now).max(0) as f64 / 1000.0;
                let rtt = phase.forward_ms + phase.reverse_ms + queue_ms + rng.unit();
                rec.rtt(rtt, now);
            }

            now += TICK_US;
        }
    }

    Run {
        log: rec.log,
        states: rec.states,
        trace: rec.trace,
    }
}

fn scenarios() -> Vec<Scenario> {
    let base = || Scenario {
        name: "",
        seed: 1,
        min_bps: 300_000,
        max_bps: 60_000_000,
        queue_ms: 200.0,
        first_seq: 1,
        receiver_clock_us: 777_000_000,
        phases: Vec::new(),
        actions: Vec::new(),
    };

    let lan_clean = Scenario {
        name: "lan_clean",
        seed: 11,
        phases: vec![Phase {
            seconds: 20.0,
            ..CALM
        }],
        ..base()
    };

    let wan = Phase {
        capacity_mbps: 20.0,
        demand_mbps: 25.0,
        forward_ms: 40.0,
        reverse_ms: 40.0,
        jitter_ms: 2.0,
        ..CALM
    };
    let queue_growth_and_recovery = Scenario {
        name: "queue_growth_and_recovery",
        seed: 22,
        max_bps: 40_000_000,
        queue_ms: 400.0,
        phases: vec![
            Phase {
                seconds: 12.0,
                ..wan
            },
            Phase {
                seconds: 10.0,
                capacity_mbps: 4.0,
                ..wan
            },
            Phase {
                seconds: 4.0,
                capacity_mbps: 0.8,
                ..wan
            },
            Phase {
                seconds: 14.0,
                ..wan
            },
        ],
        ..base()
    };

    let lossy = Phase {
        capacity_mbps: 50.0,
        demand_mbps: 30.0,
        forward_ms: 20.0,
        reverse_ms: 20.0,
        jitter_ms: 1.0,
        seconds: 8.0,
        ..CALM
    };
    let random_loss = Scenario {
        name: "random_loss",
        seed: 33,
        phases: vec![
            lossy,
            Phase {
                loss: 0.03,
                ..lossy
            },
            Phase {
                loss: 0.12,
                ..lossy
            },
            Phase {
                loss: 0.30,
                feedback_loss: 0.10,
                ..lossy
            },
            Phase {
                seconds: 15.0,
                ..lossy
            },
        ],
        ..base()
    };

    let rough = Phase {
        capacity_mbps: 8.0,
        demand_mbps: 12.0,
        forward_ms: 15.0,
        reverse_ms: 15.0,
        jitter_ms: 25.0,
        seconds: 15.0,
        ..CALM
    };
    let jitter_and_reordering = Scenario {
        name: "jitter_and_reordering",
        seed: 44,
        phases: vec![
            rough,
            Phase {
                jitter_ms: 90.0,
                ..rough
            },
            Phase {
                jitter_ms: 1.0,
                capacity_mbps: 3.0,
                ..rough
            },
        ],
        ..base()
    };

    let video = Phase {
        capacity_mbps: 30.0,
        demand_mbps: 15.0,
        forward_ms: 8.0,
        reverse_ms: 8.0,
        seconds: 8.0,
        ..CALM
    };
    let idle_silence_and_stalls = Scenario {
        name: "idle_silence_and_stalls",
        seed: 55,
        phases: vec![
            video,
            // Application limited, then semi-idle.
            Phase {
                demand_mbps: 0.1,
                ..video
            },
            video,
            Phase {
                demand_mbps: 1.2,
                ..video
            },
            // The sender stops.
            Phase {
                demand_mbps: 0.0,
                seconds: 3.0,
                ..video
            },
            video,
            // Feedback stops while video carries on.
            Phase {
                feedback_loss: 1.0,
                seconds: 2.0,
                ..video
            },
            video,
        ],
        actions: vec![
            (43.0, Action::ReceiverStall(250)),
            (45.0, Action::ReceiverStall(120)),
            (46.0, Action::ReceiverStall(600)),
        ],
        ..base()
    };

    let routed = Phase {
        capacity_mbps: 25.0,
        demand_mbps: 10.0,
        forward_ms: 10.0,
        reverse_ms: 10.0,
        seconds: 8.0,
        ..CALM
    };
    let route_shift_and_wrap = Scenario {
        name: "route_shift_and_wrap",
        seed: 66,
        first_seq: 0xFF00,
        // Just short of the 24-bit reference time wrapping.
        receiver_clock_us: (64_000 << 24) - 6_000_000,
        phases: vec![
            routed,
            // Both directions get longer.
            Phase {
                forward_ms: 80.0,
                reverse_ms: 80.0,
                ..routed
            },
            routed,
            // Only the way there gets longer.
            Phase {
                forward_ms: 70.0,
                demand_mbps: 1.0,
                ..routed
            },
            Phase {
                demand_mbps: 2.0,
                ..routed
            },
        ],
        ..base()
    };

    let limited = Phase {
        capacity_mbps: 40.0,
        demand_mbps: 40.0,
        forward_ms: 12.0,
        reverse_ms: 12.0,
        seconds: 30.0,
        ..CALM
    };
    let limits_and_step_down = Scenario {
        name: "limits_and_step_down",
        seed: 77,
        min_bps: 0,
        max_bps: 0,
        phases: vec![limited],
        actions: vec![
            (5.0, Action::Limits(0, 8_000_000)),
            (8.0, Action::Limits(2_000_000, 50_000_000)),
            (12.0, Action::StepDown),
            (12.2, Action::StepDown),
            (15.0, Action::Limits(6_000_000, 6_000_000)),
            (18.0, Action::StepDown),
            (19.0, Action::Limits(300_000, 30_000_000)),
            (22.0, Action::StepDown),
        ],
        ..base()
    };

    let attacked = Phase {
        capacity_mbps: 10.0,
        demand_mbps: 20.0,
        loss: 0.02,
        forward_ms: 25.0,
        reverse_ms: 25.0,
        jitter_ms: 5.0,
        hostile: 0.15,
        seconds: 30.0,
        ..CALM
    };
    let corrupted_feedback = Scenario {
        name: "corrupted_feedback",
        seed: 88,
        first_seq: 65_000,
        phases: vec![attacked],
        ..base()
    };

    // Random scenarios picked because together they reach the rest of the C:
    // route shifts, baseline resets, urgent cuts, forgotten packets.
    let random = |name, seed| Scenario {
        name,
        ..random_scenario(seed)
    };

    vec![
        lan_clean,
        queue_growth_and_recovery,
        random_loss,
        jitter_and_reordering,
        idle_silence_and_stalls,
        route_shift_and_wrap,
        limits_and_step_down,
        corrupted_feedback,
        random("mixed_a", 2665),
        random("mixed_b", 1970),
        random("mixed_c", 2761),
        random("mixed_d", 1032),
    ]
}

/// A scenario with everything drawn at random, to reach the paths the
/// hand-written ones do not.
fn random_scenario(seed: u64) -> Scenario {
    let mut rng = Rng(seed.wrapping_mul(0xD134_2543_DE82_EF95) | 1);
    for _ in 0..8 {
        rng.next();
    }
    fn pick<T: Copy>(rng: &mut Rng, choices: &[T]) -> T {
        choices[rng.next() as usize % choices.len()]
    }
    fn between(rng: &mut Rng, lo: f64, hi: f64) -> f64 {
        lo + rng.unit() * (hi - lo)
    }

    let mut previous = Phase {
        forward_ms: between(&mut rng, 1.0, 80.0),
        ..CALM
    };
    previous.reverse_ms = previous.forward_ms;
    let count = 3 + rng.next() % 12;
    let mut phases = Vec::new();
    for _ in 0..count {
        let mut p = previous;
        p.seconds = between(&mut rng, 0.3, 5.0);
        // Often only one or two things change, so that effects can be seen.
        let churn = pick(&mut rng, &[0.15, 0.35, 0.9]);
        if rng.chance(churn) {
            p.capacity_mbps = pick(&mut rng, &[0.15, 0.5, 1.5, 4.0, 10.0, 25.0, 80.0])
                * between(&mut rng, 0.7, 1.5);
        }
        if rng.chance(churn) {
            p.demand_mbps = match rng.next() % 10 {
                0 => 0.0,
                1 => between(&mut rng, 0.02, 0.6),
                2 | 3 => between(&mut rng, 0.6, 3.0),
                _ => between(&mut rng, 3.0, 45.0),
            };
        }
        if rng.chance(churn) {
            p.loss = pick(&mut rng, &[0.0, 0.0, 0.0, 0.01, 0.04, 0.08, 0.2, 0.5]);
        }
        match rng.next() % 8 {
            // Both directions move together: a route change.
            0 => {
                let step = between(&mut rng, 25.0, 130.0);
                p.forward_ms += step;
                p.reverse_ms += step * between(&mut rng, 0.6, 1.4);
            }
            1 => p.forward_ms += between(&mut rng, 25.0, 130.0),
            2 => p.reverse_ms += between(&mut rng, 25.0, 130.0),
            3 => {
                p.forward_ms = between(&mut rng, 1.0, 60.0);
                p.reverse_ms = p.forward_ms;
            }
            _ => {}
        }
        if rng.chance(churn) {
            p.jitter_ms = pick(&mut rng, &[0.0, 0.3, 1.0, 3.0, 15.0, 60.0, 200.0]);
            p.in_order = rng.chance(0.6);
        }
        p.feedback_loss = if rng.chance(0.15) {
            pick(&mut rng, &[0.1, 0.5, 0.9, 1.0])
        } else {
            0.0
        };
        p.hostile = if rng.chance(0.15) { 0.3 } else { 0.0 };
        p.rtt_every_s = pick(&mut rng, &[0.1, 0.3, 0.5, 0.5, 1.0, 6.0, 12.0]);
        phases.push(p);
        previous = p;
    }

    let total: f64 = phases.iter().map(|p| p.seconds).sum();
    let mut actions = Vec::new();
    for _ in 0..rng.next() % 7 {
        let at = between(&mut rng, 0.0, total);
        let action = match rng.next() % 8 {
            0 => Action::StepDown,
            1 => Action::Limits(
                pick(&mut rng, &[0, 300_000, 2_000_000]),
                pick(&mut rng, &[0, 1_000_000, 8_000_000, 40_000_000]),
            ),
            _ => Action::ReceiverStall(pick(&mut rng, &[60, 90, 150, 300, 700, 1300, 2500, 4000])),
        };
        actions.push((at, action));
    }
    actions.sort_by(|a, b| a.0.total_cmp(&b.0));

    Scenario {
        name: "random",
        seed: rng.next(),
        min_bps: pick(&mut rng, &[0, 0, 300_000, 2_000_000]),
        max_bps: pick(
            &mut rng,
            &[0, 8_000_000, 25_000_000, 60_000_000, 400_000_000],
        ),
        queue_ms: pick(&mut rng, &[30.0, 100.0, 300.0, 1000.0, 3000.0]),
        first_seq: rng.next() as u16,
        receiver_clock_us: (rng.next() % (1 << 41)) as i64,
        phases,
        actions,
    }
}

fn state_hash(states: &[[u64; STATE_WORDS]]) -> u64 {
    states
        .iter()
        .flatten()
        .fold(FNV_OFFSET, |h, w| fnv1a(h, &w.to_le_bytes()))
}

#[test]
fn matches_c_reference() {
    let scenarios = scenarios();
    assert_eq!(scenarios.len(), GOLDEN.len());
    for (scenario, golden) in scenarios.iter().zip(GOLDEN) {
        assert_eq!(scenario.name, golden.name);
        let run = simulate(scenario);
        let name = golden.name;
        // The target first: it says where a difference starts.
        for (i, (got, want)) in run.trace.iter().zip(golden.trace).enumerate() {
            // Other C libraries may round `pow` differently in the last bit.
            let slack = if cfg!(target_os = "linux") {
                0
            } else {
                want / 1000
            };
            assert!(
                got.abs_diff(*want) <= slack,
                "{name}: target {got} instead of {want} at feedback {}",
                (i + 1) * 10
            );
        }
        assert_eq!(run.trace.len(), golden.trace.len(), "{name}");
        if cfg!(target_os = "linux") {
            assert_eq!(
                fnv1a(FNV_OFFSET, run.log.as_bytes()),
                golden.log_hash,
                "{name}: the scenario no longer produces the logged calls; regenerate"
            );
            assert_eq!(state_hash(&run.states), golden.state_hash, "{name}");
        }
    }
}

#[test]
#[ignore = "writes files; see the module documentation"]
fn dump_scenarios() {
    let Some(dir) = std::env::var_os("GOSHVIEW_BWE_TRACE_DIR") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    // `GOSHVIEW_BWE_SEEDS=from..to` dumps random scenarios instead.
    let random: Vec<(String, Scenario)> = match std::env::var("GOSHVIEW_BWE_SEEDS") {
        Ok(range) => {
            let (from, to) = range.split_once("..").expect("from..to");
            (from.parse().unwrap()..to.parse::<u64>().unwrap())
                .map(|seed| (format!("seed{seed}"), random_scenario(seed)))
                .collect()
        }
        Err(_) => scenarios()
            .into_iter()
            .map(|s| (s.name.to_owned(), s))
            .collect(),
    };
    for (name, scenario) in random {
        let run = simulate(&scenario);
        let mut states = String::new();
        for words in &run.states {
            let line: Vec<String> = words.iter().map(u64::to_string).collect();
            writeln!(states, "{}", line.join(" ")).unwrap();
        }
        std::fs::write(dir.join(format!("{name}.log")), &run.log).unwrap();
        std::fs::write(dir.join(format!("{name}.state")), states).unwrap();
    }
}
