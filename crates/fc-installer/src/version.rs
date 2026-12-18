//! Comparing Framecut versions (`major.minor.patch[-pre]`), to tell an update from a repair or
//! a downgrade.

use std::cmp::Ordering;

/// Numeric parts compare as numbers (missing parts are 0); a pre-release (`1.0.0-beta`) comes
/// before its release; two pre-releases compare as text.
pub fn compare(a: &str, b: &str) -> Ordering {
    let split = |v: &str| {
        let v = v.trim().trim_start_matches(['v', 'V']);
        let v = v.split('+').next().unwrap_or("");
        match v.split_once('-') {
            Some((core, pre)) => (core.to_string(), Some(pre.to_string())),
            None => (v.to_string(), None),
        }
    };
    let (core_a, pre_a) = split(a);
    let (core_b, pre_b) = split(b);
    let nums = |c: &str| {
        c.split('.')
            .map(|p| p.parse::<u64>().unwrap_or(0))
            .collect::<Vec<_>>()
    };
    let (na, nb) = (nums(&core_a), nums(&core_b));
    for i in 0..na.len().max(nb.len()) {
        let ord = na.get(i).unwrap_or(&0).cmp(nb.get(i).unwrap_or(&0));
        if ord != Ordering::Equal {
            return ord;
        }
    }
    match (pre_a, pre_b) {
        (None, None) => Ordering::Equal,
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (Some(x), Some(y)) => x.cmp(&y),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orders_versions() {
        assert_eq!(compare("0.1.0", "0.1.0"), Ordering::Equal);
        assert_eq!(compare("0.1", "0.1.0"), Ordering::Equal);
        assert_eq!(compare("0.1.0", "0.1.1"), Ordering::Less);
        assert_eq!(compare("0.10.0", "0.9.9"), Ordering::Greater);
        assert_eq!(compare("1.0.0-beta", "1.0.0"), Ordering::Less);
        assert_eq!(compare("1.0.0-beta.2", "1.0.0-beta.1"), Ordering::Greater);
        assert_eq!(compare("v2.0.0", "1.99.0"), Ordering::Greater);
        assert_eq!(compare("1.0.0+build5", "1.0.0"), Ordering::Equal);
    }
}
