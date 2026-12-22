//! Times that come from outside: a config value, a service's "try again in".

use std::time::Duration;

/// Ten years, the longest a wait gets. A clock can still reach it, whatever the file says.
const LONGEST: f64 = 315_360_000.0;

/// `value` seconds. What is no length of time (negative, not a number) is none, where
/// [`Duration::from_secs_f64`] would end the program over it.
pub fn seconds(value: f64) -> Duration {
    Duration::from_secs_f64(if value > 0.0 { value.min(LONGEST) } else { 0.0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn any_number_makes_a_wait() {
        assert_eq!(seconds(1.5), Duration::from_millis(1500));
        for none in [0.0, -3.0, f64::NAN, f64::NEG_INFINITY] {
            assert_eq!(seconds(none), Duration::ZERO);
        }
        for long in [1e300, f64::INFINITY] {
            let _ = std::time::Instant::now() + seconds(long);
        }
    }
}
