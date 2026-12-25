//! Environment lists as the wrapper sends them: `(name, value)` pairs.

/// Last value of `k` in `env` (later entries win, as with `Command::envs`). On Windows the case
/// of names doesn't count, as for the OS: its shells spell `PATH` as `Path`.
pub fn lookup<'a>(env: &'a [(String, String)], k: &str) -> Option<&'a str> {
    lookup_as(env, k, cfg!(windows))
}

/// [`lookup`], names compared without their case if `any_case`.
fn lookup_as<'a>(env: &'a [(String, String)], k: &str, any_case: bool) -> Option<&'a str> {
    env.iter()
        .rev()
        .find(|(n, _)| n == k || (any_case && n.eq_ignore_ascii_case(k)))
        .map(|(_, v)| v.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_value_wins() {
        let env = [
            ("A".to_string(), "1".to_string()),
            ("B".to_string(), "2".to_string()),
            ("A".to_string(), "3".to_string()),
        ];
        assert_eq!(lookup(&env, "A"), Some("3"));
        assert_eq!(lookup(&env, "B"), Some("2"));
        assert_eq!(lookup(&env, "C"), None);
    }

    /// Windows finds `Path` as `PATH`; elsewhere they are two variables.
    #[test]
    fn case_of_names_counts_but_on_windows() {
        let env = [("Path".to_string(), "x".to_string())];
        assert_eq!(lookup_as(&env, "PATH", true), Some("x"));
        assert_eq!(lookup_as(&env, "PATH", false), None);
        assert_eq!(lookup(&env, "PATH").is_some(), cfg!(windows));
    }
}
