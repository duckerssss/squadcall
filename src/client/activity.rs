//! Squadcall stub of Tesseract's background-job tracker: the call code marks
//! jobs with `begin(..)`; there is no activity UI here, so it is a no-op.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum JobKind {
    Loop,
    Periodic,
    OneShot,
}

pub(crate) struct JobGuard;

pub(crate) fn begin(_name: &'static str, _group: &'static str, _kind: JobKind) -> JobGuard {
    JobGuard
}
