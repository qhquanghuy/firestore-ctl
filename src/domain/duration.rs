use std::fmt;
use std::num::NonZeroU64;
use std::str::FromStr;
use std::time::Duration;

use thiserror::Error;

const DEFAULT_SECS: NonZeroU64 = NonZeroU64::new(60).unwrap();

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("`{0}`: a deadline is a whole number of seconds or minutes above zero, e.g. 30s or 5m")]
pub struct DeadlineError(String);

/// The longest one Firestore call may take. Whole seconds, never zero: a zero deadline would fail
/// every call before it is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallDeadline(NonZeroU64);

impl CallDeadline {
    #[must_use]
    pub const fn from_secs(secs: NonZeroU64) -> Self {
        Self(secs)
    }

    #[must_use]
    pub fn duration(self) -> Duration {
        Duration::from_secs(self.0.get())
    }
}

impl Default for CallDeadline {
    fn default() -> Self {
        Self::from_secs(DEFAULT_SECS)
    }
}

impl FromStr for CallDeadline {
    type Err = DeadlineError;

    fn from_str(text: &str) -> Result<Self, DeadlineError> {
        let seconds = text.strip_suffix('s').map(|number| (number, 1));
        let minutes = || text.strip_suffix('m').map(|number| (number, 60));
        seconds
            .or_else(minutes)
            // `u64::from_str` would accept a leading `+`.
            .filter(|(number, _)| number.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|(number, unit)| number.parse::<u64>().ok()?.checked_mul(unit))
            .and_then(NonZeroU64::new)
            .map(Self::from_secs)
            .ok_or_else(|| DeadlineError(text.to_owned()))
    }
}

/// Always seconds, so that what is printed parses back.
impl fmt::Display for CallDeadline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}s", self.0)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::domain::arb;

    proptest! {
        #![proptest_config(arb::config())]

        #[test]
        fn call_deadline_display_then_parse_is_identity(d in arb::call_deadline()) {
            prop_assert_eq!(d.to_string().parse(), Ok(d));
        }

        #[test]
        fn call_deadline_reads_seconds_and_minutes(n in 1..=u64::MAX / 60) {
            let secs = |s| CallDeadline::from_secs(NonZeroU64::new(s).unwrap());
            prop_assert_eq!(format!("{n}s").parse(), Ok(secs(n)));
            let minutes = format!("{n}m").parse::<CallDeadline>();
            prop_assert_eq!(&minutes, &Ok(secs(60 * n)));
            prop_assert_eq!(minutes.unwrap().to_string(), format!("{}s", 60 * n));
        }
    }

    #[test]
    fn call_deadline_rejects_malformed_text() {
        for text in [
            "",
            "0s",
            "0m",
            "60",
            "1h",
            "5S",
            "+5s",
            "-5s",
            " 5s",
            "5s ",
            "5 s",
            "1.5s",
            "s",
            // Past `u64`, then past it only once the minutes are seconds.
            "18446744073709551616s",
            "307445734561825861m",
        ] {
            let parsed = text.parse::<CallDeadline>();
            assert!(
                matches!(&parsed, Err(e) if e.to_string().contains(text)
                    && e.to_string().contains("30s or 5m")),
                "{text:?} gave {parsed:?}"
            );
        }
    }
}
