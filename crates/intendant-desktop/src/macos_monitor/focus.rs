//! Checked application-local focus observation when the system-wide AX router
//! cannot complete. This never replaces an unavailable element with a safe state.
use super::placement;
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Process {
    pub pid: i32,
    pub birth: (u64, u32),
}

pub(crate) trait Native {
    type Element: PartialEq;
    /// The currently foreground process and its live start identity.
    fn process(&mut self) -> Result<Process, String>;
    /// AXFrontmost on the exact application object retained for `expected`.
    fn frontmost(&mut self) -> Result<bool, String>;
    fn focused(&mut self) -> Result<Self::Element, String>;
    fn element_pid(&mut self, element: &Self::Element) -> Result<i32, String>;
}

fn check<N: Native>(n: &mut N, expected: Process, deadline: Instant) -> Result<(), String> {
    placement::time_left(deadline)?;
    if n.process()? != expected || !n.frontmost()? {
        return Err(
            "foreground application identity/state changed during focus observation".into(),
        );
    }
    placement::time_left(deadline)
}

pub(crate) fn observe<N: Native>(
    n: &mut N,
    expected: Process,
    deadline: Instant,
) -> Result<N::Element, String> {
    if expected.pid <= 0 || expected.birth.0 == 0 || expected.birth.1 >= 1_000_000 {
        return Err("invalid foreground process identity".into());
    }
    check(n, expected, deadline)?;
    let first = n.focused()?;
    if n.element_pid(&first)? != expected.pid {
        return Err("focused element belongs to another process".into());
    }
    check(n, expected, deadline)?;
    let second = n.focused()?;
    if n.element_pid(&second)? != expected.pid || first != second {
        return Err("focused element changed during application observation".into());
    }
    check(n, expected, deadline)?;
    Ok(first)
}
