//! Checked time arithmetic for edits. `Time`'s operators panic on overflow; edits must
//! return an error instead.

use fc_core::{Rational, Time};

use crate::EditError;

fn lift<E>(result: Result<Rational, E>) -> Result<Time, EditError> {
    result
        .map(Time::from_seconds)
        .map_err(|_| EditError::Overflow)
}

pub(crate) fn add(a: Time, b: Time) -> Result<Time, EditError> {
    lift(a.seconds().checked_add(b.seconds()))
}

pub(crate) fn sub(a: Time, b: Time) -> Result<Time, EditError> {
    lift(a.seconds().checked_sub(b.seconds()))
}

pub(crate) fn mul(a: Time, factor: Rational) -> Result<Time, EditError> {
    lift(a.seconds().checked_mul(factor))
}

pub(crate) fn div(a: Time, divisor: Rational) -> Result<Time, EditError> {
    lift(a.seconds().checked_div(divisor))
}
