//! Exact time arithmetic for edits. `Time`'s operators round what is too fine for 64 bits,
//! which is right for playing a project; edits must refuse it, so what is saved stays exact.

use fc_core::{Rational, RationalError, Time};

use crate::EditError;

fn overflow(_: RationalError) -> EditError {
    EditError::Overflow
}

pub(crate) fn add(a: Time, b: Time) -> Result<Time, EditError> {
    a.checked_add(b).map_err(overflow)
}

pub(crate) fn sub(a: Time, b: Time) -> Result<Time, EditError> {
    a.checked_sub(b).map_err(overflow)
}

pub(crate) fn mul(a: Time, factor: Rational) -> Result<Time, EditError> {
    a.checked_scale(factor).map_err(overflow)
}

pub(crate) fn div(a: Time, divisor: Rational) -> Result<Time, EditError> {
    a.seconds()
        .checked_div(divisor)
        .map(Time::from_seconds)
        .map_err(overflow)
}
