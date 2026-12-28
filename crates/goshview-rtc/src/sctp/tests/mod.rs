//! `association`, `liveness` and `partial_reliability` port TailRTC's
//! `test_sctp.c` and `tests/sctp/`. `viewer` covers what the C never did
//! (opening channels, unreliable sending, running either end), and `golden`
//! pins the wire bytes to the C implementation's.

mod association;
mod golden;
mod liveness;
mod partial_reliability;
mod support;
mod viewer;
